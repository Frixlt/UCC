// SPDX-License-Identifier: GPL-3.0-or-later
//! Only this module creates real transports. No retries of uncertain mutations.
use crate::removal::Removal;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use ucc_dbus::MAX_JSON_PAYLOAD_BYTES as MAX;

pub type Data = BTreeMap<&'static str, Value>;
pub type Reply = Result<Value, String>;
pub trait Client {
    fn call(&mut self, req: &Call) -> Reply;
    fn backup_power(&self) -> Option<bool> {
        None
    }
}

#[derive(Debug, Clone)]
pub enum Call {
    Read(&'static str),
    History(i64),
    Fan(String),
    Text(&'static str, &'static str, String),
    Int(&'static str, &'static str, i32),
    Switch(&'static str, &'static str, bool),
    Pair(&'static str, String, String),
    SaveFan(String, String, String),
    SaveKeys(String, String, String),
    // A profile may refer to a new, private keyboard preset. Never edit a shared preset.
    Profile {
        method: &'static str,
        json: String,
        keys: Option<Box<Call>>,
    },
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Session(bool),
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Terminate(i64, u64),
    Catalog {
        item: Removal,
        restore: bool,
    },
}
impl Call {
    fn name(&self) -> &'static str {
        match self {
            Self::Read(n)
            | Self::Text(n, ..)
            | Self::Int(n, ..)
            | Self::Switch(n, ..)
            | Self::Pair(n, ..) => n,
            Self::History(_) => "GetMonitorDataSince",
            Self::Fan(_) => "GetFanProfile",
            Self::SaveFan(..) => "SaveCustomFanProfile",
            Self::SaveKeys(..) => "SaveCustomKeyboardProfile",
            Self::Profile { method, .. } => method,
            Self::Session(_) => "session",
            Self::Terminate(..) => "terminate",
            Self::Catalog { item, restore } => item.method(*restore),
        }
    }
    fn params(&self) -> Value {
        match self {
            Self::Read(_) => json!({}),
            Self::History(n) => json!({"sinceTimestampMs":n}),
            Self::Fan(n) => json!({"name":n}),
            Self::Text(_, k, v) => json!({(*k):v}),
            Self::Int(_, k, v) => json!({(*k):v}),
            Self::Switch(_, k, v) => json!({(*k):v}),
            Self::Pair("SetStateMap", a, b) => json!({"state":a,"profileId":b}),
            Self::Pair(_, a, b) => json!({"key":a,"action":b}),
            Self::Profile { json, .. } => json!({"profileJson":json}),
            Self::SaveKeys(id, name, data) | Self::SaveFan(id, name, data) => {
                json!({"id":id,"name":name,"json":data})
            }
            Self::Session(_) | Self::Terminate(..) | Self::Catalog { .. } => Value::Null,
        }
    }
    pub fn checked(&self, c: &mut impl Client) -> Reply {
        if let Self::Catalog { item, restore } = self {
            return item.execute(c, *restore);
        }
        if let Self::Text("ApplyFanProfiles", _, payload) | Self::SaveFan(_, _, payload) = self {
            ucc_dbus::ipc::validate_fan_profile_pump_table(payload)?;
        }
        if let Self::Int("SetWaterCoolerPumpVoltage", _, v) = self {
            ucc_core::SafePumpVoltage::from_discrete_code(*v).map_err(|e| e.to_string())?;
        }
        if matches!(
            self,
            Self::Fan(_)
                | Self::Text(..)
                | Self::Pair(..)
                | Self::SaveFan(..)
                | Self::SaveKeys(..)
                | Self::Profile { .. }
        ) {
            let request = ucc_dbus::IpcRequest {
                id: 1,
                method: self.name().into(),
                params: self.params(),
            };
            if ucc_dbus::encode_frame(&request)
                .map_err(|e| e.to_string())?
                .len()
                > MAX
            {
                return Err("IPC payload".into());
            }
        }
        if let Self::Profile { method, json, keys } = self {
            ucc_dbus::validate_profile_json(json).map_err(|e| e.to_string())?;
            if let Some(keys) = keys {
                keys.checked(c)?;
            }
            return Self::Text(method, "profileJson", json.clone())
                .checked(c)
                .map_err(|err| {
                    if let Some(id) = keys.as_deref().and_then(|k| match k {
                        Self::SaveKeys(id, ..) => Some(id),
                        _ => None,
                    }) {
                        format!("SaveCustomKeyboardProfile OK ({id}), {err}")
                    } else {
                        err
                    }
                });
        }
        let v = c.call(self)?;
        if let Value::String(ref s) = v {
            if s.len() > MAX {
                return Err("IPC payload".into());
            }
            if (matches!(self, Self::Read(_)) && self.name().ends_with("JSON"))
                || matches!(
                    self,
                    Self::Fan(_)
                        | Self::Read(
                            "GetFanProfileNames"
                                | "GetChargingProfilesAvailable"
                                | "GetChargingPrioritiesAvailable"
                                | "GetAvailableGovernors"
                                | "GetAvailableEPPs"
                                | "GetChargeStartAvailableThresholds"
                                | "GetChargeEndAvailableThresholds"
                        )
                )
            {
                return serde_json::from_str(s).map_err(|e| e.to_string());
            }
        } else if !matches!(self, Self::History(_))
            && matches!(v, Value::Array(_) | Value::Object(_))
        {
            // History is checked on the actual binary frame in decode(), before JSON expansion.
            struct Limit(usize);
            impl std::io::Write for Limit {
                fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                    self.0 = self.0.saturating_add(buf.len());
                    if self.0 > MAX {
                        Err(std::io::Error::other("IPC payload"))
                    } else {
                        Ok(buf.len())
                    }
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    Ok(())
                }
            }
            if serde_json::to_writer(Limit(0), &v).is_err() {
                return Err("IPC payload".into());
            }
        }
        if matches!(
            self,
            Self::Text(..)
                | Self::Int(..)
                | Self::Switch(..)
                | Self::Pair(..)
                | Self::SaveFan(..)
                | Self::SaveKeys(..)
                | Self::Terminate(..)
                | Self::Read("ScanPowerDevices" | "RevertFanProfiles")
        ) && v != true
        {
            return Err(self.name().into());
        }
        Ok(v)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Route(pub usize, pub usize);
pub struct Work {
    pub route: Route,
    pub light_mode: usize,
    pub full: bool,
    pub write: Option<Call>,
    pub since: i64,
    pub version: u64,
}
#[derive(Default)]
pub struct Update {
    pub origin_hub: Option<usize>,
    pub data: Data,
    pub light_form: Option<String>,
    pub removed: Option<Removal>,
    pub restored: bool,
    pub saved_profile: Option<ucc_core::UccProfile>,
    pub failed: Vec<&'static str>,
    pub connected: bool,
    pub result: Option<Result<String, String>>,
    pub version: u64,
}
pub fn collect(client: &mut impl Client, w: Work) -> Update {
    use Call::Read;
    let mut out = Update {
        origin_hub: Some(w.route.0),
        version: w.version,
        ..Default::default()
    };
    if let Some(req) = w.write {
        out.result = Some(req.checked(client).map(|v| {
            if w.route.0 == 4
                && matches!(
                    req,
                    Call::Text(
                        "SetKeyboardBacklightStatesJSON" | "SetLightbarSettingsJSON",
                        ..
                    )
                )
            {
                out.light_form = Some(format!("{}-{}", w.route.1, w.light_mode));
            }
            if let Call::Catalog { item, restore } = &req {
                out.restored = *restore;
                if !restore {
                    out.removed = Some(item.clone());
                }
            }
            if let Call::Profile { ref json, .. } = req {
                out.saved_profile = serde_json::from_str(json).ok();
            }
            if let Call::Fan(_) = req {
                out.data.insert("GetFanProfile", v);
            }
            req.name().to_owned()
        }));
    }
    let Ok(policy) = Read("GetPowerPolicyJSON").checked(client) else {
        return out;
    };
    out.connected = true;
    out.data.insert("GetPowerPolicyJSON", policy);
    let mut gets = vec![];
    if w.full {
        gets.extend([
            "GetDeviceName",
            "GetCapabilitiesJSON",
            "GetActiveProfileJSON",
            "GetActiveLeasesJSON",
            "GetDriverHealthJSON",
        ]);
        match w.route.0 {
            0 => gets.extend([
                "GetSystemInfoJSON",
                "GetProfilesJSON",
                "GetCpuTopologyJSON",
                "GetFanProfileNames",
                "GetCustomFanProfilesJSON",
                "GetDisplayBrightness",
                "GetKeyboardBacklightCapabilitiesJSON",
                "GetKeyboardBacklightStatesJSON",
                "GetChargeStartThreshold",
                "GetChargeEndThreshold",
                "GetChargeEndAvailableThresholds",
            ]),
            1 => gets.extend([
                "GetProfilesJSON",
                "GetCustomProfilesJSON",
                "GetSettingsJSON",
                "GetCpuTopologyJSON",
                "GetFanProfileNames",
                "GetCustomFanProfilesJSON",
                "GetKeyboardBacklightCapabilitiesJSON",
                "GetKeyboardBacklightStatesJSON",
                "GetCustomKeyboardProfilesJSON",
                "ODMPowerLimitsJSON",
                "GetCTGPAdjustmentSupported",
                "GetNVIDIAPowerCTRLAvailable",
                "GetNVIDIAPowerCTRLDefaultPowerLimit",
                "GetNVIDIAPowerCTRLMaxPowerLimit",
                "GetPowerDeviceSettingsJSON",
                "GetAvailableGovernors",
                "GetAvailableEPPs",
            ]),
            2 => gets.extend([
                "GetSystemInfoJSON",
                "GetProfilesJSON",
                "GetFanProfileNames",
                "GetCustomFanProfilesJSON",
                "GetWaterCoolerSupported",
                "IsWaterCoolerEnabled",
                "IsWaterCoolerAutoControlEnabled",
                "HasTemporaryFanCurves",
            ]),
            3 => gets.extend([
                "GetSystemInfoJSON",
                "GetPowerDeviceSettingsJSON",
                "GetPowerDeviceStatusJSON",
                "GetAvailableGovernors",
                "GetAvailableEPPs",
                "GetChargeStartThreshold",
                "GetChargeEndThreshold",
                "GetChargeStartAvailableThresholds",
                "GetChargeEndAvailableThresholds",
                "GetCurrentChargingProfile",
                "GetCurrentChargingPriority",
                "GetChargingProfilesAvailable",
                "GetChargingPrioritiesAvailable",
            ]),
            4 => gets.extend([
                "GetSystemInfoJSON",
                "GetKeyboardBacklightCapabilitiesJSON",
                "GetKeyboardBacklightStatesJSON",
                "GetLightbarSettingsJSON",
                "GetLightbarStatusJSON",
            ]),
            6 => gets.extend([
                "GetMuxStateJSON",
                "GetHotkeyActionsJSON",
                "GetModeButtonAction",
            ]),
            7 | 8 => gets.extend(["GetDiagnosticsJSON", "GetSystemInfoJSON", "UccdVersion"]),
            _ => {}
        }
    }
    if w.route.0 == 0 {
        gets.extend(["GetCpuPowerValuesJSON", "GetCpuFrequencyMHz"]);
        if !w.full {
            gets.extend(["GetActiveProfileJSON", "GetActiveLeasesJSON"]);
        }
    }
    if matches!(w.route, Route(2, 0 | 2)) {
        gets.extend([
            "GetFanDataCPU",
            "GetFanDataGPU1",
            "GetFanDataGPU2",
            "GetWaterCoolerConnected",
            "GetWaterCoolerPumpLevel",
            "GetWaterCoolerFanSpeed",
        ]);
    }
    let mut calls: Vec<_> = gets.into_iter().map(Read).collect();
    if w.route.0 == 0 || w.route.0 == 3 {
        if let Ok(session) = Call::Session(w.route == Route(3, 2)).checked(client) {
            out.data.insert("session", session);
        }
        if w.route == Route(0, 0) {
            calls.extend([
                Read("GetFanDataCPU"),
                Read("GetWaterCoolerConnected"),
                Read("GetWaterCoolerFanSpeed"),
            ]);
            if !sleeping(&out.data) {
                calls.push(Read("GetFanDataGPU1"));
            }
        }
        if (w.route.0 == 0 || w.route == Route(3, 2)) && !sleeping(&out.data) {
            calls.push(Read("GetDGpuInfoValuesJSON"))
        }
        if w.route.0 == 0 {
            calls.push(Call::History(w.since));
        }
    }
    for req in calls {
        let mut reply = req.checked(client);
        if let Call::History(since) = req {
            // A since-only endpoint cannot page backwards. Retry just the recent tail
            // if the daemon has accumulated more than the transport limit.
            if reply.as_ref().is_err_and(|e| e.contains("IPC payload")) {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as i64;
                let tail = now.saturating_sub(60_000);
                if tail > since {
                    reply = Call::History(tail).checked(client);
                }
            }
        }
        match reply {
            Ok(v) => {
                out.data.insert(req.name(), v);
            }
            Err(_) => out.failed.push(req.name()),
        }
    }
    out
}
pub fn sleeping(data: &Data) -> bool {
    matches!(
        data.get("session").and_then(|v| v["gpuState"].as_str()),
        Some("suspended" | "D3cold")
    )
}
#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Debug, Default)]
pub struct CpuStatSnapshot {
    pub total: Option<(u64, u64)>,
    pub cores: BTreeMap<usize, (u64, u64)>,
}

#[cfg(any(target_os = "linux", test))]
pub fn parse_proc_stat(text: &str) -> CpuStatSnapshot {
    let mut total = None;
    let mut cores = BTreeMap::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(tag) = parts.next() else {
            continue;
        };
        if !tag.starts_with("cpu") {
            continue;
        }
        let mut count = 0usize;
        let mut sum = 0u64;
        let mut idle = 0u64;
        for n in parts.filter_map(|p| p.parse::<u64>().ok()) {
            sum = sum.saturating_add(n);
            if count == 3 || count == 4 {
                idle = idle.saturating_add(n);
            }
            count += 1;
        }
        if count < 4 {
            continue;
        }
        let busy = sum.saturating_sub(idle);
        let suffix = &tag[3..];
        if suffix.is_empty() {
            total = Some((busy, sum));
        } else if let Ok(id) = suffix.parse::<usize>() {
            cores.insert(id, (busy, sum));
        }
    }
    CpuStatSnapshot { total, cores }
}

#[cfg(any(target_os = "linux", test))]
pub fn cpu_load_percent(prev: Option<(u64, u64)>, cur: (u64, u64)) -> i32 {
    let pct = match prev {
        Some((pb, pt)) if cur.1 > pt => {
            let db = u128::from(cur.0.saturating_sub(pb));
            let dt = u128::from(cur.1 - pt);
            ((db * 100 + dt / 2) / dt).min(100)
        }
        Some(_) => 0,
        None if cur.1 > 0 => {
            let busy = u128::from(cur.0);
            let total = u128::from(cur.1);
            ((busy * 100 + total / 2) / total).min(100)
        }
        None => 0,
    };
    pct as i32
}

#[cfg(any(target_os = "linux", test))]
pub fn compute_cpu_load_json(
    prev: Option<&CpuStatSnapshot>,
    text: &str,
    now_ms: i64,
) -> (CpuStatSnapshot, Value) {
    let snap = parse_proc_stat(text);
    let prev_total = prev.and_then(|s| s.total);
    let mut core_map = serde_json::Map::new();
    let mut sum_pct = 0i64;
    let mut cnt = 0i64;
    for (&id, &cur) in &snap.cores {
        let prev_core = prev.and_then(|s| s.cores.get(&id).copied());
        let pct = cpu_load_percent(prev_core, cur);
        sum_pct += i64::from(pct);
        cnt += 1;
        core_map.insert(id.to_string(), json!(pct));
    }
    let avg = match snap.total {
        Some(cur) => cpu_load_percent(prev_total, cur),
        None if cnt > 0 => (sum_pct / cnt) as i32,
        None => 0,
    };
    let val = json!({
        "t": now_ms,
        "avg": avg,
        "cores": core_map,
    });
    (snap, val)
}

#[cfg(target_os = "linux")]
#[derive(Default)]
pub struct Live {
    bus: Option<zbus::blocking::Connection>,
    alt: bool,
    cpu_prev: Option<CpuStatSnapshot>,
}
#[cfg(target_os = "linux")]
impl Live {
    pub fn new() -> Self {
        Self::default()
    }
    fn query(&self, q: &Call) -> Reply {
        use ucc_dbus::*;
        let (service, path, interface) = if self.alt {
            (DBUS_SERVICE_ALT, DBUS_PATH_ALT, DBUS_INTERFACE_ALT)
        } else {
            (DBUS_SERVICE, DBUS_PATH, DBUS_INTERFACE)
        };
        let bus = self.bus.as_ref().ok_or("bus")?;
        let run = || -> zbus::Result<Value> {
            let n = q.name();
            macro_rules! invoke {
                ($t:ty,$args:expr) => {{
                    let value: $t = bus
                        .call_method(Some(service), path, Some(interface), n, &$args)?
                        .body()
                        .deserialize()?;
                    json!(value)
                }};
            }
            Ok(match q {
                Call::Read(
                    "GetChargeStartThreshold"
                    | "GetChargeEndThreshold"
                    | "GetDisplayBrightness"
                    | "GetCpuFrequencyMHz"
                    | "GetWaterCoolerPumpLevel"
                    | "GetWaterCoolerFanSpeed"
                    | "GetNVIDIAPowerCTRLDefaultPowerLimit"
                    | "GetNVIDIAPowerCTRLMaxPowerLimit",
                ) => invoke!(i32, ()),
                Call::Read(
                    "IsWaterCoolerEnabled"
                    | "GetWaterCoolerConnected"
                    | "GetWaterCoolerSupported"
                    | "IsWaterCoolerAutoControlEnabled"
                    | "HasTemporaryFanCurves"
                    | "GetCTGPAdjustmentSupported"
                    | "GetNVIDIAPowerCTRLAvailable"
                    | "ScanPowerDevices"
                    | "RevertFanProfiles",
                ) => invoke!(bool, ()),
                Call::Read("GetFanDataCPU" | "GetFanDataGPU1" | "GetFanDataGPU2") => {
                    let fields: std::collections::HashMap<String, zbus::zvariant::OwnedValue> = bus
                        .call_method(Some(service), path, Some(interface), n, &())?
                        .body()
                        .deserialize()?;
                    let mut sample = json!({});
                    for (key, value) in fields {
                        if let Ok(data) = i32::try_from(&value) {
                            sample[key] = json!(data);
                        } else if let Ok(nested) = std::collections::HashMap::<
                            String,
                            zbus::zvariant::OwnedValue,
                        >::try_from(value)
                        {
                            if let Some(data) =
                                nested.get("data").and_then(|v| i32::try_from(v).ok())
                            {
                                sample[key] = json!(data);
                            }
                        }
                    }
                    sample
                }
                Call::Read(_) => invoke!(String, ()),
                Call::Fan(v) => invoke!(String, (v,)),
                Call::Text(_, _, v) => invoke!(bool, (v,)),
                Call::Int(_, _, v) => invoke!(bool, (v,)),
                Call::Switch(_, _, v) => invoke!(bool, (v,)),
                Call::Pair(_, a, b) => invoke!(bool, (a, b)),
                Call::SaveFan(a, b, c) | Call::SaveKeys(a, b, c) => invoke!(bool, (a, b, c)),
                Call::History(since) => {
                    let bytes: Vec<u8> = bus
                        .call_method(Some(service), path, Some(interface), n, &(since,))?
                        .body()
                        .deserialize()?;
                    if bytes.len() > MAX {
                        return Err(zbus::Error::Failure("IPC payload".into()));
                    }
                    decode(&bytes).map_err(zbus::Error::Failure)?
                }
                _ => Value::Null,
            })
        };
        run().map_err(|e| e.to_string())
    }
    pub fn fallback(&self) -> Option<bool> {
        let conn = zbus::blocking::connection::Builder::system()
            .ok()?
            .method_timeout(std::time::Duration::from_secs(3))
            .build()
            .ok()?;
        let p = zbus::blocking::proxy::Builder::<zbus::blocking::Proxy<'static>>::new(&conn)
            .destination("org.freedesktop.UPower")
            .ok()?
            .path("/org/freedesktop/UPower")
            .ok()?
            .interface("org.freedesktop.UPower")
            .ok()?
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .ok()?;
        p.get_property("OnBattery").ok()
    }
}
#[cfg(target_os = "linux")]
impl Client for Live {
    fn backup_power(&self) -> Option<bool> {
        self.fallback()
    }
    fn call(&mut self, q: &Call) -> Reply {
        use ucc_desktop::{ProcessTerminator, SessionReader, TerminationTarget};
        if let Call::Session(processes) = q {
            let mut val =
                serde_json::to_value(SessionReader::new(Default::default()).snapshot(*processes))
                    .map_err(|e| e.to_string())?;
            if let Ok(raw) = std::fs::read_to_string("/proc/stat") {
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as i64;
                let (snap, load) = compute_cpu_load_json(self.cpu_prev.as_ref(), &raw, now_ms);
                self.cpu_prev = Some(snap);
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("cpuLoad".into(), load);
                }
            }
            return Ok(val);
        }
        if let Call::Terminate(pid, start_time) = q {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            let target = TerminationTarget {
                pid: *pid,
                start_time: *start_time,
            };
            let report =
                rt.block_on(ProcessTerminator::new(Default::default()).terminate(&[target]));
            return Ok(json!(
                report.errors.is_empty() && report.terminated + report.killed > 0
            ));
        }
        if self.bus.is_none() {
            self.bus = Some(
                zbus::blocking::connection::Builder::system()
                    .map_err(|e| e.to_string())?
                    .method_timeout(std::time::Duration::from_secs(35))
                    .build()
                    .map_err(|e| e.to_string())?,
            )
        }
        let mut v = self.query(q);
        if v.is_err() && matches!(q, Call::Read("GetPowerPolicyJSON")) {
            self.alt = !self.alt;
            v = self.query(q);
            if v.is_err() {
                self.bus = None;
            }
        }
        v
    }
}
#[cfg(windows)]
#[derive(Default)]
pub struct Live;
#[cfg(windows)]
impl Live {
    pub fn new() -> Self {
        Self
    }
    pub fn fallback(&self) -> Option<bool> {
        use windows::System::Power::{PowerManager, PowerSupplyStatus};
        Some(PowerManager::PowerSupplyStatus().ok()? != PowerSupplyStatus::Adequate)
    }
}
#[cfg(windows)]
impl Client for Live {
    fn backup_power(&self) -> Option<bool> {
        self.fallback()
    }
    fn call(&mut self, q: &Call) -> Reply {
        use ucc_dbus::*;
        if matches!(q, Call::Session(_) | Call::Terminate(..)) {
            return Err("Linux".into());
        }
        let mut pipe =
            Win32NamedPipeClient::connect(WINDOWS_NAMED_PIPE_PATH).map_err(|e| e.to_string())?;
        let reply = pipe
            .call_with_timeout(
                &IpcRequest {
                    id: 1,
                    method: q.name().into(),
                    params: q.params(),
                },
                35000,
            )
            .map_err(|e| e.to_string())?;
        if !reply.ok || reply.id != 1 {
            return Err(reply.error.unwrap_or_default());
        }
        let v = reply.result.unwrap_or_default();
        if matches!(q, Call::History(_)) {
            return decode(&serde_json::from_value::<Vec<u8>>(v).map_err(|e| e.to_string())?);
        }
        Ok(v)
    }
}
// M15 GetMonitorDataSince: native-endian, one byte metric + u32 count + (i64,f64)*.
pub fn decode(mut bytes: &[u8]) -> Reply {
    fn take<const N: usize>(b: &mut &[u8]) -> Result<[u8; N], String> {
        let (p, tail) = b.split_at_checked(N).ok_or("truncated")?;
        *b = tail;
        p.try_into().map_err(|_| "frame".into())
    }
    if bytes.len() > MAX {
        return Err("IPC payload".into());
    }
    const KEYS: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
    let mut seen = [false; 10];
    let mut data = BTreeMap::<i64, serde_json::Map<String, Value>>::new();
    while !bytes.is_empty() {
        let id = take::<1>(&mut bytes)?[0];
        let found = seen.get_mut(usize::from(id)).ok_or("unknown metric")?;
        if *found {
            return Err("duplicate metric".into());
        }
        *found = true;
        let n = u32::from_ne_bytes(take(&mut bytes)?) as usize;
        if n > bytes.len() / 16 {
            return Err("truncated".into());
        }
        let key = KEYS[usize::from(id)];
        for _ in 0..n {
            let time = i64::from_ne_bytes(take(&mut bytes)?);
            let v = f64::from_ne_bytes(take(&mut bytes)?);
            let Some(num) = serde_json::Number::from_f64(v) else {
                return Err("non-finite sample".into());
            };
            if v >= 0.0 {
                let row = data.entry(time).or_insert_with(|| {
                    let mut m = serde_json::Map::new();
                    m.insert("t".to_owned(), Value::from(time));
                    m
                });
                row.insert(key.to_owned(), Value::Number(num));
            }
        }
    }
    Ok(Value::Array(
        data.into_values().map(Value::Object).collect(),
    ))
}

