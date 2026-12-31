// SPDX-License-Identifier: GPL-3.0-or-later
mod controls;
mod geometry;

pub use controls::{assign, clear_staged, controls, link_name, linked, press, reset, saved};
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
    let scene = v.draft.scenes.get(v.route.1)?;
    if v.route.1 == 0 {
        if scene.code == 51 {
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
        if !crate::effects::Scene::is_hardware_supported(0, scene.code) {
            return None;
        }
        let mut palette = scene.slots;
        if !scene.cycle {
            palette[0] = [r, g, blue];
        }
        let payload = json!({
            "hwEffect": {
                "code": scene.code,
                "speed": scene.speed,
                "direction": scene.dir,
                "brightness": level,
                "palette": palette,
                "cycle": scene.cycle,
            }
        });
        return Some(Call::Text(
            "SetKeyboardBacklightStatesJSON",
            "json",
            payload.to_string(),
        ));
    }
    if !crate::effects::Scene::is_hardware_supported(v.route.1, scene.code) {
        return None;
    }
    let level = if scene.code == 255 { 0 } else { level };
    let hw_effect = if (2..=6).contains(&scene.code) && level > 0 {
        let mut palette = scene.slots;
        if !scene.cycle {
            palette[0] = [r, g, blue];
        }
        json!({
            "code": scene.code,
            "speed": scene.speed,
            "direction": scene.dir,
            "brightness": level,
            "palette": palette,
            "cycle": scene.cycle,
        })
    } else {
        Value::Null
    };
    let mut payload = v.get("GetLightbarSettingsJSON").clone();
    if !payload.is_object() {
        payload = json!({});
    }
    if v.route.1 == 1 {
        let notify = lightbar_notify(v, 1);
        let mut mode = lightbar_mode(v, 1);
        if !notify
            && level > 0
            && matches!(mode.as_str(), "Pulse (stays off)" | "Flash (stays off)")
        {
            mode = "Pulse (stays on)".into();
        }
        let root_obj = payload.as_object_mut()?;
        root_obj.insert("managed".into(), json!(true));
        root_obj.insert("silent_mode".into(), json!(!notify));
        root_obj.insert("welcome_anim".into(), json!(lightbar_welcome(v, 1)));
        let obj = root_obj
            .get_mut("power_settings")?
            .get_mut(MODES[v.selected.min(2)])?
            .as_object_mut()?;
        obj.insert("color_mode".into(), json!([r, g, blue]));
        obj.insert("brightness_val".into(), json!(level));
        obj.insert("enabled".into(), json!(level > 0));
        obj.insert("mode".into(), json!(mode));
        obj.insert("hw_effect".into(), hw_effect);
    } else {
        let notify = lightbar_notify(v, 2);
        let mode = lightbar_mode(v, 2);
        let welcome = lightbar_welcome(v, 2);
        let root_obj = payload.as_object_mut()?;
        if !root_obj.get("lid_logo").is_some_and(Value::is_object) {
            root_obj.insert("lid_logo".into(), json!({}));
        }
        let obj = root_obj.get_mut("lid_logo")?.as_object_mut()?;
        obj.insert("color".into(), json!([r, g, blue]));
        obj.insert("brightness".into(), json!(level));
        obj.insert("enabled".into(), json!(level > 0));
        obj.insert("notify_enabled".into(), json!(notify));
        obj.insert("silent_mode".into(), json!(!notify));
        obj.insert("welcome_anim".into(), json!(welcome));
        if notify {
            let prof = json!({
                "enabled": level > 0,
                "brightness_val": level,
                "mode": mode,
                "color_mode": [r, g, blue],
                "hw_effect": hw_effect,
            });
            obj.insert(
                "power_settings".into(),
                json!({
                    "ac": prof,
                    "type_c": prof,
                    "bat": prof,
                }),
            );
        } else {
            obj.insert("power_settings".into(), Value::Null);
        }
        obj.insert("hw_effect".into(), hw_effect);
    }
    Some(Call::Text(
        "SetLightbarSettingsJSON",
        "json",
        payload.to_string(),
    ))
}

