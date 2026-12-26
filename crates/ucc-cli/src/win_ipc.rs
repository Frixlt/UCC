// SPDX-License-Identifier: GPL-3.0-or-later
//! Windows Named Pipe IPC transport for `CliClient` (`\\.\pipe\ucc-rusted`).

use serde_json::{json, Value};
use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use ucc_dbus::{IpcRequest, NamedPipeError, Win32NamedPipeClient, WINDOWS_NAMED_PIPE_PATH};
use zbus::zvariant::OwnedValue;

/// Resolves the Windows Named Pipe path from `UCCD_PIPE_PATH` or the canonical default.
pub fn resolve_pipe_path(pipe_env: Option<&str>) -> String {
    pipe_env
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| WINDOWS_NAMED_PIPE_PATH.to_string())
}

/// Formats a Windows daemon connection error referencing the pipe path and service control command.
pub fn windows_connect_error(pipe_path: &str) -> String {
    format!(
        "Error: Cannot connect to uccd daemon over Windows Named Pipe ({pipe_path}).\nMake sure the uccd service is running: sc query uccd"
    )
}

pub(crate) fn is_access_denied_io_msg(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("(win32 error 5)")
        || lower.contains("(os error 5)")
        || lower.contains("access is denied")
        || lower.contains("access denied")
        || lower.contains("permission denied")
}

fn map_named_pipe_error(err: NamedPipeError) -> zbus::Error {
    match err {
        NamedPipeError::Disconnected => zbus::Error::InputOutput(Arc::new(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "uccd named pipe disconnected",
        ))),
        NamedPipeError::Io(msg) => {
            if is_access_denied_io_msg(&msg) {
                zbus::Error::FDO(Box::new(zbus::fdo::Error::AccessDenied(msg)))
            } else if msg.to_ascii_lowercase().contains("timed out") {
                zbus::Error::InputOutput(Arc::new(io::Error::new(io::ErrorKind::TimedOut, msg)))
            } else {
                zbus::Error::InputOutput(Arc::new(io::Error::new(io::ErrorKind::NotConnected, msg)))
            }
        }
        NamedPipeError::FrameTooLarge { actual, max } => {
            zbus::Error::Failure(format!("IPC frame too large ({actual} > {max} bytes)"))
        }
        NamedPipeError::InvalidFrame(msg) => {
            zbus::Error::Failure(format!("invalid IPC frame: {msg}"))
        }
        NamedPipeError::InvalidAcl(err) => {
            zbus::Error::FDO(Box::new(zbus::fdo::Error::AccessDenied(err.to_string())))
        }
        NamedPipeError::Shutdown => zbus::Error::InputOutput(Arc::new(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "uccd named pipe shutting down",
        ))),
    }
}

const READ_IPC_TIMEOUT_MS: u32 = 12_000;
const WRITE_IPC_TIMEOUT_MS: u32 = 45_000;
const MAX_JSON_DEPTH: usize = 8;

fn map_ipc_failure(msg: String) -> zbus::Error {
    let lower = msg.to_ascii_lowercase();
    // Check unknown-method patterns BEFORE authorization-denied patterns because `ucc-dbus`
    // formats unknown methods on the ACL gate as `"authorization denied: unknown IPC method '...'"`.
    if lower.contains("unknown ipc method") || lower.contains("unknown method") {
        zbus::Error::FDO(Box::new(zbus::fdo::Error::UnknownMethod(msg)))
    } else if lower.contains("authorization denied")
        || lower.contains("unauthorized")
        || lower.contains("access denied")
        || lower.contains("permission denied")
        || lower.contains("not authorized")
    {
        zbus::Error::FDO(Box::new(zbus::fdo::Error::AccessDenied(msg)))
    } else {
        zbus::Error::Failure(msg)
    }
}

fn json_to_owned_value_depth(v: &Value, depth: usize) -> zbus::Result<Option<OwnedValue>> {
    if depth == 0 {
        return Err(zbus::Error::Failure(
            "IPC JSON nesting depth exceeded".to_string(),
        ));
    }
    match v {
        Value::Bool(b) => Ok(Some(OwnedValue::from(*b))),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                if let Ok(i32_val) = i32::try_from(i) {
                    Ok(Some(OwnedValue::from(i32_val)))
                } else {
                    Ok(Some(OwnedValue::from(i)))
                }
            } else if let Some(u) = n.as_u64() {
                Ok(Some(OwnedValue::from(u)))
            } else {
                Ok(n.as_f64().map(OwnedValue::from))
            }
        }
        Value::String(s) => Ok(OwnedValue::try_from(zbus::zvariant::Value::from(s.as_str())).ok()),
        Value::Object(obj) => {
            let mut map: HashMap<String, OwnedValue> = HashMap::with_capacity(obj.len());
            for (k, val) in obj {
                if let Some(ov) = json_to_owned_value_depth(val, depth - 1)? {
                    map.insert(k.clone(), ov);
                }
            }
            Ok(OwnedValue::try_from(zbus::zvariant::Value::from(map)).ok())
        }
        _ => Ok(None),
    }
}

