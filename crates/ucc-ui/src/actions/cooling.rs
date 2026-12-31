// SPDX-License-Identifier: GPL-3.0-or-later
use super::Dispatch;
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
    let flag = arg == "1";
    match k {
        "fan-preview" | "fan-other" => {
            vm.fan_catalog().find(|f| f["id"] == arg)?;
            if k == "fan-preview" {
                vm.fan_preview = arg.into()
            } else {
                vm.fan_other = arg.into()
            }
        }
        "sync-fans" => vm.sync_curves()?,
        "fan" => {
            vm.linked_fans = false;
            if vm.draft.dirty.contains(&2) {
                vm.message = Some(Protect);
                return None;
            }
            vm.curve_drag = None;
            *call = Some(Call::Fan(arg.into()));
            route.1 = 0;
        }
        "cycle-fan-preset" => {
            if vm.draft.dirty.contains(&2) {
                vm.message = Some(Protect);
                return None;
            }
            let names: Vec<String> = vm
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
            let cur = vm
                .draft
                .fans
                .as_ref()
                .map(|f| f.name.as_str())
                .unwrap_or_default();
            let i = names
                .iter()
                .position(|n| n == cur)
                .map_or(0, |i| (i + 1) % names.len());
            vm.curve_drag = None;
            *call = Some(Call::Fan(names[i].clone()));
        }
        "channel" => {
            vm.channel = num()?.min(3);
            vm.selected = 0;
            vm.curve_selected = None;
            vm.curve_drag = None;
        }
        "point" | "step" => {
            let points = vm.points();
            if points.is_empty() {
                return None;
            }
            match arg {
                "prev" => {
                    vm.curve_selected = Some(match vm.curve_selected {
                        Some(i) => i.min(points.len() - 1).saturating_sub(1),
                        None => points.len() - 1,
                    });
                }
                "next" => {
                    vm.curve_selected = Some(match vm.curve_selected {
                        Some(i) => (i.min(points.len() - 1) + 1).min(points.len() - 1),
                        None => 0,
                    });
                }
                _ => {
                    let idx = vm.curve_selected.map(|i| i.min(points.len() - 1))?;
                    let speed = points[idx].1;
                    match arg {
                        "inc" => vm.set_point(idx, speed.saturating_add(1)),
                        "dec" => {
                            let min_s = vm.fans_min_speed();
                            let dec = if vm.channel < 2
                                && vm.fans_off_available()
                                && min_s > 0
                                && speed <= min_s
                            {
                                0
                            } else {
                                speed.saturating_sub(1)
                            };
                            vm.set_point(idx, dec);
                        }
                        _ => vm.set_point(idx, PUMPS.get(num()?)?.speed_level()),
                    }
                }
            }
        }
        "curve-begin" => vm.curve_drag = vm.draft.fans.clone(),
        "curve-end" => vm.curve_drag = None,
        "curve-undo" => {
            if !vm.undo_curve() {
                return None;
            }
        }
        "curve-redo" => {
            if !vm.redo_curve() {
                return None;
            }
        }
        "curve-wheel" => {
            let mut parts = arg.split(':');
            let point_idx = parts.next()?.parse::<i32>().ok()?;
            let dir = parts.next()?.parse::<i32>().ok()?;
            let ctrl = parts.next() == Some("1");
            vm.wheel_curve(point_idx, dir, ctrl);
        }
        "curve-add-prompt" => {
            let mut parts = arg.split(':');
            let frac_x = parts.next()?.parse::<f32>().ok()?;
            let plot_x = parts.next()?.parse::<f32>().ok()?;
            let plot_y = parts.next()?.parse::<f32>().ok()?;
            let plot_w = parts.next()?.parse::<f32>().ok()?;
            let plot_h = parts.next()?.parse::<f32>().ok()?;
            if !vm.prompt_add_curve_point(frac_x, plot_x, plot_y, plot_w, plot_h) {
                return None;
            }
        }
        "curve-del-prompt" => {
            let mut parts = arg.split(':');
            let point_idx = parts.next()?.parse::<usize>().ok()?;
            let anchor_x = parts.next()?.parse::<f32>().ok()?;
            let anchor_y = parts.next()?.parse::<f32>().ok()?;
            if !vm.prompt_delete_curve_point(point_idx, anchor_x, anchor_y) {
                if vm.online && matches!(vm.route, Route(2, 0 | 2)) && vm.draft.fans.is_some() {
                    let points = vm.points();
                    let protected = if vm.channel == 3 {
                        points.len() <= 1
                    } else {
                        points.len() <= 2 || point_idx == 0 || point_idx + 1 >= points.len()
                    };
                    if protected && point_idx < points.len() {
                        vm.message = Some(CurveEndpointProtected);
                    }
                }
                return None;
            }
        }
        "curve-prompt-confirm" => {
            if !vm.confirm_curve_point() {
                return None;
            }
        }
        "curve-prompt-cancel" => {
            vm.cancel_curve_point();
        }
        "set-fan-base" => vm.new_fan_base = arg.to_string(),
        "create-fan" => {
            let name = vm.draft.value("new-fan-name").trim().to_string();
            if name.is_empty() {
                return None;
            }
            let source = vm.fan_base()?;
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
            vm.draft.fields.remove("new-fan-name");
            *call = Some(Call::SaveFan(fresh_id(), name, json));
        }
        "delete-fan" => vm.ask_removal(true, arg)?,
        "undo-removal" => vm.remove_or_restore(true, call)?,
        "restore-builtin-fans" => vm.pref.hidden_builtin_fan_profiles.clear(),
        "toggle-changes" => vm.changes_open = !vm.changes_open,
        "jump-light" | "discard-light" => {
            let (tab, mode) = arg.split_once('-')?;
            let tab = tab.parse::<usize>().ok()?;
            let mode = mode.parse::<usize>().ok()?;
            if tab > 2 || mode > 2 || (tab != 1 && mode != 0) {
                return None;
            }
            if k == "jump-light" {
                vm.change(Route(4, tab));
                vm.selected = mode;
                return Some(Dispatch::Done);
            }
            vm.draft.fields.remove(&format!("rgb{arg}"));
            vm.draft.fields.remove(&format!("level{arg}"));
            vm.draft.fields.remove(&format!("mode{arg}"));
            if tab == 1 {
                vm.draft.fields.remove("lb-notify1");
                vm.draft.fields.remove("lb-welcome1");
            } else if tab == 2 {
                vm.draft.fields.remove("lb-notify2");
                vm.draft.fields.remove("lb-welcome2");
            }
            if tab == 0 {
                keyboard::reset(vm);
            }
            if !keyboard::has_light_draft(vm) {
                vm.draft.dirty.remove(&4);
            }
        }
        "discard-hub" => {
            let h = num()?;
            if h == 4 {
                vm.clear_lighting()
            } else {
                if h == 2 {
                    vm.curve_drag = None;
                    vm.draft.fields.remove("save-fan-name");
                }
                vm.restore(h)
            }
            if vm.draft.dirty.is_empty() {
                vm.changes_open = false;
            }
        }
        "discard-all" => {
            for h in [1usize, 2, 3, 4] {
                if vm.draft.dirty.contains(&h) {
                    if h == 4 {
                        vm.clear_lighting()
                    } else {
                        if h == 2 {
                            vm.curve_drag = None;
                            vm.draft.fields.remove("save-fan-name");
                        }
                        vm.restore(h)
                    }
                }
            }
            vm.changes_open = false;
        }
        "apply-fan" => *call = Some(vm.cooling_call(false)?),
        "save-fan" => {
            let c = vm.cooling_call(true)?;
            vm.draft.fields.remove("save-fan-name");
            *call = Some(c);
        }
        "revert" => {
            vm.curve_drag = None;
            vm.draft.fields.remove("save-fan-name");
            *call = Some(Call::Read("RevertFanProfiles"));
        }
        "ble" => {
            *call = Some(Call::Switch(
                "EnableWaterCooler",
                "enable",
                !vm.get("IsWaterCoolerEnabled").as_bool()?,
            ))
        }
        "ble-auto" => {
            let cur = vm.get("IsWaterCoolerAutoControlEnabled").as_bool()?;
            let target = if arg.is_empty() { !cur } else { flag };
            if target != cur {
                *call = Some(Call::Switch("SetWaterCoolerAutoControl", "enabled", target))
            } else {
                return Some(Dispatch::Done);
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
            if vm.route != Route(2, 2)
                || !vm.online
                || vm.get("IsWaterCoolerAutoControlEnabled") != false
            {
                return None;
            }
            vm.queued_water_speed = Some(num().filter(|n| *n <= 100)? as i32);
            *call = vm.take_water_request();
        }
        "wc-led-mode" => vm.wc_led_mode = num()?.min(3),
        "wc-led-r" | "wc-led-g" | "wc-led-b" => {
            let channel = match k {
                "wc-led-r" => 0,
                "wc-led-g" => 1,
                _ => 2,
            };
            vm.wc_led_rgb[channel] = num()?.min(255) as u8;
        }
        "wc-led-apply" => {
            if !vm.online || vm.get("GetWaterCoolerSupported") != true {
                return None;
            }
            *call = Some(Call::WcLed(
                i32::from(vm.wc_led_rgb[0]),
                i32::from(vm.wc_led_rgb[1]),
                i32::from(vm.wc_led_rgb[2]),
                vm.wc_led_mode as i32,
            ));
        }
        "wc-led-off" => {
            if !vm.online || vm.get("GetWaterCoolerSupported") != true {
                return None;
            }
            *call = Some(Call::Read("TurnOffWaterCoolerLED"));
        }
        _ => return Some(Dispatch::Skip),
    }
    Some(Dispatch::Handled)
}

