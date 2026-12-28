// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::sync::Arc;
use ucc_contracts::{ActionPayload, ActionRequest, CoreCommand, CONTRACT_VERSION};
use ucc_dbus::{
    dispatch_json_rpc_authorized, method_privilege, register_uccd_service, required_access_level,
    AllowAllAuthorizer, DefaultUccdBackend, IpcAccessLevel, IpcRequest, PrivilegeLevel,
    MAX_IDENTIFIER_BYTES, MAX_IPC_FRAME_BYTES, MAX_JSON_PAYLOAD_BYTES, NVIDIA_POWER_OFFSET_MAX_W,
    NVIDIA_POWER_OFFSET_MIN_W, NVIDIA_POWER_OFFSET_RANGE,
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
    let daemon = common::PrivateDbusDaemon::spawn().await;
    let name = format!("com.uniwill.uccd.v4_audit_{}", std::process::id());
    let conn = Builder::address(daemon.address.as_str())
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
    let client = daemon.connect().await;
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
        assert_eq!(
            legacy_methods.len(),
            139,
            "{path} de.uniwill.uccd must expose 130 legacy + 4 additive M16 + 1 notification DND + 2 lightbar power limit + 2 boot flash lighting methods (139 total)"
        );
        assert_eq!(
            primary_methods.len(),
            163,
            "{path} com.uniwill.uccd must expose 139 legacy + 21 v2 EC + 3 dGPU tuning methods (163 total)"
        );
        for additive in [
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
            assert!(
                legacy_methods.contains(additive) && primary_methods.contains(additive),
                "{path} missing additive M16/v1 method {additive} on primary or legacy"
            );
        }
        assert_eq!(
            primary_signals.len(),
            7,
            "{path} com.uniwill.uccd must expose 7 signals"
        );
        assert!(
            legacy_methods.is_subset(&primary_methods),
            "{path} legacy (de.uniwill.uccd) must be a subset of primary (com.uniwill.uccd)"
        );
        let only_primary: std::collections::BTreeSet<String> = primary_methods
            .difference(&legacy_methods)
            .cloned()
            .collect();
        assert_eq!(
            only_primary, v2_ec_methods,
            "{path} only the 21 v2 EC methods may be exclusive to com.uniwill.uccd"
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
    let daemon = common::PrivateDbusDaemon::spawn().await;
    let name = format!("com.uniwill.uccd.rca_parity_{}", std::process::id());
    let conn = Builder::address(daemon.address.as_str())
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
    let client = daemon.connect().await;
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
    assert_eq!(primary_methods.len(), 163);

    for method in &primary_methods {
        let priv_level = method_privilege(method).unwrap_or_else(|| {
            panic!("D-Bus method '{method}' is missing from SSOT method_privilege() table")
        });
        let expected_ipc_level = match priv_level {
            PrivilegeLevel::Read => IpcAccessLevel::Read,
            PrivilegeLevel::Control => IpcAccessLevel::Control,
            PrivilegeLevel::ManageHardware | PrivilegeLevel::ManagePlugins => {
                IpcAccessLevel::ManageHardware
            }
        };
        let req = IpcRequest {
            id: 1,
            method: method.clone(),
            params: serde_json::Value::Null,
        };
        assert_eq!(
            required_access_level(&req),
            Some(expected_ipc_level),
            "IPC required_access_level() for '{method}' must match SSOT method_privilege() tier"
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
        "SetPowerDeviceSettingsJSON",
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

    // Verify dynamic IPC escalation/narrowing for SetPowerDeviceSettingsJSON.
    assert_eq!(
        required_access_level(&IpcRequest {
            id: 390,
            method: "SetPowerDeviceSettingsJSON".to_string(),
            params: serde_json::json!({
                "json": r#"{"enabled":true,"devices":[{"type":"usb","path":"/sys/bus/usb/devices/1-1/power/control","name":"USB","ac_val":"on","type_c_val":"auto","bat_val":"auto"}]}"#
            }),
        }),
        Some(IpcAccessLevel::Control)
    );
    assert_eq!(
        required_access_level(&IpcRequest {
            id: 3901,
            method: "SetPowerDeviceSettingsJSON".to_string(),
            params: serde_json::json!({
                "json": r#"{"enabled":true,"devices":[{"type":"pci","path":"/sys/bus/pci/devices/0000:00:00.0/power/control","name":"PCI","ac_val":"on","type_c_val":"auto","bat_val":"auto"}]}"#
            }),
        }),
        Some(IpcAccessLevel::ManageHardware)
    );
    assert_eq!(
        required_access_level(&IpcRequest {
            id: 391,
            method: "SetPowerDeviceSettingsJSON".to_string(),
            params: serde_json::json!({
                "json": r#"{"enabled":true,"devices":[{"type":"sys","path":"/proc/sys/kernel/nmi_watchdog","name":"NMI","ac_val":"0","type_c_val":"0","bat_val":"0"}]}"#
            }),
        }),
        Some(IpcAccessLevel::ManageHardware)
    );
    assert_eq!(
        required_access_level(&IpcRequest {
            id: 392,
            method: "SetPowerDeviceSettingsJSON".to_string(),
            params: serde_json::json!({ "json": "{bad" }),
        }),
        Some(IpcAccessLevel::ManageHardware)
    );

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
        "SaveHardwareBootLightingJSON",
        "TriggerLightbarAnimation",
        "TriggerLightbarNotification",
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

    // 5. Verify M16 read-only vs ExecuteActionJSON payload elevation over IPC.
    // Note: ActionPayload::Core only defines mutating commands (Control vs ManageHardware);
    // read-only M16 endpoints are GetCapabilitiesJSON / GetActiveLeasesJSON / GetDiagnosticsJSON.
    for read_method in [
        "GetCapabilitiesJSON",
        "GetActiveLeasesJSON",
        "GetDiagnosticsJSON",
    ] {
        let req = IpcRequest {
            id: 400,
            method: read_method.to_string(),
            params: serde_json::json!({}),
        };
        assert_eq!(
            required_access_level(&req),
            Some(IpcAccessLevel::Read),
            "M16 read method '{read_method}' must classify as Read"
        );
    }

    let control_payload = ActionPayload::Core(CoreCommand::SetActiveProfile {
        profile_id: "default_custom_profile".to_string(),
    });
    let control_action = ActionRequest {
        id: control_payload.action_id(),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: control_payload,
        lease: None,
    };
    let control_exec_req = IpcRequest {
        id: 401,
        method: "ExecuteActionJSON".to_string(),
        params: serde_json::json!({
            "requestJson": serde_json::to_string(&control_action).unwrap()
        }),
    };
    assert_eq!(
        required_access_level(&control_exec_req),
        Some(IpcAccessLevel::Control),
        "benign ExecuteActionJSON payload must classify as Control"
    );

    let hw_payload = ActionPayload::Core(CoreCommand::SetNvidiaPowerOffset { offset_watts: 10 });
    let hw_action = ActionRequest {
        id: hw_payload.action_id(),
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms: None,
        payload: hw_payload,
        lease: None,
    };
    let hw_exec_req = IpcRequest {
        id: 402,
        method: "ExecuteActionJSON".to_string(),
        params: serde_json::json!({
            "requestJson": serde_json::to_string(&hw_action).unwrap()
        }),
    };
    assert_eq!(
        required_access_level(&hw_exec_req),
        Some(IpcAccessLevel::ManageHardware),
        "privileged hardware ExecuteActionJSON payload must elevate to ManageHardware"
    );

    let malformed_exec_req = IpcRequest {
        id: 403,
        method: "ExecuteActionJSON".to_string(),
        params: serde_json::json!({ "requestJson": "{malformed" }),
    };
    assert_eq!(
        required_access_level(&malformed_exec_req),
        Some(IpcAccessLevel::ManageHardware),
        "malformed ExecuteActionJSON payload must fail closed to ManageHardware"
    );

    // 6. Verify SSOT NVIDIA power offset range and IPC boundary enforcement.
    assert_eq!(NVIDIA_POWER_OFFSET_MIN_W, -50);
    assert_eq!(NVIDIA_POWER_OFFSET_MAX_W, 100);
    assert_eq!(NVIDIA_POWER_OFFSET_RANGE, -50..=100);

    let backend = DefaultUccdBackend::new();
    for rejected_offset in [-51, 101] {
        let req = IpcRequest {
            id: 500,
            method: "SetNVIDIAPowerOffset".to_string(),
            params: serde_json::json!({ "offset": rejected_offset }),
        };
        let resp = dispatch_json_rpc_authorized(&backend, &req, true);
        assert!(
            !resp.ok,
            "IPC SetNVIDIAPowerOffset must reject out-of-range offset {rejected_offset}"
        );
        let err = resp.error.as_deref().unwrap_or("");
        assert!(
            err.contains("-50..=100"),
            "IPC SetNVIDIAPowerOffset error must report -50..=100 range, got: {err}"
        );
    }
    for accepted_offset in [-50, 100] {
        let req = IpcRequest {
            id: 501,
            method: "SetNVIDIAPowerOffset".to_string(),
            params: serde_json::json!({ "offset": accepted_offset }),
        };
        let resp = dispatch_json_rpc_authorized(&backend, &req, true);
        assert!(
            resp.ok,
            "IPC SetNVIDIAPowerOffset must accept in-range offset {accepted_offset}: {:?}",
            resp.error
        );
        assert_eq!(resp.result, Some(serde_json::json!(true)));
    }
}