fn json_to_fan_data(val: Value) -> zbus::Result<HashMap<String, OwnedValue>> {
    let Some(obj) = val.as_object() else {
        return Err(zbus::Error::Failure(
            "expected JSON object for fan data".to_string(),
        ));
    };
    let mut out = HashMap::with_capacity(obj.len());
    for (k, v) in obj {
        if let Some(ov) = json_to_owned_value_depth(v, MAX_JSON_DEPTH)? {
            out.insert(k.clone(), ov);
        }
    }
    Ok(out)
}

/// Async-compatible Windows Named Pipe proxy matching the `UccdProxy` method surface used by `ucc-cli`.
#[derive(Clone)]
pub struct Win32IpcProxy {
    client: Arc<Mutex<Option<Win32NamedPipeClient>>>,
    pipe_path: Option<Arc<str>>,
    next_id: Arc<AtomicU64>,
}

impl Win32IpcProxy {
    pub fn from_client_with_path(
        client: Win32NamedPipeClient,
        pipe_path: impl Into<String>,
    ) -> Self {
        Self {
            client: Arc::new(Mutex::new(Some(client))),
            pipe_path: Some(Arc::from(pipe_path.into())),
            next_id: Arc::new(AtomicU64::new(1)),
        }
    }

    /// Sends a lightweight `GetPowerState` read RPC strictly over the active Named Pipe
    /// connection without creating a new connection (`R1-01`), refreshing `last_activity_at`
    /// on `NamedPipeServer`. Returns `Err` if the active session connection was closed or broke.
    pub async fn keepalive_active_connection(&self) -> zbus::Result<()> {
        let _ = self
            .call_raw_with_timeout_and_reconnect(
                "GetPowerState",
                json!({}),
                READ_IPC_TIMEOUT_MS,
                false,
            )
            .await?;
        Ok(())
    }

    async fn call_raw_with_timeout(
        &self,
        method: &'static str,
        params: Value,
        timeout_ms: u32,
    ) -> zbus::Result<Value> {
        let allow_reconnect_retry = allow_reconnect_retry_for_call(method, &params);
        self.call_raw_with_timeout_and_reconnect(method, params, timeout_ms, allow_reconnect_retry)
            .await
    }

