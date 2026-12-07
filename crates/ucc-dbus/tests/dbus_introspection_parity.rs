// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(unix)]
use std::sync::Arc;
use ucc_dbus::{
    method_privilege, register_uccd_service, required_access_level, AllowAllAuthorizer,
    DefaultUccdBackend, IpcRequest, PrivilegeLevel, MAX_IDENTIFIER_BYTES, MAX_IPC_FRAME_BYTES,
    MAX_JSON_PAYLOAD_BYTES,
};
use zbus::{connection::Builder, fdo::IntrospectableProxy};

fn extract_iface<'a>(xml: &'a str, iface: &str) -> &'a str {
    let start_tag = format!("<interface name=\"{iface}\">");
    let start = xml
        .find(&start_tag)
        .unwrap_or_else(|| panic!("Missing {iface} in introspection XML"));
    let rest = &xml[start..];
    let end = rest
        .find("</interface>")
        .expect("unterminated interface block");
    &rest[..end + "</interface>".len()]
}

fn extract_names(block: &str, tag: &str) -> std::collections::BTreeSet<String> {
    let needle = format!("<{tag} name=\"");
    let mut out = std::collections::BTreeSet::new();
    let mut rest = block;
    while let Some(idx) = rest.find(&needle) {
        rest = &rest[idx + needle.len()..];
        let end = rest.find('"').expect("unterminated name attribute");
        out.insert(rest[..end].to_string());
        rest = &rest[end + 1..];
    }
    out
}

