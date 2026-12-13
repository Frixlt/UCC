// SPDX-License-Identifier: GPL-3.0-or-later
//! Only this module creates real transports. No retries of uncertain mutations.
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
    Session(bool),
    Terminate(i64, u64),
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
            Self::Session(_) | Self::Terminate(..) => Value::Null,
        }
    }
    pub fn checked(&self, c: &mut impl Client) -> Reply {
        if let Self::Text("ApplyFanProfiles", _, payload) | Self::SaveFan(_, _, payload) = self {
            ucc_dbus::ipc::validate_fan_profile_pump_table(payload)?;
        }
        if let Self::Int("SetWaterCoolerPumpVoltage", _, v) = self {
            ucc_core::SafePumpVoltage::from_discrete_code(*v).map_err(|e| e.to_string())?;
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
        } else if serde_json::to_vec(&v).map_err(|e| e.to_string())?.len() > MAX {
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
            0 => gets.extend(["GetSystemInfoJSON", "GetProfilesJSON"]),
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
            ]),
            2 => gets.extend([
                "GetFanProfileNames",
                "GetCustomFanProfilesJSON",
                "GetWaterCoolerSupported",
                "GetWaterCoolerConnected",
                "IsWaterCoolerEnabled",
                "IsWaterCoolerAutoControlEnabled",
                "GetWaterCoolerPumpLevel",
                "GetWaterCoolerFanSpeed",
                "HasTemporaryFanCurves",
            ]),
            3 => gets.extend([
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
    let mut calls: Vec<_> = gets.into_iter().map(Read).collect();
    if w.route.0 == 0 || w.route.0 == 3 {
        if let Ok(session) = Call::Session(w.route == Route(3, 1)).checked(client) {
            out.data.insert("session", session);
        }
        if w.route.0 == 0 {
            if !sleeping(&out.data) {
                calls.push(Read("GetDGpuInfoValuesJSON"))
            }
            calls.push(Call::History(w.since));
        }
    }
    for req in calls {
        match req.checked(client) {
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
#[cfg(target_os = "linux")]
#[derive(Default)]
pub struct Live(Option<zbus::blocking::Connection>, bool);
#[cfg(target_os = "linux")]
impl Live {
    fn query(&self, q: &Call) -> Reply {
        use ucc_dbus::*;
        let (service, path, interface) = if self.1 {
            (DBUS_SERVICE_ALT, DBUS_PATH_ALT, DBUS_INTERFACE_ALT)
        } else {
            (DBUS_SERVICE, DBUS_PATH, DBUS_INTERFACE)
        };
        let bus = self.0.as_ref().ok_or("bus")?;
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
                    | "GetWaterCoolerFanSpeed",
                ) => invoke!(i32, ()),
                Call::Read(
                    "IsWaterCoolerEnabled"
                    | "GetWaterCoolerConnected"
                    | "GetWaterCoolerSupported"
                    | "IsWaterCoolerAutoControlEnabled"
                    | "HasTemporaryFanCurves"
                    | "ScanPowerDevices"
                    | "RevertFanProfiles",
                ) => invoke!(bool, ()),
                Call::Read(_) => invoke!(String, ()),
                Call::Fan(v) => invoke!(String, (v,)),
                Call::Text(_, _, v) => invoke!(bool, (v,)),
                Call::Int(_, _, v) => invoke!(bool, (v,)),
                Call::Switch(_, _, v) => invoke!(bool, (v,)),
                Call::Pair(_, a, b) => invoke!(bool, (a, b)),
                Call::SaveFan(a, b, c) | Call::SaveKeys(a, b, c) => invoke!(bool, (a, b, c)),
                Call::History(since) => {
                    let bytes: Vec<u8> = p.call(n, &(since,))?;
                    if bytes.len() > MAX {
                        return Err(zbus::Error::Failure(n.into()));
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
            return serde_json::to_value(
                SessionReader::new(Default::default()).snapshot(*processes),
            )
            .map_err(|e| e.to_string());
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
        if self.0.is_none() {
            self.0 = Some(
                zbus::blocking::connection::Builder::system()
                    .map_err(|e| e.to_string())?
                    .method_timeout(std::time::Duration::from_secs(35))
                    .build()
                    .map_err(|e| e.to_string())?,
            )
        }
        let mut v = self.query(q);
        if v.is_err() && matches!(q, Call::Read("GetPowerPolicyJSON")) {
            self.1 = !self.1;
            v = self.query(q);
            if v.is_err() {
                self.0 = None;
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