    async fn call_raw_with_timeout_and_reconnect(
        &self,
        method: &'static str,
        params: Value,
        timeout_ms: u32,
        allow_reconnect_retry: bool,
    ) -> zbus::Result<Value> {
        let id = loop {
            let candidate = self.next_id.fetch_add(1, Ordering::Relaxed);
            if candidate != 0 {
                break candidate;
            }
        };
        let req = IpcRequest {
            id,
            method: method.to_string(),
            params,
        };
        let timeout_dur = std::time::Duration::from_millis(u64::from(timeout_ms.max(1)));
        #[allow(clippy::disallowed_methods)] // Windows named-pipe RPC deadline tracking
        let now = || std::time::Instant::now();
        let deadline = now() + timeout_dur;
        let client = Arc::clone(&self.client);
        let pipe_path = self.pipe_path.clone();
        let resp = tokio::time::timeout(
            timeout_dur,
            tokio::task::spawn_blocking(move || {
                let mut guard = client.lock().unwrap_or_else(|e| e.into_inner());
                if deadline.saturating_duration_since(now()).is_zero() {
                    return Err(zbus::Error::InputOutput(Arc::new(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "RPC call deadline exceeded",
                    ))));
                }
                if guard.is_none() && allow_reconnect_retry {
                    if let Some(path) = pipe_path.as_deref() {
                        let rem_connect = deadline.saturating_duration_since(now());
                        if rem_connect.is_zero() {
                            return Err(zbus::Error::InputOutput(Arc::new(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "RPC call deadline exceeded",
                            ))));
                        }
                        let connect_ms = u32::try_from(
                            rem_connect.as_millis().clamp(1, u128::from(u32::MAX - 1)),
                        )
                        .unwrap_or(u32::MAX - 1);
                        match Win32NamedPipeClient::connect_with_timeout(path, connect_ms) {
                            Ok(reconnected) => *guard = Some(reconnected),
                            Err(err) => {
                                return Err(map_named_pipe_error(err));
                            }
                        }
                    }
                }
                let rem = deadline.saturating_duration_since(now());
                if rem.is_zero() {
                    return Err(zbus::Error::InputOutput(Arc::new(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "RPC call deadline exceeded",
                    ))));
                }
                let remaining_ms =
                    u32::try_from(rem.as_millis().clamp(1, u128::from(u32::MAX - 1)))
                        .unwrap_or(u32::MAX - 1);
                let Some(pipe) = guard.as_mut() else {
                    return Err(map_named_pipe_error(NamedPipeError::Disconnected));
                };
                match pipe.call_with_timeout(&req, remaining_ms) {
                    Ok(resp) if resp.id == id => Ok(resp),
                    Ok(resp) if resp.id == 0 && !resp.ok => {
                        *guard = None;
                        match resp.error {
                            Some(reason) => Err(map_ipc_failure(reason)),
                            None => Err(map_named_pipe_error(NamedPipeError::InvalidFrame(
                                "server rejected IPC request before decode".to_string(),
                            ))),
                        }
                    }
                    Ok(resp) => {
                        *guard = None;
                        Err(map_named_pipe_error(NamedPipeError::InvalidFrame(format!(
                            "mismatched IPC response id (expected {id}, got {})",
                            resp.id
                        ))))
                    }
                    Err(err @ (NamedPipeError::Disconnected | NamedPipeError::Io(_)))
                        if allow_reconnect_retry
                            && !matches!(
                                &err,
                                NamedPipeError::Io(msg) if is_access_denied_io_msg(msg)
                            ) =>
                    {
                        *guard = None;
                        let Some(path) = pipe_path.as_deref() else {
                            return Err(map_named_pipe_error(err));
                        };
                        let rem_connect2 = deadline.saturating_duration_since(now());
                        if rem_connect2.is_zero() {
                            return Err(zbus::Error::InputOutput(Arc::new(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "RPC call deadline exceeded",
                            ))));
                        }
                        let connect_ms2 = u32::try_from(
                            rem_connect2.as_millis().clamp(1, u128::from(u32::MAX - 1)),
                        )
                        .unwrap_or(u32::MAX - 1);
                        match Win32NamedPipeClient::connect_with_timeout(path, connect_ms2) {
                            Ok(mut reconnected) => {
                                let rem2 = deadline.saturating_duration_since(now());
                                if rem2.is_zero() {
                                    *guard = Some(reconnected);
                                    return Err(zbus::Error::InputOutput(Arc::new(
                                        io::Error::new(
                                            io::ErrorKind::TimedOut,
                                            "RPC call deadline exceeded",
                                        ),
                                    )));
                                }
                                let remaining_ms2 = u32::try_from(
                                    rem2.as_millis().clamp(1, u128::from(u32::MAX - 1)),
                                )
                                .unwrap_or(u32::MAX - 1);
                                let res = reconnected.call_with_timeout(&req, remaining_ms2);
                                match res {
                                    Ok(resp) if resp.id == id => {
                                        *guard = Some(reconnected);
                                        Ok(resp)
                                    }
                                    Ok(resp) if resp.id == 0 && !resp.ok => match resp.error {
                                        Some(reason) => Err(map_ipc_failure(reason)),
                                        None => {
                                            Err(map_named_pipe_error(NamedPipeError::InvalidFrame(
                                                "server rejected IPC request before decode"
                                                    .to_string(),
                                            )))
                                        }
                                    },
                                    Ok(resp) => Err(map_named_pipe_error(
                                        NamedPipeError::InvalidFrame(format!(
                                            "mismatched IPC response id (expected {id}, got {})",
                                            resp.id
                                        )),
                                    )),
                                    Err(err2) => Err(map_named_pipe_error(err2)),
                                }
                            }
                            Err(connect_err @ NamedPipeError::InvalidAcl(_)) => {
                                Err(map_named_pipe_error(connect_err))
                            }
                            Err(NamedPipeError::Io(ref msg)) if is_access_denied_io_msg(msg) => {
                                Err(zbus::Error::FDO(Box::new(zbus::fdo::Error::AccessDenied(
                                    msg.clone(),
                                ))))
                            }
                            Err(_) => Err(map_named_pipe_error(err)),
                        }
                    }
                    Err(err) => {
                        *guard = None;
                        Err(map_named_pipe_error(err))
                    }
                }
            }),
        )
        .await
        .map_err(|_| {
            zbus::Error::InputOutput(Arc::new(io::Error::new(
                io::ErrorKind::TimedOut,
                "RPC call deadline exceeded",
            )))
        })?
        .map_err(|err| zbus::Error::Failure(format!("IPC worker task failed: {err}")))??;

        if resp.ok {
            Ok(resp.result.unwrap_or(Value::Null))
        } else {
            Err(map_ipc_failure(
                resp.error
                    .unwrap_or_else(|| format!("IPC method '{method}' failed")),
            ))
        }
    }

    async fn call_string(&self, method: &'static str, params: Value) -> zbus::Result<String> {
        self.call_string_with_timeout(method, params, READ_IPC_TIMEOUT_MS)
            .await
    }

    async fn call_write_string(&self, method: &'static str, params: Value) -> zbus::Result<String> {
        self.call_string_with_timeout(method, params, WRITE_IPC_TIMEOUT_MS)
            .await
    }

    async fn call_string_with_timeout(
        &self,
        method: &'static str,
        params: Value,
        timeout_ms: u32,
    ) -> zbus::Result<String> {
        let val = self
            .call_raw_with_timeout(method, params, timeout_ms)
            .await?;
        val.as_str().map(ToOwned::to_owned).ok_or_else(|| {
            zbus::Error::Failure(format!("IPC method '{method}' returned non-string result"))
        })
    }

    async fn call_bool(&self, method: &'static str, params: Value) -> zbus::Result<bool> {
        self.call_bool_with_timeout(method, params, READ_IPC_TIMEOUT_MS)
            .await
    }

    async fn call_write_bool(&self, method: &'static str, params: Value) -> zbus::Result<bool> {
        self.call_bool_with_timeout(method, params, WRITE_IPC_TIMEOUT_MS)
            .await
    }

    async fn call_bool_with_timeout(
        &self,
        method: &'static str,
        params: Value,
        timeout_ms: u32,
    ) -> zbus::Result<bool> {
        let val = self
            .call_raw_with_timeout(method, params, timeout_ms)
            .await?;
        val.as_bool().ok_or_else(|| {
            zbus::Error::Failure(format!("IPC method '{method}' returned non-bool result"))
        })
    }

    async fn call_i32(&self, method: &'static str, params: Value) -> zbus::Result<i32> {
        let val = self
            .call_raw_with_timeout(method, params, READ_IPC_TIMEOUT_MS)
            .await?;
        val.as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .ok_or_else(|| {
                zbus::Error::Failure(format!("IPC method '{method}' returned non-i32 result"))
            })
    }

    async fn call_fan_data(
        &self,
        method: &'static str,
    ) -> zbus::Result<HashMap<String, OwnedValue>> {
        let val = self
            .call_raw_with_timeout(method, json!({}), READ_IPC_TIMEOUT_MS)
            .await?;
        json_to_fan_data(val)
    }
}