#[tokio::test]
async fn export_introspection() {
    let name = format!("com.uniwill.uccd.v4_audit_{}", std::process::id());
    let conn = Builder::session()
        .unwrap()
        .name(name.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    register_uccd_service(
        &conn,
        Arc::new(DefaultUccdBackend::new()),
        Arc::new(AllowAllAuthorizer),
    )
    .await
    .unwrap();
    let client = Builder::session().unwrap().build().await.unwrap();
    let mut xmls = Vec::new();
    for path in ["/com/uniwill/uccd", "/de/uniwill/uccd"] {
        let proxy = IntrospectableProxy::builder(&client)
            .destination(name.as_str())
            .unwrap()
            .path(path)
            .unwrap()
            .build()
            .await
            .unwrap();
        let xml = proxy.introspect().await.unwrap();
        let primary_block = extract_iface(&xml, "com.uniwill.uccd");
        let legacy_block = extract_iface(&xml, "de.uniwill.uccd");
        let primary_methods = extract_names(primary_block, "method");
        let legacy_methods = extract_names(legacy_block, "method");
        let primary_signals = extract_names(primary_block, "signal");
        let legacy_signals = extract_names(legacy_block, "signal");
        assert_eq!(
            primary_methods.len(),
            135,
            "{path} com.uniwill.uccd must expose 130 legacy + 4 additive M16 + 1 notification DND methods (135 total)"
        );
        for additive in [
            "GetCapabilitiesJSON",
            "ExecuteActionJSON",
            "GetActiveLeasesJSON",
            "GetDiagnosticsJSON",
            "TriggerLightbarNotification",
        ] {
            assert!(
                primary_methods.contains(additive),
                "{path} com.uniwill.uccd missing additive M16 method {additive}"
            );
        }
        assert_eq!(
            primary_signals.len(),
            7,
            "{path} com.uniwill.uccd must expose 7 signals"
        );
        assert_eq!(
            primary_methods, legacy_methods,
            "{path} com.uniwill.uccd and de.uniwill.uccd methods must match 1-to-1"
        );
        assert_eq!(
            primary_signals, legacy_signals,
            "{path} com.uniwill.uccd and de.uniwill.uccd signals must match 1-to-1"
        );
        xmls.push(xml);
    }
    assert_eq!(
        xmls[0], xmls[1],
        "primary and alias object paths must expose identical introspection XML"
    );
}

#[tokio::test]
async fn rca_dbus_and_ipc_privilege_and_method_parity() {
    // 1. Verify SSOT payload and identifier limits are aligned across lib, D-Bus, and IPC.
    assert_eq!(MAX_JSON_PAYLOAD_BYTES, 256 * 1024);
    assert_eq!(
        ucc_dbus::interface::MAX_DBUS_JSON_PAYLOAD_BYTES,
        MAX_JSON_PAYLOAD_BYTES
    );
    assert_eq!(MAX_IPC_FRAME_BYTES, MAX_JSON_PAYLOAD_BYTES);
    assert_eq!(ucc_dbus::ipc::MAX_IPC_FRAME_BYTES, MAX_JSON_PAYLOAD_BYTES);
    assert_eq!(MAX_IDENTIFIER_BYTES, 64);
    assert_eq!(
        ucc_dbus::interface::MAX_DBUS_IDENTIFIER_BYTES,
        MAX_IDENTIFIER_BYTES
    );
    assert_eq!(
        ucc_dbus::ipc::MAX_IPC_IDENTIFIER_BYTES,
        MAX_IDENTIFIER_BYTES
    );

    // 2. Introspect live UccdInterface and verify every D-Bus method is covered in method_privilege.
    let name = format!("com.uniwill.uccd.rca_parity_{}", std::process::id());
    let conn = Builder::session()
        .unwrap()
        .name(name.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    register_uccd_service(
        &conn,
        Arc::new(DefaultUccdBackend::new()),
        Arc::new(AllowAllAuthorizer),
    )
    .await
    .unwrap();
    let client = Builder::session().unwrap().build().await.unwrap();
    let proxy = IntrospectableProxy::builder(&client)
        .destination(name.as_str())
        .unwrap()
        .path("/com/uniwill/uccd")
        .unwrap()
        .build()
        .await
        .unwrap();
    let xml = proxy.introspect().await.unwrap();
    let primary_block = extract_iface(&xml, "com.uniwill.uccd");
    let primary_methods = extract_names(primary_block, "method");
    assert_eq!(primary_methods.len(), 135);

    for method in &primary_methods {
        let priv_level = method_privilege(method);
        assert!(
            priv_level.is_some(),
            "D-Bus method '{method}' is missing from SSOT method_privilege() table"
        );
        let req = IpcRequest {
            id: 1,
            method: method.clone(),
            params: serde_json::Value::Null,
        };
        assert!(
            required_access_level(&req).is_some(),
            "D-Bus method '{method}' is missing from IPC required_access_level()"
        );
    }

    // Fail-closed check for unknown methods.
    assert_eq!(method_privilege("UnknownMethodForRcaAudit"), None);

    // 3. Verify key ManageHardware methods never degrade to Read or Control.
    let manage_hw_methods = [
        "SetChargeStartThreshold",
        "SetChargeEndThreshold",
        "SetChargeType",
        "SetChargingProfile",
        "SetChargingPriority",
        "SetNVIDIAPowerOffset",
        "SetWaterCoolerPumpVoltage",
        "TurnOffWaterCoolerFan",
        "TurnOffWaterCoolerPump",
        "SetMuxBootMode",
        "SetModeButtonAction",
        "SetHotkeyAction",
        // Payload-classified methods must fail closed to ManageHardware without payload.
        "ApplyProfile",
        "AddCustomProfile",
        "SaveCustomProfile",
        "UpdateCustomProfile",
        "ApplyFanProfiles",
        "SetFanProfile",
        "SaveCustomFanProfile",
        "SetFanProfileCPU",
        "SetFanProfileDGPU",
        "SetWaterCoolerAutoControl",
        "EnableWaterCooler",
        "SetWaterCoolerFanSpeed",
        "ExecuteActionJSON",
    ];
    for method in manage_hw_methods {
        assert!(
            primary_methods.contains(method),
            "Expected ManageHardware method '{method}' in UccdInterface introspection"
        );
        let level = method_privilege(method);
        assert_eq!(
            level,
            Some(PrivilegeLevel::ManageHardware),
            "Method '{method}' must require ManageHardware (never degrade to Read/Control)"
        );
        assert_ne!(level, Some(PrivilegeLevel::Read));
    }

    // 4. Verify key Control methods remain Control and never degrade to Read.
    let control_methods = [
        "SetActiveProfile",
        "SetTempProfile",
        "DeleteCustomProfile",
        "SetManualPowerMode",
        "SetDisplayBrightness",
        "SetDisplayRefreshRate",
        "SetWebcam",
        "SetFnLockStatus",
        "SetStateMap",
        "SetBatchStateMap",
        "RevertFanProfiles",
        "DeleteCustomFanProfile",
        "SetKeyboardBacklightStatesJSON",
        "SaveCustomKeyboardProfile",
        "DeleteCustomKeyboardProfile",
        "SetLightbarSettingsJSON",
        "TriggerLightbarAnimation",
        "TriggerLightbarNotification",
        "SetPowerDeviceSettingsJSON",
        "ScanPowerDevices",
        "RegisterPowerRequest",
        "UnregisterPowerRequest",
        "SetWaterCoolerLEDColor",
        "TurnOffWaterCoolerLED",
        "SetSensorDataCollectionStatus",
        "SetDGpuD0Metrics",
        "SetMonitorHistoryHorizon",
        "ConsumeModeReapplyPending",
    ];
    for method in control_methods {
        assert!(
            primary_methods.contains(method),
            "Expected Control method '{method}' in UccdInterface introspection"
        );
        let level = method_privilege(method);
        assert_eq!(
            level,
            Some(PrivilegeLevel::Control),
            "Method '{method}' must require Control (never degrade to Read)"
        );
        assert_ne!(level, Some(PrivilegeLevel::Read));
    }
}
