// SPDX-License-Identifier: GPL-3.0-or-later
//! IPC dispatch handlers for Phase 2 `EcExtendedFeatures` and `cpu_load_l2` methods.

use crate::backend::UccdBackend;
use crate::ipc::{IpcRequest, IpcResponse};
use serde_json::Value;

pub(crate) fn str_param<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params.get(key).and_then(|v| v.as_str())
}

pub(crate) fn i32_param(params: &Value, key: &str) -> Option<i32> {
    params
        .get(key)
        .and_then(|v| v.as_i64())
        .and_then(|n| i32::try_from(n).ok())
}

pub(crate) fn bool_param(params: &Value, key: &str) -> Option<bool> {
    params.get(key).and_then(|v| v.as_bool())
}

pub(crate) fn dispatch_ec_ext(
    backend: &dyn UccdBackend,
    req: &IpcRequest,
    p: &Value,
) -> Option<IpcResponse> {
    let resp = match req.method.as_str() {
        // --- Phase 2 EcExtendedFeatures + cpu_load_l2 (Read) ---
        "GetEcExtendedStatusJSON" => {
            IpcResponse::success(req.id, Value::String(backend.get_ec_extended_status_json()))
        }
        "GetEcDiagnosticsJSON" => {
            IpcResponse::success(req.id, Value::String(backend.get_ec_diagnostics_json()))
        }
        "GetCpuLoadL2JSON" => {
            IpcResponse::success(req.id, Value::String(backend.get_cpu_load_l2_json()))
        }
        "GetHasDiscreteGpuEc" => {
            IpcResponse::success(req.id, Value::Bool(backend.get_has_discrete_gpu_ec()))
        }
        "GetWinKeyLock" => IpcResponse::success(req.id, Value::Bool(backend.get_win_key_lock())),
        "GetTouchpadLocked" => {
            IpcResponse::success(req.id, Value::Bool(backend.get_touchpad_locked()))
        }
        "GetTypeCPowerPriority" => {
            IpcResponse::success(req.id, Value::String(backend.get_type_c_power_priority()))
        }
        "GetAcAutoBoot" => IpcResponse::success(req.id, Value::Bool(backend.get_ac_auto_boot())),
        "GetLightbarBatteryStateJSON" => IpcResponse::success(
            req.id,
            Value::String(backend.get_lightbar_battery_state_json()),
        ),
        "GetStorageDrainJSON" => {
            IpcResponse::success(req.id, Value::String(backend.get_storage_drain_json()))
        }
        "GetFanSwitchSpeedJSON" => {
            IpcResponse::success(req.id, Value::String(backend.get_fan_switch_speed_json()))
        }
        "GetTccTargetTempAmd" => IpcResponse::success(
            req.id,
            Value::Number(backend.get_tcc_target_temp_amd().into()),
        ),

        // --- Phase 2 EcExtendedFeatures (ManageHardware) ---
        "SetWinKeyLock" => {
            let Some(locked) = bool_param(p, "locked") else {
                return Some(IpcResponse::failure(req.id, "missing bool param 'locked'"));
            };
            IpcResponse::success(req.id, Value::Bool(backend.set_win_key_lock(locked)))
        }
        "SetTouchpadLocked" => {
            let Some(locked) = bool_param(p, "locked") else {
                return Some(IpcResponse::failure(req.id, "missing bool param 'locked'"));
            };
            IpcResponse::success(req.id, Value::Bool(backend.set_touchpad_locked(locked)))
        }
        "SetTypeCPowerPriority" => {
            let Some(priority) = str_param(p, "priority") else {
                return Some(IpcResponse::failure(
                    req.id,
                    "missing string param 'priority'",
                ));
            };
            if !crate::ec_ext_dbus::is_valid_type_c_power_priority(priority) {
                return Some(IpcResponse::failure(
                    req.id,
                    "expected charging or performance",
                ));
            }
            IpcResponse::success(
                req.id,
                Value::Bool(backend.set_type_c_power_priority(priority.trim())),
            )
        }
        "SetAcAutoBoot" => {
            let Some(enabled) = bool_param(p, "enabled") else {
                return Some(IpcResponse::failure(req.id, "missing bool param 'enabled'"));
            };
            IpcResponse::success(req.id, Value::Bool(backend.set_ac_auto_boot(enabled)))
        }
        "SetLightbarBatteryStateJSON" => {
            let Some(json) = str_param(p, "json") else {
                return Some(IpcResponse::failure(req.id, "missing string param 'json'"));
            };
            if let Err(msg) = crate::ec_ext_dbus::parse_lightbar_battery_patch(json) {
                return Some(IpcResponse::failure(req.id, msg));
            }
            IpcResponse::success(
                req.id,
                Value::Bool(backend.set_lightbar_battery_state_json(json)),
            )
        }
        "SetStorageDrainJSON" => {
            let Some(json) = str_param(p, "json") else {
                return Some(IpcResponse::failure(req.id, "missing string param 'json'"));
            };
            if let Err(msg) = crate::ec_ext_dbus::parse_storage_drain_command(json) {
                return Some(IpcResponse::failure(req.id, msg));
            }
            IpcResponse::success(req.id, Value::Bool(backend.set_storage_drain_json(json)))
        }
        "SetFanSwitchSpeed" => {
            let Some(enabled) = bool_param(p, "enabled") else {
                return Some(IpcResponse::failure(req.id, "missing bool param 'enabled'"));
            };
            let Some(level_i32) = i32_param(p, "level") else {
                return Some(IpcResponse::failure(req.id, "missing int param 'level'"));
            };
            let Ok(level) = u8::try_from(level_i32) else {
                return Some(IpcResponse::failure(req.id, "level must be 0..=127"));
            };
            if !crate::ec_ext_dbus::is_valid_fan_switch_speed(level) {
                return Some(IpcResponse::failure(req.id, "level must be 0..=127"));
            }
            IpcResponse::success(
                req.id,
                Value::Bool(backend.set_fan_switch_speed(enabled, level)),
            )
        }
        "SetTccTargetTempAmd" => {
            let Some(temp_c) = i32_param(p, "tempC").or_else(|| i32_param(p, "temp_c")) else {
                return Some(IpcResponse::failure(req.id, "missing int param 'tempC'"));
            };
            if !crate::ec_ext_dbus::is_valid_amd_tcc_temp(temp_c) {
                return Some(IpcResponse::failure(req.id, "temp_c must be 80..=120"));
            }
            IpcResponse::success(req.id, Value::Bool(backend.set_tcc_target_temp_amd(temp_c)))
        }
        "SetTurboMode0x1A" => {
            IpcResponse::success(req.id, Value::Bool(backend.set_turbo_mode_0x1a()))
        }

        // --- NVIDIA GPU Tuning & Undervolting ---
        "GetDGpuTuningJSON" => {
            IpcResponse::success(req.id, Value::String(backend.get_dgpu_tuning_json()))
        }
        "SetDGpuTuningJSON" => {
            let Some(payload) = str_param(p, "payload").or_else(|| str_param(p, "json")) else {
                return Some(IpcResponse::failure(
                    req.id,
                    "missing string param 'payload'",
                ));
            };
            if let Err(msg) = crate::ec_ext_dbus::validate_dgpu_tuning_json(payload) {
                return Some(IpcResponse::failure(req.id, msg));
            }
            IpcResponse::success(req.id, Value::Bool(backend.set_dgpu_tuning_json(payload)))
        }
        "ResetDGpuTuning" => IpcResponse::success(req.id, Value::Bool(backend.reset_dgpu_tuning())),
        _ => return None,
    };
    Some(resp)
}

