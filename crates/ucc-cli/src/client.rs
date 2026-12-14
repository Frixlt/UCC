// SPDX-License-Identifier: GPL-3.0-or-later
//! D-Bus client wrapper for UCC CLI commands.

use serde_json::Value;
use std::collections::HashMap;
#[cfg(not(windows))]
use std::fmt::Display;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use ucc_dbus::DBUS_SERVICE;
#[cfg(not(windows))]
use ucc_dbus::{UccdProxy, DBUS_INTERFACE, DBUS_PATH};
#[cfg(not(windows))]
use zbus::names::BusName;
use zbus::zvariant::{OwnedValue, Value as ZValue};
#[cfg(not(windows))]
use zbus::Connection;

pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(12);
pub const WRITE_RPC_TIMEOUT: Duration = Duration::from_secs(45);

/// Maximum number of concurrent read RPCs issued by a single `CliClient`.
/// Kept strictly below the daemon's `MAX_PER_SENDER_READ_AUTH = 8` limit so
/// multi-call commands such as `ucc-cli status` do not trip read auth throttling.
pub const MAX_CONCURRENT_READ_RPCS: usize = 6;

/// Parse an explicit boolean environment variable (`1`/`true`/`yes`/`on` vs `0`/`false`/`no`/`off`).
/// Unrecognized or empty values return `None`.
pub fn parse_env_bool(val: &str) -> Option<bool> {
    let trimmed = val.trim();
    if trimmed.eq_ignore_ascii_case("1")
        || trimmed.eq_ignore_ascii_case("true")
        || trimmed.eq_ignore_ascii_case("yes")
        || trimmed.eq_ignore_ascii_case("on")
    {
        Some(true)
    } else if trimmed.eq_ignore_ascii_case("0")
        || trimmed.eq_ignore_ascii_case("false")
        || trimmed.eq_ignore_ascii_case("no")
        || trimmed.eq_ignore_ascii_case("off")
    {
        Some(false)
    } else {
        None
    }
}

/// Resolved D-Bus service name and bus selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbusTarget {
    pub service_name: String,
    pub use_session: bool,
}

/// Resolve D-Bus service name and bus from optional `UCCD_DBUS_SERVICE` and `UCCD_DBUS_SESSION` values.
///
/// - `UCCD_DBUS_SERVICE` is trimmed and empty values are ignored (falling back to `DBUS_SERVICE`).
/// - An explicit `UCCD_DBUS_SESSION` boolean (`1`/`true`/`yes`/`on` or `0`/`false`/`no`/`off`)
///   overrides the default `custom_service.is_some()` bus selection.
pub fn resolve_dbus_target(service_env: Option<&str>, session_env: Option<&str>) -> DbusTarget {
    let custom_service = service_env
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let session_override = session_env.and_then(parse_env_bool);
    let use_session = session_override.unwrap_or(custom_service.is_some());
    let service_name = custom_service.unwrap_or_else(|| DBUS_SERVICE.to_string());
    DbusTarget {
        service_name,
        use_session,
    }
}

/// Format a D-Bus daemon connection error message referencing the actual service name and bus.
pub fn daemon_connect_error(service_name: &str, use_session: bool) -> String {
    let bus_name = if use_session { "session" } else { "system" };
    if use_session {
        format!(
            "Error: Cannot connect to uccd daemon ({service_name} on {bus_name} bus).\nMake sure the daemon is running on the {bus_name} bus."
        )
    } else {
        format!(
            "Error: Cannot connect to uccd daemon ({service_name} on {bus_name} bus).\nMake sure uccd is running: systemctl status uccd"
        )
    }
}

/// Returns `true` if `err` is a D-Bus or Polkit `AccessDenied` authorization error.
pub fn is_access_denied(err: &zbus::Error) -> bool {
    match err {
        zbus::Error::MethodError(name, _, _) => {
            let s = name.as_str();
            s == "org.freedesktop.DBus.Error.AccessDenied"
                || s == "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired"
                || s == "org.freedesktop.DBus.Error.AuthFailed"
                || s == "org.freedesktop.PolicyKit1.Error.NotAuthorized"
                || s.ends_with(".AccessDenied")
        }
        zbus::Error::FDO(fdo) => matches!(
            **fdo,
            zbus::fdo::Error::AccessDenied(_)
                | zbus::fdo::Error::InteractiveAuthorizationRequired(_)
                | zbus::fdo::Error::AuthFailed(_)
        ),
        _ => false,
    }
}

/// Returns `true` if `err` represents a D-Bus transport or connection failure.
pub fn is_transport_error(err: &zbus::Error) -> bool {
    match err {
        zbus::Error::InputOutput(_)
        | zbus::Error::Address(_)
        | zbus::Error::Handshake(_)
        | zbus::Error::Connection(_, _) => true,
        zbus::Error::MethodError(name, _, _) => matches!(
            name.as_str(),
            "org.freedesktop.DBus.Error.ServiceUnknown"
                | "org.freedesktop.DBus.Error.NameHasNoOwner"
                | "org.freedesktop.DBus.Error.Disconnected"
        ),
        zbus::Error::FDO(fdo) => matches!(
            **fdo,
            zbus::fdo::Error::ServiceUnknown(_)
                | zbus::fdo::Error::NameHasNoOwner(_)
                | zbus::fdo::Error::Disconnected(_)
        ),
        _ => false,
    }
}

/// Format a distinct Polkit/D-Bus permission denied error message.
pub fn format_access_denied_error(err: &zbus::Error) -> String {
    match err {
        zbus::Error::MethodError(_, Some(detail), _) if !detail.trim().is_empty() => format!(
            "Permission denied (Polkit/D-Bus authorization failed): {}",
            detail.trim()
        ),
        zbus::Error::FDO(fdo) => {
            format!("Permission denied (Polkit/D-Bus authorization failed): {fdo}")
        }
        _ => format!("Permission denied (Polkit/D-Bus authorization failed): {err}"),
    }
}

/// Classify a connection-phase `zbus::Error`:
/// - `AccessDenied` -> exit code `1` with a distinct permission/Polkit error message.
/// - Transport/connect errors -> exit code `2` with the dynamic daemon connect error.
pub fn classify_connect_error(
    err: &zbus::Error,
    service_name: &str,
    use_session: bool,
) -> (i32, String) {
    if is_access_denied(err) {
        (1, format_access_denied_error(err))
    } else {
        (
            2,
            format!(
                "{}\nDetails: {err}",
                daemon_connect_error(service_name, use_session)
            ),
        )
    }
}

/// Classify a post-connect RPC error into `(exit_code, message)`:
/// - `AccessDenied` -> `(1, permission/Polkit error message)`
/// - Transport/disconnect errors -> `(2, "{context}: {err}")`
/// - Other RPC errors -> `(1, "{context}: {err}")`
pub fn classify_rpc_error(err: &zbus::Error, context: &str) -> (i32, String) {
    if is_access_denied(err) {
        (1, format_access_denied_error(err))
    } else if is_transport_error(err) {
        (2, format!("{context}: {err}"))
    } else {
        (1, format!("{context}: {err}"))
    }
}

/// Emit a formatted RPC error and return its exit code.
pub fn emit_rpc_error(err: &zbus::Error, context: &str, json_mode: bool) -> i32 {
    let (code, msg) = classify_rpc_error(err, context);
    crate::format::err_json(&msg, json_mode, code)
}

/// Select the most informative error from a slice of concurrent RPC errors,
/// preferring `AccessDenied`, then transport errors, then the first error.
pub fn pick_primary_rpc_error<'a>(errs: &[&'a zbus::Error]) -> Option<&'a zbus::Error> {
    errs.iter()
        .copied()
        .find(|e| is_access_denied(e))
        .or_else(|| errs.iter().copied().find(|e| is_transport_error(e)))
        .or_else(|| errs.first().copied())
}

/// Normalize a raw power state string from D-Bus, treating empty or whitespace-only values as `None`.
pub fn normalize_power_state(raw: String) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else if trimmed.len() == raw.len() {
        Some(raw)
    } else {
        Some(trimmed.to_string())
    }
}

async fn with_timeout<T>(
    timeout: Duration,
    fut: impl Future<Output = zbus::Result<T>>,
) -> zbus::Result<T> {
    match tokio::time::timeout(timeout, fut).await {
        Ok(res) => res,
        Err(_) => Err(zbus::Error::Failure(
            "RPC call deadline exceeded".to_string(),
        )),
    }
}

pub async fn with_rpc_timeout<T>(fut: impl Future<Output = zbus::Result<T>>) -> zbus::Result<T> {
    with_timeout(DEFAULT_RPC_TIMEOUT, fut).await
}

