// SPDX-License-Identifier: GPL-3.0-or-later
mod controls;
mod geometry;

pub use controls::{
    assign, controls, link_name, linked, press, reset, saved,
};
pub use geometry::{geometry, is_calibrated, tiles};

use crate::{
    ipc::Call,
    model::{array, Vm, MODES},
};
use controls::{canvas, painted};
use serde_json::{json, Value};
use ucc_core::KeyboardBacklightState;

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

pub(super) fn states(v: &Vm) -> &[Value] {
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

pub(super) fn color(val: &Value) -> [u8; 3] {
    serde_json::from_value::<KeyboardBacklightState>(val.clone())
        .map(|s| [s.red, s.green, s.blue])
        .unwrap_or([30, 60, 78])
}

pub(super) fn hex([r, g, b]: [u8; 3]) -> String {
    format!("#{r:02X}{g:02X}{b:02X}")
}

pub fn baseline(v: &Vm, tab: usize, mode: usize) -> (String, String) {
    if tab == 0 {
        let rows = states(v);
        let mut selected = v.draft.zones.iter().filter_map(|&i| rows.get(i));
        let Some(first) = selected.next() else {
            return Default::default();
        };
        let mut rgb = hex(color(first));
        let mut level = first["brightness"]
            .as_u64()
            .map(|x| x.to_string())
            .unwrap_or_default();
        let mixed = v.t(ucc_i18n::Message::MixedValues);
        for row in selected {
            if color(row) != color(first) {
                rgb = mixed.into();
            }
            if row["brightness"] != first["brightness"] {
                level = mixed.into();
            }
        }
        return (rgb, level);
    }
    let lights = v.get("GetLightbarSettingsJSON");
    let (data, ck, bk) = if tab == 1 {
        (
            &lights["power_settings"][MODES[mode.min(2)]],
            "color_mode",
            "brightness_val",
        )
    } else {
        (&lights["lid_logo"], "color", "brightness")
    };
    (
        serde_json::from_value(data[ck].clone())
            .map(hex)
            .unwrap_or_default(),
        data[bk].as_u64().map(|x| x.to_string()).unwrap_or_default(),
    )
}

pub fn current(v: &Vm) -> (String, String) {
    let k = suffix(v);
    let (rgb, b) = if v.route.1 == 0 {
        let zone = v.draft.zones.first().copied().unwrap_or_default();
        let first = canvas(v).get(zone).unwrap_or(&Value::Null);
        (
            hex(color(first)),
            first["brightness"].as_u64().unwrap_or(100).to_string(),
        )
    } else {
        let (rgb, b) = baseline(v, v.route.1, v.selected);
        (
            if rgb.is_empty() {
                "#4AC9B4".into()
            } else {
                rgb
            },
            if b.is_empty() { "100".into() } else { b },
        )
    };
    (
        v.draft
            .fields
            .get(&format!("rgb{k}"))
            .cloned()
            .unwrap_or(rgb),
        v.draft
            .fields
            .get(&format!("level{k}"))
            .cloned()
            .unwrap_or(b),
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
        if v.draft.scenes[0].code != 51 || (v.draft.keymap.is_none() && v.draft.zones.is_empty()) {
            return None;
        }
        let rows = painted(v)?;
        let payload = if let Some(row) = saved(v).find(|r| {
            r["id"] == v.draft.key_id
                && array(r["json"].get("states").unwrap_or(&r["json"])) == rows
        }) {
            json!({"keyboardProfileId":row["id"],"states":rows})
        } else {
            json!(rows)
        };
        return Some(Call::Text(
            "SetKeyboardBacklightStatesJSON",
            "json",
            payload.to_string(),
        ));
    }
    if !matches!(v.draft.scenes[v.route.1].code, 1 | 255) {
        return None;
    }
    let level = if v.draft.scenes[v.route.1].code == 255 {
        0
    } else {
        level
    };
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