#[cfg(test)]
mod p0p1_cooling_tests {
    use super::*;
    use ucc_core::{FanPoint, FanProfile, PumpPoint};

    fn test_vm() -> Vm {
        let mut vm = Vm::new(Default::default());
        vm.online = true;
        vm.route = Route(2, 0);
        vm.channel = 0;
        let mut f = FanProfile::new("quiet", "Quiet");
        f.table_cpu = vec![
            FanPoint::new(20, 0),
            FanPoint::new(40, 20),
            FanPoint::new(60, 40),
            FanPoint::new(80, 80),
            FanPoint::new(90, 100),
            FanPoint::new(100, 100),
        ];
        f.table_gpu = f.table_cpu.clone();
        f.table_water_cooler_fan = f.table_cpu.clone();
        f.table_pump = vec![PumpPoint::new(20, 0), PumpPoint::new(80, 3)];
        vm.draft.fans = Some(f.clone());
        vm.draft.original_fans = Some(f);
        vm.data.insert(
            "GetFanProfileNames",
            json!([
                {"id": "quiet", "name": "Quiet"},
                {"id": "silent", "name": "Silent"}
            ]),
        );
        vm.new_fan_base = "quiet".into();
        vm
    }

    #[test]
    fn p0_01_curve_end_clears_drag_and_subsequent_edits_persist() {
        let mut vm = test_vm();
        let initial = vm.points();

        // Simulate pointer drag on knot 2 (60 °C: 40% -> 55% -> 70%).
        assert!(vm.command("curve-begin").is_none());
        assert!(vm.curve_drag.is_some());
        vm.edit_curve(2, false, 0.0, 0.55);
        vm.edit_curve(2, false, 0.0, 0.70);
        assert_eq!(vm.points()[2].1, 70);
        assert_eq!(vm.curve_undo.len(), 1);

        // Ending the drag MUST clear curve_drag.
        vm.command("curve-end");
        assert!(vm.curve_drag.is_none());

        // Subsequent non-drag edit (+1% via step:inc) MUST start from 70%, NOT revert to 40%.
        vm.curve_selected = Some(2);
        vm.command("step:inc");
        assert_eq!(vm.points()[2].1, 71);
        assert_eq!(vm.curve_undo.len(), 2);

        // Undo step 1 -> back to post-drag state (70%).
        vm.command("curve-undo");
        assert_eq!(vm.points()[2].1, 70);

        // Undo step 2 -> back to initial pre-drag state (40%).
        vm.command("curve-undo");
        assert_eq!(vm.points(), initial);

        // Redo both -> back to 71%.
        vm.command("curve-redo");
        assert_eq!(vm.points()[2].1, 70);
        vm.command("curve-redo");
        assert_eq!(vm.points()[2].1, 71);

        // Wheel edit after curve-end also preserves curve instead of reverting.
        vm.command("curve-wheel:2:1:0");
        assert_eq!(vm.points()[2].1, 72);
    }

