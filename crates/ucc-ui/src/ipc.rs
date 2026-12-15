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
    WcLed(i32, i32, i32, i32),
    // A profile may refer to a new, private keyboard preset. Never edit a shared preset.
    Profile {
        method: &'static str,
        json: String,
        keys: Option<Box<Call>>,
    },
    Session(bool),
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
            Self::WcLed(..) => "SetWaterCoolerLEDColor",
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
            Self::WcLed(r, g, b, m) => json!({"red": r, "green": g, "blue": b, "mode": m}),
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
        if let Self::WcLed(r, g, b, m) = self {
            if !(0..=255).contains(r)
                || !(0..=255).contains(g)
                || !(0..=255).contains(b)
                || !(0..=3).contains(m)
            {
                return Err("WC LED out of range".into());
            }
        }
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
            if self.name().ends_with("JSON")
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
            && serde_json::to_vec(&v).map_err(|e| e.to_string())?.len() > MAX
        {
            // History is checked on the actual binary frame in decode(), before JSON expansion.
            return Err("IPC payload".into());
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
        version: w.version,
        ..Default::default()
    };
    if let Some(req) = w.write {
        out.result = Some(req.checked(client).map(|v| {
            if matches!(
                req,
                Call::Text(
                    "SetKeyboardBacklightStatesJSON" | "SetLightbarSettingsJSON",
                    ..
                )
            ) {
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
                "GetChargeStartThreshold",
                "GetChargeEndThreshold",
                "GetChargeEndAvailableThresholds",
                "GetProfilesJSON",
                "GetCpuTopologyJSON",
                "GetFanProfileNames",
                "GetCustomFanProfilesJSON",
            ]),
            1 => gets.extend([
                "GetSystemInfoJSON",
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
                "GetProfilesJSON",
                "GetCustomKeyboardProfilesJSON",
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
            9 => gets.extend(["GetSystemInfoJSON", "GetMuxStateJSON"]),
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
    if w.route == Route(3, 0) && !w.full {
        gets.push("GetSystemInfoJSON");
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
    if matches!(w.route.0, 0 | 3 | 9) {
        if let Ok(session) = Call::Session(w.route == Route(9, 0)).checked(client) {
            out.data.insert("session", session);
        } else {
            // Do not retain stale PIDs or query a GPU whose sleep state is unknown.
            out.failed.push("session");
        }
        let gpu_active = out
            .data
            .get("session")
            .is_some_and(|s| s["gpuState"] == "active");
        if w.route == Route(0, 0) {
            calls.extend([
                Read("GetFanDataCPU"),
                Read("GetIGpuInfoValuesJSON"),
                Read("GetWaterCoolerPumpLevel"),
                Read("GetWaterCoolerConnected"),
                Read("GetWaterCoolerFanSpeed"),
            ]);
            if gpu_active {
                calls.push(Read("GetFanDataGPU1"));
            }
        }
        if matches!(w.route.0, 0 | 9) {
            if gpu_active {
                calls.push(Read("GetDGpuInfoValuesJSON"))
            } else if !sleeping(&out.data) {
                out.failed.push("GetDGpuInfoValuesJSON");
            }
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
#[derive(Clone, Debug, Default)]
pub struct CpuStatSnapshot {
    pub total: Option<(u64, u64)>,
    pub cores: BTreeMap<usize, (u64, u64)>,
}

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
        let nums: Vec<u64> = parts.filter_map(|p| p.parse::<u64>().ok()).collect();
        if nums.len() < 4 {
            continue;
        }
        let sum: u64 = nums.iter().copied().sum();
        let idle = nums[3].saturating_add(nums.get(4).copied().unwrap_or(0));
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

pub fn cpu_load_percent(prev: Option<(u64, u64)>, cur: (u64, u64)) -> i32 {
    let pct = match prev {
        Some((pb, pt)) if cur.1 > pt => {
            let db = cur.0.saturating_sub(pb);
            let dt = cur.1 - pt;
            ((db * 100 + dt / 2) / dt).min(100)
        }
        Some(_) => 0,
        None if cur.1 > 0 => ((cur.0 * 100 + cur.1 / 2) / cur.1).min(100),
        None => 0,
    };
    pct as i32
}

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

#[cfg(any(target_os = "linux", test))]
fn first_cpu_in_list(spec: &str) -> Option<u64> {
    spec.split(',')
        .filter_map(|part| part.trim().split('-').next()?.trim().parse::<u64>().ok())
        .min()
}

#[cfg(any(target_os = "linux", test))]
fn read_cpu_l2_ids(cpu_root: &std::path::Path) -> BTreeMap<u32, u64> {
    let mut map = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(cpu_root) else {
        return map;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(cpu_id) = name.strip_prefix("cpu").and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let cache_base = entry.path().join("cache");
        for index in 0..=6 {
            let dir = cache_base.join(format!("index{index}"));
            let Ok(level) = std::fs::read_to_string(dir.join("level")) else {
                continue;
            };
            if level.trim() != "2" {
                continue;
            }
            let l2_id = std::fs::read_to_string(dir.join("id"))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .or_else(|| {
                    std::fs::read_to_string(dir.join("shared_cpu_list"))
                        .ok()
                        .and_then(|s| first_cpu_in_list(&s))
                });
            if let Some(id) = l2_id {
                map.insert(cpu_id, id);
                break;
            }
        }
    }
    map
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn enrich_topology_l2_json(
    raw: &str,
    cache: &mut BTreeMap<u32, u64>,
    cpu_root: &std::path::Path,
) -> Option<String> {
    let mut rows = serde_json::from_str::<Vec<Value>>(raw).ok()?;
    let missing_any = rows
        .iter()
        .any(|r| r.is_object() && r.get("l2Id").is_none() && r.get("l2CacheId").is_none());
    if !missing_any {
        return None;
    }
    if cache.is_empty() {
        *cache = read_cpu_l2_ids(cpu_root);
    }
    if cache.is_empty() {
        return None;
    }
    let mut changed = false;
    for row in &mut rows {
        let Some(obj) = row.as_object_mut() else {
            continue;
        };
        if obj.contains_key("l2Id") || obj.contains_key("l2CacheId") {
            continue;
        }
        if let Some(l2) = obj
            .get("id")
            .and_then(Value::as_u64)
            .and_then(|id| u32::try_from(id).ok())
            .and_then(|id| cache.get(&id).copied())
        {
            obj.insert("l2Id".into(), json!(l2));
            changed = true;
        }
    }
    changed.then(|| Value::Array(rows).to_string())
}

#[cfg(target_os = "linux")]
#[derive(Default)]
pub struct Live {
    bus: Option<zbus::blocking::Connection>,
    alt: bool,
    cpu_prev: Option<CpuStatSnapshot>,
    l2_cache: BTreeMap<u32, u64>,
}
#[cfg(target_os = "linux")]
impl Live {
    fn query(&self, q: &Call) -> Reply {
        use ucc_dbus::*;
        let (service, path, interface) = if self.alt {
            (DBUS_SERVICE_ALT, DBUS_PATH_ALT, DBUS_INTERFACE_ALT)
        } else {
            (DBUS_SERVICE, DBUS_PATH, DBUS_INTERFACE)
        };
        let bus = self.bus.as_ref().ok_or("bus")?;
        let run = || -> zbus::Result<Value> {
            let p = zbus::blocking::Proxy::new(bus, service, path, interface)?;
            let n = q.name();
            macro_rules! invoke {
                ($t:ty,$args:expr) => {{
                    let value: $t = p.call(n, &$args)?;
                    json!(value)
                }};
            }
            Ok(match q {
                Call::Read(
                    "GetChargeStartThreshold"
                    | "GetChargeEndThreshold"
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
                    | "RevertFanProfiles"
                    | "TurnOffWaterCoolerLED",
                ) => invoke!(bool, ()),
                Call::Read("GetFanDataCPU" | "GetFanDataGPU1" | "GetFanDataGPU2") => {
                    let fields: std::collections::HashMap<String, zbus::zvariant::OwnedValue> =
                        p.call(n, &())?;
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
                Call::WcLed(r, g, b, m) => invoke!(bool, (*r, *g, *b, *m)),
                Call::History(since) => {
                    let bytes: Vec<u8> = p.call(n, &(since,))?;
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
        let p = zbus::blocking::Proxy::new(
            &zbus::blocking::Connection::system().ok()?,
            "org.freedesktop.UPower",
            "/org/freedesktop/UPower",
            "org.freedesktop.UPower",
        )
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
        if matches!(q, Call::Read("GetCpuTopologyJSON")) {
            if let Ok(Value::String(ref raw)) = v {
                if let Some(enriched) = enrich_topology_l2_json(
                    raw,
                    &mut self.l2_cache,
                    std::path::Path::new("/sys/devices/system/cpu"),
                ) {
                    v = Ok(Value::String(enriched));
                }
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
    let mut seen = [false; 10];
    let mut data = BTreeMap::<i64, Value>::new();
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
        for _ in 0..n {
            let time = i64::from_ne_bytes(take(&mut bytes)?);
            let v = f64::from_ne_bytes(take(&mut bytes)?);
            if !v.is_finite() {
                return Err("non-finite sample".into());
            }
            if v >= 0.0 {
                let row = data.entry(time).or_insert_with(|| json!({"t":time}));
                row[id.to_string()] = json!(v);
            }
        }
    }
    Ok(Value::Array(data.into_values().collect()))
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
                let Ok(proxy) = zbus::blocking::Proxy::new(&bus, service, path, interface) else {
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