pub async fn with_write_rpc_timeout<T>(
    fut: impl Future<Output = zbus::Result<T>>,
) -> zbus::Result<T> {
    with_timeout(WRITE_RPC_TIMEOUT, fut).await
}

/// Complete a write D-Bus RPC, formatting both boolean rejections and transport/permission errors.
pub fn finish_write_rpc(res: zbus::Result<bool>, json_mode: bool) -> Result<(), i32> {
    match res {
        Ok(val) => crate::format::ok_json(val, json_mode),
        Err(err) => Err(emit_rpc_error(&err, "D-Bus call failed", json_mode)),
    }
}

/// Complete a write D-Bus RPC silently on success (for composite commands that emit their own
/// single JSON or text summary).
pub fn finish_write_rpc_quiet(res: zbus::Result<bool>, json_mode: bool) -> Result<(), i32> {
    match res {
        Ok(true) => Ok(()),
        Ok(false) => Err(crate::format::err_json(
            "Daemon rejected the requested operation",
            json_mode,
            1,
        )),
        Err(err) => Err(emit_rpc_error(&err, "D-Bus call failed", json_mode)),
    }
}

/// Execute a read RPC with timeout and uniform error reporting.
pub async fn rpc_read<T>(
    fut: impl Future<Output = zbus::Result<T>>,
    label: &str,
    json_mode: bool,
) -> Result<T, i32> {
    with_rpc_timeout(fut)
        .await
        .map_err(|err| emit_rpc_error(&err, &format!("Could not retrieve {label}"), json_mode))
}

/// Execute a read RPC returning JSON, validating and returning both raw text and parsed value.
pub async fn rpc_read_json(
    fut: impl Future<Output = zbus::Result<String>>,
    label: &str,
    json_mode: bool,
) -> Result<(String, Value), i32> {
    let raw = rpc_read(fut, label, json_mode).await?;
    let val = crate::format::parse_daemon_json_mode(&raw, label, json_mode)?;
    Ok((raw, val))
}

/// Execute a read RPC returning JSON and print pretty JSON (in JSON mode) or raw text.
pub async fn run_raw_json_query(
    fut: impl Future<Output = zbus::Result<String>>,
    label: &str,
    json_mode: bool,
) -> Result<(), i32> {
    let (raw, val) = rpc_read_json(fut, label, json_mode).await?;
    if json_mode {
        crate::format::print_json(&val)
    } else {
        crate::outln!("{raw}")
    }
}

/// Block write operations when `UCC_READ_ONLY_PREVIEW` is active.
pub fn ensure_writable(json_mode: bool) -> Result<(), i32> {
    if ucc_config::is_read_only_preview() {
        let msg = "Write operations are disabled in read-only preview mode (UCC_READ_ONLY_PREVIEW)";
        return Err(crate::format::err_json(msg, json_mode, 1));
    }
    Ok(())
}

#[derive(Debug, Default, Clone)]
pub struct LocalAssignments {
    pub profile_states: HashMap<String, Vec<String>>,
    pub fan_states: HashMap<String, Vec<String>>,
    pub kb_states: HashMap<String, Vec<String>>,
}

#[derive(Debug, Default, Clone)]
pub struct CpuMetrics {
    pub temperature: Option<i32>,
    pub frequency: Option<i32>,
    pub power: Option<f64>,
    pub fan_percent: Option<i32>,
    pub fan_rpm: Option<i32>,
}

#[derive(Debug, Default, Clone)]
pub struct GpuMetrics {
    pub temperature: Option<i32>,
    pub frequency: Option<i32>,
    pub power: Option<f64>,
    pub fan_percent: Option<i32>,
    pub fan_rpm: Option<i32>,
}

#[derive(Debug, Default, Clone)]
pub struct IGpuMetrics {
    pub temperature: Option<i32>,
    pub frequency: Option<i32>,
    pub power: Option<f64>,
}

#[derive(Debug, Default, Clone)]
pub struct HardwareMetrics {
    pub display_brightness: Option<i32>,
    pub webcam_enabled: Option<bool>,
    pub fn_lock: Option<bool>,
}

#[derive(Debug, Default, Clone)]
pub struct WaterCoolerMetrics {
    pub supported: bool,
    pub connected: bool,
    pub enabled: Option<bool>,
    pub fan_speed: Option<i32>,
    pub pump_level: Option<i32>,
}

#[derive(Debug, Default, Clone)]
pub struct ChargingMetrics {
    pub available: bool,
    pub profile: Option<String>,
    pub priority: Option<String>,
    pub charge_type: Option<String>,
    pub start_threshold: Option<i32>,
    pub end_threshold: Option<i32>,
}

/// Convert a finite `f64` to `i32` without overflow or silent saturation.
pub fn f64_to_i32(f: f64) -> Option<i32> {
    if !f.is_finite() {
        return None;
    }
    let rounded = f.round();
    if rounded < f64::from(i32::MIN) || rounded > f64::from(i32::MAX) {
        return None;
    }
    i32::try_from(rounded as i64).ok()
}

/// Compute `(a + b) / 2` without `i32` addition overflow.
pub fn checked_avg_i32(a: i32, b: i32) -> Option<i32> {
    let sum = i64::from(a) + i64::from(b);
    i32::try_from(sum / 2).ok()
}

pub fn json_number_as_i32(val: &Value) -> Option<i32> {
    val.as_i64()
        .and_then(|n| i32::try_from(n).ok())
        .or_else(|| val.as_f64().and_then(f64_to_i32))
}

fn value_to_i64(v: &ZValue<'_>) -> Option<i64> {
    match v {
        ZValue::I64(n) => Some(*n),
        ZValue::U64(u) => i64::try_from(*u).ok(),
        ZValue::I32(n) => Some(i64::from(*n)),
        ZValue::U32(u) => Some(i64::from(*u)),
        ZValue::I16(n) => Some(i64::from(*n)),
        ZValue::U16(u) => Some(i64::from(*u)),
        ZValue::U8(u) => Some(i64::from(*u)),
        ZValue::Value(inner) => value_to_i64(inner),
        _ => None,
    }
}

