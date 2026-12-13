// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{
    device_policy,
    ipc::{Call, Route},
    keyboard,
    model::*,
    view,
};
use serde_json::{json, Value};
use std::io::{Read, Write};
use ucc_i18n::Message::*;

fn read_file(path: &str) -> Option<String> {
    let path = std::fs::canonicalize(path).ok()?;
    if ["/sys", "/proc", "/dev"]
        .iter()
        .any(|d| path.starts_with(d))
        || !path.is_file()
    {
        return None;
    }
    let mut s = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(ucc_dbus::MAX_JSON_PAYLOAD_BYTES as u64 + 1)
        .read_to_string(&mut s)
        .ok()?;
    (s.len() <= ucc_dbus::MAX_JSON_PAYLOAD_BYTES).then_some(s)
}

fn next<'a>(opts: &[&'a str], current: &Value) -> Option<&'a str> {
    if opts.is_empty() {
        return None;
    }
    let i = opts
        .iter()
        .position(|v| current == *v)
        .map_or(0, |i| (i + 1) % opts.len());
    Some(opts[i])
}

impl Vm {
    pub fn command(&mut self, cmd: &str) -> Option<Call> {
        self.message = None;
        let mut call = None;
        if self.try_command(cmd, &mut call).is_none() && self.message.is_none() {
            self.message = Some(Invalid)
        }
        call
    }

