// SPDX-License-Identifier: GPL-3.0-or-later
//! D-Bus v2 helpers, payload validators, and typed client wrapper for
//! `EcExtendedFeatures` and `cpu_load_l2` endpoints on `com.uniwill.uccd`.

#![forbid(unsafe_code)]

use crate::MAX_JSON_PAYLOAD_BYTES;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use zbus::Connection;

/// Maximum allowed duration for `StorageDrainCommand::Start` (24 hours).
pub const MAX_STORAGE_DRAIN_MINUTES: u16 = 24 * 60;

/// Accepted command payload for `SetStorageDrainJSON`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum StorageDrainCommand {
    Start { minutes: u16, target_percent: u8 },
    Stop,
}

/// Accepted payload for `SetLightbarBatteryStateJSON`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LightbarBatteryPatch {
    pub enabled: bool,
    #[serde(default)]
    pub red: Option<u8>,
    #[serde(default)]
    pub green: Option<u8>,
    #[serde(default)]
    pub blue: Option<u8>,
}

/// Returns `true` when `priority` is a valid `TypeCPowerPriority` D-Bus string.
#[must_use]
pub fn is_valid_type_c_power_priority(priority: &str) -> bool {
    matches!(priority.trim(), "charging" | "performance")
}

/// Parses and validates a `SetLightbarBatteryStateJSON` payload.
pub fn parse_lightbar_battery_patch(json: &str) -> Result<LightbarBatteryPatch, &'static str> {
    if json.len() > MAX_JSON_PAYLOAD_BYTES {
        return Err("lightbar battery JSON payload exceeds max size");
    }
    ucc_contracts::check_json_depth(json, ucc_contracts::MAX_ACTION_JSON_DEPTH)
        .map_err(|_| "lightbar battery JSON exceeds maximum nesting depth")?;
    let patch: LightbarBatteryPatch =
        serde_json::from_str(json).map_err(|_| "invalid lightbar battery JSON")?;
    let rgb_present = [
        patch.red.is_some(),
        patch.green.is_some(),
        patch.blue.is_some(),
    ];
    if rgb_present.iter().any(|&v| v) && !rgb_present.iter().all(|&v| v) {
        return Err("lightbar battery RGB must specify all three channels (red, green, blue)");
    }
    if patch.red.is_some_and(|v| v > 200)
        || patch.green.is_some_and(|v| v > 200)
        || patch.blue.is_some_and(|v| v > 200)
    {
        return Err("lightbar battery RGB channels must be 0..=200");
    }
    Ok(patch)
}

/// Parses and validates a `SetStorageDrainJSON` payload.
pub fn parse_storage_drain_command(json: &str) -> Result<StorageDrainCommand, &'static str> {
    if json.len() > MAX_JSON_PAYLOAD_BYTES {
        return Err("storage drain JSON payload exceeds max size");
    }
    ucc_contracts::check_json_depth(json, ucc_contracts::MAX_ACTION_JSON_DEPTH)
        .map_err(|_| "storage drain JSON exceeds maximum nesting depth")?;
    let cmd: StorageDrainCommand =
        serde_json::from_str(json).map_err(|_| "invalid storage drain JSON")?;
    if let StorageDrainCommand::Start {
        minutes,
        target_percent,
    } = cmd
    {
        if minutes == 0 || minutes > MAX_STORAGE_DRAIN_MINUTES || target_percent > 100 {
            return Err("storage drain requires minutes 1..=1440 and target_percent 0..=100");
        }
    }
    Ok(cmd)
}

/// Returns `true` when `level` is within the valid `0..=127` EC range.
#[must_use]
pub fn is_valid_fan_switch_speed(level: u8) -> bool {
    level <= 0x7F
}

/// Returns `true` when AMD direct TCC temperature is within `80..=120` °C.
#[must_use]
pub fn is_valid_amd_tcc_temp(temp_c: i32) -> bool {
    (80..=120).contains(&temp_c)
}

