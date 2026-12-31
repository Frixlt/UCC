// SPDX-License-Identifier: GPL-3.0-or-later
use super::{CurvePointPrompt, Draft};
use crate::{
    ipc::{Data, Route},
    removal::Removal,
    settings::{PowerSource, Preferences, HUBS},
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use ucc_core::{FanProfile, UccProfile};
use ucc_i18n::{Language, Message as M};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EventSeverity {
    Info = 0,
    Success = 1,
    Warning = 2,
    Error = 3,
}
impl EventSeverity {
    pub const fn code(self) -> i32 {
        self as i32
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationEvent {
    pub id: u64,
    pub severity: EventSeverity,
    pub source: String,
    pub title: String,
    pub detail: String,
    pub count: u32,
}
pub struct Vm {
    pub pref: Preferences,
    pub lab: crate::view::lab::Lab,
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
    pub undo_home: Option<crate::settings::HomeLayout>,
    pub about_tab: usize,
    pub has_unread: bool,
    pub fan_boost: bool,
    pub message: Option<M>,
    pub failure: String,
    pub history: VecDeque<Value>,
    pub history_revision: u64,
    pub cpu_loads: BTreeMap<usize, i32>,
    pub cpu_avg_load: Option<i32>,
    pub cpu_load_time: i64,
    pub fan_history: [VecDeque<(i32, f32)>; 3],
    pub show_igpu: bool,
    pub igpu_history: VecDeque<f64>,
    pub battery_history: VecDeque<f64>,
    pub selected: usize,
    pub curve_selected: Option<usize>,
    pub channel: usize,
    pub confirm_removal: Option<Removal>,
    pub undo_removal: Option<Removal>,
    pub confirmation: Option<String>,
    pub events: VecDeque<NotificationEvent>,
    pub event_next_id: u64,
    pub event_filter: usize,
    pub metric: usize,
    pub horizon: i64,
    pub pending: bool,
    pub queued_water_speed: Option<i32>,
    pub pending_water_speed: Option<i32>,
    pub wc_led_rgb: [u8; 3],
    pub wc_led_mode: usize,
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
    pub template: Option<usize>,
    pub comparison: String,
    pub compare_open: bool,
    pub new_fan_base: String,
    pub fan_preview: String,
    pub fan_other: String,
    pub linked_fans: bool,
    pub search_index: usize,
    pub system_dark: bool,
    pub has_igpu: bool,
    pub active_renderer: &'static str,
    pub renderer_restart_dismissed: bool,
    pub respawn_count: u8,
    pub about_doc_open: String,
    pub about_pkg_query: String,
    pub dgpu_tuning: crate::view::vf_curve::DgpuTuningDraft,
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
            lab: Default::default(),
            draft: {
                let mut d = Draft::default();
                d.scenes[0].code = 51;
                d
            },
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
            undo_home: None,
            about_tab: 0,
            has_unread: false,
            fan_boost: false,
            message: None,
            failure: String::new(),
            history: VecDeque::new(),
            history_revision: 0,
            cpu_loads: BTreeMap::new(),
            cpu_avg_load: None,
            cpu_load_time: 0,
            fan_history: Default::default(),
            show_igpu: false,
            igpu_history: VecDeque::new(),
            battery_history: VecDeque::new(),
            selected: 0,
            curve_selected: None,
            channel: 0,
            confirm_removal: None,
            undo_removal: None,
            confirmation: None,
            events: VecDeque::new(),
            event_next_id: 1,
            event_filter: 0,
            metric: 0,
            horizon: 5,
            pending: false,
            queued_water_speed: None,
            pending_water_speed: None,
            wc_led_rgb: [74, 225, 186],
            wc_led_mode: 0,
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
            template: None,
            comparison: String::new(),
            compare_open: false,
            new_fan_base: "Balanced".into(),
            fan_preview: String::new(),
            fan_other: String::new(),
            linked_fans: false,
            search_index: 0,
            system_dark: true,
            has_igpu: false,
            active_renderer: "CPU",
            renderer_restart_dismissed: false,
            respawn_count: 0,
            about_doc_open: String::new(),
            about_pkg_query: String::new(),
            dgpu_tuning: crate::view::vf_curve::DgpuTuningDraft::default(),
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

    /// True when the window is running on dGPU, laptop switched to battery with eco mode enabled,
    /// target renderer is no longer dGPU, and we have not exceeded the auto-respawn cap.
    /// Unsaved draft edits are preserved across respawn.
    pub fn should_auto_respawn_for_battery_eco(&self) -> bool {
        self.respawn_count < 2
            && self.active_renderer == "dGPU"
            && self.power == PowerSource::Battery
            && self.pref.renderer_battery_eco
            && self.desired_renderer() != "dGPU"
    }
    pub fn snapshot_for_respawn(&self) -> RespawnSnapshot {
        RespawnSnapshot {
            hub: self.route.0,
            tab: self.route.1,
            selected: self.selected,
            channel: self.channel,
            draft: self.draft.clone(),
            power_hint: (self.power != PowerSource::Unknown).then_some(self.power),
            respawn_count: self.respawn_count.saturating_add(1),
            editor_subtab: self.editor_subtab,
            curve_undo: self.curve_undo.clone(),
            curve_redo: self.curve_redo.clone(),
            curve_selected: self.curve_selected,
            wc_led_rgb: Some(self.wc_led_rgb),
            wc_led_mode: self.wc_led_mode,
            lab_open: self.lab.open,
            previous_route: Some((self.previous_route.0, self.previous_route.1)),
            last_tab: Some(self.last_tab),
            scroll_y: None,
        }
    }

    pub fn restore_respawn_snapshot(&mut self, snap: RespawnSnapshot) {
        self.change(Route(snap.hub, snap.tab));
        self.selected = snap.selected;
        self.channel = snap.channel;
        self.draft = snap.draft;
        self.respawn_count = snap.respawn_count;
        self.editor_subtab = snap.editor_subtab;
        self.curve_undo = snap.curve_undo;
        self.curve_redo = snap.curve_redo;
        self.curve_selected = snap.curve_selected;
        if let Some(rgb) = snap.wc_led_rgb {
            self.wc_led_rgb = rgb;
        }
        self.wc_led_mode = snap.wc_led_mode;
        if snap.lab_open {
            self.lab.switch(crate::view::lab::page_for(self.route));
        }
        if let Some((ph, pt)) = snap.previous_route {
            let prev = Route(ph, pt);
            if prev.0 < HUBS.len() && crate::view::valid_route(prev) {
                self.previous_route = prev;
            }
        }
        if let Some(tabs) = snap.last_tab {
            for (hub, &tab) in tabs.iter().enumerate() {
                if crate::view::valid_route(Route(hub, tab)) {
                    self.last_tab[hub] = tab;
                }
            }
            self.last_tab[self.route.0] = self.route.1;
        }
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct RespawnSnapshot {
    pub hub: usize,
    pub tab: usize,
    pub selected: usize,
    pub channel: usize,
    pub draft: Draft,
    #[serde(default)]
    pub power_hint: Option<PowerSource>,
    #[serde(default)]
    pub respawn_count: u8,
    #[serde(default)]
    pub editor_subtab: usize,
    #[serde(default)]
    pub curve_undo: Vec<FanProfile>,
    #[serde(default)]
    pub curve_redo: Vec<FanProfile>,
    #[serde(default)]
    pub curve_selected: Option<usize>,
    #[serde(default)]
    pub wc_led_rgb: Option<[u8; 3]>,
    #[serde(default)]
    pub wc_led_mode: usize,
    #[serde(default)]
    pub lab_open: bool,
    #[serde(default)]
    pub previous_route: Option<(usize, usize)>,
    #[serde(default)]
    pub last_tab: Option<[usize; HUBS.len()]>,
    #[serde(default)]
    pub scroll_y: Option<f32>,
}

impl Vm {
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
            if self.lab.open {
                self.lab.switch(crate::view::lab::page_for(r))
            }
            self.queued_water_speed = None;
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
            if r == Route(2, 0) && self.channel >= 2 {
                self.channel = 0;
            } else if r == Route(2, 2) && self.channel < 2 {
                self.channel = 3;
            }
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
        let revision = self.draft.revision;
        match key {
            "search" => {
                self.search_index = 0;
                self.search = Some(v)
            }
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
                if !matches!(
                    key,
                    "path"
                        | "qt"
                        | "new-profile-name"
                        | "new-fan-name"
                        | "save-fan-name"
                        | "led-name"
                ) {
                    self.draft.mark(self.route.0)
                }
            }
        }
        if self.draft.revision != revision {
            crate::changes::reconcile(self);
        }
    }

    pub fn clear_lighting(&mut self) {
        crate::keyboard::reset(self);
        self.draft.fields.retain(|k, _| {
            !k.starts_with("rgb")
                && !k.starts_with("level")
                && !k.starts_with("mode")
                && !k.starts_with("lb-notify")
                && !k.starts_with("lb-welcome")
        });
        self.draft.dirty.remove(&4);
    }

    pub fn restore(&mut self, hub: usize) {
        self.draft.dirty.remove(&hub);
        match hub {
            1 => {
                if let Ok(p) = serde_json::from_value(self.get("GetActiveProfileJSON").clone()) {
                    self.draft.load_profile(p)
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
                self.draft.fields.remove("save-fan-name");
            }
            3 => {
                self.draft.policy = self
                    .data
                    .get("GetPowerDeviceSettingsJSON")
                    .filter(|v| v.is_object())
                    .cloned();
            }
            4 => {
                let key = crate::keyboard::suffix(self);
                self.draft.scenes[self.route.1] = Default::default();
                if self.route.1 == 0 {
                    self.draft.scenes[0].code = 51;
                    crate::keyboard::reset(self);
                }
                self.draft.fields.remove(&format!("rgb{key}"));
                self.draft.fields.remove(&format!("level{key}"));
                self.draft.fields.retain(|k, _| {
                    !k.starts_with("mode")
                        && !k.starts_with("lb-notify")
                        && !k.starts_with("lb-welcome")
                });
                if self.draft.keymap.is_some()
                    || self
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
}