pub const LIGHTBAR_MODES: &[&str] = &[
    "Pulse (stays on)",
    "Pulse (stays off)",
    "Flash (stays off)",
    "Rainbow",
    "Police Strobe",
    "Disco",
];

pub fn lightbar_mode_label(mode: &str, english: bool) -> &'static str {
    match (mode, english) {
        ("Pulse (stays on)", true) => "Pulse (stays on)",
        ("Pulse (stays on)", false) => "Пульс (горит)",
        ("Pulse (stays off)", true) => "Pulse (stays off)",
        ("Pulse (stays off)", false) => "Пульс (погашен)",
        ("Flash (stays off)", true) => "Flash (stays off)",
        ("Flash (stays off)", false) => "Вспышка (погашен)",
        ("Rainbow", true) => "Rainbow",
        ("Rainbow", false) => "Радуга",
        ("Police Strobe", true) => "Police Strobe",
        ("Police Strobe", false) => "Стробоскоп",
        ("Disco", true) => "Disco",
        ("Disco", false) => "Диско",
        (_, true) => "Pulse (stays on)",
        (_, false) => "Пульс (горит)",
    }
}

pub fn lightbar_mode(v: &Vm, tab: usize) -> String {
    let key = if tab == 2 {
        "mode2-0".to_string()
    } else {
        format!("mode1-{}", v.selected.min(2))
    };
    if let Some(m) = v.draft.fields.get(&key) {
        return m.clone();
    }
    let settings = v.get("GetLightbarSettingsJSON");
    let raw = if tab == 2 {
        settings["lid_logo"]["power_settings"]["ac"]["mode"].as_str()
    } else {
        settings["power_settings"][MODES[v.selected.min(2)]]["mode"].as_str()
    };
    raw.filter(|m| LIGHTBAR_MODES.contains(m))
        .unwrap_or("Pulse (stays on)")
        .into()
}

pub fn lightbar_notify(v: &Vm, tab: usize) -> bool {
    let key = if tab == 2 { "lb-notify2" } else { "lb-notify1" };
    if let Some(s) = v.draft.fields.get(key) {
        return s == "1";
    }
    let settings = v.get("GetLightbarSettingsJSON");
    if tab == 2 {
        let logo = &settings["lid_logo"];
        logo["notify_enabled"].as_bool().unwrap_or(false)
            && !logo["silent_mode"].as_bool().unwrap_or(false)
    } else {
        !settings["silent_mode"].as_bool().unwrap_or(false)
    }
}

pub fn lightbar_welcome(v: &Vm, tab: usize) -> bool {
    let key = if tab == 2 {
        "lb-welcome2"
    } else {
        "lb-welcome1"
    };
    if let Some(s) = v.draft.fields.get(key) {
        return s == "1";
    }
    let settings = v.get("GetLightbarSettingsJSON");
    if tab == 2 {
        settings["lid_logo"]["welcome_anim"]
            .as_bool()
            .unwrap_or(false)
    } else {
        settings["welcome_anim"].as_bool().unwrap_or(false)
    }
}

pub fn has_light_draft(v: &Vm) -> bool {
    v.draft.keymap.is_some()
        || v.draft.fields.keys().any(|k| {
            k.starts_with("rgb")
                || k.starts_with("level")
                || k.starts_with("mode")
                || k.starts_with("lb-notify")
                || k.starts_with("lb-welcome")
        })
}

pub fn dark_text([r, g, b]: [u8; 3]) -> bool {
    299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b) > 148000
}

