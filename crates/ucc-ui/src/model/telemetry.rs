// SPDX-License-Identifier: GPL-3.0-or-later
use super::{array, EventSeverity, NotificationEvent, Vm, FAN_ALPHA};
use crate::{
    ipc::{sleeping, Route, Update},
    settings::PowerSource,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use ucc_core::FanProfile;
use ucc_i18n::Message as M;

impl Vm {
    pub fn profile_warning(&self) -> Option<M> {
        if !self.online {
            return None;
        }
        if self.get("GetDiagnosticsJSON")["durability_unknown"] == true {
            Some(M::ProfileJournalBlocked)
        } else if self.get("GetActiveProfileJSON")["id"] == "unapplied" {
            Some(M::ProfileNotApplied)
        } else {
            None
        }
    }

    pub fn push_event(
        &mut self,
        severity: EventSeverity,
        source: impl Into<String>,
        title: impl Into<String>,
        detail: impl Into<String>,
        mark_unread: bool,
    ) {
        let source = source.into();
        let title = title.into();
        let detail = detail.into();
        if let Some(front) = self.events.front_mut() {
            if front.severity == severity
                && front.source == source
                && front.title == title
                && front.detail == detail
            {
                front.count = front.count.saturating_add(1);
                if mark_unread {
                    self.has_unread |= self.route != Route(8, 0);
                }
                return;
            }
        }
        let id = self.event_next_id;
        self.event_next_id = self.event_next_id.saturating_add(1);
        self.events.push_front(NotificationEvent {
            id,
            severity,
            source,
            title,
            detail,
            count: 1,
        });
        self.events.truncate(50);
        if mark_unread {
            self.has_unread |= self.route != Route(8, 0);
        }
    }

    fn diagnostic_event(&mut self, msg: M) {
        let en = self.pref.english;
        let (severity, source) = match msg {
            M::DriverHealthError | M::DiagReadError => (
                EventSeverity::Error,
                if en {
                    "Diagnostics"
                } else {
                    "Диагностика"
                },
            ),
            M::PowerdDsmError => (EventSeverity::Error, if en { "Power" } else { "Питание" }),
            M::ProfileJournalBlocked | M::ProfileNotApplied => (
                EventSeverity::Warning,
                if en { "Profiles" } else { "Профили" },
            ),
            M::ProfileJournalReady => (
                EventSeverity::Success,
                if en { "Profiles" } else { "Профили" },
            ),
            _ => (EventSeverity::Info, "uccd"),
        };
        let title = self.t(msg).to_owned();
        self.push_event(severity, source, title, "", true);
    }

    fn describe_command_event(
        &self,
        method: &str,
    ) -> Option<(EventSeverity, &'static str, &'static str, String)> {
        let en = self.pref.english;
        let (sev, src, title, detail) = match method {
            "GetFanProfile" => return None,
            "SetLightbarSettingsJSON"
            | "SetLightbarBatteryStateJSON"
            | "SetLightbarPowerLimitPercent" => (
                EventSeverity::Success,
                if en { "Lighting" } else { "Подсветка" },
                if en {
                    "Lightbar and logo settings applied"
                } else {
                    "Настройки световой панели и логотипа применены"
                },
                String::new(),
            ),
            "SetKeyboardBacklightStatesJSON" => (
                EventSeverity::Success,
                if en { "Lighting" } else { "Подсветка" },
                if en {
                    "Keyboard backlight applied"
                } else {
                    "Подсветка клавиатуры применена"
                },
                String::new(),
            ),
            "SaveHardwareBootLightingJSON" => (
                EventSeverity::Success,
                if en { "Lighting" } else { "Подсветка" },
                if en {
                    "Boot animation saved to controller Flash"
                } else {
                    "Анимация включения сохранена в память контроллера"
                },
                String::new(),
            ),
            "GetHardwareBootLightingJSON" => (
                EventSeverity::Info,
                if en { "Lighting" } else { "Подсветка" },
                if en {
                    "Controller lighting state read (0x88)"
                } else {
                    "Считано состояние контроллера (0x88)"
                },
                String::new(),
            ),
            "SaveCustomKeyboardProfile" => (
                EventSeverity::Success,
                if en { "Lighting" } else { "Подсветка" },
                if en {
                    "Lighting profile saved"
                } else {
                    "Профиль подсветки сохранён"
                },
                String::new(),
            ),
            "DeleteCustomKeyboardProfile" => (
                EventSeverity::Info,
                if en { "Lighting" } else { "Подсветка" },
                if en {
                    "Lighting profile deleted"
                } else {
                    "Профиль подсветки удалён"
                },
                String::new(),
            ),
            "TriggerLightbarNotification" => (
                EventSeverity::Info,
                if en { "Lighting" } else { "Подсветка" },
                if en {
                    "Lightbar notification test triggered"
                } else {
                    "Запущен тест уведомления подсветки"
                },
                String::new(),
            ),
            "SetActiveProfile" => (
                EventSeverity::Success,
                if en { "Profiles" } else { "Профили" },
                if en {
                    "Active performance profile updated"
                } else {
                    "Активный профиль производительности изменён"
                },
                String::new(),
            ),
            "SaveCustomProfile" | "UpdateCustomProfile" => (
                EventSeverity::Success,
                if en { "Profiles" } else { "Профили" },
                if en {
                    "Performance profile saved"
                } else {
                    "Профиль производительности сохранён"
                },
                String::new(),
            ),
            "DeleteCustomProfile" => (
                EventSeverity::Info,
                if en { "Profiles" } else { "Профили" },
                if en {
                    "Performance profile deleted"
                } else {
                    "Профиль производительности удалён"
                },
                String::new(),
            ),
            "ApplyFanProfiles" | "SaveCustomFanProfile" => (
                EventSeverity::Success,
                if en {
                    "Cooling"
                } else {
                    "Охлаждение"
                },
                if en {
                    "Fan profile applied"
                } else {
                    "Профиль вентиляторов применён"
                },
                String::new(),
            ),
            "RevertFanProfiles" => (
                EventSeverity::Info,
                if en {
                    "Cooling"
                } else {
                    "Охлаждение"
                },
                if en {
                    "Fans restored to automatic mode"
                } else {
                    "Вентиляторы возвращены в автоматический режим"
                },
                String::new(),
            ),
            "DeleteCustomFanProfile" => (
                EventSeverity::Info,
                if en {
                    "Cooling"
                } else {
                    "Охлаждение"
                },
                if en {
                    "Fan profile deleted"
                } else {
                    "Профиль вентиляторов удалён"
                },
                String::new(),
            ),
            "SetWaterCoolerFanSpeed"
            | "SetWaterCoolerAutoControl"
            | "SetWaterCoolerLEDColor"
            | "SetWaterCoolerPumpVoltage" => (
                EventSeverity::Success,
                if en { "Liquid cooling" } else { "СЖО" },
                if en {
                    "Liquid cooler settings updated"
                } else {
                    "Настройки водяного охлаждения обновлены"
                },
                String::new(),
            ),
            "SetPowerDeviceSettingsJSON" | "SetChargingProfile" | "SetChargingPriority" => (
                EventSeverity::Success,
                if en { "Power" } else { "Питание" },
                if en {
                    "Power and battery settings applied"
                } else {
                    "Настройки питания и батареи применены"
                },
                String::new(),
            ),
            "SetMuxBootMode" => (
                EventSeverity::Warning,
                if en { "Graphics" } else { "Графика" },
                if en {
                    "Display MUX mode changed — reboot required"
                } else {
                    "Режим MUX изменён — требуется перезагрузка"
                },
                String::new(),
            ),
            other => (
                EventSeverity::Info,
                "uccd",
                if en {
                    "Service action completed"
                } else {
                    "Операция службы выполнена"
                },
                other.to_owned(),
            ),
        };
        Some((sev, src, title, detail))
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
        let unhealthy = |health: &Value| {
            health["healthy"]
                .as_bool()
                .or_else(|| health["available"].as_bool())
                == Some(false)
        };
        if u.data.get("GetDriverHealthJSON").is_some_and(unhealthy)
            && !unhealthy(self.get("GetDriverHealthJSON"))
        {
            self.diagnostic_event(M::DriverHealthError);
        }
        let previous = self.profile_warning();
        let was_blocked = self.get("GetDiagnosticsJSON")["durability_unknown"] == true;
        let new_powerd_error = u.data.get("PowerdDsmError") == Some(&Value::Bool(true))
            && self.get("PowerdDsmError") != true;
        if u.failed.contains(&"GetDiagnosticsJSON") {
            if self.get("DiagReadError") != true {
                self.diagnostic_event(M::DiagReadError);
            }
            self.data.insert("DiagReadError", Value::Bool(true));
            // A transport failure does not resolve a known journal fault.
            u.failed.retain(|name| *name != "GetDiagnosticsJSON");
        } else if u.data.contains_key("GetDiagnosticsJSON") {
            self.data.remove("DiagReadError");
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
                                crate::keyboard::clear_staged(self)
                            }
                            self.draft.fields.remove(&format!("rgb{key}"));
                            self.draft.fields.remove(&format!("level{key}"));
                            self.draft.fields.remove(&format!("mode{key}"));
                            if key.starts_with("1-") {
                                self.draft.fields.remove("lb-notify1");
                                self.draft.fields.remove("lb-welcome1");
                            } else if key.starts_with("2-") {
                                self.draft.fields.remove("lb-notify2");
                                self.draft.fields.remove("lb-welcome2");
                            }
                        }
                        if hub != 0 && (hub != 4 || !crate::keyboard::has_light_draft(self)) {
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
                    if let Some((sev, src, title, detail)) = self.describe_command_event(&n) {
                        self.push_event(sev, src, title, detail, false);
                    }
                }
                Err(e) => {
                    let is_profile_reject = e == "SetActiveProfile";
                    self.failure = if is_profile_reject {
                        self.t(M::ProfileRejected).to_owned()
                    } else {
                        e.chars().take(160).collect()
                    };
                    self.message = Some(M::Failed);
                    let en = self.pref.english;
                    let (title, detail) = if is_profile_reject {
                        (self.failure.clone(), String::new())
                    } else {
                        (
                            if en {
                                "Command failed".to_owned()
                            } else {
                                "Ошибка выполнения команды".to_owned()
                            },
                            self.failure.clone(),
                        )
                    };
                    self.push_event(EventSeverity::Error, "uccd", title, detail, true);
                }
            }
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
        if new_powerd_error {
            self.diagnostic_event(M::PowerdDsmError);
        }
        if was_blocked && self.get("GetDiagnosticsJSON")["durability_unknown"] == false {
            self.diagnostic_event(M::ProfileJournalReady);
        }
        if let Some(warning) = self.profile_warning().filter(|w| Some(*w) != previous) {
            self.diagnostic_event(warning);
        }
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