#[cfg(test)]
mod tests {
    use crate::backend::DefaultUccdBackend;
    use crate::ipc::{
        access_denied_message, dispatch_json_rpc_authorized, IpcAccessLevel, IpcRequest,
    };
    use serde_json::json;

    #[test]
    fn v2_ec_methods_ipc_dispatch_parity_and_manage_hardware_enforcement() {
        let backend = DefaultUccdBackend::new();
        let getters = [
            "GetEcExtendedStatusJSON",
            "GetEcDiagnosticsJSON",
            "GetCpuLoadL2JSON",
            "GetHasDiscreteGpuEc",
            "GetWinKeyLock",
            "GetTouchpadLocked",
            "GetTypeCPowerPriority",
            "GetAcAutoBoot",
            "GetLightbarBatteryStateJSON",
            "GetStorageDrainJSON",
            "GetFanSwitchSpeedJSON",
            "GetTccTargetTempAmd",
            "GetDGpuTuningJSON",
        ];
        for method in getters {
            let req = IpcRequest {
                id: 100,
                method: method.to_string(),
                params: json!({}),
            };
            let resp = dispatch_json_rpc_authorized(&backend, &req, false);
            assert!(
                resp.ok,
                "unprivileged getter {method} must succeed: {:?}",
                resp.error
            );
        }

        let setters = [
            ("SetWinKeyLock", json!({ "locked": true })),
            ("SetTouchpadLocked", json!({ "locked": true })),
            ("SetTypeCPowerPriority", json!({ "priority": "charging" })),
            ("SetAcAutoBoot", json!({ "enabled": true })),
            (
                "SetLightbarBatteryStateJSON",
                json!({ "json": r#"{"enabled":true,"red":10,"green":20,"blue":30}"# }),
            ),
            (
                "SetStorageDrainJSON",
                json!({ "json": r#"{"action":"stop"}"# }),
            ),
            ("SetFanSwitchSpeed", json!({ "enabled": true, "level": 64 })),
            ("SetTccTargetTempAmd", json!({ "tempC": 95 })),
            ("SetTurboMode0x1A", json!({})),
            (
                "SetDGpuTuningJSON",
                json!({ "payload": r#"{"coreOffsetMhz":100,"memOffsetMhz":250}"# }),
            ),
            ("ResetDGpuTuning", json!({})),
        ];
        for (method, params) in setters {
            let req = IpcRequest {
                id: 101,
                method: method.to_string(),
                params,
            };
            let unpriv = dispatch_json_rpc_authorized(&backend, &req, false);
            assert!(!unpriv.ok, "{method} must deny unprivileged caller");
            assert_eq!(
                unpriv.error.as_deref(),
                Some(access_denied_message(method, IpcAccessLevel::ManageHardware).as_str()),
                "{method} must require ManageHardware"
            );
            let priv_resp = dispatch_json_rpc_authorized(&backend, &req, true);
            assert!(
                priv_resp.ok,
                "{method} must dispatch cleanly for privileged caller: {:?}",
                priv_resp.error
            );
        }
    }

    #[test]
    fn set_type_c_power_priority_trims_before_backend_call() {
        use std::sync::{Arc, Mutex};

        struct RecordingBackend {
            seen: Arc<Mutex<Option<String>>>,
        }
        impl crate::backend::UccdBackend for RecordingBackend {
            fn get_device_name(&self) -> String {
                "test".to_string()
            }
            fn set_type_c_power_priority(&self, priority: &str) -> bool {
                *self.seen.lock().unwrap() = Some(priority.to_string());
                true
            }
        }

        let seen = Arc::new(Mutex::new(None));
        let backend = RecordingBackend {
            seen: Arc::clone(&seen),
        };
        let req = IpcRequest {
            id: 202,
            method: "SetTypeCPowerPriority".to_string(),
            params: json!({ "priority": "  performance  " }),
        };
        let resp = dispatch_json_rpc_authorized(&backend, &req, true);
        assert!(resp.ok, "expected ok: {:?}", resp.error);
        assert_eq!(seen.lock().unwrap().as_deref(), Some("performance"));
    }

    #[test]
    fn set_dgpu_tuning_json_accepts_json_alias_and_rejects_bad_payloads() {
        let backend = DefaultUccdBackend::new();
        let alias_req = IpcRequest {
            id: 301,
            method: "SetDGpuTuningJSON".to_string(),
            params: json!({ "json": r#"{"coreOffsetMhz":50}"# }),
        };
        let alias_resp = dispatch_json_rpc_authorized(&backend, &alias_req, true);
        assert!(
            alias_resp.ok,
            "json alias must succeed: {:?}",
            alias_resp.error
        );

        let non_obj = IpcRequest {
            id: 302,
            method: "SetDGpuTuningJSON".to_string(),
            params: json!({ "payload": "[]" }),
        };
        assert!(!dispatch_json_rpc_authorized(&backend, &non_obj, true).ok);

        let deep = format!("{}0{}", "[".repeat(32), "]".repeat(32));
        let deep_req = IpcRequest {
            id: 303,
            method: "SetDGpuTuningJSON".to_string(),
            params: json!({ "payload": deep }),
        };
        assert!(!dispatch_json_rpc_authorized(&backend, &deep_req, true).ok);

        let oversized = format!(
            r#"{{"pad":"{}"}}"#,
            "a".repeat(crate::MAX_JSON_PAYLOAD_BYTES + 1)
        );
        let big_req = IpcRequest {
            id: 304,
            method: "SetDGpuTuningJSON".to_string(),
            params: json!({ "payload": oversized }),
        };
        assert!(!dispatch_json_rpc_authorized(&backend, &big_req, true).ok);
    }
}
