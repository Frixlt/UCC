// SPDX-License-Identifier: GPL-3.0-or-later
use super::{
    apply_l2_cache_map_to_topology, decode, ec_ext, now_epoch_ms, parse_cpu_load_l2_json, Call,
    Client, Reply,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Mutex;
use ucc_dbus::ipc::MAX_IPC_RESPONSE_BYTES as MAX_RESPONSE;

pub struct Live {
    bus: Option<zbus::blocking::Connection>,
    fallback_bus: Mutex<Option<zbus::blocking::Connection>>,
    terminate_rt: Option<tokio::runtime::Runtime>,
    powerd_checked: Option<std::time::Instant>,
    powerd_error: bool,
    alt: bool,
    l2_cache: BTreeMap<u32, u64>,
    read_only_preview: bool,
}

impl Default for Live {
    fn default() -> Self {
        Self {
            bus: None,
            fallback_bus: Mutex::new(None),
            terminate_rt: None,
            powerd_checked: None,
            powerd_error: false,
            alt: false,
            l2_cache: BTreeMap::new(),
            read_only_preview: super::is_read_only_preview(),
        }
    }
}

impl Live {
    fn ensure_bus(&mut self) -> Result<&zbus::blocking::Connection, String> {
        if self.bus.is_none() {
            self.bus = Some(
                zbus::blocking::connection::Builder::system()
                    .map_err(|e| e.to_string())?
                    .method_timeout(std::time::Duration::from_secs(35))
                    .build()
                    .map_err(|e| e.to_string())?,
            );
        }
        self.bus.as_ref().ok_or_else(|| "bus".into())
    }

    fn endpoint(&self) -> (&'static str, &'static str, &'static str) {
        use ucc_dbus::*;
        if self.alt {
            (DBUS_SERVICE_ALT, DBUS_PATH_ALT, DBUS_INTERFACE_ALT)
        } else {
            (DBUS_SERVICE, DBUS_PATH, DBUS_INTERFACE)
        }
    }

    fn build_no_cache_proxy<'a>(
        bus: &'a zbus::blocking::Connection,
        service: &'a str,
        path: &'a str,
        interface: &'a str,
    ) -> zbus::Result<zbus::blocking::Proxy<'a>> {
        zbus::blocking::proxy::Builder::new(bus)
            .destination(service)?
            .path(path)?
            .interface(interface)?
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
    }

    fn service_has_owner(bus: &zbus::blocking::Connection, service: &str) -> bool {
        let Ok(proxy) = Self::build_no_cache_proxy(
            bus,
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
        ) else {
            return false;
        };
        proxy.call("NameHasOwner", &(service,)).unwrap_or(false)
    }

    fn fetch_cpu_load_l2(&mut self) -> Option<Value> {
        let (service, path, interface) = self.endpoint();
        let bus = self.ensure_bus().ok()?;
        if !Self::service_has_owner(bus, service) {
            return None;
        }
        let raw: String = {
            let proxy = Self::build_no_cache_proxy(bus, service, path, interface).ok()?;
            proxy.call("GetCpuLoadL2JSON", &()).ok()?
        };
        let (load, l2_map) = parse_cpu_load_l2_json(&raw, now_epoch_ms())?;
        if !l2_map.is_empty() {
            self.l2_cache = l2_map;
        }
        Some(load)
    }

    fn query(&self, q: &Call) -> Reply {
        let (service, path, interface) = self.endpoint();
        let bus = self.bus.as_ref().ok_or("bus")?;
        if !Self::service_has_owner(bus, service) {
            return Err("uccd service not running".into());
        }
        let run = || -> zbus::Result<Value> {
            let p = Self::build_no_cache_proxy(bus, service, path, interface)?;
            let n = q.name();
            macro_rules! invoke {
                ($t:ty,$args:expr) => {{
                    let value: $t = p.call(n, &$args)?;
                    json!(value)
                }};
            }
            Ok(match q {
                Call::Read(name)
                    if matches!(
                        *name,
                        "GetChargeStartThreshold"
                            | "GetChargeEndThreshold"
                            | "GetCpuFrequencyMHz"
                            | "GetWaterCoolerPumpLevel"
                            | "GetWaterCoolerFanSpeed"
                            | "GetNVIDIAPowerCTRLDefaultPowerLimit"
                            | "GetNVIDIAPowerCTRLMaxPowerLimit"
                    ) || ec_ext::is_i32_read(name) =>
                {
                    invoke!(i32, ())
                }
                Call::Read(name)
                    if matches!(
                        *name,
                        "IsWaterCoolerEnabled"
                            | "GetWaterCoolerConnected"
                            | "GetWaterCoolerSupported"
                            | "IsWaterCoolerAutoControlEnabled"
                            | "HasTemporaryFanCurves"
                            | "GetCTGPAdjustmentSupported"
                            | "GetNVIDIAPowerCTRLAvailable"
                            | "ScanPowerDevices"
                            | "RevertFanProfiles"
                            | "ResetDGpuTuning"
                            | "TurnOffWaterCoolerLED"
                    ) || ec_ext::is_bool_read(name) =>
                {
                    invoke!(bool, ())
                }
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
                Call::FanSwitch(enabled, level) => invoke!(bool, (*enabled, *level)),
                Call::History(since) => {
                    let bytes: Vec<u8> = p.call(n, &(since,))?;
                    if bytes.len() > MAX_RESPONSE {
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
            let p = Self::build_no_cache_proxy(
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
    // Historical event only. Never infer a power limit or a GPU fault from idle telemetry.
    fn powerd_dsm_error(&mut self) -> bool {
        if self.powerd_error
            || self
                .powerd_checked
                .is_some_and(|t| t.elapsed().as_secs() < 60)
        {
            return self.powerd_error;
        }
        // RATIONALE: Low-level Linux IPC worker throttles the journalctl DSM probe to once per 60s.
        #[allow(clippy::disallowed_methods)]
        let now = std::time::Instant::now();
        self.powerd_checked = Some(now);
        // Bound journal access on the IPC worker. Do not copy arbitrary log content to the UI.
        self.powerd_error = std::process::Command::new("/usr/bin/timeout")
            .args([
                "-k",
                "0.1s",
                "0.5s",
                "/usr/bin/journalctl",
                "--no-pager",
                "-q",
                "-b",
                "-u",
                "nvidia-powerd.service",
                "-n",
                "1",
                "-o",
                "cat",
                "--grep=DsmConfig3xStatic.*failed|Error creating DSM Config 3x",
            ])
            .stderr(std::process::Stdio::null())
            .output()
            .is_ok_and(|out| out.status.success() && !out.stdout.is_empty());
        self.powerd_error
    }

    fn backup_power(&self) -> Option<bool> {
        self.fallback()
    }

    fn call(&mut self, q: &Call) -> Reply {
        if self.read_only_preview && q.is_mutating() {
            return Err("Read-only preview mode: mutating action blocked".into());
        }
        use ucc_desktop::{ProcessTerminator, SessionReader, TerminationTarget};
        if let Call::Session(processes) = q {
            let mut val =
                serde_json::to_value(SessionReader::new(Default::default()).snapshot(*processes))
                    .map_err(|e| e.to_string())?;
            let has_server_load = val.get("cpuLoad").is_some_and(|v| !v.is_null());
            if !has_server_load {
                let load = self
                    .fetch_cpu_load_l2()
                    .unwrap_or_else(|| ec_ext::empty_cpu_load_json(now_epoch_ms()));
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("cpuLoad".into(), load);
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
        let _ = self.ensure_bus()?;
        let mut v = self.query(q);
        if v.is_err() && matches!(q, Call::Read("GetPowerPolicyJSON")) {
            self.alt = !self.alt;
            v = self.query(q);
            if v.is_err() {
                self.bus = None;
            }
        }
        if matches!(q, Call::Read("GetCpuTopologyJSON")) {
            if self.l2_cache.is_empty() {
                let _ = self.fetch_cpu_load_l2();
            }
            if let Ok(Value::String(ref raw)) = v {
                if let Some(enriched) = apply_l2_cache_map_to_topology(raw, &self.l2_cache) {
                    v = Ok(Value::String(enriched));
                }
            }
        }
        v
    }
}

pub fn watch_power(wake: slint::Weak<ucc_ui::Shell>) {
    use ucc_dbus::*;
    let handle = wake;
    if let Err(err) = std::thread::Builder::new()
        .name("ucc-power".into())
        .spawn(move || {
            let mut backoff = std::time::Duration::from_secs(1);
            let max_backoff = std::time::Duration::from_secs(30);
            let ui_alive = || handle.upgrade_in_event_loop(|_| {}).is_ok();
            let candidates = [
                (DBUS_SERVICE, DBUS_PATH, DBUS_INTERFACE),
                (DBUS_SERVICE_ALT, DBUS_PATH_ALT, DBUS_INTERFACE_ALT),
            ];
            loop {
                if !ui_alive() {
                    break;
                }
                let bus = match zbus::blocking::Connection::system() {
                    Ok(bus) => bus,
                    Err(err) => {
                        eprintln!("ucc-ui: watch_power system bus failed: {err}");
                        std::thread::sleep(backoff);
                        backoff = (backoff * 2).min(max_backoff);
                        continue;
                    }
                };
                let Ok(dbus_proxy) = Live::build_no_cache_proxy(
                    &bus,
                    "org.freedesktop.DBus",
                    "/org/freedesktop/DBus",
                    "org.freedesktop.DBus",
                ) else {
                    std::thread::sleep(backoff);
                    backoff = (backoff * 2).min(max_backoff);
                    continue;
                };
                let owned = candidates.into_iter().find(|(svc, _, _)| {
                    dbus_proxy
                        .call::<_, _, bool>("NameHasOwner", &(svc,))
                        .unwrap_or(false)
                });
                let Some((service, path, interface)) = owned else {
                    // Passively wait on NameOwnerChanged so we never auto-activate a stopped uccd.
                    let Ok(owner_stream) = dbus_proxy.receive_signal("NameOwnerChanged") else {
                        std::thread::sleep(backoff);
                        backoff = (backoff * 2).min(max_backoff);
                        continue;
                    };
                    backoff = std::time::Duration::from_secs(1);
                    for msg in owner_stream {
                        if !ui_alive() {
                            return;
                        }
                        if let Ok((name, _old, new_owner)) =
                            msg.body().deserialize::<(String, String, String)>()
                        {
                            if (name == DBUS_SERVICE || name == DBUS_SERVICE_ALT)
                                && !new_owner.is_empty()
                            {
                                break;
                            }
                        }
                    }
                    continue;
                };
                let Ok(proxy) = Live::build_no_cache_proxy(&bus, service, path, interface) else {
                    std::thread::sleep(backoff);
                    backoff = (backoff * 2).min(max_backoff);
                    continue;
                };
                let Ok(signals) = proxy.receive_signal("PowerPolicyChanged") else {
                    std::thread::sleep(backoff);
                    backoff = (backoff * 2).min(max_backoff);
                    continue;
                };
                backoff = std::time::Duration::from_secs(1);
                let mut ui_gone = false;
                for _ in signals {
                    if !Live::service_has_owner(&bus, service) {
                        break;
                    }
                    if handle
                        .upgrade_in_event_loop(|ui| ui.invoke_action("source-changed".into()))
                        .is_err()
                    {
                        ui_gone = true;
                        break;
                    }
                }
                if ui_gone || !ui_alive() {
                    break;
                }
            }
        })
    {
        eprintln!("ucc-ui: failed to spawn watch_power thread: {err}");
    }
}