pub fn save_boot_flash(v: &Vm) -> Option<Call> {
    let tab = v.route.1;
    let (rgb, b) = current(v);
    let [r, g, blue] = parse_rgb(&rgb)?;
    let level = b.parse::<u8>().ok()?;
    let scene = v.draft.scenes.get(tab)?;
    let target = match tab {
        0 => "keyboard",
        1 => "lightbar",
        2 => "lid_logo",
        _ => return None,
    };
    let (enabled, code) = if tab == 0 {
        let hw_code = if scene.code == 51 || scene.code == 0 {
            1
        } else if crate::effects::Scene::is_hardware_supported(0, scene.code) {
            scene.code
        } else {
            return None;
        };
        (level > 0, hw_code)
    } else if scene.code == 255 {
        (false, 1)
    } else if crate::effects::Scene::is_hardware_supported(tab, scene.code) {
        (level > 0, scene.code)
    } else {
        return None;
    };
    let mut palette = scene.slots;
    if !scene.cycle || (tab == 0 && scene.code == 51) {
        palette[0] = [r, g, blue];
    }
    let cycle = if tab == 0 && scene.code == 51 {
        false
    } else {
        scene.cycle
    };
    let payload = json!({
        "target": target,
        "enabled": enabled,
        "timeout": 4,
        "hw_effect": {
            "code": code,
            "speed": scene.speed,
            "direction": scene.dir,
            "brightness": level,
            "palette": palette,
            "cycle": cycle,
        }
    });
    Some(Call::Text(
        "SaveHardwareBootLightingJSON",
        "json",
        payload.to_string(),
    ))
}

pub fn boot_flash_summary(v: &Vm, tab: usize) -> String {
    let en = v.pref.english;
    let key = match tab {
        0 => "keyboard",
        1 => "lightbar",
        _ => "lid_logo",
    };
    let data = &v.get("GetHardwareBootLightingJSON")[key];
    let mut parts = Vec::new();
    if let Some(live) = data.get("live_0x88").filter(|x| x.is_object()) {
        let ctrl = live["ctrl"].as_u64().unwrap_or(0) as u8;
        let code = live["effect_code"].as_u64().unwrap_or(0) as u8;
        let brt = live["brightness_raw"].as_u64().unwrap_or(0);
        let eff_name = crate::effects::effect_title(tab, code, en);
        let ctrl_name = match (ctrl, en) {
            (0x01, true) => "Off",
            (0x01, false) => "Выкл",
            (0x02, true) => "Active",
            (0x02, false) => "Активный",
            (0x03, true) => "Welcome",
            (0x03, false) => "Приветствие",
            (0x21, true) => "Hinge",
            (0x21, false) => "Петля",
            (0x22, true) => "Front",
            (0x22, false) => "Полоса",
            (0x23, true) => "Logo",
            (0x23, false) => "Логотип",
            _ => "",
        };
        let raw_hex = live["raw_hex"].as_str().unwrap_or("");
        if en {
            parts.push(format!(
                "MCU (0x88): {eff_name} (0x{code:02X}) · {ctrl_name} (0x{ctrl:02X}) · lvl {brt} · [{raw_hex}]"
            ));
        } else {
            parts.push(format!(
                "MCU (0x88): {eff_name} (0x{code:02X}) · {ctrl_name} (0x{ctrl:02X}) · ур. {brt} · [{raw_hex}]"
            ));
        }
    } else if en {
        parts.push("MCU (0x88): unavailable".into());
    } else {
        parts.push("MCU (0x88): нет ответа".into());
    }

    if let Some(saved) = data.get("saved").filter(|x| x.is_object()) {
        let enabled = saved["enabled"].as_bool().unwrap_or(true);
        let code = saved["hw_effect"]["code"].as_u64().unwrap_or(1) as u8;
        let spd = saved["hw_effect"]["speed"].as_u64().unwrap_or(3);
        let eff_name = if !enabled {
            if en {
                "Off"
            } else {
                "Выкл"
            }
        } else {
            crate::effects::effect_title(tab, code, en)
        };
        if en {
            parts.push(format!("Saved Flash: {eff_name} · speed {spd}"));
        } else {
            parts.push(format!("Зашито: {eff_name} · скорость {spd}"));
        }
    }
    parts.join("  |  ")
}