macro_rules! ipc_no_arg {
    ($( $fn_name:ident => $method:literal : $ret:ty [ $helper:ident ] ),* $(,)?) => {
        impl Win32IpcProxy {
            $(
                pub async fn $fn_name(&self) -> zbus::Result<$ret> {
                    self.$helper($method, json!({})).await
                }
            )*
        }
    };
}

ipc_no_arg! {
    get_active_profile_json => "GetActiveProfileJSON": String [call_string],
    get_available_epps => "GetAvailableEPPs": String [call_string],
    get_available_governors => "GetAvailableGovernors": String [call_string],
    get_charge_end_available_thresholds => "GetChargeEndAvailableThresholds": String [call_string],
    get_charge_end_threshold => "GetChargeEndThreshold": i32 [call_i32],
    get_charge_start_available_thresholds => "GetChargeStartAvailableThresholds": String [call_string],
    get_charge_start_threshold => "GetChargeStartThreshold": i32 [call_i32],
    get_charge_type => "GetChargeType": String [call_string],
    get_charging_priorities_available => "GetChargingPrioritiesAvailable": String [call_string],
    get_charging_profiles_available => "GetChargingProfilesAvailable": String [call_string],
    get_cpu_core_count => "GetCpuCoreCount": i32 [call_i32],
    get_cpu_frequency_limits_json => "GetCpuFrequencyLimitsJSON": String [call_string],
    get_cpu_frequency_mhz => "GetCpuFrequencyMHz": i32 [call_i32],
    get_cpu_power_values_json => "GetCpuPowerValuesJSON": String [call_string],
    get_current_charging_priority => "GetCurrentChargingPriority": String [call_string],
    get_current_charging_profile => "GetCurrentChargingProfile": String [call_string],
    get_custom_fan_profiles_json => "GetCustomFanProfilesJSON": String [call_string],
    get_custom_keyboard_profiles_json => "GetCustomKeyboardProfilesJSON": String [call_string],
    get_custom_profiles_json => "GetCustomProfilesJSON": String [call_string],
    get_default_profiles_json => "GetDefaultProfilesJSON": String [call_string],
    get_device_name => "GetDeviceName": String [call_string],
    get_diagnostics_json => "GetDiagnosticsJSON": String [call_string],
    get_mux_state_json => "GetMuxStateJSON": String [call_string],
    get_dgpu_info_values_json => "GetDGpuInfoValuesJSON": String [call_string],
    get_display_brightness => "GetDisplayBrightness": i32 [call_i32],
    get_driver_health_json => "GetDriverHealthJSON": String [call_string],
    get_fan_profile_names => "GetFanProfileNames": String [call_string],
    get_fn_lock_status => "GetFnLockStatus": bool [call_bool],
    get_hotkey_actions_json => "GetHotkeyActionsJSON": String [call_string],
    get_igpu_info_values_json => "GetIGpuInfoValuesJSON": String [call_string],
    get_keyboard_backlight_capabilities_json => "GetKeyboardBacklightCapabilitiesJSON": String [call_string],
    get_keyboard_backlight_states_json => "GetKeyboardBacklightStatesJSON": String [call_string],
    get_lightbar_settings_json => "GetLightbarSettingsJSON": String [call_string],
    get_lightbar_status_json => "GetLightbarStatusJSON": String [call_string],
    get_nvidia_power_ctrl_available => "GetNVIDIAPowerCTRLAvailable": bool [call_bool],
    get_nvidia_power_ctrl_default_power_limit => "GetNVIDIAPowerCTRLDefaultPowerLimit": i32 [call_i32],
    get_nvidia_power_ctrl_max_power_limit => "GetNVIDIAPowerCTRLMaxPowerLimit": i32 [call_i32],
    get_power_device_settings_json => "GetPowerDeviceSettingsJSON": String [call_string],
    get_power_device_status_json => "GetPowerDeviceStatusJSON": String [call_string],
    get_power_policy_json => "GetPowerPolicyJSON": String [call_string],
    get_power_state => "GetPowerState": String [call_string],
    get_profiles_json => "GetProfilesJSON": String [call_string],
    get_settings_json => "GetSettingsJSON": String [call_string],
    get_system_info_json => "GetSystemInfoJSON": String [call_string],
    get_water_cooler_connected => "GetWaterCoolerConnected": bool [call_bool],
    get_water_cooler_fan_speed => "GetWaterCoolerFanSpeed": i32 [call_i32],
    get_water_cooler_pump_level => "GetWaterCoolerPumpLevel": i32 [call_i32],
    get_water_cooler_supported => "GetWaterCoolerSupported": bool [call_bool],
    get_webcam_sw_status => "GetWebcamSWStatus": bool [call_bool],
    is_water_cooler_enabled => "IsWaterCoolerEnabled": bool [call_bool],
    odm_power_limits_json => "ODMPowerLimitsJSON": String [call_string],
    revert_fan_profiles => "RevertFanProfiles": bool [call_write_bool],
    scan_power_devices => "ScanPowerDevices": bool [call_write_bool],
    turn_off_water_cooler_led => "TurnOffWaterCoolerLED": bool [call_write_bool],
}