/// Returns the SSOT [`crate::PrivilegeLevel`] for the 24 primary-only methods
/// (21 v2 `EcExtendedFeatures` + `cpu_load_l2` + 3 NVIDIA dGPU tuning) on `com.uniwill.uccd`.
#[must_use]
pub(crate) fn ec_ext_method_privilege(method: &str) -> Option<crate::PrivilegeLevel> {
    match method {
        "SetWinKeyLock"
        | "SetTouchpadLocked"
        | "SetTypeCPowerPriority"
        | "SetAcAutoBoot"
        | "SetLightbarBatteryStateJSON"
        | "SetStorageDrainJSON"
        | "SetFanSwitchSpeed"
        | "SetTccTargetTempAmd"
        | "SetTurboMode0x1A"
        | "SetDGpuTuningJSON"
        | "ResetDGpuTuning" => Some(crate::PrivilegeLevel::ManageHardware),
        "GetEcExtendedStatusJSON"
        | "GetEcDiagnosticsJSON"
        | "GetCpuLoadL2JSON"
        | "GetHasDiscreteGpuEc"
        | "GetWinKeyLock"
        | "GetTouchpadLocked"
        | "GetTypeCPowerPriority"
        | "GetAcAutoBoot"
        | "GetLightbarBatteryStateJSON"
        | "GetStorageDrainJSON"
        | "GetFanSwitchSpeedJSON"
        | "GetTccTargetTempAmd"
        | "GetDGpuTuningJSON" => Some(crate::PrivilegeLevel::Read),
        _ => None,
    }
}

/// Validates envelope safety (`MAX_JSON_PAYLOAD_BYTES`, nesting depth, valid JSON object) for
/// `SetDGpuTuningJSON` payloads before forwarding to the daemon backend.
pub fn validate_dgpu_tuning_json(payload: &str) -> Result<(), &'static str> {
    if payload.len() > MAX_JSON_PAYLOAD_BYTES {
        return Err("dGPU tuning JSON payload exceeds max size");
    }
    ucc_contracts::check_json_depth(payload, ucc_contracts::MAX_ACTION_JSON_DEPTH)
        .map_err(|_| "dGPU tuning JSON exceeds maximum nesting depth")?;
    let val: serde_json::Value =
        serde_json::from_str(payload).map_err(|_| "invalid dGPU tuning JSON")?;
    if !val.is_object() {
        return Err("dGPU tuning JSON payload must be an object");
    }
    Ok(())
}

/// Typed client wrapper for `com.uniwill.uccd` Phase 2 `EcExtendedFeatures`, `cpu_load_l2`,
/// and NVIDIA dGPU tuning methods.
pub struct UccdEcExtClient<'a> {
    proxy: zbus::Proxy<'a>,
    read_timeout: Duration,
    write_timeout: Duration,
}

impl<'a> UccdEcExtClient<'a> {
    /// Connects to the default `com.uniwill.uccd` service and object path.
    pub async fn new(conn: &Connection) -> zbus::Result<Self> {
        Self::with_target(conn, crate::DBUS_SERVICE, crate::DBUS_PATH).await
    }

    /// Connects to a custom destination service and object path.
    pub async fn with_target(
        conn: &Connection,
        destination: impl TryInto<zbus::names::BusName<'a>, Error = impl Into<zbus::Error>>,
        path: impl TryInto<zbus::zvariant::ObjectPath<'a>, Error = impl Into<zbus::Error>>,
    ) -> zbus::Result<Self> {
        let proxy = zbus::proxy::Builder::new(conn)
            .destination(destination)?
            .path(path)?
            .interface(crate::DBUS_INTERFACE)?
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await?;
        Ok(Self {
            proxy,
            read_timeout: crate::proxy::DEFAULT_PROXY_RPC_TIMEOUT,
            write_timeout: crate::proxy::DEFAULT_PROXY_WRITE_TIMEOUT,
        })
    }