#[cfg(target_os = "linux")]
pub fn watch_power(wake: slint::Weak<ucc_ui::Shell>) {
    use ucc_dbus::*;
    for (service, path, interface) in [
        (DBUS_SERVICE, DBUS_PATH, DBUS_INTERFACE),
        (DBUS_SERVICE_ALT, DBUS_PATH_ALT, DBUS_INTERFACE_ALT),
    ] {
        let handle = wake.clone();
        let _ = std::thread::Builder::new()
            .name("ucc-power".into())
            .spawn(move || {
                let Ok(bus) = zbus::blocking::Connection::system() else {
                    return;
                };
                let Ok(proxy) =
                    zbus::blocking::proxy::Builder::<zbus::blocking::Proxy<'static>>::new(&bus)
                        .destination(service)
                        .and_then(|b| b.path(path))
                        .and_then(|b| b.interface(interface))
                        .map(|b| b.cache_properties(zbus::proxy::CacheProperties::No))
                        .and_then(|b| b.build())
                else {
                    return;
                };
                let Ok(signals) = proxy.receive_signal("PowerPolicyChanged") else {
                    return;
                };
                for _ in signals {
                    if handle
                        .upgrade_in_event_loop(|ui| ui.invoke_action("source-changed".into()))
                        .is_err()
                    {
                        break;
                    }
                }
            });
    }
}