impl Win32IpcProxy {
    pub async fn get_fan_data_cpu(&self) -> zbus::Result<HashMap<String, OwnedValue>> {
        self.call_fan_data("GetFanDataCPU").await
    }
    pub async fn get_fan_data_gpu1(&self) -> zbus::Result<HashMap<String, OwnedValue>> {
        self.call_fan_data("GetFanDataGPU1").await
    }
    pub async fn get_fan_data_gpu2(&self) -> zbus::Result<HashMap<String, OwnedValue>> {
        self.call_fan_data("GetFanDataGPU2").await
    }
    pub async fn apply_fan_profiles(&self, fan_profiles_json: &str) -> zbus::Result<bool> {
        self.call_write_bool(
            "ApplyFanProfiles",
            json!({ "fanProfilesJson": fan_profiles_json }),
        )
        .await
    }
    pub async fn apply_profile(&self, profile_json: &str) -> zbus::Result<bool> {
        self.call_write_bool("ApplyProfile", json!({ "profileJson": profile_json }))
            .await
    }

    pub async fn delete_custom_profile(&self, profile_id: &str) -> zbus::Result<bool> {
        self.call_write_bool("DeleteCustomProfile", json!({ "profileId": profile_id }))
            .await
    }

    pub async fn enable_water_cooler(&self, enable: bool) -> zbus::Result<bool> {
        self.call_write_bool("EnableWaterCooler", json!({ "enable": enable }))
            .await
    }

