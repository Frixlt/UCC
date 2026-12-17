// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{
    ipc::{sleeping, Call, Data, Route, Update},
    removal::Removal,
    settings::{PowerSource, Preferences, HUBS},
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use ucc_core::{FanProfile, SafePumpVoltage as Pump, ThermalSafetyPolicy, UccProfile};
use ucc_i18n::{Language, Message as M};

pub const FAN_ALPHA: f32 = 0.45;
pub const PUMPS: [Pump; 4] = [Pump::Off, Pump::V7, Pump::V8, Pump::V11];
pub const MODES: [&str; 3] = [
    ucc_core::ProfileState::Ac.mode_name(),
    ucc_core::ProfileState::TypeC.mode_name(),
    ucc_core::ProfileState::Bat.mode_name(),
];

#[derive(Copy, Clone)]
pub enum Feature {
    Plugins,
    Input,
    Automation,
    Rapl,
}

impl Feature {
    pub fn id(self) -> &'static str {
        match self {
            Self::Plugins => "plugins",
            Self::Input => "input",
            Self::Automation => "automation",
            Self::Rapl => "rapl_pid",
        }
    }

    pub fn advertised(self, data: &Value) -> bool {
        let Ok(dto) =
            <ucc_contracts::GetCapabilitiesResponseDto as serde::Deserialize>::deserialize(data)
        else {
            return false;
        };
        dto.snapshot.entries.values().any(|e| {
            e.supported
                && e.availability.is_available()
                && e.id.as_str().split('.').any(|p| p == self.id())
        })
    }
}

pub fn array(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}

pub fn string(v: &Value) -> String {
    match v {
        Value::Null => "—".into(),
        Value::String(s) => s.clone(),
        _ => v.to_string(),
    }
}

/// Groups CPU logical IDs by `(core_type, l2_id)` sorted numerically (P0..P7, then E L2 #8..#11).
pub fn groups(topology: &Value) -> Vec<(String, Vec<u32>)> {
    let mut map = BTreeMap::<(u8, u64, String), Vec<u32>>::new();
    for row in array(topology) {
        let Some(id) = row["id"].as_u64().and_then(|i| u32::try_from(i).ok()) else {
            continue;
        };
        let kind = row["type"].as_str().unwrap_or("CPU");
        let rank = match kind {
            "P" => 0,
            "E" => 1,
            _ => 2,
        };
        let l2 = row
            .get("l2Id")
            .or_else(|| row.get("l2CacheId"))
            .and_then(Value::as_u64);
        let key = match l2 {
            Some(cache) => format!("{kind} · L2 {cache}"),
            None => kind.to_string(),
        };
        map.entry((rank, l2.unwrap_or(u64::MAX), key))
            .or_default()
            .push(id);
    }
    map.into_iter()
        .map(|((_, _, label), mut ids)| {
            ids.sort_unstable();
            (label, ids)
        })
        .collect()
}

pub fn lookup_group<'a>(groups: &'a [(String, Vec<u32>)], key: &str) -> Option<&'a Vec<u32>> {
    groups.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

#[derive(Default)]
pub struct Draft {
    pub fields: BTreeMap<String, String>,
    pub original_profile: Option<UccProfile>,
    pub original_fans: Option<FanProfile>,
    pub profile: Option<UccProfile>,
    pub initial_keys_brightness: Option<u8>,
    pub fans: Option<FanProfile>,
    pub policy: Option<Value>,
    pub zones: BTreeSet<usize>,
    pub dirty: BTreeSet<usize>,
    pub hub_revisions: [u64; 5],
}

impl Draft {
    pub fn hub_revision(&self, hub: usize) -> u64 {
        self.hub_revisions.get(hub).copied().unwrap_or(0)
    }

    pub fn mark(&mut self, hub: usize) {
        if hub == 2 && self.fans == self.original_fans {
            self.dirty.remove(&hub);
        } else {
            self.dirty.insert(hub);
        }
        if let Some(rev) = self.hub_revisions.get_mut(hub) {
            *rev += 1;
        }
    }

    pub fn value(&self, k: &str) -> &str {
        self.fields.get(k).map(String::as_str).unwrap_or_default()
    }

    pub fn load_profile_with(&mut self, p: UccProfile, custom_presets: &Value) {
        self.fields.remove("governor");
        self.fields.remove("epp");
        self.fields.insert("name".into(), p.name.clone());
        self.fields
            .insert("display".into(), p.display.brightness.to_string());
        let kb = profile_brightness_in(&p, custom_presets);
        self.initial_keys_brightness = kb;
        self.fields
            .insert("keys".into(), kb.map(|v| v.to_string()).unwrap_or_default());
        for i in 0..3 {
            self.fields.insert(
                format!("pl{i}"),
                p.odm_power_limits
                    .get(i)
                    .map(u32::to_string)
                    .unwrap_or_default(),
            );
        }
        self.fields.insert(
            "ctgp".into(),
            p.nvidia_ctgp_offset
                .map(|v| v.to_string())
                .unwrap_or_default(),
        );
        self.original_profile = Some(p.clone());
        self.profile = Some(p);
    }

    pub fn build_profile(&self) -> Option<UccProfile> {
        let mut p = self.profile.clone()?;
        if let Some(value) = self.fields.get("governor") {
            p.cpu.governor = value.clone()
        }
        if let Some(value) = self.fields.get("epp") {
            p.cpu.energy_performance_preference = value.clone()
        }
        p.name = self.value("name").trim().into();
        if p.name.is_empty() {
            return None;
        }
        let display = self.value("display").parse().ok()?;
        if display != p.display.brightness {
            p.display.use_brightness = true;
            p.display.brightness = display
        }
        if !self.value("keys").is_empty() {
            let level = self.value("keys").parse::<u8>().ok()?;
            if !p.keyboard.keyboard_profile_data.is_empty()
                && self
                    .initial_keys_brightness
                    .or_else(|| profile_brightness(&p))
                    != Some(level)
            {
                let mut data: Value =
                    serde_json::from_str(&p.keyboard.keyboard_profile_data).ok()?;
                if data.is_array() {
                    data = json!({"states":data})
                }
                if let Some(rows) = data.get_mut("states").and_then(Value::as_array_mut) {
                    for row in rows {
                        row.as_object_mut()?
                            .insert("brightness".into(), json!(level));
                    }
                }
                data.as_object_mut()?
                    .insert("brightness".into(), json!(level));
                p.keyboard.keyboard_profile_data = data.to_string();
            }
        } else if profile_brightness(&p).is_some() || self.initial_keys_brightness.is_some() {
            p.keyboard.keyboard_profile_data.clear();
            p.keyboard.keyboard_profile_id.clear();
            p.selected_keyboard_profile = None;
        }
        p.odm_power_limits.clear();
        for i in 0..3 {
            let text = self.value(&format!("pl{i}"));
            if text.is_empty() {
                continue;
            }
            if i != p.odm_power_limits.len() {
                return None;
            }
            p.odm_power_limits.push(text.parse().ok()?);
        }
        let ctgp_text = self.value("ctgp");
        if ctgp_text.is_empty() {
            p.nvidia_ctgp_offset = None;
        } else {
            let offset: i32 = ctgp_text.parse().ok()?;
            ucc_core::profile::validate_nvidia_ctgp_offset(offset).ok()?;
            p.nvidia_ctgp_offset = Some(offset);
        }
        p.validate().ok()?;
        Some(p)
    }
}

