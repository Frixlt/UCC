// SPDX-License-Identifier: GPL-3.0-or-later
use super::{io, Dispatch};
use crate::{
    ipc::{Call, Route},
    keyboard,
    model::*,
    view,
};
use serde_json::json;
use ucc_i18n::Message::*;

pub(super) fn handle(
    vm: &mut Vm,
    _cmd: &str,
    k: &str,
    arg: &str,
    call: &mut Option<Call>,
    route: &mut Route,
) -> Dispatch {
    match handle_inner(vm, k, arg, call, route) {
        Some(d) => d,
        None => Dispatch::Invalid,
    }
}

fn handle_inner(
    vm: &mut Vm,
    k: &str,
    arg: &str,
    call: &mut Option<Call>,
    route: &mut Route,
) -> Option<Dispatch> {
    let num = || arg.parse::<usize>().ok();
    let idx = || arg.split_once(':');
    let hub = vm.route.0;
    let flag = arg == "1";
    match k {
        "overview-gpu" if vm.route == Route(0, 0) => vm.show_igpu = !vm.show_igpu,
        "search" => {
            vm.search_index = 0;
            if vm.search.is_some() {
                vm.search = None
            } else {
                vm.search = Some(String::new())
            }
            vm.recorder = false;
            return Some(Dispatch::Done);
        }
        "search-group" => {
            vm.search_index = 0;
            vm.search_group = num()?.min(4);
            return Some(Dispatch::Done);
        }
        "search-step" if vm.search.is_some() => {
            let len = view::results(vm).len().max(1);
            vm.search_index = (vm.search_index + if arg == "up" { len - 1 } else { 1 }) % len;
        }
        "result" | "first" => {
            let (dest, m) = *view::results(vm).get(num().unwrap_or(vm.search_index))?;
            vm.lab.open = false;
            vm.change(dest);
            vm.highlight = m == Lang;
            return Some(Dispatch::Done);
        }
        "language" => {
            vm.change(Route(6, 0));
            vm.highlight = true;
            return Some(Dispatch::Done);
        }
        "about" => {
            vm.change(Route(7, 1));
            return Some(Dispatch::Done);
        }
        "about-tab" => {
            vm.about_tab = num()?.min(3);
            return Some(Dispatch::Done);
        }
        "about-doc" => {
            if vm.about_doc_open == arg {
                vm.about_doc_open.clear();
            } else {
                vm.about_doc_open = arg.to_string();
            }
            return Some(Dispatch::Done);
        }
        "events-clear" => {
            vm.events.clear();
            vm.event_filter = 0;
            vm.has_unread = false;
            return Some(Dispatch::Done);
        }
        "event-dismiss" => {
            let id = arg.parse::<u64>().ok()?;
            vm.events.retain(|e| e.id != id);
            if vm.events.is_empty() {
                vm.event_filter = 0;
                vm.has_unread = false;
            }
            return Some(Dispatch::Done);
        }
        "event-filter" => {
            vm.event_filter = num()?.min(3);
            return Some(Dispatch::Done);
        }
        "back" => {
            if vm.search.is_some() {
                vm.search = None;
                return Some(Dispatch::Done);
            }
            let dest = vm.previous_route;
            vm.change(dest);
            return Some(Dispatch::Done);
        }
        "hub" => {
            let target = num()?;
            if target != hub {
                *route = Route(target, *vm.last_tab.get(target)?);
            }
            vm.search = None;
        }
        "tab" => route.1 = num()?,
        "jump" => {
            let (a, b) = idx()?;
            *route = Route(a.parse().ok()?, b.parse().ok()?);
            vm.search = None;
        }
        "gpu-profile" => {
            if vm.draft.dirty.contains(&1) {
                vm.message = Some(Protect);
                return Some(Dispatch::Done);
            }
            let active = serde_json::from_value(vm.get("GetActiveProfileJSON").clone()).ok()?;
            vm.draft.load_profile(active);
            vm.pro = true;
            vm.editor_subtab = 0;
            *route = Route(1, 0);
        }
        "jump-policy" => {
            *route = Route(1, 0);
            vm.editor_subtab = 1;
        }
        "discard-policy" => vm.restore(3),
        "nav" => vm.pref.rail = flag,
        "home" => vm.pref.modular = flag,
        "theme" => {
            let idx = num()?;
            if idx == 4 {
                vm.pref.theme_auto = true;
            } else if idx <= 3 {
                vm.pref.theme_auto = false;
                vm.pref.theme = idx as i32;
            } else {
                return None;
            }
        }
        "theme-toggle" => {
            if vm.pref.theme_auto {
                vm.pref.theme_auto = false;
                vm.pref.theme = 0;
            } else if vm.pref.theme == 0 || vm.pref.theme == 2 {
                vm.pref.theme = 1;
            } else {
                vm.pref.theme_auto = true;
            }
        }
        "renderer" => {
            vm.pref.renderer_mode = num()?.min(2) as i32;
            vm.renderer_restart_dismissed = false;
            if vm.pending_renderer_restart().is_some() {
                vm.message = Some(RenderRestartNeeded);
            }
        }
        "renderer-battery" => {
            vm.pref.renderer_battery_eco = !vm.pref.renderer_battery_eco;
            vm.renderer_restart_dismissed = false;
            if vm.pending_renderer_restart().is_some() {
                vm.message = Some(RenderRestartNeeded);
            }
        }
        "dismiss-renderer-restart" => vm.renderer_restart_dismissed = true,
        "restart-ui" => {}
        "opaque" => {
            vm.pref.opaque = !flag;
            vm.pref.blur_mode = if vm.pref.opaque { 2 } else { 0 };
        }
        "blur" => {
            let m = num()?.min(2) as i32;
            vm.pref.blur_mode = m;
            vm.pref.opaque = m == 2;
        }
        "density" => vm.pref.density = num()?.min(3) as i32,
        "tint" => vm.pref.tint = num()?.min(2) as i32,
        "linked-side" => vm.pref.linked_side = !vm.pref.linked_side,
        "motion" => vm.pref.motion = num()?.min(2) as i32,
        "motion-battery" => vm.pref.motion_battery_save = !vm.pref.motion_battery_save,
        "lang" => vm.pref.english = flag,
        "side" => {
            vm.pref.linked_side = false;
            vm.pref.side = num()?.clamp(55, 100) as i32;
        }
        "window" => vm.pref.window = num()?.clamp(60, 100) as i32,
        "interval" => vm.pref.interval = num()?.min(4),
        "fast" => vm.pref.fast = !vm.pref.fast,
        "history" => vm.horizon = arg.parse().ok().filter(|n| matches!(n, 1 | 5 | 15 | 30))?,
        "pause" => vm.paused = !vm.paused,
        "metric" => vm.metric = num()?.min(4),
        "monitor-mode" => vm.monitor_mode = num()?.min(2),
        "monitor-series" => {
            let id = num()?;
            if !vm.hidden_series.insert(id) {
                vm.hidden_series.remove(&id);
            }
        }
        "monitor-all" => vm.hidden_series.clear(),
        "monitor-none" => vm.hidden_series = (0..=10).collect(),
        "thread-pick" => {
            let id = num()?;
            vm.monitor_mode = 2;
            if !vm.selected_threads.insert(id) {
                vm.selected_threads.remove(&id);
            }
        }
        "thread-group" => {
            let group = num()?.min(3);
            let ids: Vec<usize> = array(vm.get("GetCpuTopologyJSON"))
                .iter()
                .filter(|c| match group {
                    0 => matches!(c["type"].as_str(), Some("P" | "E")),
                    1 => c["type"].as_str() == Some("P"),
                    2 => c["type"].as_str() == Some("E"),
                    _ => false,
                })
                .filter_map(|c| c["id"].as_u64().and_then(|v| usize::try_from(v).ok()))
                .collect();
            vm.selected_threads.clear();
            vm.selected_threads.extend(ids);
            vm.monitor_mode = 2;
        }
        "home-edit" => vm.home_editing = !vm.home_editing,
        "edit-home-from-settings" => {
            *route = Route(0, 0);
            vm.home_editing = true;
        }
        "home-toggle" => {
            vm.pref.normalize_home();
            let id = num()?;
            if id < crate::settings::HOME_MODULE_COUNT {
                vm.pref.home_modules[id] = !vm.pref.home_modules[id];
            } else {
                return None;
            }
        }
        "home-size" => {
            let (id, size) = idx()?;
            let id = id.parse::<usize>().ok()?;
            let size = size.parse::<u8>().ok().filter(|n| (1..=3).contains(n))?;
            *vm.pref.home_sizes.get_mut(id)? = size;
        }
        "home-move" => {
            vm.pref.normalize_home();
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
            if to >= vm.pref.home_order.len() {
                return None;
            }
            let id = vm.pref.home_order.remove(pos);
            vm.pref.home_order.insert(to, id);
        }
        "undo-home" => {
            let previous = vm.undo_home.take()?;
            vm.pref.home_order = previous.order;
            vm.pref.home_modules = previous.visible;
            vm.pref.home_sizes = previous.sizes;
        }
        "home-reset" => {
            vm.undo_home = Some(crate::settings::HomeLayout {
                visible: vm.pref.home_modules.clone(),
                order: vm.pref.home_order.clone(),
                sizes: vm.pref.home_sizes,
            });
            vm.message = Some(Done);
            vm.pref.home_modules = crate::settings::default_home_modules();
            vm.pref.home_order = crate::settings::default_home_order();
            vm.pref.home_sizes.fill(1);
        }
        "home-boost" => {
            if vm.fan_boost {
                vm.fan_boost = false;
                *call = Some(Call::Read("RevertFanProfiles"));
            } else {
                let f = vm.draft.fans.as_ref().cloned().or_else(|| {
                    serde_json::from_value::<ucc_core::UccProfile>(
                        vm.get("GetActiveProfileJSON").clone(),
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
                vm.fan_boost = true;
                *call = Some(Call::Text("ApplyFanProfiles", "fanProfilesJson", json));
            }
        }
        "home-rgb" => {
            let zones = keyboard::count(vm);
            if zones == 0 {
                return None;
            }
            let currently_on = array(
                vm.get("GetKeyboardBacklightStatesJSON")
                    .get("states")
                    .unwrap_or(vm.get("GetKeyboardBacklightStatesJSON")),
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
                serde_json::from_value(vm.get("GetActiveProfileJSON").clone()).ok()?;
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
        "record" => vm.recorder = !vm.recorder,
        "default-key" => {
            vm.recorder = false;
            vm.pref.shortcut = crate::settings::Preferences::default().shortcut
        }
        "import-qt" => {
            if !vm.pref.import_qt(&io::read_file(vm.draft.value("qt"))?) {
                return None;
            }
            vm.message = Some(Done)
        }
        "refresh" => {}
        _ => return Some(Dispatch::Skip),
    }
    Some(Dispatch::Handled)
}
