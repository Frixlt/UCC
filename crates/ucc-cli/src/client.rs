//! D-Bus client wrapper for UCC CLI commands.

use serde_json::Value;
use std::collections::HashMap;
use std::fmt::Display;
use std::future::Future;
use std::time::Duration;
use ucc_dbus::{UccdProxy, DBUS_INTERFACE, DBUS_PATH, DBUS_SERVICE};
use zbus::zvariant::{OwnedValue, Value as ZValue};
use zbus::Connection;

pub const DAEMON_CONNECT_ERR: &str =
    "Error: Cannot connect to uccd daemon (com.uniwill.uccd on system bus).\nMake sure uccd is running: systemctl status uccd";

pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_millis(1500);
pub const WRITE_RPC_TIMEOUT: Duration = Duration::from_secs(35);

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

pub fn unwrap_write_rpc(res: zbus::Result<bool>) -> bool {
    match res {
        Ok(val) => val,
        Err(err) => {
            eprintln!("Error: D-Bus call failed: {err}");
            false
        }
    }
}

/// Complete a write D-Bus RPC, formatting both boolean rejections and transport errors.
pub fn finish_write_rpc(res: zbus::Result<bool>, json_mode: bool) -> Result<(), i32> {
    match res {
        Ok(val) => crate::format::ok_json(val, json_mode),
        Err(err) => Err(crate::format::err_json(
            &format!("D-Bus call failed: {err}"),
            json_mode,
            1,
        )),
    }
}