fn brightness_in_json(v: &Value) -> Option<u8> {
    if let Some(s) = v.as_str() {
        let parsed: Value = serde_json::from_str(s).ok()?;
        return brightness_in_json(&parsed);
    }
    v["brightness"]
        .as_u64()
        .or_else(|| v["states"][0]["brightness"].as_u64())
        .or_else(|| v[0]["brightness"].as_u64())
        .and_then(|i| i.try_into().ok())
}

pub fn profile_brightness(p: &UccProfile) -> Option<u8> {
    let v: Value = serde_json::from_str(&p.keyboard.keyboard_profile_data).ok()?;
    brightness_in_json(&v)
}

pub fn profile_brightness_in(p: &UccProfile, custom_presets: &Value) -> Option<u8> {
    let id = p
        .selected_keyboard_profile
        .as_deref()
        .filter(|id| !id.is_empty())
        .unwrap_or(&p.keyboard.keyboard_profile_id);
    if !id.is_empty() {
        if let Some(row) = array(custom_presets)
            .iter()
            .find(|row| row["id"] == id || row["name"] == id)
        {
            if let Some(level) = brightness_in_json(&row["json"]) {
                return Some(level);
            }
        }
    }
    profile_brightness(p)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CurvePointOp {
    Add { temp: i32, speed: u8 },
    Delete { index: usize, temp: i32, speed: u8 },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CurvePointPrompt {
    pub op: CurvePointOp,
    pub anchor_x: f32,
    pub anchor_y: f32,
}

pub struct Vm {
    pub pref: Preferences,
    pub route: Route,
    pub previous_route: Route,
    pub last_tab: [usize; HUBS.len()],
    controls: BTreeMap<(usize, usize), (usize, usize)>,
    pub data: Data,
    pub draft: Draft,
    pub online: bool,
    pub power: PowerSource,
    pub search: Option<String>,
    pub search_group: usize,
    pub recorder: bool,
    pub highlight: bool,
    pub paused: bool,
    pub pro: bool,
    pub editor_subtab: usize,
    pub profile_search: String,
    pub lang_filter: String,
    pub monitor_mode: usize,
    pub hidden_series: BTreeSet<usize>,
    pub selected_threads: BTreeSet<usize>,
    pub home_editing: bool,
    pub about_tab: usize,
    pub has_unread: bool,
    pub fan_boost: bool,
    pub(crate) fan_boost_pending: Option<bool>,
    pub message: Option<M>,
    pub failure: String,
    pub history: VecDeque<Value>,
    pub cpu_loads: BTreeMap<usize, i32>,
    pub cpu_avg_load: Option<i32>,
    pub cpu_load_time: i64,
    pub fan_history: [VecDeque<(i32, f32)>; 3],
    pub battery_history: VecDeque<f64>,
    pub selected: usize,
    pub curve_selected: Option<usize>,
    pub channel: usize,
    pub confirm_removal: Option<Removal>,
    pub undo_removal: Option<Removal>,
    pub confirmation: Option<String>,
    pub events: VecDeque<String>,
    pub metric: usize,
    pub horizon: i64,
    pub pending: bool,
    pub color_wheel_open: bool,
    pub picker_hue: f32,
    pub curve_drag: Option<FanProfile>,
    pub curve_undo: Vec<FanProfile>,
    pub curve_redo: Vec<FanProfile>,
    pub curve_prompt: Option<CurvePointPrompt>,
    pub ctrl_held: bool,
    pub changes_open: bool,
    pub new_profile_open: bool,
    pub new_profile_base: String,
    pub new_fan_base: String,
    pub system_dark: bool,
    pub has_igpu: bool,
    pub active_renderer: &'static str,
    pub renderer_restart_dismissed: bool,
    pub about_doc_open: String,
    pub about_pkg_query: String,
}

impl Vm {
    pub fn new(mut pref: Preferences) -> Self {
        pref.normalize_home();
        let mut selected_threads = BTreeSet::new();
        selected_threads.insert(0);
        selected_threads.insert(8);
        Self {
            pref,
            route: Route(0, 0),
            previous_route: Route(0, 0),
            last_tab: [0; HUBS.len()],
            controls: BTreeMap::new(),
            data: Data::new(),
            draft: Draft::default(),
            online: false,
            power: PowerSource::Unknown,
            search: None,
            search_group: 0,
            recorder: false,
            highlight: false,
            paused: false,
            pro: false,
            editor_subtab: 0,
            profile_search: String::new(),
            lang_filter: String::new(),
            monitor_mode: 0,
            hidden_series: BTreeSet::new(),
            selected_threads,
            home_editing: false,
            about_tab: 0,
            has_unread: false,
            fan_boost: false,
            fan_boost_pending: None,
            message: None,
            failure: String::new(),
            history: VecDeque::new(),
            cpu_loads: BTreeMap::new(),
            cpu_avg_load: None,
            cpu_load_time: 0,
            fan_history: Default::default(),
            battery_history: VecDeque::new(),
            selected: 0,
            curve_selected: None,
            channel: 0,
            confirm_removal: None,
            undo_removal: None,
            confirmation: None,
            events: VecDeque::new(),
            metric: 0,
            horizon: 5,
            pending: false,
            color_wheel_open: false,
            picker_hue: 168.0,
            curve_drag: None,
            curve_undo: Vec::new(),
            curve_redo: Vec::new(),
            curve_prompt: None,
            ctrl_held: false,
            changes_open: false,
            new_profile_open: false,
            new_profile_base: String::new(),
            new_fan_base: "Balanced".into(),
            system_dark: true,
            has_igpu: false,
            active_renderer: "CPU",
            renderer_restart_dismissed: false,
            about_doc_open: String::new(),
            about_pkg_query: String::new(),
        }
    }

    pub fn desired_renderer(&self) -> &'static str {
        crate::settings::resolve_renderer(
            self.pref.renderer_mode,
            self.pref.renderer_battery_eco,
            self.power == PowerSource::Battery,
            self.has_igpu,
            cfg!(feature = "gpu-femtovg"),
        )
        .1
    }

    pub fn pending_renderer_restart(&self) -> Option<(&'static str, bool)> {
        if self.renderer_restart_dismissed {
            return None;
        }
        let target = self.desired_renderer();
        if target == self.active_renderer {
            return None;
        }
        let battery_eco = self.active_renderer == "dGPU"
            && self.power == PowerSource::Battery
            && self.pref.renderer_battery_eco;
        Some((target, battery_eco))
    }

    pub fn hw_power_limits(&self) -> [u32; 3] {
        let mut out = [210u32, 210, 420];
        let arr = array(self.get("ODMPowerLimitsJSON"));
        for (i, slot) in out.iter_mut().enumerate() {
            if let Some(val) = arr
                .get(i)
                .and_then(|v| v["max"].as_u64().or_else(|| v.as_u64()))
                .and_then(|n| u32::try_from(n).ok())
                .filter(|&n| (1..=500).contains(&n))
            {
                *slot = val;
            }
        }
        out
    }

    pub fn hw_power_limits_count(&self) -> usize {
        let len = array(self.get("ODMPowerLimitsJSON")).len();
        if len == 0 {
            3
        } else {
            len.min(3)
        }
    }

    pub fn fans_min_speed(&self) -> u8 {
        self.get("GetSystemInfoJSON")["fansMinSpeed"]
            .as_u64()
            .and_then(|v| u8::try_from(v.min(100)).ok())
            .unwrap_or(20)
    }

    pub fn fans_off_available(&self) -> bool {
        self.get("GetSystemInfoJSON")["fansOffAvailable"]
            .as_bool()
            .unwrap_or(true)
    }

    pub fn gpu_ctgp_range(&self) -> Option<(i32, i32, i32)> {
        if self.get("GetCTGPAdjustmentSupported") != true
            || self.get("GetNVIDIAPowerCTRLAvailable") != true
        {
            return None;
        }
        let def_w =
            i32::try_from(self.get("GetNVIDIAPowerCTRLDefaultPowerLimit").as_i64()?).ok()?;
        let max_hw = i32::try_from(self.get("GetNVIDIAPowerCTRLMaxPowerLimit").as_i64()?).ok()?;
        if def_w <= 0 || max_hw < def_w {
            return None;
        }
        let min_w = def_w
            .saturating_add(ucc_core::profile::NVIDIA_CTGP_OFFSET_MIN)
            .max(0);
        let max_w = def_w
            .saturating_add(ucc_core::profile::NVIDIA_CTGP_OFFSET_MAX)
            .min(max_hw);
        (min_w < max_w).then_some((def_w, min_w, max_w))
    }

    pub fn lang(&self) -> Language {
        if self.pref.english {
            Language::En
        } else {
            Language::Ru
        }
    }

    pub fn t(&self, k: M) -> &'static str {
        self.lang().text(k)
    }

    pub fn get(&self, k: &str) -> &Value {
        self.data.get(k).unwrap_or(&Value::Null)
    }

    pub fn visible_builtins(&self) -> impl Iterator<Item = &Value> {
        array(self.get("GetFanProfileNames")).iter().filter(|f| {
            !self
                .pref
                .hidden_builtin_fan_profiles
                .iter()
                .any(|h| f["id"] == *h || f["name"] == *h)
        })
    }

    pub fn fan_catalog(&self) -> impl Iterator<Item = &Value> {
        self.visible_builtins()
            .chain(array(self.get("GetCustomFanProfilesJSON")))
    }

    pub fn fan_base(&self) -> Option<&Value> {
        self.fan_catalog()
            .find(|f| f["name"] == self.new_fan_base || f["id"] == self.new_fan_base)
            .or_else(|| self.visible_builtins().find(|f| f["id"] == "fan-balanced"))
            .or_else(|| self.fan_catalog().next())
    }

    pub fn fan_entry(&self, key: &str) -> Option<&Value> {
        if key.is_empty() {
            return None;
        }
        array(self.get("GetCustomFanProfilesJSON"))
            .iter()
            .chain(array(self.get("GetFanProfileNames")))
            .find(|f| f["id"] == key || f["name"] == key)
    }

    pub fn fan_label<'a>(&'a self, key: &'a str) -> &'a str {
        self.fan_entry(key)
            .and_then(|f| f["name"].as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(key)
    }

    pub fn fan_same(&self, entry: &Value, key: &str) -> bool {
        !key.is_empty()
            && (entry["id"] == key
                || entry["name"] == key
                || self
                    .fan_entry(key)
                    .is_some_and(|e| !e["id"].is_null() && e["id"] == entry["id"]))
    }

    pub fn is_utility_route(&self) -> bool {
        self.route == Route(7, 1) || self.route == Route(8, 0)
    }

    pub fn change(&mut self, r: Route) {
        if r.0 >= HUBS.len() || !crate::view::valid_route(r) {
            return;
        }
        if !self.is_utility_route() && r != self.route {
            self.previous_route = self.route;
        }
        if self.route != r {
            self.curve_drag = None;
            self.curve_selected = None;
            if !matches!(r, Route(2, 0 | 2)) {
                self.fan_history = Default::default();
            }
            self.controls
                .insert((self.route.0, self.route.1), (self.selected, self.channel));
            (self.selected, self.channel) = self
                .controls
                .get(&(r.0, r.1))
                .copied()
                .unwrap_or((0, if r == Route(2, 2) { 3 } else { 0 }));
            self.last_tab[r.0] = r.1;
        }
        self.route = r;
        self.search = None;
        self.recorder = false;
        self.highlight = false;
        self.confirmation = None;
        self.confirm_removal = None;
        self.curve_prompt = None;
        if r == Route(8, 0) {
            self.has_unread = false;
        }
    }

    pub fn edit(&mut self, key: &str, v: String) {
        let revisions = self.draft.hub_revisions;
        match key {
            "search" => self.search = Some(v),
            "profile-search" => self.profile_search = v,
            "lang-filter" => self.lang_filter = v,
            "about-pkg-query" => self.about_pkg_query = v,
            "rgb-hex" => {
                let k = crate::keyboard::suffix(self);
                self.draft.fields.insert(format!("rgb{k}"), v);
                self.draft.mark(4);
            }
            _ => {
                self.draft.fields.insert(key.into(), v);
                if !matches!(key, "path" | "qt" | "new-profile-name" | "fan-name") {
                    self.draft.mark(self.route.0)
                }
            }
        }
        if self.draft.hub_revisions != revisions {
            crate::changes::reconcile(self);
        }
        if self.draft.dirty.is_empty() {
            self.changes_open = false;
        }
    }

    pub fn poll(&self, visible: bool) -> Option<u64> {
        if !visible || self.search.is_some() || self.pending {
            return None;
        }
        if !self.online {
            return Some(5000);
        }
        match self.route {
            Route(0, 1) if self.paused => None,
            Route(0, 1) => Some(self.pref.interval_ms(true)),
            Route(2, 0 | 2) => Some(1000),
            Route(0, _) | Route(3, 2) => Some(2000),
            _ => Some(5000),
        }
    }

    pub fn history_since(&self, now: i64, full: bool) -> i64 {
        let minutes = if self.route == Route(0, 1) {
            self.horizon
        } else {
            5
        };
        let start = now.saturating_sub(minutes * 60_000);
        if full {
            return start;
        }
        // Fan and telemetry producers publish independently and may arrive out of order.
        self.history
            .back()
            .and_then(|row| row["t"].as_i64())
            .filter(|t| *t <= now)
            .map_or(start, |last| last.saturating_sub(12_000).max(start))
    }

    fn merge_history(&mut self, rows: Vec<Value>, cold: bool) -> bool {
        let mut changed = false;
        let last = rows.last().and_then(|r| r["t"].as_i64());
        let previous = self.history.back().and_then(|r| r["t"].as_i64());
        let was_cold = sleeping(&self.data);
        for mut row in rows {
            let Some(t) = row["t"].as_i64() else { continue };
            // D3cold describes the current snapshot, not the entire requested window.
            if cold && (Some(t) == last || (was_cold && previous.is_some_and(|p| t > p))) {
                for id in 4..10 {
                    row[id.to_string()] = Value::Null;
                }
            }
            if self
                .history
                .back()
                .is_none_or(|last| last["t"].as_i64() < Some(t))
            {
                changed = true;
                self.history.push_back(row);
                continue;
            }
            match self
                .history
                .binary_search_by_key(&Some(t), |r| r["t"].as_i64())
            {
                Ok(i) => {
                    // Preserve explicit sleep markers when a later query overlaps this row.
                    if let (Some(target), Value::Object(fields)) =
                        (self.history[i].as_object_mut(), row)
                    {
                        for (key, value) in fields {
                            if !target
                                .get(&key)
                                .is_some_and(|old| old.is_null() || *old == value)
                            {
                                changed = true;
                                target.insert(key, value);
                            }
                        }
                    }
                }
                Err(i) => {
                    self.history.insert(i, row);
                    changed = true;
                }
            }
        }
        if let Some(end) = self.history.back().and_then(|r| r["t"].as_i64()) {
            while self.history.len() > 32_768
                || self
                    .history
                    .front()
                    .is_some_and(|r| r["t"].as_i64() < Some(end.saturating_sub(1_800_000)))
            {
                self.history.pop_front();
            }
        }
        changed
    }

    /// Returns true if the chart history changed, including a late or corrected sample.
    pub fn apply(&mut self, mut u: Update) -> bool {
        let mut chart_changed = false;
        let write_succeeded = matches!(u.result, Some(Ok(_)));
        self.pending = false;
        if u.connected {
            self.online = true;
        } else if !write_succeeded {
            self.online = false;
            self.curve_prompt = None;
        }
        let prev_power = self.power;
        self.power = match u
            .data
            .get("GetPowerPolicyJSON")
            .and_then(|v| v["real_power_source"].as_str())
        {
            Some("ac" | "type_c") => PowerSource::Ac,
            Some("bat") => PowerSource::Battery,
            _ if !u.connected && write_succeeded => prev_power,
            _ if !u.connected => match u.data.get("fallback").and_then(Value::as_bool) {
                Some(true) => PowerSource::Battery,
                Some(false) => PowerSource::Ac,
                None => PowerSource::Unknown,
            },
            _ => PowerSource::Unknown,
        };
        if prev_power != PowerSource::Battery
            && self.power == PowerSource::Battery
            && self.active_renderer == "dGPU"
            && self.pref.renderer_battery_eco
        {
            self.renderer_restart_dismissed = false;
        }
        if !u.connected && !write_succeeded {
            self.data.clear();
            self.fan_history = Default::default();
            self.cpu_loads.clear();
            self.cpu_avg_load = None;
            self.cpu_load_time = 0;
            self.battery_history.clear();
            self.fan_boost = false;
            self.fan_boost_pending = None;
        }
        if let Some(load) = u.data.get("session").and_then(|s| s.get("cpuLoad")) {
            let avg = load["avg"].as_i64().map(|v| v.clamp(0, 100) as i32);
            let ts = load["t"].as_i64().unwrap_or(0);
            let mut next_cores = BTreeMap::new();
            let mut row = serde_json::Map::new();
            if ts > 0 {
                row.insert("t".into(), json!(ts));
            }
            if let Some(a) = avg {
                self.cpu_avg_load = Some(a);
                row.insert("10".into(), json!(a));
            }
            if let Some(cores_obj) = load.get("cores").and_then(Value::as_object) {
                for (k, v) in cores_obj {
                    if let (Ok(id), Some(pct)) = (k.parse::<usize>(), v.as_i64()) {
                        let pct = pct.clamp(0, 100) as i32;
                        next_cores.insert(id, pct);
                        row.insert(format!("t{id}"), json!(pct));
                    }
                }
            }
            if !next_cores.is_empty() {
                self.cpu_loads = next_cores;
            }
            if ts > 0 {
                self.cpu_load_time = ts;
                if (self.route != Route(0, 1) || !self.paused)
                    && self.merge_history(vec![Value::Object(row)], false)
                {
                    chart_changed = true;
                }
            }
        }
        if self.route == Route(0, 0) && u.data.contains_key("session") {
            if let Some(cap) = u
                .data
                .get("session")
                .and_then(|s| s["batteries"][0]["capacity"].as_f64())
                .filter(|v| (0.0..=100.0).contains(v))
            {
                self.battery_history.push_back(cap);
                if self.battery_history.len() > 40 {
                    self.battery_history.pop_front();
                }
            } else {
                self.battery_history.clear();
            }
        }
        if let Some(res) = u.result {
            match res {
                Ok(n) => {
                    self.message = (n != "GetFanProfile").then_some(M::Done);
                    if u.restored {
                        self.undo_removal = None;
                    }
                    let hub = crate::ipc::method_hub(&n);
                    if !u.restored && self.draft.hub_revision(hub) == u.version {
                        let is_temp_fan_apply =
                            matches!(n.as_str(), "ApplyFanProfiles" | "DeleteCustomFanProfile");
                        let origin = u.origin_hub.unwrap_or(self.route.0);
                        let preserve_profile_draft =
                            hub == 1 && origin != 1 && self.draft.dirty.contains(&1);
                        let preserve_fan_draft =
                            hub == 2 && origin != 2 && self.draft.dirty.contains(&2);
                        let preserve_light_draft =
                            hub == 4 && origin != 4 && self.draft.dirty.contains(&4);
                        if hub == 2 && !is_temp_fan_apply && !preserve_fan_draft {
                            self.draft.original_fans = self.draft.fans.clone();
                        }
                        let saved_profile_name = u.saved_profile.as_ref().map(|p| p.name.clone());
                        if !preserve_profile_draft {
                            if let Some(profile) = u.saved_profile.take() {
                                let kb = u
                                    .data
                                    .get("GetCustomKeyboardProfilesJSON")
                                    .or_else(|| self.data.get("GetCustomKeyboardProfilesJSON"))
                                    .unwrap_or(&Value::Null);
                                self.draft.load_profile_with(profile, kb);
                            }
                        }
                        if !preserve_light_draft {
                            if let Some(key) = u.light_form.take() {
                                self.draft.fields.remove(&format!("rgb{key}"));
                                self.draft.fields.remove(&format!("level{key}"));
                            }
                        }
                        if hub != 0
                            && !is_temp_fan_apply
                            && !preserve_profile_draft
                            && !preserve_fan_draft
                            && !preserve_light_draft
                            && (hub != 4
                                || !self
                                    .draft
                                    .fields
                                    .keys()
                                    .any(|k| k.starts_with("rgb") || k.starts_with("level")))
                        {
                            self.draft.dirty.remove(&hub);
                            if self.draft.dirty.is_empty() {
                                self.changes_open = false;
                            }
                        }
                        if n == "DeleteCustomFanProfile" && !self.draft.dirty.contains(&2) {
                            if let Some(rows) = u
                                .data
                                .get("GetCustomFanProfilesJSON")
                                .and_then(Value::as_array)
                            {
                                if self.draft.fans.as_ref().is_some_and(|f| {
                                    array(self.get("GetCustomFanProfilesJSON"))
                                        .iter()
                                        .any(|old| old["id"] == f.id)
                                        && rows.iter().all(|row| row["id"] != f.id)
                                }) {
                                    self.draft.fans = None;
                                    self.curve_prompt = None;
                                }
                            }
                        }
                        if n == "GetFanProfile" {
                            let mut loaded = u
                                .data
                                .get("GetFanProfile")
                                .and_then(|v| serde_json::from_value::<FanProfile>(v.clone()).ok());
                            if let Some(f) = &mut loaded {
                                if let Some(entry) =
                                    self.fan_entry(&f.id).or_else(|| self.fan_entry(&f.name))
                                {
                                    if let Some(id) = entry["id"].as_str().filter(|s| !s.is_empty())
                                    {
                                        f.id = id.into();
                                    }
                                    if let Some(name) =
                                        entry["name"].as_str().filter(|s| !s.is_empty())
                                    {
                                        f.name = name.into();
                                    }
                                }
                            }
                            self.draft.fans = loaded;
                            self.draft.original_fans = self.draft.fans.clone();
                            self.selected = 0;
                            self.curve_selected = None;
                            self.curve_drag = None;
                            self.curve_prompt = None;
                            self.curve_undo.clear();
                            self.curve_redo.clear();
                        }
                        if n == "SaveCustomProfile" && !preserve_profile_draft {
                            let current = self.draft.value("new-profile-name").trim();
                            let unchanged = saved_profile_name
                                .as_deref()
                                .is_some_and(|submitted| current == submitted.trim());
                            if current.is_empty() || unchanged {
                                self.new_profile_open = false;
                                self.draft.fields.remove("new-profile-name");
                            }
                        } else if n == "SaveCustomFanProfile" && !preserve_fan_draft {
                            let current = self.draft.value("fan-name").trim();
                            let unchanged = u
                                .saved_fan_name
                                .as_deref()
                                .is_some_and(|submitted| current == submitted.trim());
                            if current.is_empty() || unchanged {
                                self.draft.fields.remove("fan-name");
                            }
                        }
                    }
                    if n == "ApplyFanProfiles" {
                        self.fan_boost_pending = None;
                        self.data.insert("HasTemporaryFanCurves", Value::Bool(true));
                    } else if n == "RevertFanProfiles" {
                        self.fan_boost = false;
                        self.fan_boost_pending = None;
                    }
                    self.events.push_front(n);
                }
                Err(e) => {
                    if let Some(prev) = self.fan_boost_pending.take() {
                        self.fan_boost = prev;
                    }
                    self.failure = e.chars().take(100).collect();
                    self.message = Some(M::Failed);
                    self.events.push_front(self.failure.clone());
                    self.has_unread = true;
                }
            }
            self.events.truncate(50);
        }
        let policy_updated = (!u.connected && !write_succeeded)
            || u.data.contains_key("GetPowerDeviceSettingsJSON")
            || u.failed.contains(&"GetPowerDeviceSettingsJSON");
        let cooling_sample = u.connected
            && matches!(self.route, Route(2, 0 | 2))
            && ["GetFanDataCPU", "GetFanDataGPU1", "GetWaterCoolerFanSpeed"]
                .iter()
                .all(|k| u.data.contains_key(k) || u.failed.contains(k));
        for n in u.failed {
            self.data.remove(n);
            if self.failure.is_empty() {
                self.failure = n.into();
            }
        }
        if sleeping(&u.data) {
            self.data.remove("GetDGpuInfoValuesJSON");
        }
        if let Some(Value::Array(rows)) = u.data.remove("GetMonitorDataSince") {
            if self.route != Route(0, 1) || !self.paused {
                chart_changed |= self.merge_history(rows, sleeping(&u.data));
            }
        }
        let temp_curves_cleared = u.data.get("HasTemporaryFanCurves") == Some(&Value::Bool(false));
        let kb_presets_loaded = u.data.contains_key("GetCustomKeyboardProfilesJSON");
        self.data.append(&mut u.data);
        if temp_curves_cleared {
            self.fan_boost = false;
        }
        if let Some(item) = u.removed {
            self.after_removal(item);
        }
        if cooling_sample {
            self.record_fans();
            chart_changed = true;
        }
        if !self.draft.dirty.contains(&1) {
            if self.draft.profile.is_none() {
                self.restore(1);
            } else if kb_presets_loaded {
                if let Some(p) = self.draft.profile.clone() {
                    self.draft.load_profile_with(
                        p,
                        self.data
                            .get("GetCustomKeyboardProfilesJSON")
                            .unwrap_or(&Value::Null),
                    );
                }
            }
        }
        if self.draft.fans.is_none() && !self.draft.dirty.contains(&2) {
            self.restore(2)
        }
        if !self.draft.dirty.contains(&3) && (self.draft.policy.is_none() || policy_updated) {
            self.restore(3)
        }
        chart_changed
    }

    pub fn clear_lighting(&mut self) {
        self.draft.zones.clear();
        self.draft
            .fields
            .retain(|k, _| !k.starts_with("rgb") && !k.starts_with("level"));
        self.draft.dirty.remove(&4);
    }

    pub fn restore(&mut self, hub: usize) {
        self.draft.dirty.remove(&hub);
        match hub {
            1 => {
                if let Ok(p) = serde_json::from_value(self.get("GetActiveProfileJSON").clone()) {
                    self.draft.load_profile_with(
                        p,
                        self.data
                            .get("GetCustomKeyboardProfilesJSON")
                            .unwrap_or(&Value::Null),
                    )
                }
            }
            2 => {
                if let Ok(p) =
                    serde_json::from_value::<UccProfile>(self.get("GetActiveProfileJSON").clone())
                {
                    let mut f = FanProfile::new("draft", p.fan.fan_profile);
                    if let Some(entry) = self.fan_entry(&f.name) {
                        if let Some(id) = entry["id"].as_str().filter(|s| !s.is_empty()) {
                            f.id = id.into();
                        }
                        if let Some(name) = entry["name"].as_str().filter(|s| !s.is_empty()) {
                            f.name = name.into();
                        }
                    }
                    f.table_cpu = p.fan.table_cpu;
                    f.table_gpu = p.fan.table_gpu;
                    f.table_pump = p.fan.table_pump;
                    f.table_water_cooler_fan = p.fan.table_water_cooler_fan;
                    self.draft.original_fans = Some(f.clone());
                    self.draft.fans = Some(f);
                    self.selected = 0;
                    self.curve_selected = None;
                    self.curve_drag = None;
                    self.curve_prompt = None;
                    self.curve_undo.clear();
                    self.curve_redo.clear();
                }
                self.draft.fields.remove("fan-name");
            }
            3 => {
                self.draft.policy = self
                    .data
                    .get("GetPowerDeviceSettingsJSON")
                    .filter(|v| v.is_object())
                    .cloned();
            }
            4 => {
                if self.route.0 == 4 {
                    let key = crate::keyboard::suffix(self);
                    if self.route.1 == 0 {
                        self.draft.zones.clear();
                    }
                    self.draft.fields.remove(&format!("rgb{key}"));
                    self.draft.fields.remove(&format!("level{key}"));
                }
                if self
                    .draft
                    .fields
                    .keys()
                    .any(|k| k.starts_with("rgb") || k.starts_with("level"))
                {
                    self.draft.dirty.insert(4);
                }
            }
            _ => {}
        }
    }

    pub fn points(&self) -> Vec<(i32, u8)> {
        let Some(f) = &self.draft.fans else {
            return vec![];
        };
        match self.channel {
            3 => return f.table_pump.iter().map(|p| (p.temp, p.speed)).collect(),
            0 => &f.table_cpu,
            1 => &f.table_gpu,
            _ => &f.table_water_cooler_fan,
        }
        .iter()
        .map(|p| (p.temp, p.speed))
        .collect()
    }

    pub fn fan_sample(&self, key: &str, field: &str) -> Option<i32> {
        let item = &self.get(key)[field];
        item.get("data")
            .unwrap_or(item)
            .as_i64()
            .and_then(|v| i32::try_from(v).ok())
            .filter(|v| *v >= 0)
    }

    pub fn fan_duty(&self, channel: usize) -> Option<i32> {
        match channel {
            0 => self.fan_sample("GetFanDataCPU", "speed"),
            1 if !sleeping(&self.data) => self.fan_sample("GetFanDataGPU1", "speed"),
            2 if self.get("GetWaterCoolerConnected") == true => self
                .get("GetWaterCoolerFanSpeed")
                .as_i64()
                .and_then(|n| i32::try_from(n).ok()),
            _ => None,
        }
        .filter(|n| (0..=100).contains(n))
    }

    // Pair readings from one poll. Monitor streams can have different timestamps.
    pub fn record_fans(&mut self) {
        for channel in 0..3 {
            let pair = self
                .channel_temperature(channel)
                .zip(self.fan_duty(channel));
            let history = &mut self.fan_history[channel];
            if let Some((temp, duty)) = pair {
                let duty = duty as f32;
                let smooth = history
                    .back()
                    .map_or(duty, |(_, old)| old + FAN_ALPHA * (duty - old));
                if history.len() == 16 {
                    history.pop_front();
                }
                history.push_back((temp, smooth));
            } else {
                history.clear();
            }
        }
    }

    pub fn curve_temperature(&self) -> Option<i32> {
        self.channel_temperature(self.channel)
    }

    fn channel_temperature(&self, channel: usize) -> Option<i32> {
        let read = |key| {
            self.fan_sample(key, "temp")
                .filter(|t| (1..=150).contains(t))
        };
        let cpu = read("GetFanDataCPU");
        let gpu = read("GetFanDataGPU1").filter(|_| !sleeping(&self.data));
        match channel {
            0 => cpu,
            1 => gpu,
            _ => cpu
                .max(gpu)
                .max(read("GetFanDataGPU2").filter(|_| !sleeping(&self.data))),
        }
    }

    pub fn edit_curve(&mut self, index: i32, horizontal: bool, x: f32, y: f32) {
        let Ok(idx) = usize::try_from(index) else {
            return;
        };
        if !self.online || self.route.0 != 2 || !x.is_finite() || !y.is_finite() {
            return;
        }
        self.curve_prompt = None;
        let Some((_, old)) = self.points().get(idx).copied() else {
            return;
        };
        self.curve_selected = Some(idx);
        if horizontal {
            if self.channel != 3 {
                return;
            }
            let Some(mut fan) = self.draft.fans.clone() else {
                return;
            };
            let curve = &mut fan.table_pump;
            let min = idx
                .checked_sub(1)
                .map_or(20, |i| curve[i].temp.saturating_add(1).max(20));
            let max = curve
                .get(idx + 1)
                .map_or(100, |p| p.temp.saturating_sub(1).min(100));
            if min > max {
                return;
            }
            let temp = (20. + 80. * x.clamp(0., 1.)).round() as i32;
            curve[idx].temp = temp.clamp(min, max);
            if ucc_core::PumpPoint::validate_slice(curve).is_ok() {
                self.commit_curve(fan);
            }
        } else {
            let min_s = self.fans_min_speed();
            let off_ok = self.fans_off_available();
            let level = if self.channel == 3 {
                (y.clamp(0., 1.) * 3.).round() as u8
            } else if self.ctrl_held {
                let raw = y.clamp(0., 1.) * 100.0;
                if raw > f32::from(old) + 0.4 {
                    if old == 0 && self.channel < 2 && min_s > 0 {
                        min_s
                    } else {
                        ((raw / 5.0).ceil() as u8).saturating_mul(5).min(100)
                    }
                } else if raw < f32::from(old) - 0.4 {
                    if old <= min_s && self.channel < 2 && min_s > 0 {
                        if off_ok {
                            0
                        } else {
                            min_s
                        }
                    } else {
                        ((raw / 5.0).floor() as u8).saturating_mul(5)
                    }
                } else {
                    return;
                }
            } else {
                (y.clamp(0., 1.) * 100.).round() as u8
            };
            if old != level {
                self.set_point(idx, level);
            }
        }
    }

    pub fn wheel_curve(&mut self, index: i32, dir: i32, ctrl: bool) {
        if !self.online || self.route.0 != 2 || dir == 0 {
            return;
        }
        self.curve_prompt = None;
        let step5 = ctrl || self.ctrl_held;
        let points = self.points();
        if points.is_empty() {
            return;
        }
        let Some(idx) = usize::try_from(index)
            .ok()
            .filter(|&i| i < points.len())
            .or_else(|| self.curve_selected.map(|i| i.min(points.len() - 1)))
        else {
            return;
        };
        let cur = points[idx].1;
        let min_s = self.fans_min_speed();
        let off_ok = self.fans_off_available();
        let next_lvl = if self.channel == 3 {
            if dir > 0 {
                cur.saturating_add(1).min(3)
            } else {
                cur.saturating_sub(1)
            }
        } else if step5 {
            if dir > 0 {
                if cur == 0 && self.channel < 2 && min_s > 0 {
                    min_s
                } else {
                    ((cur / 5) + 1).saturating_mul(5).min(100)
                }
            } else if cur <= min_s && self.channel < 2 && min_s > 0 {
                if off_ok {
                    0
                } else {
                    min_s
                }
            } else if cur.is_multiple_of(5) {
                cur.saturating_sub(5)
            } else {
                (cur / 5) * 5
            }
        } else if dir > 0 {
            if cur == 0 && self.channel < 2 && min_s > 0 {
                min_s
            } else {
                cur.saturating_add(1).min(100)
            }
        } else if cur <= min_s && self.channel < 2 && min_s > 0 {
            if off_ok {
                0
            } else {
                min_s
            }
        } else {
            cur.saturating_sub(1)
        };
        self.curve_selected = Some(idx);
        if next_lvl != cur {
            self.set_point(idx, next_lvl);
        }
    }

    fn commit_curve(&mut self, next: FanProfile) {
        if self.draft.fans.as_ref() == Some(&next) {
            return;
        }
        let Some(prev) = self.draft.fans.replace(next) else {
            return;
        };
        // One undo entry per gesture, even when the pointer sends hundreds of moves.
        let origin = self.curve_drag.as_ref().unwrap_or(&prev);
        if self.curve_undo.last() != Some(origin) {
            self.curve_undo.push(origin.clone());
            if self.curve_undo.len() > 40 {
                self.curve_undo.remove(0);
            }
        }
        if self.curve_drag.is_some() && self.draft.fans == self.curve_drag {
            self.curve_undo.pop();
        }
        self.curve_redo.clear();
        self.draft.mark(2);
    }

    pub fn undo_curve(&mut self) -> bool {
        self.curve_drag = None;
        self.curve_prompt = None;
        let Some(prev) = self.curve_undo.pop() else {
            return false;
        };
        if let Some(cur) = self.draft.fans.replace(prev) {
            self.curve_redo.push(cur);
        }
        let len = self.points().len();
        self.curve_selected = self
            .curve_selected
            .filter(|_| len > 0)
            .map(|i| i.min(len - 1));
        self.draft.mark(2);
        true
    }

    pub fn redo_curve(&mut self) -> bool {
        self.curve_drag = None;
        self.curve_prompt = None;
        let Some(next_f) = self.curve_redo.pop() else {
            return false;
        };
        if let Some(cur) = self.draft.fans.replace(next_f) {
            self.curve_undo.push(cur);
        }
        let len = self.points().len();
        self.curve_selected = self
            .curve_selected
            .filter(|_| len > 0)
            .map(|i| i.min(len - 1));
        self.draft.mark(2);
        true
    }

    pub fn prompt_add_curve_point(
        &mut self,
        frac_x: f32,
        plot_x: f32,
        plot_y: f32,
        plot_w: f32,
        plot_h: f32,
    ) -> bool {
        if !self.online
            || !matches!(self.route, Route(2, 0 | 2))
            || self.draft.fans.is_none()
            || !frac_x.is_finite()
            || !plot_x.is_finite()
            || !plot_y.is_finite()
            || !plot_w.is_finite()
            || !plot_h.is_finite()
            || plot_w <= 0.0
            || plot_h <= 0.0
        {
            return false;
        }
        let temp = (20.0 + 80.0 * frac_x.clamp(0.0, 1.0)).round() as i32;
        let points = self.points();
        if points.is_empty() || points.iter().any(|(t, _)| *t == temp) {
            return false;
        }
        let speed = if self.channel == 3 {
            let left = points
                .iter()
                .rev()
                .find(|(t, _)| *t < temp)
                .map_or(0, |(_, s)| *s);
            let right = points
                .iter()
                .find(|(t, _)| *t > temp)
                .map_or(3, |(_, s)| *s);
            left.min(right).min(3)
        } else {
            let left = points.iter().rev().find(|(t, _)| *t < temp).copied();
            let right = points.iter().find(|(t, _)| *t > temp).copied();
            let raw = match (left, right) {
                (Some((lt, ls)), Some((rt, rs))) => {
                    if self.channel < 2 && self.fans_min_speed() > 0 && ls == 0 && rs > 0 {
                        0
                    } else {
                        (f32::from(ls)
                            + (f32::from(rs) - f32::from(ls)) * (temp - lt) as f32
                                / (rt - lt) as f32)
                            .round()
                            .clamp(0.0, 100.0) as u8
                    }
                }
                (Some((_, ls)), None) => ls,
                (None, Some((_, rs))) => rs,
                (None, None) => 0,
            };
            let water = self.channel == 2;
            let mut s = thermal_floor(temp, raw, water);
            if let Some((_, ls)) = left {
                s = s.max(ls);
            }
            if let Some((_, rs)) = right {
                if s > rs {
                    s = thermal_floor(temp, rs, water);
                }
            }
            s
        };
        let denom = if self.channel == 3 { 3.0 } else { 100.0 };
        let kx = ((temp as f32 - 20.0) / 80.0).clamp(0.0, 1.0);
        let ky = (138.0 - 134.0 * (f32::from(speed) / denom)).clamp(2.0, 138.0) / 140.0;
        self.curve_prompt = Some(CurvePointPrompt {
            op: CurvePointOp::Add { temp, speed },
            anchor_x: plot_x + kx * plot_w,
            anchor_y: plot_y + ky * plot_h,
        });
        true
    }

    pub fn prompt_delete_curve_point(
        &mut self,
        index: usize,
        anchor_x: f32,
        anchor_y: f32,
    ) -> bool {
        if !self.online
            || !matches!(self.route, Route(2, 0 | 2))
            || self.draft.fans.is_none()
            || !anchor_x.is_finite()
            || !anchor_y.is_finite()
        {
            return false;
        }
        let points = self.points();
        let forbidden = if self.channel == 3 {
            points.len() <= 1
        } else {
            points.len() <= 2 || index == 0 || index.saturating_add(1) >= points.len()
        };
        if forbidden {
            return false;
        }
        let Some(&(temp, speed)) = points.get(index) else {
            return false;
        };
        self.curve_selected = Some(index);
        self.curve_prompt = Some(CurvePointPrompt {
            op: CurvePointOp::Delete { index, temp, speed },
            anchor_x,
            anchor_y,
        });
        true
    }

    pub fn confirm_curve_point(&mut self) -> bool {
        let Some(prompt) = self.curve_prompt.take() else {
            return false;
        };
        let Some(mut f) = self.draft.fans.clone() else {
            return false;
        };
        self.curve_drag = None;
        match prompt.op {
            CurvePointOp::Add { temp, speed } => {
                if self.channel == 3 {
                    if f.table_pump.iter().any(|p| p.temp == temp) {
                        return false;
                    }
                    let pos = f.table_pump.partition_point(|p| p.temp < temp);
                    let s = speed.min(3);
                    f.table_pump.insert(pos, ucc_core::PumpPoint::new(temp, s));
                    for (i, p) in f.table_pump.iter_mut().enumerate() {
                        p.speed = if i < pos {
                            p.speed.min(s)
                        } else if i > pos {
                            p.speed.max(s)
                        } else {
                            s
                        };
                    }
                    if ucc_core::PumpPoint::validate_slice(&f.table_pump).is_err() {
                        return false;
                    }
                    self.curve_selected = Some(pos);
                    self.commit_curve(f);
                    true
                } else {
                    let water = self.channel == 2;
                    let table = match self.channel {
                        0 => &mut f.table_cpu,
                        1 => &mut f.table_gpu,
                        _ => &mut f.table_water_cooler_fan,
                    };
                    if table.iter().any(|p| p.temp == temp) {
                        return false;
                    }
                    let pos = table.partition_point(|p| p.temp < temp);
                    let s = thermal_floor(temp, speed, water);
                    table.insert(pos, ucc_core::FanPoint::new(temp, s));
                    for (i, p) in table.iter_mut().enumerate() {
                        let target = match i.cmp(&pos) {
                            std::cmp::Ordering::Less => p.speed.min(s),
                            std::cmp::Ordering::Equal => s,
                            std::cmp::Ordering::Greater => p.speed.max(s),
                        };
                        if p.speed != target {
                            p.speed = thermal_floor(p.temp, target, water);
                        }
                    }
                    if ucc_core::FanCurve::validate_slice(table).is_err() {
                        return false;
                    }
                    self.curve_selected = Some(pos);
                    self.commit_curve(f);
                    true
                }
            }
            CurvePointOp::Delete { index, temp, .. } => {
                if self.channel == 3 {
                    if f.table_pump.len() <= 1
                        || f.table_pump.get(index).is_none_or(|p| p.temp != temp)
                    {
                        return false;
                    }
                    f.table_pump.remove(index);
                    if ucc_core::PumpPoint::validate_slice(&f.table_pump).is_err() {
                        return false;
                    }
                    self.curve_selected =
                        self.curve_selected.map(|i| i.min(f.table_pump.len() - 1));
                    self.commit_curve(f);
                    true
                } else {
                    let table = match self.channel {
                        0 => &mut f.table_cpu,
                        1 => &mut f.table_gpu,
                        _ => &mut f.table_water_cooler_fan,
                    };
                    if table.len() <= 2
                        || index == 0
                        || index.saturating_add(1) >= table.len()
                        || table.get(index).is_none_or(|p| p.temp != temp)
                    {
                        return false;
                    }
                    table.remove(index);
                    if ucc_core::FanCurve::validate_slice(table).is_err() {
                        return false;
                    }
                    self.curve_selected = self.curve_selected.map(|i| i.min(table.len() - 1));
                    self.commit_curve(f);
                    true
                }
            }
        }
    }

    pub fn cancel_curve_point(&mut self) -> bool {
        self.curve_prompt.take().is_some()
    }

    pub fn set_point(&mut self, idx: usize, speed: u8) {
        let Some(mut f) = self
            .curve_drag
            .as_ref()
            .or(self.draft.fans.as_ref())
            .cloned()
        else {
            return;
        };
        if self.channel == 3 {
            let Some(p) = f.table_pump.get_mut(idx) else {
                return;
            };
            self.curve_selected = Some(idx);
            let speed = speed.min(3);
            p.speed = speed;
            for (i, p) in f.table_pump.iter_mut().enumerate() {
                p.speed = if i < idx {
                    p.speed.min(speed)
                } else {
                    p.speed.max(speed)
                };
            }
        } else {
            let min_s = self.fans_min_speed();
            let off_ok = self.fans_off_available();
            let table = match self.channel {
                0 => &mut f.table_cpu,
                1 => &mut f.table_gpu,
                _ => &mut f.table_water_cooler_fan,
            };
            let Some(point) = table.get(idx) else { return };
            self.curve_selected = Some(idx);
            // Apply the selected knot's hardware minimum deadzone and safety limit BEFORE enforcing monotonicity.
            let water = self.channel == 2;
            let snapped = if !water && min_s > 0 && speed < min_s {
                if !off_ok || (speed > 0 && !(speed < point.speed && speed < min_s / 2)) {
                    min_s
                } else {
                    0
                }
            } else {
                speed
            };
            let speed = thermal_floor(point.temp, snapped, water);
            if point.speed == speed {
                self.commit_curve(f);
                return;
            }
            for (i, p) in table.iter_mut().enumerate() {
                let target = match i.cmp(&idx) {
                    std::cmp::Ordering::Less => p.speed.min(speed),
                    std::cmp::Ordering::Equal => speed,
                    std::cmp::Ordering::Greater => p.speed.max(speed),
                };
                if p.speed != target {
                    p.speed = thermal_floor(p.temp, target, water);
                }
            }
        }
        self.commit_curve(f);
    }

    pub fn cooling_call(&self, save: bool) -> Option<Call> {
        let f = self.draft.fans.as_ref()?;
        let c = ucc_core::TemporaryFanCurves {
            cpu: f.table_cpu.clone(),
            gpu: f.table_gpu.clone(),
            water_cooler_fan: f.table_water_cooler_fan.clone(),
            pump: f.table_pump.clone(),
        };
        c.validate().ok()?;
        if self.points().is_empty()
            || c.cpu
                .iter()
                .chain(&c.gpu)
                .any(|p| p.speed != thermal_floor(p.temp, p.speed, false))
        {
            return None;
        }
        let json = json!({"tableCPU":c.cpu,"tableGPU":c.gpu,"tableWaterCoolerFan":c.water_cooler_fan,"tablePump":c.pump}).to_string();
        if save {
            let name = self.draft.value("fan-name").trim();
            if name.is_empty() {
                return None;
            }
            Some(Call::SaveFan(fresh_id(), name.into(), json))
        } else {
            Some(Call::Text("ApplyFanProfiles", "fanProfilesJson", json))
        }
    }

    pub fn select_cores(&mut self, key: &str) -> Option<()> {
        let raw = self.get("GetCpuTopologyJSON");
        let map = groups(raw);
        let ids: Vec<_> = map.iter().flat_map(|(_, v)| v.iter().copied()).collect();
        let mut all_ids = ids.clone();
        all_ids.sort_unstable();
        all_ids.dedup();
        let locked: Vec<_> = array(raw)
            .iter()
            .filter(|v| v["hotpluggable"] == false)
            .filter_map(|v| v["id"].as_u64().and_then(|id| u32::try_from(id).ok()))
            .collect();
        let p = self.draft.profile.as_mut()?;
        let mut set = p.cpu.enabled_cores.clone().unwrap_or_else(|| ids.clone());
        match key {
            "all" => set = ids,
            "P" | "E" => {
                set = map
                    .iter()
                    .filter(|(k, _)| k.starts_with(key))
                    .flat_map(|(_, v)| v.iter().copied())
                    .collect()
            }
            _ => {
                let group = if let Some(name) = key.strip_prefix("group:") {
                    lookup_group(&map, name)?.clone()
                } else if let Some(row) = lookup_group(&map, key) {
                    row.clone()
                } else {
                    vec![key.parse().ok()?]
                };
                if group.iter().all(|i| set.contains(i)) {
                    set.retain(|id| !group.contains(id))
                } else {
                    set.extend(group)
                }
            }
        }
        set.extend(locked);
        set.sort_unstable();
        set.dedup();
        if set.is_empty() {
            return None;
        }
        let mut cpu = p.cpu.clone();
        cpu.enabled_cores = (set != all_ids).then_some(set);
        cpu.online_cores = None;
        cpu.validate(&p.odm_power_limits).ok()?;
        p.cpu = cpu;
        self.draft.mark(1);
        Some(())
    }
}

pub fn fresh_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("ucc-{nanos}-{seq}")
}

pub fn thermal_floor(t: i32, v: u8, water: bool) -> u8 {
    let value = v.min(100);
    if water {
        return value;
    }
    ThermalSafetyPolicy::DEFAULT.apply_emergency_floor(t, t, value.into()) as u8
}

pub fn hw_fan_floor(t: i32, v: u8, water: bool, min_speed: u8, off_available: bool) -> u8 {
    let mut value = v.min(100);
    if water {
        return value;
    }
    if min_speed > 0 && value < min_speed {
        value = if off_available && (value == 0 || value < min_speed / 2) {
            0
        } else {
            min_speed
        };
    }
    thermal_floor(t, value, false)
}

#[cfg(test)]
pub fn fan_floor(t: i32, v: u8, water: bool) -> u8 {
    hw_fan_floor(t, v, water, 20, true)
}