    fn try_command(&mut self, cmd: &str, call: &mut Option<Call>) -> Option<()> {
        let (k, arg) = cmd.split_once(':').unwrap_or((cmd, ""));
        let num = || arg.parse::<usize>().ok();
        let idx = || arg.split_once(':');
        let hub = self.route.0;
        let flag = arg == "1";
        let mut route = self.route;
        match k {
            "search" => {
                if self.search.is_some() {
                    self.search = None
                } else {
                    self.search = Some(String::new())
                }
                self.recorder = false;
                return Some(());
            }
            "search-group" => {
                self.search_group = num()?.min(2);
                return Some(());
            }
            "result" | "first" => {
                let (dest, m) = *view::results(self).get(num().unwrap_or_default())?;
                self.change(dest);
                self.highlight = m == Lang;
                return Some(());
            }
            "language" => {
                self.change(Route(6, 0));
                self.highlight = true;
                return Some(());
            }
            "about" => {
                self.change(Route(7, 1));
                return Some(());
            }
            "about-tab" => {
                self.about_tab = num()?.min(3);
                return Some(());
            }
            "back" => {
                if self.search.is_some() {
                    self.search = None;
                    return Some(());
                }
                let dest = self.previous_route;
                self.change(dest);
                return Some(());
            }
            "hub" => {
                let target = num()?;
                if target != hub {
                    route = Route(target, *self.last_tab.get(target)?);
                }
                self.search = None;
            }
            "tab" => route.1 = num()?,
            "jump" => {
                let (a, b) = idx()?;
                route = Route(a.parse().ok()?, b.parse().ok()?)
            }
            "jump-policy" => {
                route = Route(1, 0);
                self.editor_subtab = 1;
            }
            "discard-policy" => self.restore(3),
            "nav" => self.pref.rail = flag,
            "home" => self.pref.modular = flag,
            "theme" => self.pref.theme = num()?.min(3) as i32,
            "theme-toggle" => self.pref.theme = if self.pref.theme == 1 { 0 } else { 1 },
            "opaque" => {
                self.pref.opaque = !flag;
                self.pref.blur_mode = if self.pref.opaque { 2 } else { 0 };
            }
            "blur" => {
                let m = num()?.min(2) as i32;
                self.pref.blur_mode = m;
                self.pref.opaque = m == 2;
            }
            "density" => self.pref.density = num()?.min(3) as i32,
            "tint" => self.pref.tint = num()?.min(2) as i32,
            "linked-side" => self.pref.linked_side = !self.pref.linked_side,
            "motion" => self.pref.motion = num()?.min(2) as i32,
            "motion-battery" => self.pref.motion_battery_save = !self.pref.motion_battery_save,
            "lang" => self.pref.english = flag,
            "side" => {
                self.pref.linked_side = false;
                self.pref.side = num()?.clamp(55, 100) as i32;
            }
            "window" => self.pref.window = num()?.clamp(60, 100) as i32,
            "interval" => self.pref.interval = num()?.min(4),
            "fast" => self.pref.fast = !self.pref.fast,
            "history" => {
                self.horizon = arg.parse().ok().filter(|n| matches!(n, 1 | 5 | 15 | 30))?
            }
            "pause" => self.paused = !self.paused,
            "metric" => self.metric = num()?.min(4),
            "monitor-mode" => self.monitor_mode = num()?.min(2),
            "monitor-series" => {
                let id = num()?;
                if !self.hidden_series.insert(id) {
                    self.hidden_series.remove(&id);
                }
            }
            "monitor-all" => self.hidden_series.clear(),
            "monitor-none" => self.hidden_series = (0..=10).collect(),
            "thread-pick" => {
                let id = num()?;
                self.monitor_mode = 2;
                if !self.selected_threads.insert(id) {
                    self.selected_threads.remove(&id);
                }
            }
            "thread-group" => {
                let group = num()?.min(3);
                let ids: Vec<usize> = array(self.get("GetCpuTopologyJSON"))
                    .iter()
                    .filter(|c| match group {
                        0 => matches!(c["type"].as_str(), Some("P" | "E")),
                        1 => c["type"].as_str() == Some("P"),
                        2 => c["type"].as_str() == Some("E"),
                        _ => false,
                    })
                    .filter_map(|c| c["id"].as_u64().and_then(|v| usize::try_from(v).ok()))
                    .collect();
                self.selected_threads.clear();
                self.selected_threads.extend(ids);
                self.monitor_mode = 2;
            }
            "home-edit" => self.home_editing = !self.home_editing,
            "home-toggle" => {
                let id = num()?;
                if id < 4 {
                    self.pref.home_modules[id] = !self.pref.home_modules[id];
                } else {
                    return None;
                }
            }
            "home-move" => {
                let (pos_s, dir) = idx()?;
                let pos = pos_s.parse::<usize>().ok()?;
                if pos >= 4 {
                    return None;
                }
                match dir {
                    "up" if pos > 0 => self.pref.home_order.swap(pos, pos - 1),
                    "down" if pos < 3 => self.pref.home_order.swap(pos, pos + 1),
                    _ => return None,
                }
            }
            "home-boost" => {
                if self.fan_boost {
                    self.fan_boost = false;
                    *call = Some(Call::Read("RevertFanProfiles"));
                } else {
                    let f = self.draft.fans.as_ref().cloned().or_else(|| {
                        serde_json::from_value::<ucc_core::UccProfile>(
                            self.get("GetActiveProfileJSON").clone(),
                        )
                        .ok()
                        .map(|p| {
                            let mut f = ucc_core::FanProfile::new("boost", p.fan.fan_profile);
                            f.table_cpu = p.fan.table_cpu;
                            f.table_gpu = p.fan.table_gpu;
                            f.table_water_cooler_fan = p.fan.table_water_cooler_fan;
                            f.table_pump = p.fan.table_pump;
                            f
                        })
                    })?;
                    let full_air: Vec<_> = (0..17)
                        .map(|i| ucc_core::FanPoint::new(20 + i * 5, 100))
                        .collect();
                    let json = json!({
                        "tableCPU": full_air,
                        "tableGPU": full_air,
                        "tableWaterCoolerFan": f.table_water_cooler_fan,
                        "tablePump": f.table_pump,
                    })
                    .to_string();
                    self.fan_boost = true;
                    *call = Some(Call::Text("ApplyFanProfiles", "fanProfilesJson", json));
                }
            }
            "home-rgb" => {
                let zones = keyboard::count(self);
                if zones == 0 {
                    return None;
                }
                let currently_on = array(
                    self.get("GetKeyboardBacklightStatesJSON")
                        .get("states")
                        .unwrap_or(self.get("GetKeyboardBacklightStatesJSON")),
                )
                .first()
                .and_then(|v| v["brightness"].as_u64())
                .unwrap_or(0)
                    > 0;
                let target_level: u8 = if currently_on { 0 } else { 150 };
                let states: Vec<_> = (0..zones)
                    .map(|_| ucc_core::KeyboardBacklightState::new(target_level, 102, 238, 209))
                    .collect();
                *call = Some(Call::Text(
                    "SetKeyboardBacklightStatesJSON",
                    "json",
                    json!(states).to_string(),
                ));
            }
            "display-slider" => {
                let val = num()?.min(100) as i32;
                let mut p: ucc_core::UccProfile =
                    serde_json::from_value(self.get("GetActiveProfileJSON").clone()).ok()?;
                p.display.use_brightness = true;
                p.display.brightness = val;
                let payload = serde_json::to_string(&p).ok()?;
                ucc_dbus::validate_profile_json(&payload).ok()?;
                *call = Some(Call::Profile {
                    method: "SaveCustomProfile",
                    json: payload,
                    keys: None,
                });
            }
            "record" => self.recorder = !self.recorder,
            "default-key" => {
                self.recorder = false;
                self.pref.shortcut = "Ctrl+Space".into()
            }
            "import-qt" => {
                if !self.pref.import_qt(&read_file(self.draft.value("qt"))?) {
                    return None;
                }
                self.message = Some(Done)
            }
            "pro" => self.pro = flag,
            "editor-tab" => self.editor_subtab = num()?.min(1),
            "pin" => {
                if arg.is_empty() {
                    return None;
                }
                if let Some(pos) = self.pref.pinned_profiles.iter().position(|id| id == arg) {
                    self.pref.pinned_profiles.remove(pos);
                } else {
                    self.pref.pinned_profiles.push(arg.to_string());
                }
            }
            "discard" => self.restore(hub),
            "activate" => *call = Some(Call::Text("SetActiveProfile", "id", arg.into())),
            "clone" | "pick" | "import" => {
                if self.draft.dirty.contains(&1) {
                    self.message = Some(Protect);
                    return None;
                }
                let mut p = match k {
                    "pick" => serde_json::from_value(
                        array(self.get("GetProfilesJSON"))
                            .iter()
                            .find(|p| p["id"] == arg)?
                            .clone(),
                    )
                    .ok()?,
                    "import" => {
                        ucc_dbus::validate_profile_json(&read_file(self.draft.value("path"))?)
                            .ok()?
                    }
                    _ => self.draft.build_profile()?,
                };
                if k != "pick" {
                    p.id = fresh_id();
                    if k == "clone" {
                        p.name = format!("{} +", p.name)
                    }
                    self.draft.mark(1)
                }
                self.draft.load_profile(p);
            }
            "toggle-wc" => {
                let p = self.draft.profile.as_mut()?;
                p.fan.auto_control_wc = !p.fan.auto_control_wc;
                self.draft.mark(1);
            }
            "toggle-profile-kb" => {
                if self.draft.value("keys").is_empty() {
                    self.draft.fields.insert("keys".into(), "120".into());
                } else {
                    self.draft.fields.insert("keys".into(), String::new());
                }
                self.draft.mark(1);
            }
            "toggle-pl" => {
                let p = self.draft.profile.as_ref()?;
                if p.odm_power_limits.is_empty() {
                    self.draft.fields.insert("pl0".into(), "45".into());
                    self.draft.fields.insert("pl1".into(), "75".into());
                    self.draft.fields.insert("pl2".into(), "115".into());
                } else {
                    self.draft.fields.insert("pl0".into(), String::new());
                    self.draft.fields.insert("pl1".into(), String::new());
                    self.draft.fields.insert("pl2".into(), String::new());
                }
                if let Some(pm) = self.draft.profile.as_mut() {
                    if pm.odm_power_limits.is_empty() {
                        pm.odm_power_limits = vec![45, 75, 115];
                    } else {
                        pm.odm_power_limits.clear();
                    }
                }
                self.draft.mark(1);
            }
            "pl-slider" => {
                let (i_str, val_s) = idx()?;
                let i = i_str.parse::<usize>().ok()?;
                let v = val_s.parse::<u32>().ok()?.clamp(5, 500);
                if i >= 3 {
                    return None;
                }
                let mut vals = [
                    self.draft.value("pl0").parse::<u32>().unwrap_or(45),
                    self.draft.value("pl1").parse::<u32>().unwrap_or(75),
                    self.draft.value("pl2").parse::<u32>().unwrap_or(115),
                ];
                vals[i] = v;
                for item in vals.iter_mut().take(i) {
                    *item = (*item).min(v);
                }
                for item in &mut vals[(i + 1)..] {
                    *item = (*item).max(v);
                }
                for (j, val) in vals.iter().enumerate() {
                    self.draft.fields.insert(format!("pl{j}"), val.to_string());
                }
                if let Some(p) = self.draft.profile.as_mut() {
                    p.odm_power_limits = vals.to_vec();
                }
                self.draft.mark(1);
            }
            "cycle-profile-gov" => {
                let p = self.draft.profile.as_ref()?;
                let cur = self
                    .draft
                    .fields
                    .get("governor")
                    .map(String::as_str)
                    .unwrap_or(&p.cpu.governor);
                let opts = &device_policy::VALID_GOVERNORS[1..];
                let nxt = opts
                    .iter()
                    .position(|s| *s == cur)
                    .map_or(0, |i| (i + 1) % opts.len());
                self.draft
                    .fields
                    .insert("governor".into(), opts[nxt].into());
                self.draft.mark(1);
            }
            "cycle-profile-epp" => {
                let p = self.draft.profile.as_ref()?;
                let cur = self
                    .draft
                    .fields
                    .get("epp")
                    .map(String::as_str)
                    .unwrap_or(&p.cpu.energy_performance_preference);
                let opts = &device_policy::VALID_EPP[1..];
                let nxt = opts
                    .iter()
                    .position(|s| *s == cur)
                    .map_or(0, |i| (i + 1) % opts.len());
                self.draft.fields.insert("epp".into(), opts[nxt].into());
                self.draft.mark(1);
            }
            "set-profile-gov" => {
                if !device_policy::VALID_GOVERNORS[1..].contains(&arg) {
                    return None;
                }
                self.draft.profile.as_ref()?;
                self.draft.fields.insert("governor".into(), arg.into());
                self.draft.mark(1);
            }
            "set-profile-epp" => {
                if !device_policy::VALID_EPP[1..].contains(&arg) {
                    return None;
                }
                self.draft.profile.as_ref()?;
                self.draft.fields.insert("epp".into(), arg.into());
                self.draft.mark(1);
            }
            "set-fan" => {
                let p = self.draft.profile.as_mut()?;
                p.fan.fan_profile = arg.to_string();
                self.draft.mark(1);
            }
            "save-profile" | "export" => {
                let mut p = self.draft.build_profile()?;
                if let Some(max) =
                    self.get("GetKeyboardBacklightCapabilitiesJSON")["maxBrightness"].as_u64()
                {
                    if profile_brightness(&p).is_some_and(|n| u64::from(n) > max) {
                        return None;
                    }
                }
                let custom = array(self.get("GetCustomProfilesJSON"))
                    .iter()
                    .any(|entry| entry["id"] == p.id);
                if k == "save-profile"
                    && !custom
                    && array(self.get("GetProfilesJSON"))
                        .iter()
                        .any(|entry| entry["id"] == p.id)
                {
                    p.id = fresh_id();
                    p.name.push_str(" +");
                }
                let mut keys = None;
                if let Some(level) = profile_brightness(&p).filter(|level| {
                    self.draft.profile.as_ref().and_then(profile_brightness) != Some(*level)
                }) {
                    let data = keyboard::preset(self, &p, level)?;
                    p.keyboard.keyboard_profile_data = data.clone();
                    if k == "save-profile" {
                        let id = fresh_id();
                        p.keyboard.keyboard_profile_id = id.clone();
                        p.selected_keyboard_profile = Some(id.clone());
                        keys = Some(Box::new(Call::SaveKeys(
                            id,
                            format!("{} · LED", p.name),
                            data,
                        )));
                    }
                }
                let s = serde_json::to_string(&p).ok()?;
                ucc_dbus::validate_profile_json(&s).ok()?;
                if k == "export" {
                    let mut file = std::fs::File::create_new(self.draft.value("path")).ok()?;
                    file.write_all(s.as_bytes()).ok()?;
                    self.message = Some(Done)
                } else {
                    *call = Some(Call::Profile {
                        method: if custom {
                            "UpdateCustomProfile"
                        } else {
                            "SaveCustomProfile"
                        },
                        json: s,
                        keys,
                    });
                }
            }
            "core" => self.select_cores(arg)?,
            "choose-fan" => {
                let fans: Vec<_> = ["GetFanProfileNames", "GetCustomFanProfilesJSON"]
                    .iter()
                    .flat_map(|&k| array(self.get(k)))
                    .filter_map(|f| f["name"].as_str().map(String::from))
                    .collect();
                if fans.is_empty() {
                    return None;
                }
                let p = self.draft.profile.as_mut()?;
                let i = fans
                    .iter()
                    .position(|s| *s == p.fan.fan_profile)
                    .map_or(0, |i| (i + 1) % fans.len());
                p.fan.fan_profile = fans[i].clone();
                self.draft.mark(1);
            }
            "state" => {
                let (a, b) = idx()?;
                *call = Some(Call::Pair("SetStateMap", a.into(), b.into()))
            }
            "cycle-state" => {
                let profiles = array(self.get("GetProfilesJSON"));
                if profiles.is_empty() {
                    return None;
                }
                let cur = &self.get("GetSettingsJSON")["stateMap"][arg];
                let pos = profiles
                    .iter()
                    .position(|p| p["id"] == *cur)
                    .map_or(0, |i| (i + 1) % profiles.len());
                let next_id = profiles[pos]["id"].as_str()?.to_string();
                *call = Some(Call::Pair("SetStateMap", arg.into(), next_id));
            }
            "fan" => {
                if self.draft.dirty.contains(&2) {
                    self.message = Some(Protect);
                    return None;
                }
                *call = Some(Call::Fan(arg.into()));
                route.1 = 0;
            }
            "cycle-fan-preset" => {
                if self.draft.dirty.contains(&2) {
                    self.message = Some(Protect);
                    return None;
                }
                let names: Vec<String> = ["GetFanProfileNames", "GetCustomFanProfilesJSON"]
                    .iter()
                    .flat_map(|&k| array(self.get(k)))
                    .filter_map(|f| {
                        f["id"]
                            .as_str()
                            .or_else(|| f["name"].as_str())
                            .map(String::from)
                    })
                    .collect();
                if names.is_empty() {
                    return None;
                }
                let cur = self
                    .draft
                    .fans
                    .as_ref()
                    .map(|f| f.name.as_str())
                    .unwrap_or_default();
                let i = names
                    .iter()
                    .position(|n| n == cur)
                    .map_or(0, |i| (i + 1) % names.len());
                *call = Some(Call::Fan(names[i].clone()));
            }
            "channel" => {
                self.channel = num()?.min(2);
                self.selected = 0;
            }
            "point" | "step" => {
                let points = self.points();
                if points.is_empty() {
                    return None;
                }
                self.selected = self.selected.min(points.len() - 1);
                let speed = points[self.selected].1;
                match arg {
                    "prev" => self.selected = self.selected.saturating_sub(1),
                    "next" => self.selected = (self.selected + 1).min(points.len() - 1),
                    "inc" => self.set_point(self.selected, speed.saturating_add(1)),
                    "dec" => self.set_point(
                        self.selected,
                        if speed == 25 && self.channel < 2 {
                            0
                        } else {
                            speed.saturating_sub(1)
                        },
                    ),
                    _ => self.set_point(self.selected, PUMPS.get(num()?)?.speed_level()),
                }
            }
            "curve-undo" => {
                if !self.undo_curve() {
                    return None;
                }
            }
            "curve-redo" => {
                if !self.redo_curve() {
                    return None;
                }
            }
            "apply-fan" | "save-fan" => *call = Some(self.cooling_call(k == "save-fan")?),
            "revert" => *call = Some(Call::Read("RevertFanProfiles")),
            "ble" => {
                *call = Some(Call::Switch(
                    "EnableWaterCooler",
                    "enable",
                    !self.get("IsWaterCoolerEnabled").as_bool()?,
                ))
            }
            "ble-auto" => {
                let cur = self.get("IsWaterCoolerAutoControlEnabled").as_bool()?;
                let target = if arg.is_empty() { !cur } else { flag };
                if target != cur {
                    *call = Some(Call::Switch("SetWaterCoolerAutoControl", "enabled", target))
                } else {
                    return Some(());
                }
            }
            "pump" => {
                *call = Some(Call::Int(
                    "SetWaterCoolerPumpVoltage",
                    "voltage",
                    PUMPS.get(num()?)?.to_discrete_code(),
                ))
            }
            "water" => {
                *call = Some(Call::Int(
                    "SetWaterCoolerFanSpeed",
                    "speed",
                    num()?.min(4) as i32 * 25,
                ))
            }
            "water-pct" => {
                *call = Some(Call::Int(
                    "SetWaterCoolerFanSpeed",
                    "speed",
                    num()?.min(100) as i32,
                ))
            }
            "mode" => {
                let mode = arg.parse::<ucc_core::ManualPowerMode>().ok()?;
                *call = Some(Call::Text("SetManualPowerMode", "mode", mode.to_string()))
            }
            "charging-profile" | "priority" => {
                let (avail, method, key) = if k == "priority" {
                    (
                        "GetChargingPrioritiesAvailable",
                        "SetChargingPriority",
                        "priority",
                    )
                } else {
                    (
                        "GetChargingProfilesAvailable",
                        "SetChargingProfile",
                        "profile",
                    )
                };
                if !array(self.get(avail)).iter().any(|x| x == arg) {
                    return None;
                }
                *call = Some(Call::Text(method, key, arg.to_owned()));
            }
            "charge" => {
                let (which, n) = idx()?;
                let n = n.parse::<u8>().ok()?;
                let current = |k| self.get(k).as_u64().and_then(|i| u8::try_from(i).ok());
                let (m, a, b) = if which == "from" {
                    (
                        "SetChargeStartThreshold",
                        Some(n),
                        current("GetChargeEndThreshold"),
                    )
                } else {
                    (
                        "SetChargeEndThreshold",
                        current("GetChargeStartThreshold"),
                        Some(n),
                    )
                };
                let options = if which == "from" {
                    "GetChargeStartAvailableThresholds"
                } else {
                    "GetChargeEndAvailableThresholds"
                };
                if !array(self.get(options)).iter().any(|x| x == n) {
                    return None;
                }
                ucc_core::charging::validate_charging_thresholds(a, b).ok()?;
                *call = Some(Call::Int(m, "value", n.into()))
            }
            "wake" | "enabled" | "policy" | "set-policy" | "device" | "set-device" => {
                let mut data = self.draft.policy.clone()?;
                match k {
                    "wake" => {
                        let wake = data["lid"]["wakeOnlyLidAndKeyboard"]
                            .as_bool()
                            .unwrap_or_default();
                        if !data["lid"].is_null() && !data["lid"].is_object() {
                            return None;
                        }
                        data["lid"]["wakeOnlyLidAndKeyboard"] = json!(!wake)
                    }
                    "enabled" => data["enabled"] = json!(data["enabled"] != true),
                    "policy" | "set-policy" => {
                        let (mode, key, chosen) = if k == "set-policy" {
                            let (mode, rest) = idx()?;
                            let (key, val) = rest.split_once(':')?;
                            (mode, key, Some(val))
                        } else {
                            let (mode, key) = idx()?;
                            (mode, key, None)
                        };
                        if !device_policy::is_valid_mode(mode) {
                            return None;
                        }
                        let allowed = match key {
                            "governor" => device_policy::VALID_GOVERNORS,
                            "epp" => device_policy::VALID_EPP,
                            "aspm" => device_policy::VALID_ASPM,
                            _ => return None,
                        };
                        let advertised = array(self.get(if key == "governor" {
                            "GetAvailableGovernors"
                        } else {
                            "GetAvailableEPPs"
                        }));
                        let opts: Vec<_> = allowed
                            .iter()
                            .copied()
                            .filter(|v| {
                                !v.is_empty()
                                    && (key == "aspm"
                                        || advertised.is_empty()
                                        || advertised.iter().any(|a| a == *v))
                            })
                            .collect();
                        if !data["cpu"].is_null() && !data["cpu"].is_object()
                            || !data["cpu"][mode].is_null() && !data["cpu"][mode].is_object()
                        {
                            return None;
                        }
                        let val = match chosen {
                            Some(v) if opts.contains(&v) => v,
                            Some(_) => return None,
                            None => next(&opts, &data["cpu"][mode][key])?,
                        };
                        data["cpu"][mode][key] = json!(val);
                    }
                    _ => {
                        let (i, m, chosen) = if k == "set-device" {
                            let (i, rest) = idx()?;
                            let (m, val) = rest.split_once(':')?;
                            (i, m, Some(val))
                        } else {
                            let (i, m) = idx()?;
                            (i, m, None)
                        };
                        if !device_policy::is_valid_mode(m) {
                            return None;
                        }
                        let device = data.get_mut("devices")?.get_mut(i.parse::<usize>().ok()?)?;
                        let key = format!("{m}_val");
                        let ty = device["type"].as_str()?;
                        let path = device["path"].as_str()?;
                        let opts: Vec<_> = ["on", "auto", "off", "active", "inactive", "0", "1"]
                            .into_iter()
                            .filter(|v| device_policy::is_valid_value(ty, path, v))
                            .collect();
                        let val = match chosen {
                            Some(v) if opts.contains(&v) => v,
                            Some(_) => return None,
                            None => next(&opts, &device[&key])?,
                        };
                        device.as_object_mut()?.insert(key, json!(val));
                    }
                }
                self.draft.policy = Some(data);
                self.draft.mark(3);
            }
            "save-policy" => {
                let data = self.draft.policy.as_ref()?;
                device_policy::validate_settings_json(data).ok()?;
                *call = Some(Call::Text(
                    "SetPowerDeviceSettingsJSON",
                    "json",
                    data.to_string(),
                ))
            }
            "scan" => *call = Some(Call::Read("ScanPowerDevices")),
            "hotkey" => {
                if !ucc_core::VALID_HOTKEY_IDS.contains(&arg) {
                    return None;
                }
                let val = next(
                    ucc_core::VALID_HOTKEY_ACTIONS,
                    &self.get("GetHotkeyActionsJSON")[arg],
                )?;
                *call = Some(Call::Pair("SetHotkeyAction", arg.into(), val.into()))
            }
            "set-hotkey" => {
                let (key, val) = idx()?;
                if !ucc_core::VALID_HOTKEY_IDS.contains(&key)
                    || !ucc_core::VALID_HOTKEY_ACTIONS.contains(&val)
                {
                    return None;
                }
                *call = Some(Call::Pair("SetHotkeyAction", key.into(), val.into()))
            }
            "stop" | "mux" => self.confirmation = Some(cmd.into()),
            "cancel" => self.confirmation = None,
            "confirm" => {
                let action = self.confirmation.take()?;
                let (op, s) = action.split_once(':')?;
                if op == "stop" {
                    let (pid, start) = s.split_once(':')?;
                    let (pid, start) = (pid.parse::<i64>().ok()?, start.parse::<u64>().ok()?);
                    if self.route != Route(3, 1)
                        || !array(&self.get("session")["processes"])
                            .iter()
                            .any(|p| p["pid"] == pid && p["startTime"] == start)
                    {
                        return None;
                    }
                    *call = Some(Call::Terminate(pid, start))
                } else if op == "mux"
                    && self.get("GetMuxStateJSON")["writable"] == true
                    && array(&self.get("GetMuxStateJSON")["supportedModes"])
                        .iter()
                        .any(|m| m == s)
                {
                    *call = Some(Call::Text("SetMuxBootMode", "mode", s.into()))
                } else {
                    return None;
                }
            }
            "layout" => self.pref.iso = flag,
            "bar" => self.selected = num()?.min(2),
            "key" => {
                let i = num()?;
                if i >= keyboard::count(self) {
                    return None;
                }
                if !self.draft.zones.insert(i) {
                    self.draft.zones.remove(&i);
                }
            }
            "keys-clear" => self.draft.zones.clear(),
            "keys-all" => self.draft.zones = (0..keyboard::count(self)).collect(),
            "swatch" => {
                keyboard::parse_rgb(arg)?;
                let suffix = keyboard::suffix(self);
                self.draft
                    .fields
                    .insert(format!("rgb{suffix}"), arg.to_ascii_uppercase());
                self.draft.mark(4);
            }
            "rgb-slider" => {
                let (ch, val_s) = idx()?;
                let val = val_s.parse::<u8>().ok()?;
                let suffix = keyboard::suffix(self);
                let cur = keyboard::current(self).0;
                let mut rgb = keyboard::parse_rgb(&cur).unwrap_or([102, 238, 209]);
                match ch {
                    "r" => rgb[0] = val,
                    "g" => rgb[1] = val,
                    "b" => rgb[2] = val,
                    _ => return None,
                }
                self.draft.fields.insert(
                    format!("rgb{suffix}"),
                    format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2]),
                );
                self.draft.mark(4);
            }
            "brightness-slider" => {
                let val = num()?.min(keyboard::max_brightness(self) as usize);
                let suffix = keyboard::suffix(self);
                self.draft
                    .fields
                    .insert(format!("level{suffix}"), val.to_string());
                self.draft.mark(4);
            }
            "lights" => *call = Some(keyboard::write(self)?),
            "toggle-wheel" => self.color_wheel_open = !self.color_wheel_open,
            "wheel-pick" => {
                let (xs, ys) = idx()?;
                let (nx, ny) = (xs.parse::<f32>().ok()?, ys.parse::<f32>().ok()?);
                let cur =
                    keyboard::parse_rgb(&keyboard::current(self).0).unwrap_or([102, 238, 209]);
                let (_, _, cur_v) = crate::color_wheel::rgb_to_hsv(cur[0], cur[1], cur[2]);
                let v = if cur_v < 0.15 { 1.0 } else { cur_v };
                let [r, g, b] = crate::color_wheel::pick_at(nx, ny, v)?;
                let suffix = keyboard::suffix(self);
                self.draft
                    .fields
                    .insert(format!("rgb{suffix}"), format!("#{r:02X}{g:02X}{b:02X}"));
                self.draft.mark(4);
            }
            "save-swatch" => {
                let [r, g, b] = keyboard::parse_rgb(&keyboard::current(self).0)?;
                let hex = format!("#{r:02X}{g:02X}{b:02X}");
                let builtin = [
                    "#66EED1", "#8FB5FF", "#B193FF", "#FF839B", "#FFD06A", "#FFFFFF", "#000000",
                ];
                if !builtin.contains(&hex.as_str())
                    && !self.pref.custom_colors.iter().any(|c| c == &hex)
                {
                    if self.pref.custom_colors.len() >= 8 {
                        self.pref.custom_colors.remove(0);
                    }
                    self.pref.custom_colors.push(hex);
                }
            }
            "remove-swatch" => {
                let hex = arg.to_ascii_uppercase();
                let before = self.pref.custom_colors.len();
                self.pref.custom_colors.retain(|c| c != &hex);
                if self.pref.custom_colors.len() == before {
                    return None;
                }
            }
            "refresh" => {}
            _ => return None,
        }
        if route != self.route {
            self.change(route)
        }
        Some(())
    }
}
