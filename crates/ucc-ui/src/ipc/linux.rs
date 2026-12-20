// SPDX-License-Identifier: GPL-3.0-or-later
use super::{
    compute_cpu_load_json, decode, enrich_topology_l2_json, now_epoch_ms, Call, Client,
    CpuStatSnapshot, Reply,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Mutex;
use ucc_dbus::MAX_JSON_PAYLOAD_BYTES as MAX;

#[derive(Default)]
pub struct Live {
    bus: Option<zbus::blocking::Connection>,
    fallback_bus: Mutex<Option<zbus::blocking::Connection>>,
    terminate_rt: Option<tokio::runtime::Runtime>,
    alt: bool,
    cpu_prev: Option<CpuStatSnapshot>,
    l2_cache: BTreeMap<u32, u64>,
}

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
        let upower_on_battery = |conn: &zbus::blocking::Connection| -> Option<bool> {
            let p = zbus::blocking::Proxy::new(
                conn,
                "org.freedesktop.UPower",
                "/org/freedesktop/UPower",
                "org.freedesktop.UPower",
            )
            .ok()?;
            p.get_property("OnBattery").ok()
        };
        if let Some(bus) = self.bus.as_ref() {
            return upower_on_battery(bus);
        }
        let mut guard = match self.fallback_bus.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.is_none() {
            *guard = zbus::blocking::Connection::system().ok();
        }
        let conn = guard.as_ref()?;
        let res = upower_on_battery(conn);
        if res.is_none() {
            *guard = None;
        }
        res
    }
}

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
            let has_server_load = val.get("cpuLoad").is_some_and(|v| !v.is_null());
            if !has_server_load {
                if let Ok(raw) = std::fs::read_to_string("/proc/stat") {
                    let (snap, load) =
                        compute_cpu_load_json(self.cpu_prev.as_ref(), &raw, now_epoch_ms());
                    self.cpu_prev = Some(snap);
                    if let Some(obj) = val.as_object_mut() {
                        obj.insert("cpuLoad".into(), load);
                    }
                }
            }
            return Ok(val);
        }
        if let Call::Terminate(pid, start_time) = q {
            let rt = match self.terminate_rt.as_ref() {
                Some(rt) => rt,
                None => {
                    let built = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|e| e.to_string())?;
                    self.terminate_rt.insert(built)
                }
            };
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
