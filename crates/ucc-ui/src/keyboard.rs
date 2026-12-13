// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{
    ipc::Call,
    model::{array, Vm, MODES},
};
use serde_json::{json, Value};
use slint::Color;
use ucc_core::KeyboardBacklightState;
use ucc_ui::KeyTileData;

pub fn suffix(v: &Vm) -> String {
    format!(
        "{}-{}",
        v.route.1,
        if v.route.1 == 1 { v.selected.min(2) } else { 0 }
    )
}

pub fn count(v: &Vm) -> usize {
    v.get("GetKeyboardBacklightCapabilitiesJSON")["zones"]
        .as_u64()
        .unwrap_or_default()
        .min(1024) as usize
}

pub fn max_brightness(v: &Vm) -> i32 {
    if v.route.1 == 0 {
        v.get("GetKeyboardBacklightCapabilitiesJSON")["maxBrightness"]
            .as_i64()
            .unwrap_or(255)
            .clamp(1, 255) as i32
    } else {
        255
    }
}

fn states(v: &Vm) -> &[Value] {
    let data = v.get("GetKeyboardBacklightStatesJSON");
    array(data.get("states").unwrap_or(data))
}

pub fn preset(v: &Vm, p: &ucc_core::UccProfile, level: u8) -> Option<String> {
    let id = p
        .selected_keyboard_profile
        .as_deref()
        .filter(|id| !id.is_empty())
        .unwrap_or(&p.keyboard.keyboard_profile_id);
    let embedded = serde_json::from_str::<Value>(&p.keyboard.keyboard_profile_data).ok();
    let data = array(v.get("GetCustomKeyboardProfilesJSON"))
        .iter()
        .find(|row| !id.is_empty() && (row["id"] == id || row["name"] == id))
        .map(|row| &row["json"])
        .or(embedded.as_ref());
    let saved = data
        .map(|data| array(data.get("states").unwrap_or(data)))
        .unwrap_or_default();
    let base = if saved.is_empty() { states(v) } else { saved };
    if base.is_empty() || base.len() != count(v) {
        return None;
    }
    let mut rows: Vec<KeyboardBacklightState> =
        serde_json::from_value(Value::Array(base.to_vec())).ok()?;
    for row in &mut rows {
        row.brightness = level;
    }
    serde_json::to_string(&rows).ok()
}

fn color(val: &Value) -> [u8; 3] {
    serde_json::from_value::<KeyboardBacklightState>(val.clone())
        .map(|s| [s.red, s.green, s.blue])
        .unwrap_or([30, 60, 78])
}

pub fn current(v: &Vm) -> (String, String) {
    let k = suffix(v);
    let lights = v.get("GetLightbarSettingsJSON");
    let (rgb, b) = match v.route.1 {
        0 => {
            let zone = v.draft.zones.first().copied().unwrap_or_default();
            let s = states(v).get(zone).unwrap_or(&Value::Null);
            (color(s), s["brightness"].as_u64())
        }
        i => {
            let (data, ck, bk) = if i == 1 {
                (
                    &lights["power_settings"][MODES[v.selected.min(2)]],
                    "color_mode",
                    "brightness_val",
                )
            } else {
                (&lights["lid_logo"], "color", "brightness")
            };
            (
                serde_json::from_value(data[ck].clone()).unwrap_or([74, 201, 180]),
                data[bk].as_u64(),
            )
        }
    };
    (
        v.draft
            .fields
            .get(&format!("rgb{k}"))
            .cloned()
            .unwrap_or_else(|| format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2])),
        v.draft
            .fields
            .get(&format!("level{k}"))
            .cloned()
            .unwrap_or_else(|| b.unwrap_or(100).to_string()),
    )
}

pub fn parse_rgb(s: &str) -> Option<[u8; 3]> {
    let s = s.trim().trim_start_matches('#');
    if s.len() != 6 {
        return None;
    }
    let [_, r, g, b] = u32::from_str_radix(s, 16).ok()?.to_be_bytes();
    Some([r, g, b])
}

pub fn write(v: &Vm) -> Option<Call> {
    let (rgb, b) = current(v);
    let [r, g, blue] = parse_rgb(&rgb)?;
    let level = b.parse::<u8>().ok()?;
    if v.route.1 == 0 {
        let caps = v.get("GetKeyboardBacklightCapabilitiesJSON");
        let mut rows = states(v).to_vec();
        if v.draft.zones.is_empty() || rows.len() != count(v) {
            return None;
        }
        for (key, n) in [
            ("maxBrightness", level),
            ("maxRed", r),
            ("maxGreen", g),
            ("maxBlue", blue),
        ] {
            if caps[key].as_u64().is_some_and(|max| u64::from(n) > max) {
                return None;
            }
        }
        for idx in &v.draft.zones {
            *rows.get_mut(*idx)? = json!(KeyboardBacklightState::new(level, r, g, blue));
        }
        return Some(Call::Text(
            "SetKeyboardBacklightStatesJSON",
            "json",
            json!(rows).to_string(),
        ));
    }
    let mut payload = v.get("GetLightbarSettingsJSON").clone();
    let (item, ck, bk) = if v.route.1 == 1 {
        (
            payload
                .get_mut("power_settings")?
                .get_mut(MODES[v.selected.min(2)])?,
            "color_mode",
            "brightness_val",
        )
    } else {
        (payload.get_mut("lid_logo")?, "color", "brightness")
    };
    let obj = item.as_object_mut()?;
    obj.insert(ck.into(), json!([r, g, blue]));
    obj.insert(bk.into(), json!(level));
    obj.insert("enabled".into(), json!(level > 0));
    Some(Call::Text(
        "SetLightbarSettingsJSON",
        "json",
        payload.to_string(),
    ))
}