    pub async fn execute_action_json(&self, request_json: &str) -> zbus::Result<String> {
        self.call_write_string("ExecuteActionJSON", json!({ "requestJson": request_json }))
            .await
    }

    pub async fn get_fan_profile(&self, name: &str) -> zbus::Result<String> {
        self.call_string("GetFanProfile", json!({ "name": name }))
            .await
    }

    pub async fn save_custom_profile(&self, profile_json: &str) -> zbus::Result<bool> {
        self.call_write_bool("SaveCustomProfile", json!({ "profileJson": profile_json }))
            .await
    }

    pub async fn set_active_profile(&self, id: &str) -> zbus::Result<bool> {
        self.call_write_bool("SetActiveProfile", json!({ "id": id }))
            .await
    }

    pub async fn set_charge_end_threshold(&self, value: i32) -> zbus::Result<bool> {
        self.call_write_bool("SetChargeEndThreshold", json!({ "value": value }))
            .await
    }

    pub async fn set_charge_start_threshold(&self, value: i32) -> zbus::Result<bool> {
        self.call_write_bool("SetChargeStartThreshold", json!({ "value": value }))
            .await
    }

    pub async fn set_charging_priority(&self, priority_descriptor: &str) -> zbus::Result<bool> {
        self.call_write_bool(
            "SetChargingPriority",
            json!({ "priority": priority_descriptor }),
        )
        .await
    }

    pub async fn set_charging_profile(&self, profile_descriptor: &str) -> zbus::Result<bool> {
        self.call_write_bool(
            "SetChargingProfile",
            json!({ "profile": profile_descriptor }),
        )
        .await
    }

    pub async fn set_display_brightness(&self, brightness: i32) -> zbus::Result<bool> {
        self.call_write_bool("SetDisplayBrightness", json!({ "brightness": brightness }))
            .await
    }

    pub async fn set_keyboard_backlight_states_json(
        &self,
        keyboard_backlight_states_json: &str,
    ) -> zbus::Result<bool> {
        self.call_write_bool(
            "SetKeyboardBacklightStatesJSON",
            json!({ "json": keyboard_backlight_states_json }),
        )
        .await
    }

    pub async fn set_lightbar_settings_json(&self, json: &str) -> zbus::Result<bool> {
        self.call_write_bool("SetLightbarSettingsJSON", json!({ "json": json }))
            .await
    }

    pub async fn set_manual_power_mode(&self, mode_val: &str) -> zbus::Result<bool> {
        self.call_write_bool("SetManualPowerMode", json!({ "mode": mode_val }))
            .await
    }

    pub async fn set_power_device_settings_json(&self, json: &str) -> zbus::Result<bool> {
        self.call_write_bool("SetPowerDeviceSettingsJSON", json!({ "json": json }))
            .await
    }

    pub async fn set_state_map(&self, state: &str, profile_id: &str) -> zbus::Result<bool> {
        self.call_write_bool(
            "SetStateMap",
            json!({ "state": state, "profileId": profile_id }),
        )
        .await
    }
    pub async fn set_temp_profile(&self, profile_name: &str) -> zbus::Result<bool> {
        self.call_write_bool("SetTempProfile", json!({ "profileName": profile_name }))
            .await
    }
    pub async fn set_water_cooler_fan_speed(&self, duty_cycle_percent: i32) -> zbus::Result<bool> {
        self.call_write_bool(
            "SetWaterCoolerFanSpeed",
            json!({ "speed": duty_cycle_percent }),
        )
        .await
    }
    pub async fn set_water_cooler_led_color(
        &self,
        red: i32,
        green: i32,
        blue: i32,
        mode_val: i32,
    ) -> zbus::Result<bool> {
        self.call_write_bool(
            "SetWaterCoolerLEDColor",
            json!({ "red": red, "green": green, "blue": blue, "mode": mode_val }),
        )
        .await
    }
    pub async fn set_water_cooler_pump_voltage(&self, voltage: i32) -> zbus::Result<bool> {
        if !ucc_dbus::is_valid_pump_voltage_code(voltage) {
            return Err(zbus::Error::Failure(format!(
                "unsupported pump voltage code {voltage} (allowed: 0, 2, 3, 4)"
            )));
        }
        self.call_write_bool("SetWaterCoolerPumpVoltage", json!({ "voltage": voltage }))
            .await
    }

