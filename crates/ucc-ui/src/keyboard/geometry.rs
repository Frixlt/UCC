// SPDX-License-Identifier: GPL-3.0-or-later
use super::{canvas, color, count, current, dark_text, parse_rgb};
use crate::model::{array, Vm};
use serde_json::Value;
use slint::Color;
use ucc_ui::KeyTileData;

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
