// SPDX-License-Identifier: GPL-3.0-or-later
use super::curves::{
    builtin_preset_curves, mini_curve_path, stepped_pump_path,
};
use super::helpers::{
    choice, choices, set_model,
};
use crate::model::*;
use serde_json::Value;
use slint::Color;
use ucc_i18n::Message::*;
use ucc_ui::{Choice, CoolPresetTileData, CurveKnot, Shell};

pub(super) fn update_cooling(ui: &Shell, v: &Vm) {
    let t = |m| v.t(m);
    let c = v.channel;
    let cur_key = v
        .draft
        .fans
        .as_ref()
        .map(|f| {
            if f.id != "draft" && !f.id.is_empty() {
                f.id.clone()
            } else {
                f.name.clone()
            }
        })
        .unwrap_or_default();
    let fan_name = if cur_key.is_empty() {
        "—"
    } else {
        let lbl = v.fan_label(&cur_key);
        if lbl.is_empty() {
            "—"
        } else {
            lbl
        }
    };
    ui.set_current_fan_name(fan_name.into());
    ui.set_new_fan_name(v.draft.value("fan-name").into());
    ui.set_temp_override_active(v.get("HasTemporaryFanCurves") == true);
    ui.set_cool_channel(c as i32);
    ui.set_can_curve_undo(!v.curve_undo.is_empty());
    ui.set_can_curve_redo(!v.curve_redo.is_empty());
    set_model(
        ui.get_channel_choices(),
        |m| ui.set_channel_choices(m),
        choices(&["CPU", "dGPU", t(CoolerShort)], "channel", c),
    );
    let fan_base = v.fan_base().and_then(|f| f["name"].as_str()).unwrap_or("—");
    let fan_base_choices: Vec<Choice> = v
        .fan_templates()
        .filter_map(|f| {
            let name = f["name"].as_str()?;
            Some(choice(
                name,
                format!("set-fan-base:{name}"),
                name == fan_base,
            ))
        })
        .collect();
    ui.set_fan_base_name(fan_base.into());
    set_model(
        ui.get_fan_base_choices(),
        |m| ui.set_fan_base_choices(m),
        fan_base_choices,
    );
    ui.set_fan_has_hidden_builtins(!v.pref.hidden_builtin_fan_profiles.is_empty());

    let cool_drop_choices: Vec<Choice> = v
        .fan_catalog()
        .filter_map(|f| {
            let name = f["name"].as_str()?;
            let id = f["id"].as_str().unwrap_or(name);
            Some(choice(name, format!("fan:{id}"), v.fan_same(f, &cur_key)))
        })
        .collect();
    set_model(
        ui.get_cool_preset_choices(),
        |m| ui.set_cool_preset_choices(m),
        cool_drop_choices,
    );

    // 3-column preset preview tiles
    let active_fan = v.get("GetActiveProfileJSON")["fan"]["fanProfile"]
        .as_str()
        .unwrap_or("");
    let all_profiles = array(v.get("GetProfilesJSON"));
    let cur_entry = v.fan_entry(&cur_key);
    let owners: Vec<String> = all_profiles
        .iter()
        .filter(|p| {
            p["fan"]["fanProfile"].as_str().is_some_and(|k| {
                k == cur_key || k == fan_name || cur_entry.is_some_and(|e| v.fan_same(e, k))
            })
        })
        .map(|p| string(&p["name"]))
        .collect();
    ui.set_assigned_profiles_text(owners.join(" · ").into());

    let custom_fans = array(v.get("GetCustomFanProfilesJSON"));
    let mut presets = Vec::new();
    for entry in v.visible_builtins() {
        let id = string(&entry["id"]);
        let name = string(&entry["name"]);
        let (cpu, gpu, wc) = builtin_preset_curves(&name);
        presets.push(CoolPresetTileData {
            id: id.into(),
            name: name.clone().into(),
            meta: format!(
                "{}{}",
                t(Builtin),
                if v.fan_same(entry, active_fan) {
                    format!(" · {}", t(Assigned))
                } else {
                    String::new()
                }
            )
            .into(),
            selected: v.fan_same(entry, &cur_key),
            builtin: true,
            path_cpu: mini_curve_path(&cpu).into(),
            path_gpu: mini_curve_path(&gpu).into(),
            path_wc: mini_curve_path(&wc).into(),
        });
    }
    for entry in custom_fans {
        let id = string(&entry["id"]);
        let name = string(&entry["name"]);
        let payload = &entry["json"];
        let decoded = payload
            .as_str()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
        let preview = |key: &str| {
            let points = array(&decoded.as_ref().unwrap_or(payload)[key]);
            points
                .iter()
                .filter_map(|pt| Some((pt["temp"].as_i64()?, pt["speed"].as_i64()?)))
                .enumerate()
                .map(|(i, (t, y))| {
                    format!(
                        "{}{} {}",
                        if i == 0 { 'M' } else { 'L' },
                        (t.clamp(20, 100) - 20) * 2,
                        100 - y.clamp(0, 100)
                    )
                })
                .collect::<String>()
                .into()
        };
        presets.push(CoolPresetTileData {
            id: id.into(),
            name: name.clone().into(),
            meta: format!(
                "{}{}",
                t(Custom),
                if v.fan_same(entry, active_fan) {
                    format!(" · {}", t(Assigned))
                } else {
                    String::new()
                }
            )
            .into(),
            selected: v.fan_same(entry, &cur_key),
            builtin: false,
            path_cpu: preview("tableCPU"),
            path_gpu: preview("tableGPU"),
            path_wc: preview("tableWaterCoolerFan"),
        });
    }
    ui.set_fan_sync(v.linked_fans);
    let at = |id: &str| presets.iter().position(|f| f.id == id);
    let current = at(&v.fan_preview);
    ui.set_fan_preview(current.map_or(-1, |i| i as i32));
    let other = at(&v.fan_other)
        .or_else(|| presets.iter().position(|f| f.selected))
        .unwrap_or_default();
    ui.set_fan_other(other as i32);
    let compare = presets
        .iter()
        .enumerate()
        .map(|(i, f)| choice(f.name.clone(), format!("fan-other:{}", f.id), i == other))
        .collect();
    set_model(ui.get_fan_compare(), |m| ui.set_fan_compare(m), compare);
    set_model(ui.get_cool_presets(), |m| ui.set_cool_presets(m), presets);

    // BLE Status & Controls
    let wc_sup = v.get("GetWaterCoolerSupported") == true;
    let wc_en = v.get("IsWaterCoolerEnabled") == true;
    let wc_auto = v.get("IsWaterCoolerAutoControlEnabled") == true;
    let manual_lvl = ui.get_wc_manual_level() as usize;
    ui.set_wc_supported(wc_sup);
    ui.set_wc_enabled(wc_en);
    ui.set_wc_auto(wc_auto);
    ui.set_wc_fan_val(
        v.queued_water_speed
            .or(v.pending_water_speed)
            .unwrap_or_else(|| {
                v.get("GetWaterCoolerFanSpeed")
                    .as_i64()
                    .unwrap_or(50)
                    .clamp(0, 100) as i32
            }),
    );
    let [wr, wg, wb] = v.wc_led_rgb;
    ui.set_wc_led_color(Color::from_rgb_u8(wr, wg, wb));
    ui.set_wc_led_r(i32::from(wr));
    ui.set_wc_led_g(i32::from(wg));
    ui.set_wc_led_b(i32::from(wb));
    set_model(
        ui.get_wc_led_mode_choices(),
        |m| ui.set_wc_led_mode_choices(m),
        choices(
            &["Static", "Breathe", "Colorful", "BreatheColor"],
            "wc-led-mode",
            v.wc_led_mode,
        ),
    );

    let levels = [t(Off), "7 V", "8 V", "11 V"];
    let points = v.points();
    if points.is_empty() {
        ui.set_curve_has_selected(false);
        set_model(ui.get_knots(), |m| ui.set_knots(m), vec![]);
        return;
    }

    let min_speed = v.fans_min_speed();
    let off_available = v.fans_off_available();
    let sel = v.curve_selected.map(|i| i.min(points.len() - 1));
    let val_label = |duty: u8| {
        if c == 3 {
            levels.get(duty as usize).unwrap_or(&"—").to_string()
        } else {
            format!("{duty}%")
        }
    };

    let curve_path = if c == 3 {
        stepped_pump_path(&points)
    } else {
        let mut p = String::new();
        let mut prev_y: Option<u8> = None;
        let mut prev_ay = 138.0f32;
        for (i, (x, y)) in points.iter().enumerate() {
            let tx = ((*x as f32) - 20.0) / 80.0;
            let ax = (tx * 800.0).clamp(0.0, 800.0);
            let ay = (138.0 - 134.0 * (*y as f32) / 100.0).clamp(2.0, 138.0);
            if i == 0 {
                p.push_str(&format!("M{ax:.1} {ay:.1}"));
            } else {
                if c < 2 && min_speed > 0 && prev_y == Some(0) && *y > 0 {
                    p.push_str(&format!("L{ax:.1} {prev_ay:.1}"));
                }
                p.push_str(&format!("L{ax:.1} {ay:.1}"));
            }
            prev_y = Some(*y);
            prev_ay = ay;
        }
        p
    };
    let sensor = v.curve_temperature();

    let denom = if c == 3 { 3.0 } else { 100.0 };
    let knots: Vec<CurveKnot> = points
        .iter()
        .enumerate()
        .map(|(i, (pt, py))| CurveKnot {
            x: (((*pt as f32) - 20.0) / 80.0).clamp(0.0, 1.0),
            y: (138.0 - 134.0 * (*py as f32) / denom).clamp(2.0, 138.0) / 140.0,
            selected: sel == Some(i),
        })
        .collect();

    let curve_title = if c == 3 { t(Pump) } else { t(Fans) };
    ui.set_curve_left(
        match sel {
            Some(i) => {
                let (temp, duty) = points[i];
                format!("{curve_title}: {temp} °C · {}", val_label(duty))
            }
            None => curve_title.to_string(),
        }
        .into(),
    );
    let sensor_label = match c {
        0 => "CPU",
        1 => "dGPU",
        _ => t(SensorMax),
    };
    ui.set_fans_min_speed(i32::from(min_speed));
    ui.set_fans_off_available(off_available);
    let reading = sensor.map_or_else(|| "—".into(), |temp| format!("{temp} °C"));
    let range = match c {
        0 | 1 => {
            if min_speed == 0 {
                t(AirRangeFull).to_string()
            } else if off_available {
                t(AirRangeOrZero).replace("{}", &min_speed.to_string())
            } else {
                t(AirRangeMin).replace("{}", &min_speed.to_string())
            }
        }
        2 => t(WaterRange).to_string(),
        _ => String::new(),
    };
    ui.set_curve_right(
        if range.is_empty() {
            format!("{sensor_label} {reading}")
        } else {
            format!("{range} · {sensor_label} {reading}")
        }
        .into(),
    );
    ui.set_sensor_temp(sensor.unwrap_or(-1));
    ui.set_curve_path(curve_path.into());

    let actual = v.fan_duty(c);
    let forecast = sensor
        .filter(|t| (20..=100).contains(t))
        .zip(actual)
        .zip(v.fan_history.get(c))
        .map(|((temp, duty), history)| {
            crate::forecast::project(
                &points,
                c == 2,
                min_speed,
                off_available,
                history,
                (temp as f32, duty as f32),
            )
        })
        .unwrap_or_default();
    let end = forecast.last().copied().or_else(|| {
        sensor.filter(|_| c < 3).map(|t| {
            (
                t as f32,
                crate::forecast::target(&points, t as f32, c == 2, min_speed, off_available),
            )
        })
    });
    ui.set_curve_forecast_path(crate::forecast::dashed_path(&forecast).into());
    ui.set_curve_target_temp(end.map_or(-1., |(t, _)| t));
    ui.set_curve_target_pct(end.map_or(-1., |(_, y)| y));
    let pct = |n: Option<i32>| n.map_or_else(|| "—".to_string(), |v| format!("{v}%"));
    ui.set_curve_actual_pct(actual.unwrap_or(-1));
    ui.set_curve_actual_label(if c == 3 {
        Default::default()
    } else {
        format!("EWMA · {} {}", t(ActualWord), pct(actual)).into()
    });
    ui.set_curve_target_label(if c == 3 {
        Default::default()
    } else {
        let label = if forecast.is_empty() {
            t(TargetWord)
        } else {
            t(TargetForecastWord)
        };
        end.map_or_else(
            || "—".into(),
            |(t, y)| format!("{label} {t:.1} °C · {y:.0}%").into(),
        )
    });
    let trail: Vec<_> = v
        .fan_history
        .get(c)
        .into_iter()
        .flatten()
        .map(|&(temp, speed)| CurveKnot {
            x: ((temp as f32 - 20.) / 80.).clamp(0., 1.),
            y: (138. - 1.34 * speed) / 140.,
            selected: false,
        })
        .collect();
    let path: String = trail
        .iter()
        .enumerate()
        .map(|(i, k)| {
            format!(
                "{}{:.1} {:.1}",
                if i == 0 { 'M' } else { 'L' },
                k.x * 800.,
                k.y * 140.
            )
        })
        .collect();
    ui.set_curve_trail_path(path.into());
    set_model(ui.get_curve_trail(), |m| ui.set_curve_trail(m), trail);
    ui.set_curve_has_selected(sel.is_some());
    ui.set_selected_point_label(
        match sel {
            Some(i) => {
                let (temp, duty) = points[i];
                format!("{temp} °C · {}", val_label(duty))
            }
            None => "—".to_string(),
        }
        .into(),
    );
    set_model(ui.get_knots(), |m| ui.set_knots(m), knots);

    if v.route.1 == 2 && wc_auto {
        let active_step = sel.map_or(usize::MAX, |i| points[i].1 as usize);
        set_model(
            ui.get_wc_pump_choices(),
            |m| ui.set_wc_pump_choices(m),
            choices(&levels, "step", active_step),
        );
    } else {
        set_model(
            ui.get_wc_pump_choices(),
            |m| ui.set_wc_pump_choices(m),
            choices(&levels, "pump", manual_lvl),
        );
    }
}
