// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{
    ipc::Call,
    model::{array, Vm, MODES},
};
use serde::Deserialize;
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
    let custom_parsed = array(v.get("GetCustomKeyboardProfilesJSON"))
        .iter()
        .find(|row| !id.is_empty() && (row["id"] == id || row["name"] == id))
        .and_then(|row| match &row["json"] {
            Value::String(raw) => serde_json::from_str::<Value>(raw).ok(),
            other => Some(other.clone()),
        });
    let data = custom_parsed.as_ref().or(embedded.as_ref());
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
    KeyboardBacklightState::deserialize(val)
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
        let first_color = color(first);
        let mut rgb = hex(first_color);
        let mut level = first["brightness"]
            .as_u64()
            .map(|x| x.to_string())
            .unwrap_or_default();
        let mixed = v.t(ucc_i18n::Message::MixedValues);
        for row in selected {
            if color(row) != first_color {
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
        let first = states(v).get(zone).unwrap_or(&Value::Null);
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

pub fn clamp_rgb(v: &Vm, [r, g, b]: [u8; 3]) -> [u8; 3] {
    if v.route.1 != 0 {
        return [r, g, b];
    }
    let caps = v.get("GetKeyboardBacklightCapabilitiesJSON");
    let cap = |k: &str| {
        caps[k]
            .as_u64()
            .and_then(|n| u8::try_from(n).ok())
            .unwrap_or(255)
    };
    [
        r.min(cap("maxRed")),
        g.min(cap("maxGreen")),
        b.min(cap("maxBlue")),
    ]
}

pub fn parse_rgb(s: &str) -> Option<[u8; 3]> {
    let s = s.trim();
    let s = s.strip_prefix('#').unwrap_or(s);
    if s.len() != 6 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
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
        let has_level = v.draft.fields.contains_key("level0-0");
        let has_rgb = v.draft.fields.contains_key("rgb0-0");
        if has_level
            && caps["maxBrightness"]
                .as_u64()
                .is_some_and(|max| u64::from(level) > max)
        {
            return None;
        }
        if has_rgb {
            for (key, n) in [("maxRed", r), ("maxGreen", g), ("maxBlue", blue)] {
                if caps[key].as_u64().is_some_and(|max| u64::from(n) > max) {
                    return None;
                }
            }
        }
        for idx in &v.draft.zones {
            let row = rows.get_mut(*idx)?;
            let [red, green, blue] = if v.draft.fields.contains_key("rgb0-0") {
                [r, g, blue]
            } else {
                let saved: KeyboardBacklightState = serde_json::from_value(row.clone()).ok()?;
                [saved.red, saved.green, saved.blue]
            };
            let brightness = if v.draft.fields.contains_key("level0-0") {
                level
            } else {
                u8::try_from(row["brightness"].as_u64()?).ok()?
            };
            *row = json!(KeyboardBacklightState::new(brightness, red, green, blue));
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

fn geometry(v: &Vm) -> Vec<(String, usize, f32, f32, f32, f32)> {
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
                let zone = if zones >= if iso { 105 } else { 104 } {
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
    let geo = geometry(v);
    let mut out = Vec::with_capacity(geo.len());
    let preview = parse_rgb(&current(v).0);
    let zones = count(v);
    let rows = states(v);
    for (label, zone, x, y, w, h) in geo {
        let active = zone < zones && v.draft.zones.contains(&zone);
        let rgb = if active {
            preview.unwrap_or_else(|| color(rows.get(zone).unwrap_or(&Value::Null)))
        } else {
            color(rows.get(zone).unwrap_or(&Value::Null))
        };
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