    /// Overrides the per-call read and write timeouts used by this client.
    #[must_use]
    pub fn with_timeouts(mut self, read_timeout: Duration, write_timeout: Duration) -> Self {
        self.read_timeout = read_timeout;
        self.write_timeout = write_timeout;
        self
    }

    /// Returns the configured per-call read timeout.
    #[must_use]
    pub fn read_timeout(&self) -> Duration {
        self.read_timeout
    }

    /// Returns the configured per-call write timeout.
    #[must_use]
    pub fn write_timeout(&self) -> Duration {
        self.write_timeout
    }

    /// Rebuilds the underlying proxy against `conn` using the existing destination and path.
    pub async fn reconnect(&mut self, conn: &Connection) -> zbus::Result<()> {
        let dest = self.proxy.destination().to_owned();
        let path = self.proxy.path().to_owned();
        let fresh = zbus::proxy::Builder::new(conn)
            .destination(dest)?
            .path(path)?
            .interface(crate::DBUS_INTERFACE)?
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await?;
        self.proxy = fresh;
        Ok(())
    }

    /// Rebuilds the underlying proxy against `conn` and invokes `resubscribe` with the fresh
    /// proxy so callers can re-attach signal streams after a reconnect.
    pub async fn reconnect_and_resubscribe<S, F, Fut>(
        &mut self,
        conn: &Connection,
        resubscribe: F,
    ) -> zbus::Result<S>
    where
        F: FnOnce(zbus::Proxy<'a>) -> Fut,
        Fut: std::future::Future<Output = zbus::Result<S>>,
    {
        self.reconnect(conn).await?;
        resubscribe(self.proxy.clone()).await
    }

    /// Opens a fresh system D-Bus connection and returns a connected client.
    pub async fn connect_system() -> zbus::Result<(Connection, UccdEcExtClient<'static>)> {
        let conn = Connection::system().await?;
        let client = UccdEcExtClient::new(&conn).await?;
        Ok((conn, client))
    }

    async fn call_read<R>(&self, method: &'static str) -> zbus::Result<R>
    where
        R: for<'d> zbus::zvariant::DynamicDeserialize<'d>,
    {
        crate::proxy::call_with_timeout(self.read_timeout, self.proxy.call(method, &())).await
    }

    async fn call_write<B>(&self, method: &'static str, body: &B) -> zbus::Result<bool>
    where
        B: serde::ser::Serialize + zbus::zvariant::DynamicType,
    {
        crate::proxy::call_with_timeout(self.write_timeout, self.proxy.call(method, body)).await
    }

    pub async fn get_ec_extended_status_json(&self) -> zbus::Result<String> {
        self.call_read("GetEcExtendedStatusJSON").await
    }

    pub async fn get_ec_diagnostics_json(&self) -> zbus::Result<String> {
        self.call_read("GetEcDiagnosticsJSON").await
    }

    pub async fn get_cpu_load_l2_json(&self) -> zbus::Result<String> {
        self.call_read("GetCpuLoadL2JSON").await
    }

    pub async fn get_has_discrete_gpu_ec(&self) -> zbus::Result<bool> {
        self.call_read("GetHasDiscreteGpuEc").await
    }

    pub async fn get_win_key_lock(&self) -> zbus::Result<bool> {
        self.call_read("GetWinKeyLock").await
    }

    pub async fn set_win_key_lock(&self, locked: bool) -> zbus::Result<bool> {
        self.call_write("SetWinKeyLock", &(locked,)).await
    }

    pub async fn get_touchpad_locked(&self) -> zbus::Result<bool> {
        self.call_read("GetTouchpadLocked").await
    }

    pub async fn set_touchpad_locked(&self, locked: bool) -> zbus::Result<bool> {
        self.call_write("SetTouchpadLocked", &(locked,)).await
    }

    pub async fn get_type_c_power_priority(&self) -> zbus::Result<String> {
        self.call_read("GetTypeCPowerPriority").await
    }

    pub async fn set_type_c_power_priority(&self, priority: &str) -> zbus::Result<bool> {
        if !is_valid_type_c_power_priority(priority) {
            return Err(zbus::Error::FDO(Box::new(zbus::fdo::Error::InvalidArgs(
                "type-C power priority must be 'charging' or 'performance'".to_string(),
            ))));
        }
        self.call_write("SetTypeCPowerPriority", &(priority.trim(),))
            .await
    }

    pub async fn get_ac_auto_boot(&self) -> zbus::Result<bool> {
        self.call_read("GetAcAutoBoot").await
    }

    pub async fn set_ac_auto_boot(&self, enabled: bool) -> zbus::Result<bool> {
        self.call_write("SetAcAutoBoot", &(enabled,)).await
    }

    pub async fn get_lightbar_battery_state_json(&self) -> zbus::Result<String> {
        self.call_read("GetLightbarBatteryStateJSON").await
    }

    pub async fn set_lightbar_battery_state_json(&self, json: &str) -> zbus::Result<bool> {
        parse_lightbar_battery_patch(json).map_err(|msg| {
            zbus::Error::FDO(Box::new(zbus::fdo::Error::InvalidArgs(msg.to_string())))
        })?;
        self.call_write("SetLightbarBatteryStateJSON", &(json,))
            .await
    }

    pub async fn get_storage_drain_json(&self) -> zbus::Result<String> {
        self.call_read("GetStorageDrainJSON").await
    }

    pub async fn set_storage_drain_json(&self, json: &str) -> zbus::Result<bool> {
        parse_storage_drain_command(json).map_err(|msg| {
            zbus::Error::FDO(Box::new(zbus::fdo::Error::InvalidArgs(msg.to_string())))
        })?;
        self.call_write("SetStorageDrainJSON", &(json,)).await
    }

    pub async fn get_fan_switch_speed_json(&self) -> zbus::Result<String> {
        self.call_read("GetFanSwitchSpeedJSON").await
    }

    pub async fn set_fan_switch_speed(&self, enabled: bool, level: u8) -> zbus::Result<bool> {
        if !is_valid_fan_switch_speed(level) {
            return Err(zbus::Error::FDO(Box::new(zbus::fdo::Error::InvalidArgs(
                "fan switch speed level must be 0..=127".to_string(),
            ))));
        }
        self.call_write("SetFanSwitchSpeed", &(enabled, level))
            .await
    }

    pub async fn get_tcc_target_temp_amd(&self) -> zbus::Result<i32> {
        self.call_read("GetTccTargetTempAmd").await
    }

    pub async fn set_tcc_target_temp_amd(&self, temp_c: i32) -> zbus::Result<bool> {
        if !is_valid_amd_tcc_temp(temp_c) {
            return Err(zbus::Error::FDO(Box::new(zbus::fdo::Error::InvalidArgs(
                "AMD TCC target temperature must be 80..=120".to_string(),
            ))));
        }
        self.call_write("SetTccTargetTempAmd", &(temp_c,)).await
    }

    pub async fn set_turbo_mode_0x1a(&self) -> zbus::Result<bool> {
        self.call_write("SetTurboMode0x1A", &()).await
    }

    pub async fn get_dgpu_tuning_json(&self) -> zbus::Result<String> {
        self.call_read("GetDGpuTuningJSON").await
    }

    pub async fn set_dgpu_tuning_json(&self, payload: &str) -> zbus::Result<bool> {
        validate_dgpu_tuning_json(payload).map_err(|msg| {
            zbus::Error::FDO(Box::new(zbus::fdo::Error::InvalidArgs(msg.to_string())))
        })?;
        self.call_write("SetDGpuTuningJSON", &(payload,)).await
    }

    pub async fn reset_dgpu_tuning(&self) -> zbus::Result<bool> {
        self.call_write("ResetDGpuTuning", &()).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validators_accept_valid_and_reject_invalid_payloads() {
        assert!(is_valid_type_c_power_priority("charging"));
        assert!(is_valid_type_c_power_priority("performance"));
        assert!(!is_valid_type_c_power_priority("turbo"));

        assert!(is_valid_fan_switch_speed(0));
        assert!(is_valid_fan_switch_speed(127));
        assert!(!is_valid_fan_switch_speed(128));

        assert!(is_valid_amd_tcc_temp(80));
        assert!(is_valid_amd_tcc_temp(120));
        assert!(!is_valid_amd_tcc_temp(79));
        assert!(!is_valid_amd_tcc_temp(121));

        assert!(parse_lightbar_battery_patch(r#"{"enabled":true}"#).is_ok());
        assert!(
            parse_lightbar_battery_patch(r#"{"enabled":true,"red":10,"green":20,"blue":200}"#)
                .is_ok()
        );
        assert!(parse_lightbar_battery_patch(r#"{"enabled":true,"red":10}"#).is_err());
        assert!(
            parse_lightbar_battery_patch(r#"{"enabled":true,"red":201,"green":0,"blue":0}"#)
                .is_err()
        );

        assert_eq!(
            parse_storage_drain_command(r#"{"action":"stop"}"#),
            Ok(StorageDrainCommand::Stop)
        );
        assert_eq!(
            parse_storage_drain_command(r#"{"action":"start","minutes":120,"target_percent":60}"#),
            Ok(StorageDrainCommand::Start {
                minutes: 120,
                target_percent: 60
            })
        );
        assert!(parse_storage_drain_command(
            r#"{"action":"start","minutes":0,"target_percent":60}"#
        )
        .is_err());
        assert!(parse_storage_drain_command(
            r#"{"action":"start","minutes":1441,"target_percent":60}"#
        )
        .is_err());
        assert!(parse_storage_drain_command(
            r#"{"action":"start","minutes":1440,"target_percent":60}"#
        )
        .is_ok());
        assert!(parse_storage_drain_command(
            r#"{"action":"start","minutes":10,"target_percent":101}"#
        )
        .is_err());

        // Deeply nested JSON must be rejected before deserialization.
        let deep = format!("{}0{}", "[".repeat(32), "]".repeat(32));
        assert!(parse_lightbar_battery_patch(&deep).is_err());
        assert!(parse_storage_drain_command(&deep).is_err());

        // All 11 mutating primary-only methods require ManageHardware; all 13 getters require Read.
        for mutator in [
            "SetWinKeyLock",
            "SetTouchpadLocked",
            "SetTypeCPowerPriority",
            "SetAcAutoBoot",
            "SetLightbarBatteryStateJSON",
            "SetStorageDrainJSON",
            "SetFanSwitchSpeed",
            "SetTccTargetTempAmd",
            "SetTurboMode0x1A",
            "SetDGpuTuningJSON",
            "ResetDGpuTuning",
        ] {
            assert_eq!(
                ec_ext_method_privilege(mutator),
                Some(crate::PrivilegeLevel::ManageHardware),
                "{mutator} must require ManageHardware"
            );
        }
        for getter in [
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
        ] {
            assert_eq!(
                ec_ext_method_privilege(getter),
                Some(crate::PrivilegeLevel::Read),
                "{getter} must require Read"
            );
        }

        // dGPU tuning JSON envelope checks.
        assert!(validate_dgpu_tuning_json("{}").is_ok());
        assert!(validate_dgpu_tuning_json(r#"{"coreOffsetMhz":150,"memOffsetMhz":500}"#).is_ok());
        assert!(validate_dgpu_tuning_json("[]").is_err());
        assert!(validate_dgpu_tuning_json("not-json").is_err());
        assert!(validate_dgpu_tuning_json(&deep).is_err());
        let oversized = format!(r#"{{"pad":"{}"}}"#, "a".repeat(MAX_JSON_PAYLOAD_BYTES + 1));
        assert!(validate_dgpu_tuning_json(&oversized).is_err());
    }
}