    pub async fn set_webcam(&self, enabled: bool) -> zbus::Result<bool> {
        self.call_write_bool("SetWebcam", json!({ "enabled": enabled }))
            .await
    }

    pub async fn set_fn_lock_status(&self, status: bool) -> zbus::Result<()> {
        let _ = self
            .call_raw_with_timeout(
                "SetFnLockStatus",
                json!({ "status": status }),
                WRITE_IPC_TIMEOUT_MS,
            )
            .await?;
        Ok(())
    }

    pub async fn set_hotkey_action(&self, key: &str, action: &str) -> zbus::Result<bool> {
        self.call_write_bool("SetHotkeyAction", json!({ "key": key, "action": action }))
            .await
    }

    pub async fn set_mux_boot_mode(&self, mode: &str) -> zbus::Result<bool> {
        self.call_write_bool("SetMuxBootMode", json!({ "mode": mode }))
            .await
    }

    pub async fn trigger_lightbar_animation(&self, force: bool) -> zbus::Result<bool> {
        self.call_write_bool("TriggerLightbarAnimation", json!({ "force": force }))
            .await
    }
}

fn is_idempotent_lease_release_request(params: &Value) -> bool {
    let Some(raw) = params.get("requestJson").and_then(Value::as_str) else {
        return false;
    };
    let Ok(req) = ucc_contracts::ActionRequest::parse_pre_auth(raw) else {
        return false;
    };
    req.lease.is_none()
        && req.id.as_str() == "core.lease.release"
        && matches!(
            req.payload,
            ucc_contracts::ActionPayload::Core(ucc_contracts::CoreCommand::ReleaseLease { .. })
        )
}