/// Execute a read RPC with timeout and uniform error reporting.
pub async fn rpc_read<T>(
    fut: impl Future<Output = zbus::Result<T>>,
    label: &str,
    json_mode: bool,
) -> Result<T, i32> {
    with_rpc_timeout(fut).await.map_err(|err| {
        crate::format::err_json(&format!("Could not retrieve {label}: {err}"), json_mode, 1)
    })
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

fn parse_gpu_telemetry_json(raw: &str) -> (Option<i32>, Option<i32>, Option<f64>) {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return (None, None, None);
    };
    let temperature = val
        .get("temp")
        .and_then(json_number_as_i32)
        .filter(|&t| t >= 0);
    let frequency = val
        .get("coreFrequency")
        .or_else(|| val.get("coreFreq"))
        .and_then(json_number_as_i32)
        .filter(|&f| f >= 0);
    let power = val
        .get("powerDraw")
        .and_then(Value::as_f64)
        .filter(|&p| p >= 0.0);
    (temperature, frequency, power)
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

pub struct CliClient {
    _conn: Connection,
    proxy: UccdProxy<'static>,
}

impl CliClient {
    /// Connect to D-Bus, emitting `{"ok":false,"error":"..."}` on stdout when `json_mode` is true.
    pub async fn connect_with_json(json_mode: bool) -> Result<Self, i32> {
        let connect_err = |details: &dyn Display| {
            crate::format::err_json(
                &format!("{DAEMON_CONNECT_ERR}\nDetails: {details}"),
                json_mode,
                2,
            )
        };

        let service_env = std::env::var("UCCD_DBUS_SERVICE").ok();
        let use_session = service_env.is_some() || std::env::var("UCCD_DBUS_SESSION").is_ok();
        let service_name = service_env.unwrap_or_else(|| DBUS_SERVICE.to_string());

        let connect_timeout = Duration::from_secs(2);

        let conn_fut = async {
            if use_session {
                Connection::session().await
            } else {
                Connection::system().await
            }
        };
        let conn = match tokio::time::timeout(connect_timeout, conn_fut).await {
            Ok(Ok(conn)) => conn,
            Ok(Err(err)) => return Err(connect_err(&err)),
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
            Ok(Err(err)) => return Err(connect_err(&err)),
            Err(_) => return Err(connect_err(&"D-Bus connection timed out")),
        };
        let has_owner = has_owner_reply
            .body()
            .deserialize::<bool>()
            .map_err(|err| connect_err(&err))?;

        if !has_owner {
            return Err(crate::format::err_json(DAEMON_CONNECT_ERR, json_mode, 2));
        }

        let proxy_builder = UccdProxy::builder(&conn)
            .destination(service_name)
            .map_err(|err| {
                crate::format::err_json(&format!("Invalid D-Bus service name: {err}"), json_mode, 2)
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
            })?;
        let proxy = match tokio::time::timeout(connect_timeout, proxy_builder.build()).await {
            Ok(Ok(proxy)) => proxy,
            Ok(Err(err)) => return Err(connect_err(&err)),
            Err(_) => return Err(connect_err(&"D-Bus connection timed out")),
        };

        // Verify that the destination actually exposes UCC API and is responsive
        match tokio::time::timeout(Duration::from_secs(2), proxy.get_device_name()).await {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => return Err(connect_err(&err)),
            Err(_) => return Err(connect_err(&"GetDeviceName timed out")),
        }

        Ok(Self { _conn: conn, proxy })
    }

    /// Access the typed UccdProxy.
    pub fn proxy(&self) -> &UccdProxy<'static> {
        &self.proxy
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

    async fn fetch_json_opt(fut: impl Future<Output = zbus::Result<String>>) -> Option<Value> {
        let raw = with_rpc_timeout(fut).await.ok()?;
        serde_json::from_str(&raw).ok()
    }

    pub async fn get_system_info_json(&self) -> Option<Value> {
        Self::fetch_json_opt(self.proxy.get_system_info_json()).await
    }

    pub async fn get_power_state(&self) -> Option<String> {
        with_rpc_timeout(self.proxy.get_power_state()).await.ok()
    }

    pub async fn get_active_profile_json(&self) -> Option<Value> {
        Self::fetch_json_opt(self.proxy.get_active_profile_json()).await
    }

    pub async fn get_power_policy_json(&self) -> Option<Value> {
        Self::fetch_json_opt(self.proxy.get_power_policy_json()).await
    }

    pub async fn get_settings_json(&self) -> Option<Value> {
        Self::fetch_json_opt(self.proxy.get_settings_json()).await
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
            if let Ok(val) = serde_json::from_str::<Value>(&raw_pow) {
                m.power = val
                    .get("powerDraw")
                    .and_then(Value::as_f64)
                    .filter(|&p| p >= 0.0);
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

    pub async fn get_cpu_metrics(&self) -> CpuMetrics {
        let (fan_res, freq_res, pow_res) = tokio::join!(
            with_rpc_timeout(self.proxy.get_fan_data_cpu()),
            with_rpc_timeout(self.proxy.get_cpu_frequency_mhz()),
            with_rpc_timeout(self.proxy.get_cpu_power_values_json()),
        );
        Self::parse_cpu_metrics(fan_res.ok(), freq_res.ok(), pow_res.ok())
    }

    pub async fn get_gpu_metrics(&self) -> GpuMetrics {
        let (dgpu_res, gpu1_res, gpu2_res) = tokio::join!(
            with_rpc_timeout(self.proxy.get_dgpu_info_values_json()),
            with_rpc_timeout(self.proxy.get_fan_data_gpu1()),
            with_rpc_timeout(self.proxy.get_fan_data_gpu2()),
        );
        Self::parse_gpu_metrics(dgpu_res.ok(), gpu1_res.ok(), gpu2_res.ok())
    }

    /// Fetch CPU and GPU metrics for `monitor`, failing if every underlying D-Bus RPC errors.
    pub async fn try_get_monitor_metrics(&self) -> Result<(CpuMetrics, GpuMetrics), String> {
        let (fan_res, freq_res, pow_res, dgpu_res, gpu1_res, gpu2_res) = tokio::join!(
            with_rpc_timeout(self.proxy.get_fan_data_cpu()),
            with_rpc_timeout(self.proxy.get_cpu_frequency_mhz()),
            with_rpc_timeout(self.proxy.get_cpu_power_values_json()),
            with_rpc_timeout(self.proxy.get_dgpu_info_values_json()),
            with_rpc_timeout(self.proxy.get_fan_data_gpu1()),
            with_rpc_timeout(self.proxy.get_fan_data_gpu2()),
        );

        if let (Err(e_fan), Err(_), Err(_), Err(_), Err(_), Err(_)) = (
            &fan_res, &freq_res, &pow_res, &dgpu_res, &gpu1_res, &gpu2_res,
        ) {
            return Err(format!("Could not retrieve telemetry from uccd: {e_fan}"));
        }

        let cpu = Self::parse_cpu_metrics(fan_res.ok(), freq_res.ok(), pow_res.ok());
        let gpu = Self::parse_gpu_metrics(dgpu_res.ok(), gpu1_res.ok(), gpu2_res.ok());
        Ok((cpu, gpu))
    }

    pub async fn get_igpu_metrics(&self) -> IGpuMetrics {
        let Ok(raw) = with_rpc_timeout(self.proxy.get_igpu_info_values_json()).await else {
            return IGpuMetrics::default();
        };
        let (temperature, frequency, power) = parse_gpu_telemetry_json(&raw);
        IGpuMetrics {
            temperature,
            frequency,
            power,
        }
    }

    pub async fn get_hardware_metrics(&self) -> HardwareMetrics {
        let (brightness, webcam, fn_lock) = tokio::join!(
            with_rpc_timeout(self.proxy.get_display_brightness()),
            with_rpc_timeout(self.proxy.get_webcam_sw_status()),
            with_rpc_timeout(self.proxy.get_fn_lock_status()),
        );
        HardwareMetrics {
            display_brightness: brightness.ok().filter(|&v| v >= 0),
            webcam_enabled: webcam.ok(),
            fn_lock: fn_lock.ok(),
        }
    }

    /// Query water cooler metrics, propagating D-Bus RPC errors instead of treating them as unsupported.
    pub async fn try_get_water_cooler_metrics(&self) -> zbus::Result<WaterCoolerMetrics> {
        let supported = with_rpc_timeout(self.proxy.get_water_cooler_supported()).await?;
        if !supported {
            return Ok(WaterCoolerMetrics::default());
        }

        let (connected_res, enabled_res) = tokio::join!(
            with_rpc_timeout(self.proxy.get_water_cooler_connected()),
            with_rpc_timeout(self.proxy.is_water_cooler_enabled()),
        );
        let connected = connected_res?;
        let enabled = enabled_res.ok();

        let (fan_speed, pump_level) = if connected {
            let (fan_res, pump_res) = tokio::join!(
                with_rpc_timeout(self.proxy.get_water_cooler_fan_speed()),
                with_rpc_timeout(self.proxy.get_water_cooler_pump_level()),
            );
            (
                fan_res.ok().filter(|&v| v >= 0),
                pump_res.ok().filter(|&v| v >= 0),
            )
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

    pub async fn get_charging_metrics(&self) -> ChargingMetrics {
        let has_hw = with_rpc_timeout(self.proxy.get_charging_profiles_available())
            .await
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .is_some_and(|val| val.as_array().is_some_and(|a| !a.is_empty()));
        self.get_charging_metrics_if_available(has_hw).await
    }

    pub async fn get_charging_metrics_if_available(&self, has_hw: bool) -> ChargingMetrics {
        if !has_hw {
            return ChargingMetrics::default();
        }

        let (profile_res, priority_res, charge_type_res, end_avail_res) = tokio::join!(
            with_rpc_timeout(self.proxy.get_current_charging_profile()),
            with_rpc_timeout(self.proxy.get_current_charging_priority()),
            with_rpc_timeout(self.proxy.get_charge_type()),
            with_rpc_timeout(self.proxy.get_charge_end_available_thresholds()),
        );

        let profile = profile_res.ok().filter(|s| !s.is_empty());
        let priority = priority_res.ok().filter(|s| !s.is_empty());
        let charge_type = charge_type_res
            .ok()
            .filter(|s| !s.is_empty() && s != "Unknown" && s != "N/A");

        let has_thresholds = end_avail_res
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .is_some_and(|val| val.as_array().is_some_and(|a| !a.is_empty()));

        let (start_threshold, end_threshold) = if has_thresholds {
            let (start_res, end_res) = tokio::join!(
                with_rpc_timeout(self.proxy.get_charge_start_threshold()),
                with_rpc_timeout(self.proxy.get_charge_end_threshold()),
            );
            (
                start_res.ok().filter(|&v| v >= 0),
                end_res.ok().filter(|&v| v >= 0),
            )
        } else {
            (None, None)
        };

        ChargingMetrics {
            available: true,
            profile,
            priority,
            charge_type,
            start_threshold,
            end_threshold,
        }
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
    use zbus::zvariant::{OwnedValue, Value};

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