    #[test]
    fn p0_01_channel_preset_revert_discard_clear_curve_drag() {
        let mut vm = test_vm();

        vm.command("curve-begin");
        assert!(vm.curve_drag.is_some());
        vm.command("channel:1");
        assert!(vm.curve_drag.is_none());

        vm.command("curve-begin");
        assert!(vm.curve_drag.is_some());
        vm.command("revert");
        assert!(vm.curve_drag.is_none());

        vm.command("curve-begin");
        assert!(vm.curve_drag.is_some());
        vm.command("fan:silent");
        assert!(vm.curve_drag.is_none());

        vm.command("curve-begin");
        assert!(vm.curve_drag.is_some());
        vm.command("discard-hub:2");
        assert!(vm.curve_drag.is_none());
    }

    #[test]
    fn p1_33_new_fan_name_and_save_fan_name_are_isolated() {
        let mut vm = test_vm();

        // Residual draft text on Tab 1 must NOT hijack toolbar Save.
        vm.draft
            .fields
            .insert("new-fan-name".into(), "Residual Tab1".into());
        assert!(matches!(
            vm.command("save-fan"),
            Some(Call::SaveFan(_, name, _)) if name == "Quiet Custom"
        ));
        assert_eq!(vm.draft.value("new-fan-name"), "Residual Tab1");

        // Toolbar Save uses save-fan-name and clears only save-fan-name.
        vm.draft
            .fields
            .insert("save-fan-name".into(), "Toolbar Save".into());
        assert!(matches!(
            vm.command("save-fan"),
            Some(Call::SaveFan(_, name, _)) if name == "Toolbar Save"
        ));
        assert!(vm.draft.value("save-fan-name").is_empty());
        assert_eq!(vm.draft.value("new-fan-name"), "Residual Tab1");

        // Tab 1 Create uses new-fan-name and clears only new-fan-name.
        vm.draft
            .fields
            .insert("save-fan-name".into(), "Keep Toolbar".into());
        assert!(matches!(
            vm.command("create-fan"),
            Some(Call::SaveFan(_, name, _)) if name == "Residual Tab1"
        ));
        assert!(vm.draft.value("new-fan-name").is_empty());
        assert_eq!(vm.draft.value("save-fan-name"), "Keep Toolbar");
    }

    #[test]
    fn p1_32_33_34_slint_contracts() {
        let cooling = include_str!("../../ui/pages/cooling.slint");
        assert!(cooling.contains("root.width < 820px"));
        assert!(cooling.contains("save-fan-name"));
        assert!(!cooling.contains("root.edit(\"fan-name\""));

        let presets = include_str!("../../ui/pages/cooling/presets_tab.slint");
        assert!(presets.contains("root.edit(\"new-fan-name\""));
        assert!(!presets.contains("root.edit(\"fan-name\""));

        let wc = include_str!("../../ui/pages/cooling/water_cooler_tab.slint");
        assert!(wc.contains("root.wc-manual-level == 0 ? root.t.off"));
        assert!(wc.contains("\"7 V\""));
        assert!(wc.contains("\"8 V\""));
        assert!(wc.contains("\"11 V\""));
    }
}
