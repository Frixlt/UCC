// SPDX-License-Identifier: GPL-3.0-or-later
use super::{color, count, current, geometry, hex, max_brightness, parse_rgb, states};
use crate::{
    ipc::Call,
    model::{array, Vm},
};
use serde_json::{json, Value};
use ucc_core::KeyboardBacklightState;

pub fn saved(v: &Vm) -> impl Iterator<Item = &Value> {
    array(v.get("GetCustomKeyboardProfilesJSON"))
        .iter()
        .filter(|row| {
            let data = &row["json"];
            row["id"].as_str().is_some_and(|s| !s.is_empty())
                && count(v) > 0
                && array(data.get("states").unwrap_or(data)).len() == count(v)
        })
}

pub fn linked(p: &ucc_core::UccProfile) -> &str {
    p.selected_keyboard_profile
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(&p.keyboard.keyboard_profile_id)
}

pub fn link_name(v: &Vm, p: &ucc_core::UccProfile) -> String {
    let id = linked(p);
    if id.is_empty() {
        return v.t(ucc_i18n::Message::Off).into();
    }
    saved(v)
        .find(|r| r["id"] == id || r["name"] == id)
        .and_then(|r| r["name"].as_str())
        .unwrap_or(v.t(ucc_i18n::Message::Unsupported))
        .into()
}

pub fn assign(v: &mut Vm, id: &str) -> Option<()> {
    let (name, data) = if id.is_empty() {
        (String::new(), String::new())
    } else {
        let row = saved(v).find(|r| r["id"] == id)?;
        (row["name"].as_str()?.to_owned(), row["json"].to_string())
    };
    let p = v.draft.profile.as_mut()?;
    p.keyboard.keyboard_profile_id = id.into();
    p.selected_keyboard_profile = (!id.is_empty()).then(|| id.to_string());
    p.keyboard.keyboard_profile_name = name;
    p.keyboard.keyboard_profile_data = data;
    v.draft.fields.insert(
        "keys".into(),
        crate::model::profile_brightness(p)
            .map(|n| n.to_string())
            .unwrap_or_default(),
    );
    v.draft.mark(1);
    Some(())
}

fn checked(v: &Vm, rows: &[Value]) -> Option<()> {
    let caps = v.get("GetKeyboardBacklightCapabilitiesJSON");
    if rows.is_empty() || rows.len() != count(v) {
        return None;
    }
    for row in rows {
        let s: KeyboardBacklightState = serde_json::from_value(row.clone()).ok()?;
        for (key, n) in [
            ("maxBrightness", s.brightness),
            ("maxRed", s.red),
            ("maxGreen", s.green),
            ("maxBlue", s.blue),
        ] {
            if caps[key].as_u64().is_some_and(|m| u64::from(n) > m) {
                return None;
            }
        }
    }
    Some(())
}

pub(super) fn canvas(v: &Vm) -> &[Value] {
    v.draft.keymap.as_deref().unwrap_or_else(|| states(v))
}

pub(super) fn painted(v: &Vm) -> Option<Vec<Value>> {
    let mut rows = canvas(v).to_vec();
    let rgb = v.draft.fields.get("rgb0-0");
    let level = v.draft.fields.get("level0-0");
    if v.draft.zones.is_empty() {
        if rgb.is_some() || level.is_some() {
            for row in &mut rows {
                let mut s: KeyboardBacklightState = serde_json::from_value(row.clone()).ok()?;
                if let Some(value) = rgb {
                    [s.red, s.green, s.blue] = parse_rgb(value)?;
                }
                if let Some(value) = level {
                    s.brightness = value.parse().ok()?;
                }
                *row = json!(s);
            }
        }
    } else {
        for &i in &v.draft.zones {
            let row = rows.get_mut(i)?;
            let mut s: KeyboardBacklightState = serde_json::from_value(row.clone()).ok()?;
            if let Some(value) = rgb {
                [s.red, s.green, s.blue] = parse_rgb(value)?
            }
            if let Some(value) = level {
                s.brightness = value.parse().ok()?
            }
            *row = json!(s);
        }
    }
    checked(v, &rows)?;
    Some(rows)
}

pub fn clear_staged(v: &mut Vm) {
    v.draft.keymap = None;
    v.draft.key_id.clear();
    v.draft.zones.clear();
    v.draft.fields.remove("rgb0-0");
    v.draft.fields.remove("level0-0");
}

pub fn reset(v: &mut Vm) {
    clear_staged(v);
    v.draft.scenes[0].code = 51;
}

pub fn stage(v: &mut Vm, rows: Vec<Value>, id: String) -> Option<()> {
    checked(v, &rows)?;
    reset(v);
    v.draft.keymap = Some(rows);
    v.draft.key_id = id;
    v.draft.mark(4);
    Some(())
}

pub fn built_in(v: &Vm, n: usize) -> Option<Vec<Value>> {
    crate::effects::PRESETS.get(n)?;
    let level = max_brightness(v) as u8;
    let cell = |label: &str, x, y| {
        let [r, g, b] = crate::effects::preset_rgb(n, label, x, y);
        json!(KeyboardBacklightState::new(level, r, g, b))
    };
    let mut rows = (0..count(v))
        .map(|i| cell("", (i % 21) as f32 / 21., 0.5))
        .collect::<Vec<_>>();
    for (label, i, x, y, w, h) in geometry(v) {
        if let Some(row) = rows.get_mut(i) {
            *row = cell(&label, x + w / 2., y + h / 2.)
        }
    }
    Some(rows)
}

