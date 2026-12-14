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

fn hex([r, g, b]: [u8; 3]) -> String {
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

pub fn is_calibrated(v: &Vm) -> bool {
    let board = v.get("GetSystemInfoJSON");
    let zones = count(v);
    (board["boardName"] == "YAOSHI Series-X6AR55xY"
        || board["laptopModel"]
            .as_str()
            .is_some_and(|s| s.contains("MECHREVO YAOSHI Series-X6AR55xY")))
        && zones >= 90
}

fn calibrated_geometry(v: &Vm) -> Vec<(String, usize, f32, f32, f32, f32)> {
    const W: f32 = 18.25;
    const H: f32 = 6.75;
    let zones = count(v);
    let map = array(&v.get("GetKeyboardBacklightCapabilitiesJSON")["ledIds"]);
    let resolve = |led: usize| {
        if map.is_empty() {
            led
        } else {
            map.iter().position(|id| *id == led).unwrap_or(zones)
        }
    };
    let mut out = Vec::with_capacity(101);
    let f_pitch = W / 20.0;
    for (i, (label, led)) in [
        ("Esc", 105),
        ("F1", 106),
        ("F2", 107),
        ("F3", 108),
        ("F4", 109),
        ("F5", 110),
        ("F6", 111),
        ("F7", 112),
        ("F8", 113),
        ("F9", 114),
        ("F10", 115),
        ("F11", 116),
        ("F12", 117),
        ("Sc", 118),
        ("Prt", 119),
        ("Del", 120),
        ("Home", 121),
        ("PgUp", 122),
        ("PgDn", 123),
        ("End", 124),
    ]
    .into_iter()
    .enumerate()
    {
        out.push((
            label.to_owned(),
            resolve(led),
            (i as f32 * f_pitch) / W,
            0.0,
            f_pitch / W,
            0.75 / H,
        ));
    }

    type KeySpec = (&'static str, f32, usize);
    let main_rows: [(f32, f32, &[KeySpec]); 6] = [
        (
            0.75,
            0.0,
            &[
                ("`", 1.0, 84),
                ("1", 1.0, 85),
                ("2", 1.0, 86),
                ("3", 1.0, 87),
                ("4", 1.0, 88),
                ("5", 1.0, 89),
                ("6", 1.0, 90),
                ("7", 1.0, 91),
                ("8", 1.0, 92),
                ("9", 1.0, 93),
                ("0", 1.0, 94),
                ("-", 1.0, 95),
                ("=", 1.0, 96),
                ("⌫", 2.0, 98),
            ],
        ),
        (
            1.75,
            0.0,
            &[
                ("↹", 1.5, 63),
                ("Q", 1.0, 65),
                ("W", 1.0, 66),
                ("E", 1.0, 67),
                ("R", 1.0, 68),
                ("T", 1.0, 69),
                ("Y", 1.0, 70),
                ("U", 1.0, 71),
                ("I", 1.0, 72),
                ("O", 1.0, 73),
                ("P", 1.0, 74),
                ("[", 1.0, 75),
                ("]", 1.0, 76),
                ("\\", 1.5, 77),
            ],
        ),
        (
            2.75,
            0.0,
            &[
                ("Caps", 1.75, 42),
                ("A", 1.0, 44),
                ("S", 1.0, 45),
                ("D", 1.0, 46),
                ("F", 1.0, 47),
                ("G", 1.0, 48),
                ("H", 1.0, 49),
                ("J", 1.0, 50),
                ("K", 1.0, 51),
                ("L", 1.0, 52),
                (";", 1.0, 53),
                ("'", 1.0, 54),
                ("↵", 2.25, 56),
            ],
        ),
        (
            3.75,
            0.0,
            &[
                ("⇧", 2.0, 21),
                ("Z", 1.0, 24),
                ("X", 1.0, 25),
                ("C", 1.0, 26),
                ("V", 1.0, 27),
                ("B", 1.0, 28),
                ("N", 1.0, 29),
                ("M", 1.0, 30),
                (",", 1.0, 31),
                (".", 1.0, 32),
                ("/", 1.0, 33),
                ("⇧", 3.0, 35),
            ],
        ),
        (
            4.75,
            0.0,
            &[
                ("Ctrl", 1.0, 0),
                ("Fn", 1.0, 2),
                ("Win", 1.0, 3),
                ("Alt", 1.0, 4),
                ("Space", 5.0, 7),
                ("Alt", 1.25, 10),
                ("Ctrl", 1.75, 12),
                ("_", 1.0, usize::MAX),
                ("↑", 1.0, 14),
            ],
        ),
        (
            5.75,
            12.0,
            &[("←", 1.0, 13), ("↓", 1.0, 18), ("→", 1.0, 15)],
        ),
    ];
    for (y, start_x, keys) in main_rows {
        let mut x = start_x;
        for (label, w, led) in keys {
            if *label != "_" {
                out.push((
                    (*label).to_owned(),
                    resolve(*led),
                    x / W,
                    y / H,
                    w / W,
                    1.0 / H,
                ));
            }
            x += w;
        }
    }

    type NumSpec = (&'static str, f32, f32, usize);
    let n_pitch = 3.25 / 4.0;
    let num_rows: [(f32, &[NumSpec]); 5] = [
        (
            0.75,
            &[
                ("Num", 1.0, 1.0, 99),
                ("/", 1.0, 1.0, 100),
                ("*", 1.0, 1.0, 101),
                ("−", 1.0, 1.0, 102),
            ],
        ),
        (
            1.75,
            &[
                ("7", 1.0, 1.0, 78),
                ("8", 1.0, 1.0, 79),
                ("9", 1.0, 1.0, 80),
                ("+", 1.0, 2.0, 81),
            ],
        ),
        (
            2.75,
            &[
                ("4", 1.0, 1.0, 57),
                ("5", 1.0, 1.0, 58),
                ("6", 1.0, 1.0, 59),
            ],
        ),
        (
            3.75,
            &[
                ("1", 1.0, 1.0, 36),
                ("2", 1.0, 1.0, 37),
                ("3", 1.0, 1.0, 38),
                ("↵", 1.0, 2.0, 39),
            ],
        ),
        (4.75, &[("0", 2.0, 1.0, 16), (".", 1.0, 1.0, 17)]),
    ];
    for (y, keys) in num_rows {
        let mut x = 0.0f32;
        for (label, w, h, led) in keys {
            out.push((
                (*label).to_owned(),
                resolve(*led),
                (15.0 + x * n_pitch) / W,
                y / H,
                (*w * n_pitch) / W,
                *h / H,
            ));
            x += *w;
        }
    }
    out
}

pub fn geometry(v: &Vm) -> Vec<(String, usize, f32, f32, f32, f32)> {
    let zones = count(v);
    if is_calibrated(v) {
        return calibrated_geometry(v);
    }
    let mut out = vec![];
    let iso = v.pref.iso;
    const W: f32 = 23.0;
    const H: f32 = 6.5;
    let rows: [(f32, f32, &str); 14] = [
        (
            0.0,
            0.0,
            "Esc _:1 F1 F2 F3 F4 _:0.5 F5 F6 F7 F8 _:0.5 F9 F10 F11 F12",
        ),
        (0.0, 15.5, "Prt Scr Brk"),
        (1.5, 0.0, "` 1 2 3 4 5 6 7 8 9 0 - = ⌫:2"),
        (
            2.5,
            0.0,
            if iso {
                "↹:1.5 Q W E R T Y U I O P [ ] ↵:1.5:2"
            } else {
                "↹:1.5 Q W E R T Y U I O P [ ] \\:1.5"
            },
        ),
        (
            3.5,
            0.0,
            if iso {
                "Caps:1.75 A S D F G H J K L ; ' #"
            } else {
                "Caps:1.75 A S D F G H J K L ; ' ↵:2.25"
            },
        ),
        (
            4.5,
            0.0,
            if iso {
                "⇧:1.25 < Z X C V B N M , . / ⇧:2.75"
            } else {
                "⇧:2.25 Z X C V B N M , . / ⇧:2.75"
            },
        ),
        (
            5.5,
            0.0,
            "Ctrl:1.25 Win:1.25 Alt:1.25 Space:6.25 Alt:1.25 Win:1.25 Fn:1.25 Ctrl:1.25",
        ),
        (1.5, 15.5, "Ins Hm Pg↑"),
        (2.5, 15.5, "Del End Pg↓"),
        (4.5, 16.5, "↑"),
        (5.5, 15.5, "← ↓ →"),
        (1.5, 19.0, "Num ÷ × −"),
        (2.5, 19.0, "7 8 9 +:1:2"),
        (3.5, 19.0, "4 5 6"),
    ];
    let tail_rows: [(f32, f32, &str); 2] = [(4.5, 19.0, "1 2 3 ↵:1:2"), (5.5, 19.0, "0:2 .")];

    for (y, start_x, row) in rows.into_iter().chain(tail_rows) {
        let mut x = start_x;
        for spec in row.split_ascii_whitespace() {
            let mut parts = spec.split(':');
            let label = parts.next().unwrap_or("_");
            let w = parts
                .next()
                .and_then(|s| s.parse::<f32>().ok())
                .unwrap_or(1.0);
            let h = parts
                .next()
                .and_then(|s| s.parse::<f32>().ok())
                .unwrap_or(1.0);
            if label != "_" {
                let zone = if zones >= 104 {
                    out.len()
                } else {
                    ((x + w / 2.0) * zones as f32 / W) as usize
                };
                out.push((label.to_owned(), zone, x / W, y / H, w / W, h / H));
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
        let mut rgb = color(canvas(v).get(zone).unwrap_or(&Value::Null));
        if active && v.draft.fields.contains_key("rgb0-0") {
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
fn canvas(v: &Vm) -> &[Value] {
    v.draft.keymap.as_deref().unwrap_or_else(|| states(v))
}
fn painted(v: &Vm) -> Option<Vec<Value>> {
    let mut rows = canvas(v).to_vec();
    let rgb = v.draft.fields.get("rgb0-0");
    let level = v.draft.fields.get("level0-0");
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
    checked(v, &rows)?;
    Some(rows)
}
pub fn reset(v: &mut Vm) {
    v.draft.keymap = None;
    v.draft.key_id.clear();
    v.draft.zones.clear();
    v.draft.fields.remove("rgb0-0");
    v.draft.fields.remove("level0-0");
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
        "fx-notify" if tab == 1 => {
            v.draft.scenes[tab].flash = Some(std::time::Instant::now());
            *call = Some(Call::Switch(
                "TriggerLightbarNotification",
                "dndActive",
                false,
            ))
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