fn fan_map_entry_is_stale(map: &HashMap<String, OwnedValue>, field: &str) -> bool {
    if let Some(ts) = map.get("timestamp").and_then(|v| value_to_i64(v)) {
        if ts <= 0 {
            return true;
        }
    }
    if let Some(entry) = map.get(field) {
        if let ZValue::Dict(ref dict) = **entry {
            for (k, val) in dict.iter() {
                if matches!(<&str>::try_from(k), Ok("timestamp")) {
                    if let Some(ts) = value_to_i64(val) {
                        if ts <= 0 {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

fn extract_value_i32(v: &ZValue<'_>) -> Option<i32> {
    match v {
        ZValue::I32(val) => Some(*val),
        ZValue::F64(val) => f64_to_i32(*val),
        ZValue::U32(val) => i32::try_from(*val).ok(),
        ZValue::I64(val) => i32::try_from(*val).ok(),
        ZValue::U64(val) => i32::try_from(*val).ok(),
        ZValue::U8(val) => Some(i32::from(*val)),
        ZValue::I16(val) => Some(i32::from(*val)),
        ZValue::U16(val) => Some(i32::from(*val)),
        ZValue::Value(inner) => extract_value_i32(inner),
        ZValue::Dict(dict) => {
            for (k, val) in dict.iter() {
                if matches!(<&str>::try_from(k), Ok("data")) {
                    return extract_value_i32(val);
                }
            }
            None
        }
        ZValue::Structure(s) => s.fields().last().and_then(extract_value_i32),
        _ => None,
    }
}

pub fn extract_variant_i32(v: &OwnedValue) -> Option<i32> {
    extract_value_i32(v)
}

struct TolerantOptF64(Option<f64>);

impl<'de> serde::Deserialize<'de> for TolerantOptF64 {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = TolerantOptF64;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(TolerantOptF64(Some(v as f64)))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                Ok(TolerantOptF64(Some(v as f64)))
            }
            fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
                Ok(TolerantOptF64(Some(v)))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(TolerantOptF64(None))
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(TolerantOptF64(None))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(TolerantOptF64(None))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(TolerantOptF64(None))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(TolerantOptF64(None))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(TolerantOptF64(None))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

struct CpuPowerDrawDto {
    power_draw: Option<f64>,
}

impl<'de> serde::Deserialize<'de> for CpuPowerDrawDto {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = CpuPowerDrawDto;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("CPU power JSON object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut power_draw = None;
                while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                    if key == "powerDraw" {
                        power_draw = map.next_value::<TolerantOptF64>()?.0;
                    } else {
                        let _ = map.next_value::<serde::de::IgnoredAny>()?;
                    }
                }
                Ok(CpuPowerDrawDto { power_draw })
            }
        }
        deserializer.deserialize_map(Visitor)
    }
}

struct GpuTelemetryDto {
    temp: Option<f64>,
    core_frequency: Option<f64>,
    core_freq_fallback: Option<f64>,
    power_draw: Option<f64>,
}

impl<'de> serde::Deserialize<'de> for GpuTelemetryDto {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = GpuTelemetryDto;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("GPU telemetry JSON object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut temp = None;
                let mut core_frequency = None;
                let mut core_freq_fallback = None;
                let mut power_draw = None;
                while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                    match key.as_ref() {
                        "temp" => temp = map.next_value::<TolerantOptF64>()?.0,
                        "coreFrequency" => core_frequency = map.next_value::<TolerantOptF64>()?.0,
                        "coreFreq" => core_freq_fallback = map.next_value::<TolerantOptF64>()?.0,
                        "powerDraw" => power_draw = map.next_value::<TolerantOptF64>()?.0,
                        _ => {
                            let _ = map.next_value::<serde::de::IgnoredAny>()?;
                        }
                    }
                }
                Ok(GpuTelemetryDto {
                    temp,
                    core_frequency,
                    core_freq_fallback,
                    power_draw,
                })
            }
        }
        deserializer.deserialize_map(Visitor)
    }
}

fn f64_to_nonneg_i32(v: f64) -> Option<i32> {
    (v.is_finite() && v >= 0.0 && v <= f64::from(i32::MAX)).then_some(v.round() as i32)
}

fn parse_gpu_telemetry_json(raw: &str) -> (Option<i32>, Option<i32>, Option<f64>) {
    let Ok(dto) = serde_json::from_str::<GpuTelemetryDto>(raw) else {
        return (None, None, None);
    };
    (
        dto.temp.and_then(f64_to_nonneg_i32),
        dto.core_frequency
            .or(dto.core_freq_fallback)
            .and_then(f64_to_nonneg_i32),
        dto.power_draw.filter(|&p| p.is_finite() && p >= 0.0),
    )
}

fn push_unique_state(map: &mut HashMap<String, Vec<String>>, key: &str, state: &str) {
    if key.is_empty() {
        return;
    }
    let list = map.entry(key.to_string()).or_default();
    if !list.iter().any(|s| s == state) {
        list.push(state.to_string());
    }
}

fn push_unique_states(map: &mut HashMap<String, Vec<String>>, key: &str, states: &[String]) {
    if key.is_empty() {
        return;
    }
    let list = map.entry(key.to_string()).or_default();
    for s in states {
        if !list.contains(s) {
            list.push(s.clone());
        }
    }
}

fn attach_sub_assignments(
    fan_states: &mut HashMap<String, Vec<String>>,
    kb_states: &mut HashMap<String, Vec<String>>,
    prof: &Value,
    states: &[String],
) {
    if let Some(fan_id) = prof
        .get("fan")
        .and_then(|f| f.get("fanProfile"))
        .and_then(Value::as_str)
    {
        push_unique_states(fan_states, fan_id, states);
    }
    if let Some(kb_id) = prof
        .get("selectedKeyboardProfile")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            prof.get("keyboard")
                .and_then(|kb| kb.get("keyboardProfileId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
    {
        push_unique_states(kb_states, kb_id, states);
    }
}

#[cfg(not(windows))]
pub type CliProxy = UccdProxy<'static>;
#[cfg(windows)]
pub type CliProxy = crate::win_ipc::Win32IpcProxy;

const _: () = assert!(
    CliClient::SESSION_LEASE_KEEPALIVE_INTERVAL.as_secs() * 2
        < ucc_dbus::DEFAULT_CONNECTION_TIMEOUT.as_secs()
);

pub struct CliClient {
    #[cfg(not(windows))]
    _conn: Connection,
    proxy: CliProxy,
    read_sem: Arc<Semaphore>,
}

/// Handle returned by [`CliClient::acquire_temp_profile_lease`] for deterministic release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TempProfileLeaseHandle {
    /// M16 `SessionBound` lease acquired via `ExecuteActionJSON` (with optional server TTL).
    Lease { lease_id: Option<u64> },
    /// Legacy `SetTempProfile` fallback when talking to a pre-M16 daemon.
    Legacy,
}

/// Returns `true` if `err` indicates the daemon does not implement a newer M16 D-Bus/IPC method.
pub fn is_unknown_method(err: &zbus::Error) -> bool {
    match err {
        zbus::Error::MethodError(name, _, _) => matches!(
            name.as_str(),
            "org.freedesktop.DBus.Error.UnknownMethod"
                | "org.freedesktop.DBus.Error.UnknownInterface"
        ),
        zbus::Error::FDO(fdo) => matches!(
            **fdo,
            zbus::fdo::Error::UnknownMethod(_) | zbus::fdo::Error::UnknownInterface(_)
        ),
        _ => false,
    }
}

impl CliClient {
    /// Connect to `uccd` (D-Bus on Unix, Windows Named Pipe on Windows), emitting
    /// `{"ok":false,"error":"..."}` on stdout when `json_mode` is true.
    #[cfg(windows)]
    pub async fn connect_with_json(json_mode: bool) -> Result<Self, i32> {
        let pipe_env = std::env::var("UCCD_PIPE_PATH").ok();
        let pipe_path = crate::win_ipc::resolve_pipe_path(pipe_env.as_deref());
        let base_connect_err = crate::win_ipc::windows_connect_error(&pipe_path);
        let connect_timeout = Duration::from_secs(2);
        let pipe_path_clone = pipe_path.clone();
        let client = match tokio::time::timeout(
            connect_timeout,
            tokio::task::spawn_blocking(move || {
                ucc_dbus::Win32NamedPipeClient::connect(&pipe_path_clone)
            }),
        )
        .await
        {
            Ok(Ok(Ok(client))) => client,
            Ok(Ok(Err(err))) => {
                let code = match &err {
                    ucc_dbus::NamedPipeError::InvalidAcl(_) => 1,
                    ucc_dbus::NamedPipeError::Io(msg) if msg.contains("(Win32 error 5)") => 1,
                    _ => 2,
                };
                return Err(crate::format::err_json(
                    &format!("{base_connect_err}\nDetails: {err}"),
                    json_mode,
                    code,
                ));
            }
            Ok(Err(err)) => {
                return Err(crate::format::err_json(
                    &format!("{base_connect_err}\nDetails: {err}"),
                    json_mode,
                    2,
                ));
            }
            Err(_) => {
                return Err(crate::format::err_json(
                    &format!("{base_connect_err}\nDetails: Named Pipe connection timed out"),
                    json_mode,
                    2,
                ));
            }
        };
        let proxy = crate::win_ipc::Win32IpcProxy::from_client_with_path(client, pipe_path);
        match tokio::time::timeout(DEFAULT_RPC_TIMEOUT, proxy.get_device_name()).await {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                let (code, msg) = if is_access_denied(&err) {
                    (1, format_access_denied_error(&err))
                } else {
                    (2, format!("{base_connect_err}\nDetails: {err}"))
                };
                return Err(crate::format::err_json(&msg, json_mode, code));
            }
            Err(_) => {
                return Err(crate::format::err_json(
                    &format!("{base_connect_err}\nDetails: GetDeviceName timed out"),
                    json_mode,
                    2,
                ));
            }
        }
        Ok(Self {
            proxy,
            read_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_READ_RPCS)),
        })
    }

    /// Connect to D-Bus, emitting `{"ok":false,"error":"..."}` on stdout when `json_mode` is true.
    #[cfg(not(windows))]
    pub async fn connect_with_json(json_mode: bool) -> Result<Self, i32> {
        let service_env = std::env::var("UCCD_DBUS_SERVICE").ok();
        let session_env = std::env::var("UCCD_DBUS_SESSION").ok();
        let DbusTarget {
            service_name,
            use_session,
        } = resolve_dbus_target(service_env.as_deref(), session_env.as_deref());

        let conn_fut = async {
            if use_session {
                Connection::session().await
            } else {
                Connection::system().await
            }
        };
        Self::connect_on_connection(conn_fut, service_name, use_session, json_mode).await
    }

    /// Connect to a specific D-Bus bus address and service name without reading process
    /// environment variables (`DBUS_SESSION_BUS_ADDRESS` / `UCCD_DBUS_SERVICE`).
    #[cfg(unix)]
    pub async fn connect_with_bus_and_service(
        bus_address: &str,
        service_name: &str,
        json_mode: bool,
    ) -> Result<Self, i32> {
        let addr = bus_address.to_string();
        let conn_fut = async move {
            let builder = zbus::connection::Builder::address(addr.as_str())?;
            builder.build().await
        };
        Self::connect_on_connection(conn_fut, service_name.to_string(), true, json_mode).await
    }

    #[cfg(not(windows))]
    async fn connect_on_connection(
        conn_fut: impl Future<Output = zbus::Result<Connection>>,
        service_name: String,
        use_session: bool,
        json_mode: bool,
    ) -> Result<Self, i32> {
        // Validate the service name before connecting or calling NameHasOwner.
        if let Err(err) = BusName::try_from(service_name.as_str()) {
            return Err(crate::format::err_json(
                &format!("Invalid D-Bus service name '{service_name}': {err}"),
                json_mode,
                2,
            ));
        }

        let base_connect_err = daemon_connect_error(&service_name, use_session);
        let connect_err = |details: &dyn Display| {
            crate::format::err_json(
                &format!("{base_connect_err}\nDetails: {details}"),
                json_mode,
                2,
            )
        };
        let connect_zbus_err = |err: &zbus::Error| {
            let (code, msg) = classify_connect_error(err, &service_name, use_session);
            crate::format::err_json(&msg, json_mode, code)
        };

        let connect_timeout = Duration::from_secs(2);

        let conn = match tokio::time::timeout(connect_timeout, conn_fut).await {
            Ok(Ok(conn)) => conn,
            Ok(Err(err)) => return Err(connect_zbus_err(&err)),
            Err(_) => return Err(connect_err(&"D-Bus connection timed out")),
        };

        // Check if service exists / is owned on the bus
        let has_owner_reply = match tokio::time::timeout(
            connect_timeout,
            conn.call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "NameHasOwner",
                &(&service_name),
            ),
        )
        .await
        {
            Ok(Ok(reply)) => reply,
            Ok(Err(err)) => return Err(connect_zbus_err(&err)),
            Err(_) => return Err(connect_err(&"D-Bus connection timed out")),
        };
        let has_owner = has_owner_reply
            .body()
            .deserialize::<bool>()
            .map_err(|err| connect_err(&err))?;

        if !has_owner {
            return Err(crate::format::err_json(&base_connect_err, json_mode, 2));
        }

        let proxy_builder = UccdProxy::builder(&conn)
            .destination(service_name.clone())
            .map_err(|err| {
                crate::format::err_json(
                    &format!("Invalid D-Bus service name '{service_name}': {err}"),
                    json_mode,
                    2,
                )
            })?
            .path(DBUS_PATH)
            .map_err(|err| {
                crate::format::err_json(&format!("Invalid D-Bus object path: {err}"), json_mode, 2)
            })?
            .interface(DBUS_INTERFACE)
            .map_err(|err| {
                crate::format::err_json(
                    &format!("Invalid D-Bus interface name: {err}"),
                    json_mode,
                    2,
                )
            })?
            .cache_properties(zbus::proxy::CacheProperties::No);
        let proxy = match tokio::time::timeout(connect_timeout, proxy_builder.build()).await {
            Ok(Ok(proxy)) => proxy,
            Ok(Err(err)) => return Err(connect_zbus_err(&err)),
            Err(_) => return Err(connect_err(&"D-Bus connection timed out")),
        };

        // Verify that the destination actually exposes UCC API and is responsive
        match tokio::time::timeout(DEFAULT_RPC_TIMEOUT, proxy.get_device_name()).await {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => return Err(connect_zbus_err(&err)),
            Err(_) => return Err(connect_err(&"GetDeviceName timed out")),
        }

        Ok(Self {
            _conn: conn,
            proxy,
            read_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_READ_RPCS)),
        })
    }

    /// Periodic keepalive interval (`120s`) for long-lived `SessionBound` temporary profile
    /// leases over Windows Named Pipes, synchronized below
    /// `ucc_dbus::DEFAULT_CONNECTION_TIMEOUT` (`300s`) (`R1-01`).
    pub const SESSION_LEASE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(120);

    /// Access the typed daemon proxy (`UccdProxy` on Unix, `Win32IpcProxy` on Windows).
    pub fn proxy(&self) -> &CliProxy {
        &self.proxy
    }

    /// Sends a lightweight read-RPC keepalive over the existing active daemon connection without
    /// opening a new connection (`R1-01`), refreshing `last_activity_at` on `NamedPipeServer`.
    #[cfg(windows)]
    pub async fn keepalive_session_lease(&self) -> Result<(), String> {
        match with_rpc_timeout(self.proxy().keepalive_active_connection()).await {
            Ok(()) => Ok(()),
            Err(err) => {
                let (_, msg) = classify_rpc_error(&err, "Session keepalive failed");
                Err(msg)
            }
        }
    }

    /// Sends a lightweight read-RPC keepalive over the active daemon connection (`R1-01`).
    #[cfg(not(windows))]
    pub async fn keepalive_session_lease(&self) -> Result<(), String> {
        match with_rpc_timeout(self.proxy().get_power_state()).await {
            Ok(_) => Ok(()),
            Err(err) => {
                let (_, msg) = classify_rpc_error(&err, "Session keepalive failed");
                Err(msg)
            }
        }
    }

    /// Acquire a `SessionBound` `TempProfile` lease via M16 `ExecuteActionJSON` (with optional
    /// server-side TTL), falling back to legacy `SetTempProfile` on `UnknownMethod` or
    /// `UnsupportedInVersion`.
    pub async fn acquire_temp_profile_lease(
        &self,
        profile_id: &str,
        ttl: Option<Duration>,
        json_mode: bool,
    ) -> Result<TempProfileLeaseHandle, i32> {
        self.ensure_writable(json_mode)?;
        let ttl_ms = ttl.map(|d| {
            let ms = u64::try_from(d.as_millis()).unwrap_or(ucc_contracts::MAX_LEASE_TTL_MS);
            ms.clamp(1, ucc_contracts::MAX_LEASE_TTL_MS)
        });
        let req = ucc_contracts::ActionRequest {
            id: ucc_contracts::ActionId::new("core.profile.set_temp"),
            schema_version: ucc_contracts::CONTRACT_VERSION,
            idempotency_key: None,
            expected_revision: None,
            deadline_ms: None,
            payload: ucc_contracts::ActionPayload::Core(
                ucc_contracts::CoreCommand::SetTempProfile {
                    profile_id: profile_id.to_string(),
                },
            ),
            lease: Some(ucc_contracts::LeaseSpec {
                scope: ucc_contracts::LeaseScope::SessionBound,
                ttl_ms,
            }),
        };
        let req_json = serde_json::to_string(&req).map_err(|err| {
            crate::format::err_json(
                &format!("Failed to serialize temp profile lease request: {err}"),
                json_mode,
                1,
            )
        })?;
        match with_write_rpc_timeout(self.proxy().execute_action_json(&req_json)).await {
            Ok(resp_raw) => {
                let resp: ucc_contracts::ExecuteActionResponseDto = serde_json::from_str(&resp_raw)
                    .map_err(|err| {
                        crate::format::err_json(
                            &format!("Malformed ExecuteActionJSON response: {err}"),
                            json_mode,
                            1,
                        )
                    })?;
                match resp.outcome {
                    ucc_contracts::ActionOutcome::Applied { data, .. } => {
                        let lease_id = data.get("lease_id").and_then(Value::as_u64);
                        Ok(TempProfileLeaseHandle::Lease { lease_id })
                    }
                    ucc_contracts::ActionOutcome::PartiallyApplied { details } => {
                        let lease_id = details
                            .get("data")
                            .and_then(|d| d.get("lease_id"))
                            .and_then(Value::as_u64)
                            .or_else(|| details.get("lease_id").and_then(Value::as_u64));
                        Ok(TempProfileLeaseHandle::Lease { lease_id })
                    }
                    ucc_contracts::ActionOutcome::Rejected(err)
                        if err.code == ucc_contracts::ActionErrorCode::UnsupportedInVersion =>
                    {
                        self.run_write_rpc_quiet(
                            self.proxy().set_temp_profile(profile_id),
                            json_mode,
                        )
                        .await?;
                        Ok(TempProfileLeaseHandle::Legacy)
                    }
                    ucc_contracts::ActionOutcome::Rejected(err) => Err(crate::format::err_json(
                        &format!("Daemon rejected temporary profile '{profile_id}': {}", err.message),
                        json_mode,
                        1,
                    )),
                    other => Err(crate::format::err_json(
                        &format!(
                            "Unexpected daemon outcome for temporary profile '{profile_id}': {other:?}"
                        ),
                        json_mode,
                        1,
                    )),
                }
            }
            Err(err) if is_unknown_method(&err) => {
                self.run_write_rpc_quiet(self.proxy().set_temp_profile(profile_id), json_mode)
                    .await?;
                Ok(TempProfileLeaseHandle::Legacy)
            }
            Err(err) => {
                let (code, msg) = classify_rpc_error(
                    &err,
                    &format!("Failed to set temporary profile '{profile_id}'"),
                );
                Err(crate::format::err_json(&msg, json_mode, code))
            }
        }
    }

    /// Release a previously acquired temporary profile lease (or clear legacy `SetTempProfile("")`).
    pub async fn release_temp_profile_lease(
        &self,
        handle: &TempProfileLeaseHandle,
        profile_id: &str,
    ) -> Result<(), (i32, String)> {
        match handle {
            TempProfileLeaseHandle::Lease {
                lease_id: Some(lease_id),
            } => {
                let req = ucc_contracts::ActionRequest {
                    id: ucc_contracts::ActionId::new("core.lease.release"),
                    schema_version: ucc_contracts::CONTRACT_VERSION,
                    idempotency_key: None,
                    expected_revision: None,
                    deadline_ms: None,
                    payload: ucc_contracts::ActionPayload::Core(
                        ucc_contracts::CoreCommand::ReleaseLease {
                            lease_id: *lease_id,
                        },
                    ),
                    lease: None,
                };
                let req_json = serde_json::to_string(&req).map_err(|err| {
                    (
                        1,
                        format!("Failed to serialize lease release request: {err}"),
                    )
                })?;
                match with_write_rpc_timeout(self.proxy().execute_action_json(&req_json)).await {
                    Ok(resp_raw) => {
                        let resp: ucc_contracts::ExecuteActionResponseDto =
                            serde_json::from_str(&resp_raw).map_err(|err| {
                                (1, format!("Malformed ExecuteActionJSON response: {err}"))
                            })?;
                        match resp.outcome {
                            ucc_contracts::ActionOutcome::Applied { .. }
                            | ucc_contracts::ActionOutcome::PartiallyApplied { .. } => Ok(()),
                            ucc_contracts::ActionOutcome::Rejected(err)
                                if err.code == ucc_contracts::ActionErrorCode::ValidationError
                                    && err.message.to_ascii_lowercase().contains("not found") =>
                            {
                                // Server-side TTL or power-state-change revocation already ended
                                // this lease cleanly before explicit release.
                                Ok(())
                            }
                            ucc_contracts::ActionOutcome::Rejected(err) => Err((
                                1,
                                format!(
                                    "Daemon rejected reverting temporary profile '{profile_id}': {}",
                                    err.message
                                ),
                            )),
                            other => Err((
                                1,
                                format!(
                                    "Unexpected daemon outcome reverting temporary profile '{profile_id}': {other:?}"
                                ),
                            )),
                        }
                    }
                    Err(err) => Err(classify_rpc_error(
                        &err,
                        &format!("Failed to revert temporary profile '{profile_id}'"),
                    )),
                }
            }
            TempProfileLeaseHandle::Lease { lease_id: None, .. }
            | TempProfileLeaseHandle::Legacy => {
                match with_write_rpc_timeout(self.proxy().set_temp_profile("")).await {
                    Ok(true) => Ok(()),
                    Ok(false) => Err((
                        1,
                        format!("Daemon rejected reverting temporary profile '{profile_id}'"),
                    )),
                    Err(err) => Err(classify_rpc_error(
                        &err,
                        &format!("Failed to revert temporary profile '{profile_id}'"),
                    )),
                }
            }
        }
    }

    /// Access the read concurrency semaphore bounding parallel read RPCs.
    pub fn read_semaphore(&self) -> &Arc<Semaphore> {
        &self.read_sem
    }

    /// Execute a read RPC bounded by `read_sem` and `DEFAULT_RPC_TIMEOUT`.
    pub async fn read_rpc<T>(&self, fut: impl Future<Output = zbus::Result<T>>) -> zbus::Result<T> {
        let _permit =
            self.read_sem.acquire().await.map_err(|_| {
                zbus::Error::Failure("read concurrency semaphore closed".to_string())
            })?;
        with_rpc_timeout(fut).await
    }

    /// Guard write operations against `UCC_READ_ONLY_PREVIEW`.
    pub fn ensure_writable(&self, json_mode: bool) -> Result<(), i32> {
        ensure_writable(json_mode)
    }

    /// Guard writability and execute a mutating D-Bus RPC with write timeout and formatted output.
    pub async fn run_write_rpc(
        &self,
        fut: impl Future<Output = zbus::Result<bool>>,
        json_mode: bool,
    ) -> Result<(), i32> {
        self.ensure_writable(json_mode)?;
        finish_write_rpc(with_write_rpc_timeout(fut).await, json_mode)
    }

    /// Guard writability and execute a mutating D-Bus RPC without printing `"OK"` / `{"ok":true}`
    /// on success.
    pub async fn run_write_rpc_quiet(
        &self,
        fut: impl Future<Output = zbus::Result<bool>>,
        json_mode: bool,
    ) -> Result<(), i32> {
        self.ensure_writable(json_mode)?;
        finish_write_rpc_quiet(with_write_rpc_timeout(fut).await, json_mode)
    }

    async fn try_fetch_json(
        &self,
        fut: impl Future<Output = zbus::Result<String>>,
    ) -> zbus::Result<Option<Value>> {
        let raw = self.read_rpc(fut).await?;
        Ok(serde_json::from_str(&raw).ok())
    }

    async fn fetch_json_opt(
        &self,
        fut: impl Future<Output = zbus::Result<String>>,
    ) -> Option<Value> {
        self.try_fetch_json(fut).await.ok().flatten()
    }

    pub async fn try_get_system_info_json(&self) -> zbus::Result<Option<Value>> {
        self.try_fetch_json(self.proxy.get_system_info_json()).await
    }

    pub async fn try_get_driver_health_json(&self) -> zbus::Result<Option<Value>> {
        self.try_fetch_json(self.proxy.get_driver_health_json())
            .await
    }

    pub async fn get_system_info_json(&self) -> Option<Value> {
        self.try_get_system_info_json().await.ok().flatten()
    }

    pub async fn try_get_power_state(&self) -> zbus::Result<Option<String>> {
        self.read_rpc(self.proxy.get_power_state())
            .await
            .map(normalize_power_state)
    }

    pub async fn get_power_state(&self) -> Option<String> {
        self.try_get_power_state().await.ok().flatten()
    }

    pub async fn try_get_active_profile_json(&self) -> zbus::Result<Option<Value>> {
        self.try_fetch_json(self.proxy.get_active_profile_json())
            .await
    }

    pub async fn get_active_profile_json(&self) -> Option<Value> {
        self.try_get_active_profile_json().await.ok().flatten()
    }

    pub async fn try_get_power_policy_json(&self) -> zbus::Result<Option<Value>> {
        self.try_fetch_json(self.proxy.get_power_policy_json())
            .await
    }

    pub async fn get_power_policy_json(&self) -> Option<Value> {
        self.try_get_power_policy_json().await.ok().flatten()
    }

    pub async fn get_settings_json(&self) -> Option<Value> {
        self.fetch_json_opt(self.proxy.get_settings_json()).await
    }

    fn parse_cpu_metrics(
        fan_res: Option<HashMap<String, OwnedValue>>,
        freq_res: Option<i32>,
        pow_res: Option<String>,
    ) -> CpuMetrics {
        let mut m = CpuMetrics::default();

        if let Some(raw_fan) = fan_res {
            let fresh_i32 = |field: &str| {
                if fan_map_entry_is_stale(&raw_fan, field) {
                    None
                } else {
                    raw_fan
                        .get(field)
                        .and_then(extract_variant_i32)
                        .filter(|&v| v >= 0)
                }
            };
            m.temperature = fresh_i32("temp");
            if let Some(spd) = fresh_i32("speed") {
                m.fan_percent = Some(spd);
                m.fan_rpm = spd.checked_mul(60);
            }
            if let Some(rpm) = fresh_i32("realRpm") {
                m.fan_rpm = Some(rpm);
            }
        }

        m.frequency = freq_res.filter(|&freq| freq > 0);

        if let Some(raw_pow) = pow_res {
            if let Ok(dto) = serde_json::from_str::<CpuPowerDrawDto>(&raw_pow) {
                m.power = dto.power_draw.filter(|&p| p.is_finite() && p >= 0.0);
            }
        }

        m
    }

    fn parse_gpu_metrics(
        dgpu_res: Option<String>,
        gpu1_map: Option<HashMap<String, OwnedValue>>,
        gpu2_map: Option<HashMap<String, OwnedValue>>,
    ) -> GpuMetrics {
        let mut m = GpuMetrics::default();

        if let Some(raw) = dgpu_res {
            let (temperature, frequency, power) = parse_gpu_telemetry_json(&raw);
            m.temperature = temperature;
            m.frequency = frequency;
            m.power = power;
        }

        let extract_fresh = |map: &Option<HashMap<String, OwnedValue>>, key: &str| {
            map.as_ref().and_then(|m| {
                if fan_map_entry_is_stale(m, key) {
                    None
                } else {
                    m.get(key).and_then(extract_variant_i32).filter(|&v| v >= 0)
                }
            })
        };

        let combine = |a: Option<i32>, b: Option<i32>| match (a, b) {
            (Some(x), Some(y)) => checked_avg_i32(x, y),
            (Some(x), None) => Some(x),
            (None, Some(y)) => Some(y),
            (None, None) => None,
        };

        if let Some(spd) = combine(
            extract_fresh(&gpu1_map, "speed"),
            extract_fresh(&gpu2_map, "speed"),
        ) {
            m.fan_percent = Some(spd);
            m.fan_rpm = spd.checked_mul(60);
        }

        if let Some(rpm) = combine(
            extract_fresh(&gpu1_map, "realRpm"),
            extract_fresh(&gpu2_map, "realRpm"),
        ) {
            m.fan_rpm = Some(rpm);
        }

        m
    }

    pub async fn try_get_cpu_metrics(&self) -> (CpuMetrics, Vec<zbus::Error>) {
        let (fan_res, freq_res, pow_res) = tokio::join!(
            self.read_rpc(self.proxy.get_fan_data_cpu()),
            self.read_rpc(self.proxy.get_cpu_frequency_mhz()),
            self.read_rpc(self.proxy.get_cpu_power_values_json()),
        );
        let mut errs = Vec::new();
        let fan = match fan_res {
            Ok(v) => Some(v),
            Err(e) => {
                errs.push(e);
                None
            }
        };
        let freq = match freq_res {
            Ok(v) => Some(v),
            Err(e) => {
                errs.push(e);
                None
            }
        };
        let pow = match pow_res {
            Ok(v) => Some(v),
            Err(e) => {
                errs.push(e);
                None
            }
        };
        (Self::parse_cpu_metrics(fan, freq, pow), errs)
    }

    pub async fn get_cpu_metrics(&self) -> CpuMetrics {
        self.try_get_cpu_metrics().await.0
    }

    pub async fn try_get_gpu_metrics(&self) -> (GpuMetrics, Vec<zbus::Error>) {
        let (dgpu_res, gpu1_res, gpu2_res) = tokio::join!(
            self.read_rpc(self.proxy.get_dgpu_info_values_json()),
            self.read_rpc(self.proxy.get_fan_data_gpu1()),
            self.read_rpc(self.proxy.get_fan_data_gpu2()),
        );
        let mut errs = Vec::new();
        let dgpu = match dgpu_res {
            Ok(v) => Some(v),
            Err(e) => {
                errs.push(e);
                None
            }
        };
        let gpu1 = match gpu1_res {
            Ok(v) => Some(v),
            Err(e) => {
                errs.push(e);
                None
            }
        };
        let gpu2 = match gpu2_res {
            Ok(v) => Some(v),
            Err(e) => {
                errs.push(e);
                None
            }
        };
        (Self::parse_gpu_metrics(dgpu, gpu1, gpu2), errs)
    }

    pub async fn get_gpu_metrics(&self) -> GpuMetrics {
        self.try_get_gpu_metrics().await.0
    }

    fn take_primary_rpc_error(mut errs: Vec<zbus::Error>) -> Option<zbus::Error> {
        if errs.is_empty() {
            return None;
        }
        let idx = {
            let refs: Vec<&zbus::Error> = errs.iter().collect();
            pick_primary_rpc_error(&refs)
                .and_then(|p| errs.iter().position(|e| std::ptr::eq(e, p)))
                .unwrap_or(0)
        };
        Some(errs.swap_remove(idx))
    }

    fn take_primary_fatal_rpc_error(mut errs: Vec<zbus::Error>) -> Option<zbus::Error> {
        errs.retain(|e| is_access_denied(e) || is_transport_error(e));
        Self::take_primary_rpc_error(errs)
    }

    /// Fetch CPU and GPU metrics for `monitor`, failing on fatal errors or if every RPC errors.
    pub async fn try_get_monitor_metrics(&self) -> Result<(CpuMetrics, GpuMetrics), (i32, String)> {
        let (fan_res, freq_res, pow_res, dgpu_res, gpu1_res, gpu2_res) = tokio::join!(
            self.read_rpc(self.proxy.get_fan_data_cpu()),
            self.read_rpc(self.proxy.get_cpu_frequency_mhz()),
            self.read_rpc(self.proxy.get_cpu_power_values_json()),
            self.read_rpc(self.proxy.get_dgpu_info_values_json()),
            self.read_rpc(self.proxy.get_fan_data_gpu1()),
            self.read_rpc(self.proxy.get_fan_data_gpu2()),
        );

        let mut errs: Vec<&zbus::Error> = Vec::new();
        if let Err(ref e) = fan_res {
            errs.push(e);
        }
        if let Err(ref e) = freq_res {
            errs.push(e);
        }
        if let Err(ref e) = pow_res {
            errs.push(e);
        }
        if let Err(ref e) = dgpu_res {
            errs.push(e);
        }
        if let Err(ref e) = gpu1_res {
            errs.push(e);
        }
        if let Err(ref e) = gpu2_res {
            errs.push(e);
        }
        let fatal_errs: Vec<&zbus::Error> = errs
            .iter()
            .copied()
            .filter(|e| is_access_denied(e) || is_transport_error(e))
            .collect();
        if let Some(primary) = pick_primary_rpc_error(&fatal_errs) {
            return Err(classify_rpc_error(
                primary,
                "Could not retrieve telemetry from uccd",
            ));
        }
        if errs.len() == 6 {
            let primary = pick_primary_rpc_error(&errs).unwrap_or(errs[0]);
            return Err(classify_rpc_error(
                primary,
                "Could not retrieve telemetry from uccd",
            ));
        }

        let cpu = Self::parse_cpu_metrics(fan_res.ok(), freq_res.ok(), pow_res.ok());
        let gpu = Self::parse_gpu_metrics(dgpu_res.ok(), gpu1_res.ok(), gpu2_res.ok());
        Ok((cpu, gpu))
    }

    pub async fn try_get_igpu_metrics(&self) -> zbus::Result<IGpuMetrics> {
        let raw = self
            .read_rpc(self.proxy.get_igpu_info_values_json())
            .await?;
        let (temperature, frequency, power) = parse_gpu_telemetry_json(&raw);
        Ok(IGpuMetrics {
            temperature,
            frequency,
            power,
        })
    }

    pub async fn get_igpu_metrics(&self) -> IGpuMetrics {
        self.try_get_igpu_metrics().await.unwrap_or_default()
    }

    pub async fn try_get_hardware_metrics(&self) -> (HardwareMetrics, Vec<zbus::Error>) {
        let (brightness_res, webcam_res, fn_lock_res) = tokio::join!(
            self.read_rpc(self.proxy.get_display_brightness()),
            self.read_rpc(self.proxy.get_webcam_sw_status()),
            self.read_rpc(self.proxy.get_fn_lock_status()),
        );
        let mut errs = Vec::new();
        let display_brightness = match brightness_res {
            Ok(v) if v >= 0 => Some(v),
            Ok(_) => None,
            Err(e) => {
                errs.push(e);
                None
            }
        };
        let webcam_enabled = match webcam_res {
            Ok(v) => Some(v),
            Err(e) => {
                errs.push(e);
                None
            }
        };
        let fn_lock = match fn_lock_res {
            Ok(v) => Some(v),
            Err(e) => {
                errs.push(e);
                None
            }
        };
        (
            HardwareMetrics {
                display_brightness,
                webcam_enabled,
                fn_lock,
            },
            errs,
        )
    }

    pub async fn get_hardware_metrics(&self) -> HardwareMetrics {
        self.try_get_hardware_metrics().await.0
    }

    /// Query water cooler metrics, propagating D-Bus RPC errors instead of treating them as unsupported.
    pub async fn try_get_water_cooler_metrics(&self) -> zbus::Result<WaterCoolerMetrics> {
        let supported = self
            .read_rpc(self.proxy.get_water_cooler_supported())
            .await?;
        if !supported {
            return Ok(WaterCoolerMetrics::default());
        }

        let (connected_res, enabled_res) = tokio::join!(
            self.read_rpc(self.proxy.get_water_cooler_connected()),
            self.read_rpc(self.proxy.is_water_cooler_enabled()),
        );
        let mut stage1_errs = Vec::new();
        let connected_opt = match connected_res {
            Ok(v) => Some(v),
            Err(e) => {
                stage1_errs.push(e);
                None
            }
        };
        let enabled = match enabled_res {
            Ok(v) => Some(v),
            Err(e) => {
                stage1_errs.push(e);
                None
            }
        };
        let connected = match connected_opt {
            Some(v) => {
                if let Some(fatal) = Self::take_primary_fatal_rpc_error(stage1_errs) {
                    return Err(fatal);
                }
                v
            }
            None => {
                if let Some(primary) = Self::take_primary_rpc_error(stage1_errs) {
                    return Err(primary);
                }
                false
            }
        };

        let (fan_speed, pump_level) = if connected {
            let (fan_res, pump_res) = tokio::join!(
                self.read_rpc(self.proxy.get_water_cooler_fan_speed()),
                self.read_rpc(self.proxy.get_water_cooler_pump_level()),
            );
            let mut stage2_errs = Vec::new();
            let fan = match fan_res {
                Ok(v) => (v >= 0).then_some(v),
                Err(e) => {
                    stage2_errs.push(e);
                    None
                }
            };
            let pump = match pump_res {
                Ok(v) => (v >= 0).then_some(v),
                Err(e) => {
                    stage2_errs.push(e);
                    None
                }
            };
            if let Some(fatal) = Self::take_primary_fatal_rpc_error(stage2_errs) {
                return Err(fatal);
            }
            (fan, pump)
        } else {
            (None, None)
        };

        Ok(WaterCoolerMetrics {
            supported,
            connected,
            enabled,
            fan_speed,
            pump_level,
        })
    }

    pub async fn get_water_cooler_metrics(&self) -> WaterCoolerMetrics {
        self.try_get_water_cooler_metrics()
            .await
            .unwrap_or_default()
    }

    pub async fn try_get_charging_metrics(&self) -> zbus::Result<ChargingMetrics> {
        let (profiles_res, priorities_res, end_avail_res) = tokio::join!(
            self.read_rpc(self.proxy.get_charging_profiles_available()),
            self.read_rpc(self.proxy.get_charging_priorities_available()),
            self.read_rpc(self.proxy.get_charge_end_available_thresholds()),
        );
        let mut errs = Vec::new();
        let raw_opt = match profiles_res {
            Ok(s) => Some(s),
            Err(e) => {
                errs.push(e);
                None
            }
        };
        let priorities_raw = match priorities_res {
            Ok(s) => Some(s),
            Err(e) => {
                errs.push(e);
                None
            }
        };
        let end_avail_raw = match end_avail_res {
            Ok(s) => Some(s),
            Err(e) => {
                errs.push(e);
                None
            }
        };
        let raw = match raw_opt {
            Some(s) => {
                if let Some(fatal) = Self::take_primary_fatal_rpc_error(errs) {
                    return Err(fatal);
                }
                s
            }
            None => {
                return Err(Self::take_primary_rpc_error(errs).unwrap_or_else(|| {
                    zbus::Error::Failure("Failed to query charging profiles".to_string())
                }));
            }
        };
        let has_profiles = serde_json::from_str::<Value>(&raw)
            .ok()
            .is_some_and(|val| val.as_array().is_some_and(|a| !a.is_empty()));
        let has_priorities = priorities_raw
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .is_some_and(|val| val.as_array().is_some_and(|a| !a.is_empty()));
        let has_end_thresholds = end_avail_raw
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .is_some_and(|val| val.as_array().is_some_and(|a| !a.is_empty()));
        let has_hw = has_profiles || has_priorities || has_end_thresholds;
        let (ch, ch_errs) = self
            .try_get_charging_metrics_with_thresholds(has_hw, has_end_thresholds)
            .await;
        if let Some(fatal) = Self::take_primary_fatal_rpc_error(ch_errs) {
            return Err(fatal);
        }
        Ok(ch)
    }

    pub async fn get_charging_metrics(&self) -> ChargingMetrics {
        self.try_get_charging_metrics().await.unwrap_or_default()
    }

    pub async fn get_charging_metrics_if_available(&self, has_hw: bool) -> ChargingMetrics {
        if !has_hw {
            return ChargingMetrics::default();
        }
        let has_thresholds = self
            .read_rpc(self.proxy.get_charge_end_available_thresholds())
            .await
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .is_some_and(|val| val.as_array().is_some_and(|a| !a.is_empty()));
        self.get_charging_metrics_with_thresholds(true, has_thresholds)
            .await
    }

    pub(crate) async fn get_charging_metrics_with_thresholds(
        &self,
        has_hw: bool,
        has_thresholds: bool,
    ) -> ChargingMetrics {
        self.try_get_charging_metrics_with_thresholds(has_hw, has_thresholds)
            .await
            .0
    }

    pub(crate) async fn try_get_charging_metrics_with_thresholds(
        &self,
        has_hw: bool,
        has_thresholds: bool,
    ) -> (ChargingMetrics, Vec<zbus::Error>) {
        if !has_hw {
            return (ChargingMetrics::default(), Vec::new());
        }

        let (profile_res, priority_res, charge_type_res, start_res, end_res) = tokio::join!(
            self.read_rpc(self.proxy.get_current_charging_profile()),
            self.read_rpc(self.proxy.get_current_charging_priority()),
            self.read_rpc(self.proxy.get_charge_type()),
            async {
                if has_thresholds {
                    Some(self.read_rpc(self.proxy.get_charge_start_threshold()).await)
                } else {
                    None
                }
            },
            async {
                if has_thresholds {
                    Some(self.read_rpc(self.proxy.get_charge_end_threshold()).await)
                } else {
                    None
                }
            },
        );

        let mut errs = Vec::new();
        let profile = match profile_res {
            Ok(s) if !s.is_empty() => Some(s),
            Ok(_) => None,
            Err(e) => {
                errs.push(e);
                None
            }
        };
        let priority = match priority_res {
            Ok(s) if !s.is_empty() => Some(s),
            Ok(_) => None,
            Err(e) => {
                errs.push(e);
                None
            }
        };
        let charge_type = match charge_type_res {
            Ok(s) if !s.is_empty() && s != "Unknown" && s != "N/A" => Some(s),
            Ok(_) => None,
            Err(e) => {
                errs.push(e);
                None
            }
        };
        let start_threshold = match start_res {
            Some(Ok(v)) if v >= 0 => Some(v),
            Some(Ok(_)) | None => None,
            Some(Err(e)) => {
                errs.push(e);
                None
            }
        };
        let end_threshold = match end_res {
            Some(Ok(v)) if v >= 0 => Some(v),
            Some(Ok(_)) | None => None,
            Some(Err(e)) => {
                errs.push(e);
                None
            }
        };

        (
            ChargingMetrics {
                available: true,
                profile,
                priority,
                charge_type,
                start_threshold,
                end_threshold,
            },
            errs,
        )
    }

    pub async fn load_local_assignments(&self) -> LocalAssignments {
        let mut assignments = LocalAssignments::default();
        let Some(settings) = self.get_settings_json().await else {
            return assignments;
        };

        // stateMap: { "power_ac": "uuid", ... }
        if let Some(map) = settings.get("stateMap").and_then(Value::as_object) {
            for (state, prof_val) in map {
                if let Some(prof_id) = prof_val.as_str() {
                    push_unique_state(&mut assignments.profile_states, prof_id, state);
                }
            }
        }

        // profiles: can be EITHER { "power_ac": "profile_id" } OR { "profile_id": { ...UccProfile... } }
        if let Some(profiles_obj) = settings.get("profiles").and_then(Value::as_object) {
            for (k, v) in profiles_obj {
                if let Some(prof_id) = v.as_str() {
                    push_unique_state(&mut assignments.profile_states, prof_id, k);
                } else if v.is_object() {
                    if let Some(states) = assignments.profile_states.get(k) {
                        if !states.is_empty() {
                            attach_sub_assignments(
                                &mut assignments.fan_states,
                                &mut assignments.kb_states,
                                v,
                                states,
                            );
                        }
                    }
                }
            }
        }

        // customProfiles: fan and keyboard profiles linked to assigned main profiles
        if let Some(custom_profiles) = settings.get("customProfiles").and_then(Value::as_array) {
            for prof in custom_profiles {
                if let Some(prof_id) = prof.get("id").and_then(Value::as_str) {
                    if let Some(states) = assignments.profile_states.get(prof_id) {
                        attach_sub_assignments(
                            &mut assignments.fan_states,
                            &mut assignments.kb_states,
                            prof,
                            states,
                        );
                    }
                }
            }
        }

        assignments
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::names::OwnedErrorName;
    use zbus::zvariant::{OwnedValue, Value};

    #[test]
    fn test_rpc_timeout_and_semaphore_bounds() {
        assert_eq!(DEFAULT_RPC_TIMEOUT, Duration::from_secs(12));
        assert_eq!(WRITE_RPC_TIMEOUT, Duration::from_secs(45));
        assert_eq!(MAX_CONCURRENT_READ_RPCS, 6);
        const {
            assert!(MAX_CONCURRENT_READ_RPCS <= 8);
        }

        let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_READ_RPCS));
        assert_eq!(sem.available_permits(), 6);
        let mut permits = Vec::new();
        for _ in 0..MAX_CONCURRENT_READ_RPCS {
            permits.push(sem.try_acquire().expect("permit available"));
        }
        assert!(sem.try_acquire().is_err(), "7th permit must block");
        drop(permits);
        assert_eq!(sem.available_permits(), 6);
    }

    #[test]
    fn test_parse_env_bool_and_resolve_dbus_target() {
        for truthy in ["1", "true", "TRUE", "yes", "Yes", "on", " ON "] {
            assert_eq!(parse_env_bool(truthy), Some(true), "truthy: {truthy}");
        }
        for falsy in ["0", "false", "FALSE", "no", "No", "off", " OFF "] {
            assert_eq!(parse_env_bool(falsy), Some(false), "falsy: {falsy}");
        }
        for invalid in ["", "   ", "maybe", "2"] {
            assert_eq!(parse_env_bool(invalid), None, "invalid: {invalid}");
        }

        // Default: system bus with default service
        assert_eq!(
            resolve_dbus_target(None, None),
            DbusTarget {
                service_name: DBUS_SERVICE.to_string(),
                use_session: false,
            }
        );

        // Blank/whitespace service env is trimmed/ignored
        assert_eq!(
            resolve_dbus_target(Some("   "), None),
            DbusTarget {
                service_name: DBUS_SERVICE.to_string(),
                use_session: false,
            }
        );

        // Custom service defaults to session bus when UCCD_DBUS_SESSION is unset
        assert_eq!(
            resolve_dbus_target(Some("  org.test.uccd  "), None),
            DbusTarget {
                service_name: "org.test.uccd".to_string(),
                use_session: true,
            }
        );

        // Explicit UCCD_DBUS_SESSION=0 overrides custom_service.is_some()
        assert_eq!(
            resolve_dbus_target(Some("org.test.uccd"), Some("0")),
            DbusTarget {
                service_name: "org.test.uccd".to_string(),
                use_session: false,
            }
        );
        assert_eq!(
            resolve_dbus_target(Some("org.test.uccd"), Some("false")),
            DbusTarget {
                service_name: "org.test.uccd".to_string(),
                use_session: false,
            }
        );

        // Explicit UCCD_DBUS_SESSION=1 forces session bus with default service
        assert_eq!(
            resolve_dbus_target(None, Some("yes")),
            DbusTarget {
                service_name: DBUS_SERVICE.to_string(),
                use_session: true,
            }
        );

        // Unrecognized UCCD_DBUS_SESSION does not accidentally enable session bus
        assert_eq!(
            resolve_dbus_target(None, Some("")),
            DbusTarget {
                service_name: DBUS_SERVICE.to_string(),
                use_session: false,
            }
        );
    }

    #[test]
    fn test_daemon_connect_error_is_dynamic() {
        let sys_err = daemon_connect_error("com.uniwill.uccd", false);
        assert!(sys_err.contains("com.uniwill.uccd on system bus"));
        assert!(sys_err.contains("systemctl status uccd"));

        let sess_err = daemon_connect_error("org.example.custom", true);
        assert!(sess_err.contains("org.example.custom on session bus"));
        assert!(!sess_err.contains("com.uniwill.uccd"));
        assert!(!sess_err.contains("system bus"));
    }

    #[test]
    fn test_access_denied_vs_transport_error_classification() {
        let dummy_msg = zbus::Message::method_call("/com/uniwill/uccd", "GetDeviceName")
            .unwrap()
            .build(&())
            .unwrap();

        let denied = zbus::Error::MethodError(
            OwnedErrorName::try_from("org.freedesktop.DBus.Error.AccessDenied").unwrap(),
            Some("Polkit denied action com.uniwill.uccd.read".to_string()),
            dummy_msg.clone(),
        );
        assert!(is_access_denied(&denied));
        assert!(!is_transport_error(&denied));

        let interactive = zbus::Error::MethodError(
            OwnedErrorName::try_from("org.freedesktop.DBus.Error.InteractiveAuthorizationRequired")
                .unwrap(),
            Some("Interactive authorization required".to_string()),
            dummy_msg.clone(),
        );
        assert!(is_access_denied(&interactive));

        let auth_failed = zbus::Error::MethodError(
            OwnedErrorName::try_from("org.freedesktop.DBus.Error.AuthFailed").unwrap(),
            Some("Authentication failed".to_string()),
            dummy_msg.clone(),
        );
        assert!(is_access_denied(&auth_failed));

        assert!(is_access_denied(&zbus::Error::FDO(Box::new(
            zbus::fdo::Error::InteractiveAuthorizationRequired("prompt".to_string())
        ))));
        assert!(is_access_denied(&zbus::Error::FDO(Box::new(
            zbus::fdo::Error::AuthFailed("failed".to_string())
        ))));

        let (conn_code, conn_msg) = classify_connect_error(&denied, "com.uniwill.uccd", false);
        assert_eq!(conn_code, 1);
        assert!(conn_msg.contains("Permission denied"));
        assert!(conn_msg.contains("Polkit"));

        let (rpc_code, rpc_msg) = classify_rpc_error(&denied, "Could not retrieve CPU status");
        assert_eq!(rpc_code, 1);
        assert!(rpc_msg.contains("Permission denied"));

        let transport = zbus::Error::MethodError(
            OwnedErrorName::try_from("org.freedesktop.DBus.Error.ServiceUnknown").unwrap(),
            Some("The name com.uniwill.uccd was not provided".to_string()),
            dummy_msg,
        );
        assert!(!is_access_denied(&transport));
        assert!(is_transport_error(&transport));

        let (t_conn_code, t_conn_msg) = classify_connect_error(&transport, "org.test.uccd", true);
        assert_eq!(t_conn_code, 2);
        assert!(t_conn_msg.contains("org.test.uccd on session bus"));

        let (t_rpc_code, _) = classify_rpc_error(&transport, "Could not retrieve CPU status");
        assert_eq!(t_rpc_code, 2);
    }

    #[test]
    fn test_normalize_power_state_filters_empty() {
        assert_eq!(normalize_power_state(String::new()), None);
        assert_eq!(normalize_power_state("   ".to_string()), None);
        assert_eq!(
            normalize_power_state("power_ac".to_string()),
            Some("power_ac".to_string())
        );
        assert_eq!(
            normalize_power_state(" power_bat ".to_string()),
            Some("power_bat".to_string())
        );
    }

    #[test]
    fn test_json_number_as_i32_parses_int_and_float() {
        assert_eq!(json_number_as_i32(&serde_json::json!(49)), Some(49));
        assert_eq!(json_number_as_i32(&serde_json::json!(49.0)), Some(49));
        assert_eq!(json_number_as_i32(&serde_json::json!(950.4)), Some(950));
        assert_eq!(json_number_as_i32(&serde_json::json!(-1.0)), Some(-1));
        assert_eq!(json_number_as_i32(&serde_json::json!("bad")), None);
        // Overflowing float / i64 must return None instead of saturating/truncating
        assert_eq!(json_number_as_i32(&serde_json::json!(1e20)), None);
        assert_eq!(json_number_as_i32(&serde_json::json!(-1e20)), None);
        assert_eq!(
            json_number_as_i32(&serde_json::json!(i64::from(i32::MAX) + 1)),
            None
        );
    }

    #[test]
    fn test_extract_variant_i32_nested_and_flat() {
        let flat = OwnedValue::from(55i32);
        assert_eq!(extract_variant_i32(&flat), Some(55));

        let mut inner = std::collections::HashMap::<String, OwnedValue>::new();
        inner.insert("timestamp".to_string(), OwnedValue::from(1234567i64));
        inner.insert("data".to_string(), OwnedValue::from(42i32));
        let nested = OwnedValue::try_from(Value::from(inner)).unwrap();
        assert_eq!(extract_variant_i32(&nested), Some(42));

        // Out-of-range u32 inside dict must return None rather than wrapping negative
        let mut overflow_dict = std::collections::HashMap::<String, OwnedValue>::new();
        overflow_dict.insert("data".to_string(), OwnedValue::from(u32::MAX));
        let overflow_val = OwnedValue::try_from(Value::from(overflow_dict)).unwrap();
        assert_eq!(extract_variant_i32(&overflow_val), None);

        // Out-of-range f64 must return None
        let big_f64 = OwnedValue::from(1e20_f64);
        assert_eq!(extract_variant_i32(&big_f64), None);
    }

    #[test]
    fn test_checked_avg_i32_no_overflow() {
        assert_eq!(checked_avg_i32(i32::MAX, i32::MAX), Some(i32::MAX));
        assert_eq!(checked_avg_i32(i32::MIN, i32::MIN), Some(i32::MIN));
        assert_eq!(checked_avg_i32(40, 80), Some(60));
    }
}
