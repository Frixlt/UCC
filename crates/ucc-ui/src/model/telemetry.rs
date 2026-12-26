// SPDX-License-Identifier: GPL-3.0-or-later
use super::{array, Vm, FAN_ALPHA};
use crate::{
    ipc::{sleeping, Route, Update},
    settings::PowerSource,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use ucc_core::FanProfile;
use ucc_i18n::Message as M;

impl Vm {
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
            Route(0, _) | Route(9, 0) => Some(2000),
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
        if changed {
            self.history_revision = self.history_revision.wrapping_add(1);
        }
        changed
    }

    /// Returns true if the chart history changed, including a late or corrected sample.
    pub fn apply(&mut self, mut u: Update) -> bool {
        let mut chart_changed = false;
        self.pending = false;
        self.pending_water_speed = None;
        self.online = u.connected;
        if !self.online {
            self.queued_water_speed = None;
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
            _ if !u.connected => match u.data.get("fallback").and_then(Value::as_bool) {
                Some(true) => PowerSource::Battery,
                Some(false) => PowerSource::Ac,
                None => PowerSource::Unknown,
            },
            _ => PowerSource::Unknown,
        };
        if self.power == PowerSource::Ac {
            self.respawn_count = 0;
        }
        if prev_power != PowerSource::Battery
            && self.power == PowerSource::Battery
            && self.active_renderer == "dGPU"
            && self.pref.renderer_battery_eco
        {
            self.renderer_restart_dismissed = false;
        }
        if !u.connected {
            self.data.clear();
            self.fan_history = Default::default();
            self.cpu_loads.clear();
            self.cpu_avg_load = None;
            self.cpu_load_time = 0;
            self.battery_history.clear();
            self.igpu_history.clear();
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
        if self.route == Route(0, 0) {
            if let Some(temp) = u
                .data
                .get("GetIGpuInfoValuesJSON")
                .and_then(|gpu| gpu["temp"].as_f64())
                .filter(|x| *x >= 0.)
            {
                self.igpu_history.push_back(temp);
                if self.igpu_history.len() > 40 {
                    self.igpu_history.pop_front();
                }
            } else {
                self.igpu_history.clear();
            }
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
                    if !u.restored && self.draft.revision == u.version {
                        let hub = match n.as_str() {
                            "SaveCustomProfile" | "UpdateCustomProfile" => 1,
                            "SaveCustomFanProfile" | "ApplyFanProfiles" => 2,
                            "SetPowerDeviceSettingsJSON" => 3,
                            "SetKeyboardBacklightStatesJSON" | "SetLightbarSettingsJSON" => 4,
                            _ => 0,
                        };
                        if hub == 2 {
                            self.draft.original_fans = self.draft.fans.clone();
                        }
                        if let Some(profile) = u.saved_profile.take() {
                            self.draft.load_profile(profile);
                        }
                        if n == "SaveCustomKeyboardProfile" {
                            self.draft.fields.remove("led-name");
                        }
                        if let Some(key) = u.light_form.take() {
                            if key == "0-0" {
                                crate::keyboard::reset(self)
                            }
                            self.draft.fields.remove(&format!("rgb{key}"));
                            self.draft.fields.remove(&format!("level{key}"));
                        }
                        if hub != 0
                            && (hub != 4
                                || self.draft.keymap.is_none()
                                    && !self
                                        .draft
                                        .fields
                                        .keys()
                                        .any(|k| k.starts_with("rgb") || k.starts_with("level")))
                        {
                            self.draft.dirty.remove(&hub);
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
                    }
                    if n == "ApplyFanProfiles" {
                        // Sync fan_boost if triggered via home boost
                    } else if n == "RevertFanProfiles" {
                        self.fan_boost = false;
                    }
                    self.events.push_front(n);
                }
                Err(e) => {
                    self.failure = e.chars().take(100).collect();
                    self.message = Some(M::Failed);
                    self.events.push_front(self.failure.clone());
                    self.has_unread = true;
                }
            }
            self.events.truncate(50);
        }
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
                chart_changed = self.merge_history(rows, sleeping(&u.data));
            }
        }
        self.data.append(&mut u.data);
        if let Some(item) = u.removed {
            self.after_removal(item);
        }
        if cooling_sample {
            self.record_fans();
            chart_changed = true;
        }
        if self.draft.profile.is_none() && !self.draft.dirty.contains(&1) {
            self.restore(1)
        }
        if self.draft.fans.is_none() && !self.draft.dirty.contains(&2) {
            self.restore(2)
        }
        if !self.draft.dirty.contains(&3) {
            self.restore(3)
        }
        chart_changed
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
}