pub fn capture(v: &Vm) -> Option<Vec<Value>> {
    let frame = crate::effects::Frame::new(v);
    let time = frame.scene.time();
    let mut rows = canvas(v).to_vec();
    for (label, i, x, y, w, h) in geometry(v) {
        if let Some(row) = rows.get_mut(i) {
            let [r, g, b] = frame.sample(&label, x + w / 2., y + h / 2., time);
            *row = json!(KeyboardBacklightState::new(
                max_brightness(v) as u8,
                r,
                g,
                b
            ))
        }
    }
    Some(rows)
}

pub fn controls(v: &mut Vm, op: &str, arg: &str, call: &mut Option<Call>) -> Option<()> {
    use crate::effects::{group, Scene};
    let tab = v.route.1;
    let num = || arg.parse::<usize>().ok();
    match op {
        "fx" => {
            let code = arg.parse::<u8>().ok()?;
            Scene::catalog(tab).iter().find(|p| p.0 == code)?;
            let scene = v.draft.scenes.get_mut(tab)?;
            scene.code = code;
            scene.restart();
            scene.focus = None;
            if tab == 0 && code != 51 {
                v.draft.key_id.clear();
            }
        }
        "fx-speed" => v.draft.scenes[tab].speed = num()?.clamp(1, 5),
        "fx-dir" => v.draft.scenes[tab].dir = num()?.min(5),
        "fx-cycle" => v.draft.scenes[tab].cycle = !v.draft.scenes[tab].cycle,
        "fx-slot" => {
            let i = num()?.min(6);
            let rgb = parse_rgb(&current(v).0)?;
            let scene = &mut v.draft.scenes[tab];
            scene.slots[i] = rgb;
            scene.focus = Some(i);
            scene.cycle = true;
        }
        "fx-notify" if tab == 1 || tab == 2 => {
            v.draft.scenes[tab].trigger_flash();
            *call = Some(Call::Switch(
                "TriggerLightbarNotification",
                "dndActive",
                false,
            ))
        }
        "lb-notify" if tab == 1 || tab == 2 => {
            let next = !super::lightbar_notify(v, tab);
            let key = if tab == 2 { "lb-notify2" } else { "lb-notify1" };
            v.draft
                .fields
                .insert(key.into(), if next { "1" } else { "0" }.into());
            v.draft.mark(4);
        }
        "lb-mode" if tab == 1 || tab == 2 => {
            let mode = *super::LIGHTBAR_MODES.get(num()?)?;
            let key = if tab == 2 {
                "mode2-0".to_string()
            } else {
                format!("mode1-{}", v.selected.min(2))
            };
            v.draft.fields.insert(key, mode.into());
            v.draft.mark(4);
        }
        "lb-welcome" if tab == 1 || tab == 2 => {
            let next = !super::lightbar_welcome(v, tab);
            let key = if tab == 2 {
                "lb-welcome2"
            } else {
                "lb-welcome1"
            };
            v.draft
                .fields
                .insert(key.into(), if next { "1" } else { "0" }.into());
            v.draft.mark(4);
        }
        "fx-static" if tab == 0 => stage(v, capture(v)?, String::new())?,
        "led-fill" if tab == 0 && !v.draft.zones.is_empty() => {
            stage(v, painted(v)?, String::new())?
        }
        "led-group" if tab == 0 => {
            let n = num()?;
            v.draft.zones = geometry(v)
                .into_iter()
                .filter(|(label, i, x, ..)| *i < count(v) && group(n, label, *x))
                .map(|r| r.1)
                .collect();
        }
        "led-dropper" if tab == 0 => v.draft.dropper = !v.draft.dropper,
        "led-preset" if tab == 0 => {
            let i = num()?;
            stage(v, built_in(v, i)?, format!("preset:{i}"))?;
        }
        "led-load" if tab == 0 => {
            let data = &saved(v).find(|row| row["id"] == arg)?["json"];
            let rows = array(data.get("states").unwrap_or(data)).to_vec();
            stage(v, rows, arg.into())?;
        }
        "led-save" if tab == 0 => {
            let name = v.draft.value("led-name").trim();
            if name.is_empty()
                || name.len() > 128
                || array(v.get("GetCustomKeyboardProfilesJSON"))
                    .iter()
                    .any(|r| r["name"] == name)
            {
                return None;
            }
            let rows = if v.draft.scenes[0].code == 51 {
                painted(v)?
            } else {
                capture(v)?
            };
            checked(v, &rows)?;
            *call = Some(Call::SaveKeys(
                crate::model::fresh_id(),
                name.into(),
                json!(rows).to_string(),
            ));
        }
        "led-delete" if tab == 0 => v.ask_keyboard_removal(arg)?,
        _ => return None,
    }
    Some(())
}

pub fn press(v: &mut Vm, i: usize) -> Option<()> {
    if i >= count(v) {
        return None;
    }
    if v.draft.scenes[0].code != 51 {
        let (_, _, x, y, w, h) = geometry(v).into_iter().find(|r| r.1 == i)?;
        v.draft.scenes[0].tap(x + w / 2., y + h / 2.);
    } else if v.draft.dropper {
        let rgb = hex(color(canvas(v).get(i)?));
        v.draft.fields.insert("rgb0-0".into(), rgb);
        v.draft.dropper = false;
        v.draft.mark(4);
    } else if !v.draft.zones.insert(i) {
        v.draft.zones.remove(&i);
    }
    Some(())
}