fn allow_reconnect_retry_for_call(method: &str, params: &Value) -> bool {
    method.starts_with("Get")
        || matches!(method, "IsWaterCoolerEnabled" | "ODMPowerLimitsJSON")
        || (method == "SetTempProfile"
            && params
                .get("profileName")
                .and_then(Value::as_str)
                .is_some_and(|name| name.trim().is_empty()))
        || (method == "ExecuteActionJSON" && is_idempotent_lease_release_request(params))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::extract_variant_i32;

    #[test]
    fn json_to_fan_data_preserves_nested_objects() {
        let raw = serde_json::json!({
            "temp": { "timestamp": 1234567_i64, "data": 62 },
            "speed": { "timestamp": 1234567_i64, "data": 45 },
            "realRpm": { "timestamp": 1234567_i64, "data": 3200 }
        });
        let map = json_to_fan_data(raw).expect("fan data map");
        assert_eq!(extract_variant_i32(map.get("temp").unwrap()), Some(62));
        assert_eq!(extract_variant_i32(map.get("speed").unwrap()), Some(45));
        assert_eq!(extract_variant_i32(map.get("realRpm").unwrap()), Some(3200));
    }

    #[test]
    fn map_named_pipe_error_maps_access_denied_io_to_fdo_access_denied() {
        let err = map_named_pipe_error(NamedPipeError::Io(
            "CreateFileW failed (win32 error 5): Access denied".into(),
        ));
        assert!(matches!(
            err,
            zbus::Error::FDO(ref inner) if matches!(**inner, zbus::fdo::Error::AccessDenied(_))
        ));
        assert!(ucc_dbus::is_access_denied(&err));

        let non_denied = map_named_pipe_error(NamedPipeError::Io("pipe busy".into()));
        assert!(matches!(non_denied, zbus::Error::InputOutput(_)));
        assert!(!ucc_dbus::is_access_denied(&non_denied));
    }

    #[test]
    fn map_ipc_failure_classifies_ucc_dbus_unknown_method_and_auth_denied() {
        assert!(matches!(
            map_ipc_failure("authorization denied: unknown IPC method 'ExecuteActionJSON'".into()),
            zbus::Error::FDO(err) if matches!(*err, zbus::fdo::Error::UnknownMethod(_))
        ));
        assert!(matches!(
            map_ipc_failure("unknown IPC method 'LegacyMethod'".into()),
            zbus::Error::FDO(err) if matches!(*err, zbus::fdo::Error::UnknownMethod(_))
        ));
        assert!(matches!(
            map_ipc_failure("authorization denied: method 'SetActiveProfile' requires control privilege".into()),
            zbus::Error::FDO(err) if matches!(*err, zbus::fdo::Error::AccessDenied(_))
        ));
    }

    #[test]
    fn allow_reconnect_retry_covers_reads_and_idempotent_lease_release() {
        assert!(allow_reconnect_retry_for_call(
            "GetActiveProfileJSON",
            &json!({})
        ));
        assert!(allow_reconnect_retry_for_call(
            "IsWaterCoolerEnabled",
            &json!({})
        ));
        assert!(allow_reconnect_retry_for_call(
            "ODMPowerLimitsJSON",
            &json!({})
        ));
        assert!(allow_reconnect_retry_for_call(
            "SetTempProfile",
            &json!({ "profileName": "" })
        ));
        assert!(!allow_reconnect_retry_for_call(
            "SetTempProfile",
            &json!({ "profileName": "Balanced" })
        ));
        let release_req_json = serde_json::to_string(&ucc_contracts::ActionRequest {
            id: ucc_contracts::ActionId::new("core.lease.release"),
            schema_version: ucc_contracts::CONTRACT_VERSION,
            idempotency_key: None,
            expected_revision: None,
            deadline_ms: None,
            payload: ucc_contracts::ActionPayload::Core(ucc_contracts::CoreCommand::ReleaseLease {
                lease_id: 42,
            }),
            lease: None,
        })
        .expect("serialize release lease request");
        assert!(allow_reconnect_retry_for_call(
            "ExecuteActionJSON",
            &json!({ "requestJson": release_req_json })
        ));
        let forged_id_req_json = serde_json::to_string(&ucc_contracts::ActionRequest {
            id: ucc_contracts::ActionId::new("core.lease.release"),
            schema_version: ucc_contracts::CONTRACT_VERSION,
            idempotency_key: None,
            expected_revision: None,
            deadline_ms: None,
            payload: ucc_contracts::ActionPayload::Core(
                ucc_contracts::CoreCommand::SetActiveProfile {
                    profile_id: "Balanced".to_string(),
                },
            ),
            lease: None,
        })
        .expect("serialize forged id request");
        assert!(!allow_reconnect_retry_for_call(
            "ExecuteActionJSON",
            &json!({ "requestJson": forged_id_req_json })
        ));
        let set_active_req_json = serde_json::to_string(&ucc_contracts::ActionRequest {
            id: ucc_contracts::ActionId::new("core.profile.set_active"),
            schema_version: ucc_contracts::CONTRACT_VERSION,
            idempotency_key: None,
            expected_revision: None,
            deadline_ms: None,
            payload: ucc_contracts::ActionPayload::Core(
                ucc_contracts::CoreCommand::SetActiveProfile {
                    profile_id: "Balanced".to_string(),
                },
            ),
            lease: None,
        })
        .expect("serialize set_active request");
        assert!(!allow_reconnect_retry_for_call(
            "ExecuteActionJSON",
            &json!({ "requestJson": set_active_req_json })
        ));
        assert!(!allow_reconnect_retry_for_call(
            "ExecuteActionJSON",
            &json!({
                "requestJson": r#"{"id":"core.lease.release","payload":{"Core":{"ReleaseLease":{"lease_id":"l1"}}}}"#
            })
        ));
        assert!(!allow_reconnect_retry_for_call(
            "SetActiveProfile",
            &json!({ "id": "Balanced" })
        ));
    }

    #[test]
    fn json_to_fan_data_rejects_excessive_nesting_depth() {
        let mut at_limit = json!(42);
        for _ in 0..MAX_JSON_DEPTH {
            at_limit = json!({ "next": at_limit });
        }
        assert!(
            json_to_fan_data(at_limit).is_ok(),
            "JSON exactly at MAX_JSON_DEPTH must be accepted"
        );

        let mut nested = json!(42);
        for _ in 0..=MAX_JSON_DEPTH {
            nested = json!({ "next": nested });
        }
        let err = json_to_fan_data(nested).expect_err("deep JSON must fail closed");
        assert!(
            err.to_string().contains("depth"),
            "unexpected error for excessive nesting depth: {err}"
        );
    }
}