pub fn dark_text([r, g, b]: [u8; 3]) -> bool {
    299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b) > 148000
}

#[derive(serde::Deserialize)]
struct PhysicalKey {
    label: String,
    led: usize,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

#[derive(serde::Deserialize)]
struct Layout {
    keys: Vec<PhysicalKey>,
}

pub fn is_calibrated(v: &Vm) -> bool {
    let board = v.get("GetSystemInfoJSON");
    let zones = count(v);
    (board["boardName"] == "YAOSHI Series-X6AR55xY"
        || board["laptopModel"]
            .as_str()
            .is_some_and(|s| s.contains("MECHREVO YAOSHI Series-X6AR55xY")))
        && zones >= 90
}

fn geometry(v: &Vm) -> Vec<(String, usize, f32, f32, f32, f32)> {
    let zones = count(v);
    let mut out = vec![];
    if is_calibrated(v) && !v.pref.iso {
        let map = array(&v.get("GetKeyboardBacklightCapabilitiesJSON")["ledIds"]);
        if let Ok(layout) = serde_json::from_str::<Layout>(include_str!(
            "../../../ucc-gui/resources/keyboard-layout.json"
        )) {
            for key in layout.keys {
                let zone = if map.is_empty() {
                    key.led
                } else {
                    map.iter().position(|id| *id == key.led).unwrap_or(zones)
                };
                out.push((
                    key.label,
                    zone,
                    key.x / 19.,
                    key.y / 6.,
                    key.width / 19.,
                    key.height / 6.,
                ));
            }
            return out;
        }
    }
    let iso = v.pref.iso;
    let rows = [
        "Esc F1 F2 F3 F4 F5 F6 F7 F8 F9 F10 F11 F12 Prt Del Home End PgUp PgDn",
        "~ 1 2 3 4 5 6 7 8 9 0 - = ⌫:2 Num / * -",
        if iso {
            "Tab:1.5 Q W E R T Y U I O P [ ] ↵:1.5 7 8 9 +"
        } else {
            "Tab:1.5 Q W E R T Y U I O P [ ] \\:1.5 7 8 9 +"
        },
        if iso {
            "Caps:1.75 A S D F G H J K L ; ' # _:1.25 4 5 6 _"
        } else {
            "Caps:1.75 A S D F G H J K L ; ' ↵:2.25 4 5 6 _"
        },
        if iso {
            "⇧:1.25 < Z X C V B N M , . / ⇧:2.75 1 2 3 Enter"
        } else {
            "⇧:2.25 Z X C V B N M , . / ⇧:2.75 1 2 3 Enter"
        },
        "Ctrl:1.25 Fn Win Alt Space:5.75 Alt Ctrl _:1 ↑ _ 0:2 . _",
        "_:12 ← ↓ →",
    ];

    for (line, row) in rows.iter().enumerate() {
        let mut x = 0f32;
        for spec in row.split_ascii_whitespace() {
            let (label, width) = spec.split_once(':').unwrap_or((spec, "1"));
            let w = width.parse::<f32>().unwrap_or(1.);
            if label != "_" {
                let long = label == "+" || label == "Enter" || (iso && label == "↵");
                let zone = if zones >= 90 {
                    out.len()
                } else {
                    ((x + w / 2.) * zones as f32 / 19.) as usize
                };
                out.push((
                    label.to_owned(),
                    zone,
                    x / 19.,
                    line as f32 / 7.,
                    w / 19.,
                    if long { 2. } else { 1. } / 7.,
                ));
            }
            x += w;
        }
    }
    out
}

pub fn tiles(v: &Vm) -> Vec<KeyTileData> {
    let mut out = Vec::new();
    let preview = parse_rgb(&current(v).0);
    let zones = count(v);
    for (label, zone, x, y, w, h) in geometry(v) {
        let active = zone < zones && v.draft.zones.contains(&zone);
        let mut rgb = color(states(v).get(zone).unwrap_or(&Value::Null));
        if active {
            rgb = preview.unwrap_or(rgb)
        }
        out.push(KeyTileData {
            x,
            y,
            w,
            h,
            bg: Color::from_rgb_u8(rgb[0], rgb[1], rgb[2]),
            fg: if dark_text(rgb) {
                Color::from_rgb_u8(7, 15, 22)
            } else {
                Color::from_rgb_u8(248, 250, 255)
            },
            title: label.into(),
            id: if zone < zones {
                format!("key:{zone}").into()
            } else {
                Default::default()
            },
            active,
        });
    }
    out
}
