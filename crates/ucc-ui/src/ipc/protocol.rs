// SPDX-License-Identifier: GPL-3.0-or-later
use crate::removal::Removal;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use ucc_dbus::ipc::MAX_IPC_RESPONSE_BYTES as MAX_RESPONSE;
use ucc_dbus::MAX_JSON_PAYLOAD_BYTES as MAX_REQUEST;

pub type Data = BTreeMap<&'static str, Value>;
pub type Reply = Result<Value, String>;

pub trait Client {
    fn call(&mut self, req: &Call) -> Reply;
    fn powerd_dsm_error(&mut self) -> bool {
        false
    }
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
    FanSwitch(bool, u8),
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
    pub(super) fn name(&self) -> &'static str {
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
            Self::FanSwitch(..) => "SetFanSwitchSpeed",
            Self::Profile { method, .. } => method,
            Self::Session(_) => "session",
            Self::Terminate(..) => "terminate",
            Self::Catalog { item, restore } => item.method(*restore),
        }
    }

    pub(super) fn params(&self) -> Value {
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
            Self::FanSwitch(enabled, level) => json!({"enabled": enabled, "level": level}),
            Self::Session(_) | Self::Terminate(..) | Self::Catalog { .. } => Value::Null,
        }
    }

    /// Returns `true` for calls that mutate daemon/hardware/process state.
    ///
    /// Note: `RevertFanProfiles`, `ScanPowerDevices`, and `TurnOffWaterCoolerLED`
    /// are legacy `Call::Read(...)` variants that perform mutations on `uccd`.
    pub fn is_mutating(&self) -> bool {
        match self {
            Self::Read(
                "RevertFanProfiles"
                | "ScanPowerDevices"
                | "TurnOffWaterCoolerLED"
                | "ResetDGpuTuning",
            ) => true,
            Self::Read(_) | Self::History(_) | Self::Fan(_) | Self::Session(_) => false,
            Self::Text(..)
            | Self::Int(..)
            | Self::Switch(..)
            | Self::Pair(..)
            | Self::SaveFan(..)
            | Self::SaveKeys(..)
            | Self::WcLed(..)
            | Self::FanSwitch(..)
            | Self::Profile { .. }
            | Self::Terminate(..)
            | Self::Catalog { .. } => true,
        }
    }

    pub fn checked(&self, c: &mut impl Client) -> Reply {
        self.checked_with_mode(c, super::is_read_only_preview())
    }

    pub fn checked_with_mode(&self, c: &mut impl Client, read_only_preview: bool) -> Reply {
        if read_only_preview && self.is_mutating() {
            return Err("Read-only preview mode: mutating action blocked".into());
        }
        if let Self::Catalog { item, restore } = self {
            return item.execute(c, *restore);
        }
        if let Self::Text("ApplyFanProfiles", _, payload) | Self::SaveFan(_, _, payload) = self {
            ucc_dbus::ipc::validate_fan_profile_pump_table(payload)?;
        }
        if let Self::Int("SetWaterCoolerPumpVoltage", _, v) = self {
            ucc_core::SafePumpVoltage::from_discrete_code(*v).map_err(|e| e.to_string())?;
        }
        super::ec_ext::validate_call(self)?;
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
            > MAX_REQUEST
        {
            return Err("IPC payload".into());
        }
        if let Self::Profile { method, json, keys } = self {
            ucc_dbus::validate_profile_json(json).map_err(|e| e.to_string())?;
            if let Some(keys) = keys {
                keys.checked_with_mode(c, read_only_preview)?;
            }
            return Self::Text(method, "profileJson", json.clone())
                .checked_with_mode(c, read_only_preview)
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
            if s.len() > MAX_RESPONSE {
                return Err("IPC payload".into());
            }
            if super::ec_ext::is_json_read(self.name())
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
            && serde_json::to_vec(&v).map_err(|e| e.to_string())?.len() > MAX_RESPONSE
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
                | Self::WcLed(..)
                | Self::FanSwitch(..)
                | Self::Terminate(..)
                | Self::Read("ScanPowerDevices" | "RevertFanProfiles" | "ResetDGpuTuning")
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
    if client.powerd_dsm_error() {
        out.data.insert("PowerdDsmError", Value::Bool(true));
    }
    let mut gets = vec!["GetDiagnosticsJSON"];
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
                "GetDisplayModesJSON",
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
                "GetHardwareBootLightingJSON",
            ]),
            6 => gets.extend([
                "GetMuxStateJSON",
                "GetHotkeyActionsJSON",
                "GetModeButtonAction",
            ]),
            9 => gets.extend(["GetSystemInfoJSON", "GetMuxStateJSON"]),
            7 | 8 => gets.extend(["GetSystemInfoJSON", "UccdVersion"]),
            _ => {}
        }
        super::ec_ext::append_route_reads(&mut gets, w.route.0, w.full);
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
            "GetWaterCoolerConnected",
            "GetWaterCoolerPumpLevel",
            "GetWaterCoolerFanSpeed",
        ]);
    }
    let mut calls: Vec<_> = gets.into_iter().map(Read).collect();
    if matches!(w.route.0, 0 | 3 | 9) || matches!(w.route, Route(2, 0 | 2)) {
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
        if matches!(w.route, Route(2, 0 | 2)) && gpu_active {
            calls.extend([Read("GetFanDataGPU1"), Read("GetFanDataGPU2")]);
        }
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
                calls.push(Read("GetDGpuInfoValuesJSON"));
                if w.route.0 == 9 {
                    calls.push(Read("GetDGpuTuningJSON"));
                }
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
                let tail = super::now_epoch_ms().saturating_sub(60_000);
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

// M15 GetMonitorDataSince: native-endian, one byte metric + u32 count + (i64,f64)*.
pub fn decode(mut bytes: &[u8]) -> Reply {
    fn take<const N: usize>(b: &mut &[u8]) -> Result<[u8; N], String> {
        let (p, tail) = b.split_at_checked(N).ok_or("truncated")?;
        *b = tail;
        p.try_into().map_err(|_| "frame".into())
    }
    if bytes.len() > MAX_RESPONSE {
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
