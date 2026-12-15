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
    // A telemetry poll can be in flight when the pointer is released.
    // Keep only the last committed speed and recheck manual mode on reply.
    pub fn take_water_request(&mut self) -> Option<Call> {
        if self.pending {
            return None;
        }
        let speed = self.queued_water_speed.take()?;
        if self.route != Route(2, 2)
            || !self.online
            || self.get("IsWaterCoolerAutoControlEnabled") != false
            || self.get("GetWaterCoolerFanSpeed") == speed
        {
            return None;
        }
        self.pending_water_speed = Some(speed);
        Some(Call::Int("SetWaterCoolerFanSpeed", "speed", speed))
    }

    pub fn command(&mut self, cmd: &str) -> Option<Call> {
        if cmd == "lab" || cmd.starts_with("lab:") || cmd.starts_with("lab-") {
            let (op, arg) = cmd.split_once(':').unwrap_or((cmd, ""));
            self.lab.command(op, arg, self.route, self.pref.english);
            return None;
        }
        self.curve_drag = None;
        if self.confirm_removal.is_some() && !matches!(cmd, "cancel" | "confirm") {
            self.confirm_removal = None;
        }
        if self.curve_prompt.is_some()
            && !matches!(
                cmd,
                "cancel" | "curve-prompt-confirm" | "curve-prompt-cancel"
            )
        {
            self.curve_prompt = None;
        }
        if cmd != "undo-home" {
            self.undo_home = None;
        }
        if !matches!(cmd, "undo-removal" | "confirm") {
            self.undo_removal = None;
        }
        self.message = None;
        let mut call = None;
        let revision = self.draft.revision;
        if self.try_command(cmd, &mut call).is_none() && self.message.is_none() {
            self.message = Some(Invalid)
        }
        if self.draft.revision != revision {
            crate::changes::reconcile(self);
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
            "overview-gpu" if self.route == Route(0, 0) => self.show_igpu = !self.show_igpu,
            "search" => {
                self.search_index = 0;
                if self.search.is_some() {
                    self.search = None
                } else {
                    self.search = Some(String::new())
                }
                self.recorder = false;
                return Some(());
            }
            "search-group" => {
                self.search_index = 0;
                self.search_group = num()?.min(4);
                return Some(());
            }
            "search-step" if self.search.is_some() => {
                let len = view::results(self).len().max(1);
                self.search_index =
                    (self.search_index + if arg == "up" { len - 1 } else { 1 }) % len;
            }
            "result" | "first" => {
                let (dest, m) = *view::results(self).get(num().unwrap_or(self.search_index))?;
                self.lab.open = false;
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
            "about-doc" => {
                if self.about_doc_open == arg {
                    self.about_doc_open.clear();
                } else {
                    self.about_doc_open = arg.to_string();
                }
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
                route = Route(a.parse().ok()?, b.parse().ok()?);
                self.search = None;
            }
            "gpu-profile" => {
                if self.draft.dirty.contains(&1) {
                    self.message = Some(Protect);
                    return Some(());
                }
                let active =
                    serde_json::from_value(self.get("GetActiveProfileJSON").clone()).ok()?;
                self.draft.load_profile(active);
                self.pro = true;
                self.editor_subtab = 0;
                route = Route(1, 0);
            }
            "jump-policy" => {
                route = Route(1, 0);
                self.editor_subtab = 1;
            }
            "discard-policy" => self.restore(3),
            "nav" => self.pref.rail = flag,
            "home" => self.pref.modular = flag,
            "theme" => {
                let idx = num()?;
                if idx == 4 {
                    self.pref.theme_auto = true;
                } else if idx <= 3 {
                    self.pref.theme_auto = false;
                    self.pref.theme = idx as i32;
                } else {
                    return None;
                }
            }
            "theme-toggle" => {
                if self.pref.theme_auto {
                    self.pref.theme_auto = false;
                    self.pref.theme = 0;
                } else if self.pref.theme == 0 || self.pref.theme == 2 {
                    self.pref.theme = 1;
                } else {
                    self.pref.theme_auto = true;
                }
            }
            "renderer" => {
                self.pref.renderer_mode = num()?.min(2) as i32;
                self.renderer_restart_dismissed = false;
                if self.pending_renderer_restart().is_some() {
                    self.message = Some(RenderRestartNeeded);
                }
            }
            "renderer-battery" => {
                self.pref.renderer_battery_eco = !self.pref.renderer_battery_eco;
                self.renderer_restart_dismissed = false;
                if self.pending_renderer_restart().is_some() {
                    self.message = Some(RenderRestartNeeded);
                }
            }
            "dismiss-renderer-restart" => self.renderer_restart_dismissed = true,
            "restart-ui" => {}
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
            "edit-home-from-settings" => {
                route = Route(0, 0);
                self.home_editing = true;
            }
            "home-toggle" => {
                self.pref.normalize_home();
                let id = num()?;
                if id < crate::settings::HOME_MODULE_COUNT {
                    self.pref.home_modules[id] = !self.pref.home_modules[id];
                } else {
                    return None;
                }
            }
            "home-size" => {
                let (id, size) = idx()?;
                let id = id.parse::<usize>().ok()?;
                let size = size.parse::<u8>().ok().filter(|n| (1..=3).contains(n))?;
                *self.pref.home_sizes.get_mut(id)? = size;
            }
            "home-move" => {
                self.pref.normalize_home();
                let (pos_s, dir) = idx()?;
                let pos = pos_s.parse::<usize>().ok()?;
                if pos >= crate::settings::HOME_MODULE_COUNT {
                    return None;
                }
                let to = match dir {
                    "up" => pos.checked_sub(1)?,
                    "down" => pos + 1,
                    target => target.parse::<usize>().ok()?,
                };
                if to >= self.pref.home_order.len() {
                    return None;
                }
                let id = self.pref.home_order.remove(pos);
                self.pref.home_order.insert(to, id);
            }
            "undo-home" => {
                let previous = self.undo_home.take()?;
                self.pref.home_order = previous.order;
                self.pref.home_modules = previous.visible;
                self.pref.home_sizes = previous.sizes;
            }
            "home-reset" => {
                self.undo_home = Some(crate::settings::HomeLayout {
                    visible: self.pref.home_modules.clone(),
                    order: self.pref.home_order.clone(),
                    sizes: self.pref.home_sizes,
                });
                self.message = Some(Done);
                self.pref.home_modules = crate::settings::default_home_modules();
                self.pref.home_order = crate::settings::default_home_order();
                self.pref.home_sizes.fill(1);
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
                self.pref.shortcut = crate::settings::Preferences::default().shortcut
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
                self.template = None;
            }
            "template" => {
                let i = num()?;
                view::catalog::template(self, i)?;
                self.template = Some(i);
                self.compare_open = true;
            }
            "template-close" => {
                self.template = None;
                self.compare_open = false;
            }
            "template-use" => {
                if self.draft.dirty.contains(&1) {
                    self.message = Some(Protect);
                    return None;
                }
                let mut p = view::catalog::template(self, self.template?)?;
                p.id = fresh_id();
                self.draft.load_profile(p);
                self.draft.mark(1);
                self.template = None;
                self.compare_open = false;
            }
            "compare-toggle" => self.compare_open = !self.compare_open,
            "compare" => {
                view::catalog::source(self, arg)?;
                self.comparison = arg.into();
                self.compare_open = true;
            }
            "new-profile-toggle" => {
                self.new_profile_open = !self.new_profile_open;
                if self.new_profile_open {
                    if self.new_profile_base.is_empty() {
                        self.new_profile_base = self
                            .draft
                            .profile
                            .as_ref()
                            .map(|p| p.id.clone())
                            .or_else(|| {
                                array(self.get("GetProfilesJSON"))
                                    .first()
                                    .and_then(|p| p["id"].as_str())
                                    .map(String::from)
                            })
                            .unwrap_or_default();
                    }
                    if self.draft.value("new-profile-name").is_empty() {
                        let base_name = array(self.get("GetProfilesJSON"))
                            .iter()
                            .find(|p| p["id"] == self.new_profile_base)
                            .and_then(|p| p["name"].as_str())
                            .or_else(|| self.draft.profile.as_ref().map(|p| p.name.as_str()))
                            .unwrap_or("Profile");
                        self.draft
                            .fields
                            .insert("new-profile-name".into(), format!("{base_name} +"));
                    }
                }
            }
            "set-profile-base" => {
                self.new_profile_base = arg.to_string();
                let base_name = view::catalog::source(self, arg)?.name;
                self.draft
                    .fields
                    .insert("new-profile-name".into(), format!("{base_name} +"));
            }
            "create-profile" => {
                if self.draft.dirty.contains(&1) {
                    self.message = Some(Protect);
                    return None;
                }
                let base_id = if self.new_profile_base.is_empty() {
                    self.draft
                        .profile
                        .as_ref()
                        .map(|p| p.id.clone())
                        .unwrap_or_default()
                } else {
                    self.new_profile_base.clone()
                };
                let mut p = view::catalog::source(self, &base_id)?;
                self.template = None;
                p.id = fresh_id();
                let custom_name = self.draft.value("new-profile-name").trim();
                if !custom_name.is_empty() {
                    p.name = custom_name.to_string();
                } else {
                    p.name = format!("{} +", p.name);
                }
                let s = serde_json::to_string(&p).ok()?;
                ucc_dbus::validate_profile_json(&s).ok()?;
                self.new_profile_open = false;
                self.draft.fields.remove("new-profile-name");
                self.draft.load_profile(p);
                *call = Some(Call::Profile {
                    method: "SaveCustomProfile",
                    json: s,
                    keys: None,
                });
            }
            "delete-profile" => {
                let id = if arg.is_empty() {
                    self.draft.profile.as_ref()?.id.clone()
                } else {
                    arg.into()
                };
                self.ask_removal(false, &id)?;
            }
            "restore-builtin-profiles" => self.pref.hidden_builtin_profiles.clear(),
            "restore-builtin-lights" => self.pref.hidden_builtin_lighting_presets.clear(),
            "toggle-wc" => {
                let p = self.draft.profile.as_mut()?;
                p.fan.auto_control_wc = !p.fan.auto_control_wc;
                self.draft.mark(1);
            }
            "toggle-profile-kb" => {
                if self.draft.value("keys").is_empty() {
                    let cap = keyboard::max_brightness(self);
                    self.draft
                        .fields
                        .insert("keys".into(), ((cap * 50) / 100).to_string());
                } else {
                    self.draft.fields.insert("keys".into(), String::new());
                }
                self.draft.mark(1);
            }
            "keys-pct" => {
                let pct = num()?.min(100) as i32;
                let max = self.get("GetKeyboardBacklightCapabilitiesJSON")["maxBrightness"]
                    .as_i64()
                    .unwrap_or(255)
                    .clamp(1, 255) as i32;
                let raw = (pct * max + 50) / 100;
                self.draft.fields.insert("keys".into(), raw.to_string());
                self.draft.mark(1);
            }
            "profile-boost" => {
                let (lo, hi) = self.boost_range()?;
                let value = match arg {
                    "default" => None,
                    _ => Some(arg.parse::<u8>().ok().filter(|w| (lo..=hi).contains(w))?),
                };
                self.draft.profile.as_mut()?.nvidia_dynamic_boost_w = value;
                self.draft.mark(1);
            }
            "toggle-ctgp" => {
                self.draft.profile.as_ref()?;
                if self.draft.value("ctgp").is_empty() {
                    self.draft.fields.insert("ctgp".into(), "0".into());
                    if let Some(p) = self.draft.profile.as_mut() {
                        p.nvidia_ctgp_offset = Some(0);
                    }
                } else {
                    self.draft.fields.insert("ctgp".into(), String::new());
                    if let Some(p) = self.draft.profile.as_mut() {
                        p.nvidia_ctgp_offset = None;
                    }
                }
                self.draft.mark(1);
            }
            "ctgp-slider" => {
                let target_w = arg.parse::<i32>().ok()?;
                let (def_w, min_w, max_w) = self.gpu_ctgp_range()?;
                let clamped_w = target_w.clamp(min_w, max_w);
                let offset = (clamped_w - def_w).clamp(
                    ucc_core::profile::NVIDIA_CTGP_OFFSET_MIN,
                    ucc_core::profile::NVIDIA_CTGP_OFFSET_MAX,
                );
                self.draft.fields.insert("ctgp".into(), offset.to_string());
                if let Some(p) = self.draft.profile.as_mut() {
                    p.nvidia_ctgp_offset = Some(offset);
                }
                self.draft.mark(1);
            }
            "toggle-pl" => {
                let hw = self.hw_power_limits();
                let p = self.draft.profile.as_ref()?;
                if p.odm_power_limits.is_empty() {
                    let v0 = 45u32.min(hw[0]);
                    let v1 = 75u32.max(v0).min(hw[1]);
                    let v2 = 115u32.max(v1).min(hw[2]);
                    self.draft.fields.insert("pl0".into(), v0.to_string());
                    self.draft.fields.insert("pl1".into(), v1.to_string());
                    self.draft.fields.insert("pl2".into(), v2.to_string());
                    if let Some(pm) = self.draft.profile.as_mut() {
                        pm.odm_power_limits = vec![v0, v1, v2];
                    }
                } else {
                    self.draft.fields.insert("pl0".into(), String::new());
                    self.draft.fields.insert("pl1".into(), String::new());
                    self.draft.fields.insert("pl2".into(), String::new());
                    if let Some(pm) = self.draft.profile.as_mut() {
                        pm.odm_power_limits.clear();
                    }
                }
                self.draft.mark(1);
            }
            "pl-slider" => {
                let (i_str, val_s) = idx()?;
                let i = i_str.parse::<usize>().ok()?;
                let hw = self.hw_power_limits();
                if i >= 3 {
                    return None;
                }
                let v = val_s.parse::<u32>().ok()?.clamp(5, hw[i]);
                let mut vals = [
                    self.draft
                        .value("pl0")
                        .parse::<u32>()
                        .unwrap_or(45)
                        .min(hw[0]),
                    self.draft
                        .value("pl1")
                        .parse::<u32>()
                        .unwrap_or(75)
                        .min(hw[1]),
                    self.draft
                        .value("pl2")
                        .parse::<u32>()
                        .unwrap_or(115)
                        .min(hw[2]),
                ];
                vals[i] = v;
                for j in (0..i).rev() {
                    vals[j] = vals[j].min(vals[j + 1]).min(hw[j]);
                }
                for j in (i + 1)..3 {
                    vals[j] = vals[j].max(vals[j - 1]).min(hw[j]);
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
                let fans: Vec<_> = self
                    .fan_catalog()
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
            "fan-preview" | "fan-other" => {
                self.fan_catalog().find(|f| f["id"] == arg)?;
                if k == "fan-preview" {
                    self.fan_preview = arg.into()
                } else {
                    self.fan_other = arg.into()
                }
            }
            "sync-fans" => self.sync_curves()?,
            "fan" => {
                self.linked_fans = false;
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
                let names: Vec<String> = self
                    .fan_catalog()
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
                self.curve_selected = None;
            }
            "point" | "step" => {
                let points = self.points();
                if points.is_empty() {
                    return None;
                }
                match arg {
                    "prev" => {
                        self.curve_selected = Some(match self.curve_selected {
                            Some(i) => i.min(points.len() - 1).saturating_sub(1),
                            None => points.len() - 1,
                        });
                    }
                    "next" => {
                        self.curve_selected = Some(match self.curve_selected {
                            Some(i) => (i.min(points.len() - 1) + 1).min(points.len() - 1),
                            None => 0,
                        });
                    }
                    _ => {
                        let idx = self.curve_selected.map(|i| i.min(points.len() - 1))?;
                        let speed = points[idx].1;
                        match arg {
                            "inc" => self.set_point(idx, speed.saturating_add(1)),
                            "dec" => {
                                let min_s = self.fans_min_speed();
                                let dec = if self.channel < 2
                                    && self.fans_off_available()
                                    && min_s > 0
                                    && speed <= min_s
                                {
                                    0
                                } else {
                                    speed.saturating_sub(1)
                                };
                                self.set_point(idx, dec);
                            }
                            _ => self.set_point(idx, PUMPS.get(num()?)?.speed_level()),
                        }
                    }
                }
            }
            "curve-begin" => self.curve_drag = self.draft.fans.clone(),
            "curve-end" => {}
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
            "curve-wheel" => {
                let mut parts = arg.split(':');
                let point_idx = parts.next()?.parse::<i32>().ok()?;
                let dir = parts.next()?.parse::<i32>().ok()?;
                let ctrl = parts.next() == Some("1");
                self.wheel_curve(point_idx, dir, ctrl);
            }
            "curve-add-prompt" => {
                let mut parts = arg.split(':');
                let frac_x = parts.next()?.parse::<f32>().ok()?;
                let plot_x = parts.next()?.parse::<f32>().ok()?;
                let plot_y = parts.next()?.parse::<f32>().ok()?;
                let plot_w = parts.next()?.parse::<f32>().ok()?;
                let plot_h = parts.next()?.parse::<f32>().ok()?;
                if !self.prompt_add_curve_point(frac_x, plot_x, plot_y, plot_w, plot_h) {
                    return None;
                }
            }
            "curve-del-prompt" => {
                let mut parts = arg.split(':');
                let point_idx = parts.next()?.parse::<usize>().ok()?;
                let anchor_x = parts.next()?.parse::<f32>().ok()?;
                let anchor_y = parts.next()?.parse::<f32>().ok()?;
                if !self.prompt_delete_curve_point(point_idx, anchor_x, anchor_y) {
                    if self.online
                        && matches!(self.route, Route(2, 0 | 2))
                        && self.draft.fans.is_some()
                    {
                        let points = self.points();
                        let protected = if self.channel == 3 {
                            points.len() <= 1
                        } else {
                            points.len() <= 2 || point_idx == 0 || point_idx + 1 >= points.len()
                        };
                        if protected && point_idx < points.len() {
                            self.message = Some(CurveEndpointProtected);
                        }
                    }
                    return None;
                }
            }
            "curve-prompt-confirm" => {
                if !self.confirm_curve_point() {
                    return None;
                }
            }
            "curve-prompt-cancel" => {
                self.cancel_curve_point();
            }
            "set-fan-base" => self.new_fan_base = arg.to_string(),
            "create-fan" => {
                let name = self.draft.value("fan-name").trim().to_string();
                if name.is_empty() {
                    return None;
                }
                let source = self.fan_base()?;
                let base = source["name"].as_str()?;
                let json = if !source["json"].is_null() {
                    let raw = source["json"]
                        .as_str()
                        .map_or_else(|| source["json"].to_string(), String::from);
                    ucc_dbus::ipc::validate_fan_profile_pump_table(&raw).ok()?;
                    raw
                } else {
                    let (cpu, gpu, wc) = view::builtin_preset_curves(base);
                    let pts = |arr: &[u8; 17]| -> Vec<ucc_core::FanPoint> {
                        arr.iter()
                            .enumerate()
                            .map(|(i, &s)| ucc_core::FanPoint::new(20 + i as i32 * 5, s))
                            .collect()
                    };
                    let pump: Vec<ucc_core::PumpPoint> = (0..17)
                        .map(|i| {
                            let t = 20 + i * 5;
                            let lvl = if t < 40 {
                                0
                            } else if t < 60 {
                                1
                            } else if t < 80 {
                                2
                            } else {
                                3
                            };
                            ucc_core::PumpPoint::new(t, lvl)
                        })
                        .collect();
                    let payload = json!({
                        "tableCPU": pts(&cpu),
                        "tableGPU": pts(&gpu),
                        "tableWaterCoolerFan": pts(&wc),
                        "tablePump": pump,
                    })
                    .to_string();
                    ucc_dbus::ipc::validate_fan_profile_pump_table(&payload).ok()?;
                    payload
                };
                self.draft.fields.remove("fan-name");
                *call = Some(Call::SaveFan(fresh_id(), name, json));
            }
            "delete-fan" => self.ask_removal(true, arg)?,
            "undo-removal" => self.remove_or_restore(true, call)?,
            "restore-builtin-fans" => self.pref.hidden_builtin_fan_profiles.clear(),
            "toggle-changes" => self.changes_open = !self.changes_open,
            "jump-light" | "discard-light" => {
                let (tab, mode) = arg.split_once('-')?;
                let tab = tab.parse::<usize>().ok()?;
                let mode = mode.parse::<usize>().ok()?;
                if tab > 2 || mode > 2 || (tab != 1 && mode != 0) {
                    return None;
                }
                if k == "jump-light" {
                    self.change(Route(4, tab));
                    self.selected = mode;
                    return Some(());
                }
                self.draft.fields.remove(&format!("rgb{arg}"));
                self.draft.fields.remove(&format!("level{arg}"));
                if tab == 0 {
                    keyboard::reset(self);
                }
                if self.draft.keymap.is_none()
                    && !self
                        .draft
                        .fields
                        .keys()
                        .any(|k| k.starts_with("rgb") || k.starts_with("level"))
                {
                    self.draft.dirty.remove(&4);
                }
            }
            "discard-hub" => {
                let h = num()?;
                if h == 4 {
                    self.clear_lighting()
                } else {
                    self.restore(h)
                }
                if self.draft.dirty.is_empty() {
                    self.changes_open = false;
                }
            }
            "discard-all" => {
                for h in [1usize, 2, 3, 4] {
                    if self.draft.dirty.contains(&h) {
                        if h == 4 {
                            self.clear_lighting()
                        } else {
                            self.restore(h)
                        }
                    }
                }
                self.changes_open = false;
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
                if self.route != Route(2, 2)
                    || !self.online
                    || self.get("IsWaterCoolerAutoControlEnabled") != false
                {
                    return None;
                }
                self.queued_water_speed = Some(num().filter(|n| *n <= 100)? as i32);
                *call = self.take_water_request();
            }
            "wc-led-mode" => self.wc_led_mode = num()?.min(3),
            "wc-led-r" | "wc-led-g" | "wc-led-b" => {
                let channel = match k {
                    "wc-led-r" => 0,
                    "wc-led-g" => 1,
                    _ => 2,
                };
                self.wc_led_rgb[channel] = num()?.min(255) as u8;
            }
            "wc-led-apply" => {
                if !self.online || self.get("GetWaterCoolerSupported") != true {
                    return None;
                }
                *call = Some(Call::WcLed(
                    i32::from(self.wc_led_rgb[0]),
                    i32::from(self.wc_led_rgb[1]),
                    i32::from(self.wc_led_rgb[2]),
                    self.wc_led_mode as i32,
                ));
            }
            "wc-led-off" => {
                if !self.online || self.get("GetWaterCoolerSupported") != true {
                    return None;
                }
                *call = Some(Call::Read("TurnOffWaterCoolerLED"));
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
            "stop" => self.confirmation = Some(cmd.into()),
            "mux" => {
                let mux = self.get("GetMuxStateJSON");
                if mux["bootMode"].as_str() == Some(arg) {
                    if self
                        .confirmation
                        .as_deref()
                        .is_some_and(|c| c.starts_with("mux:"))
                    {
                        self.confirmation = None;
                    }
                    return Some(());
                }
                if mux["writable"] != true
                    || !array(&mux["supportedModes"]).iter().any(|m| m == arg)
                {
                    if self
                        .confirmation
                        .as_deref()
                        .is_some_and(|c| c.starts_with("mux:"))
                    {
                        self.confirmation = None;
                    }
                    return None;
                }
                self.confirmation = Some(cmd.into());
            }
            "cancel" => {
                if self.curve_prompt.is_some() {
                    self.cancel_curve_point();
                    return Some(());
                }
                self.confirmation = None;
                self.confirm_removal = None;
                self.changes_open = false;
            }
            "confirm" if self.confirm_removal.is_some() => self.remove_or_restore(false, call)?,
            "confirm" => {
                let action = self.confirmation.take()?;
                let (op, s) = action.split_once(':')?;
                if op == "stop" {
                    let (pid, start) = s.split_once(':')?;
                    let (pid, start) = (pid.parse::<i64>().ok()?, start.parse::<u64>().ok()?);
                    if self.route != Route(9, 0)
                        || !array(&self.get("session")["processes"])
                            .iter()
                            .any(|p| p["pid"] == pid && p["startTime"] == start)
                    {
                        return None;
                    }
                    *call = Some(Call::Terminate(pid, start))
                } else if op == "mux"
                    && self.get("GetMuxStateJSON")["writable"] == true
                    && self.get("GetMuxStateJSON")["bootMode"].as_str() != Some(s)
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
            op if hub == 4 && (op.starts_with("fx") || op.starts_with("led-")) => {
                keyboard::controls(self, op, arg, call)?
            }
            "link-light" if hub == 1 => keyboard::assign(self, arg)?,
            "key" => keyboard::press(self, num()?)?,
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
                self.picker_hue = crate::color_wheel::rgb_to_hsv(r, g, b).0;
                let suffix = keyboard::suffix(self);
                self.draft
                    .fields
                    .insert(format!("rgb{suffix}"), format!("#{r:02X}{g:02X}{b:02X}"));
                self.draft.mark(4);
            }
            "sv-pick" => {
                let (xs, ys) = idx()?;
                let (nx, ny) = (xs.parse::<f32>().ok()?, ys.parse::<f32>().ok()?);
                let [r, g, b] = crate::color_wheel::pick_sv(nx, ny, self.picker_hue)?;
                let suffix = keyboard::suffix(self);
                self.draft
                    .fields
                    .insert(format!("rgb{suffix}"), format!("#{r:02X}{g:02X}{b:02X}"));
                self.draft.mark(4);
            }
            "hue-pick" => {
                let nx = arg.parse::<f32>().ok()?;
                let cur =
                    keyboard::parse_rgb(&keyboard::current(self).0).unwrap_or([102, 238, 209]);
                let (_, s, v) = crate::color_wheel::rgb_to_hsv(cur[0], cur[1], cur[2]);
                let sat = if s < 0.02 { 1.0 } else { s };
                let val = if v < 0.02 { 1.0 } else { v };
                let (hue, [r, g, b]) = crate::color_wheel::pick_hue(nx, sat, val)?;
                self.picker_hue = hue;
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
