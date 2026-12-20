// SPDX-License-Identifier: GPL-3.0-or-later
use super::helpers::{choices, set_model};
use super::{lighting, View};
use crate::{color_wheel, model::*};
use slint::Color;
use ucc_i18n::Message::*;
use ucc_ui::{ColorSwatchItem, Shell};

pub(super) fn update_peripherals(view: &mut View, ui: &Shell, v: &Vm) {
    let t = |m| v.t(m);
    let settings = v.get("GetLightbarSettingsJSON");
    let caps = v.get("GetKeyboardBacklightCapabilitiesJSON");
    let zones = crate::keyboard::count(v);

    ui.set_kb_supported(zones > 0);
    ui.set_kb_selected_count(v.draft.zones.len() as i32);
    ui.set_kb_total_zones(zones as i32);
    ui.set_bar_supported(settings["power_settings"].is_object());
    ui.set_logo_supported(settings["lid_logo"].is_object());

    if crate::keyboard::is_calibrated(v) {
        ui.set_kb_layout_badge(format!("MECHREVO YAOSHI · 101 · {}", t(Automatic)).into());
        set_model(
            ui.get_kb_layout_choices(),
            |m| ui.set_kb_layout_choices(m),
            vec![],
        );
    } else {
        ui.set_kb_layout_badge(Default::default());
        set_model(
            ui.get_kb_layout_choices(),
            |m| ui.set_kb_layout_choices(m),
            choices(&["ANSI · 104", "ISO · 105"], "layout", v.pref.iso as usize),
        );
    }
    set_model(
        ui.get_light_source_choices(),
        |m| ui.set_light_source_choices(m),
        choices(&["AC", "Type-C", t(Battery)], "bar", v.selected.min(2)),
    );

    if v.route.1 == 0 && zones > 0 {
        set_model(
            ui.get_tiles(),
            |m| ui.set_tiles(m),
            crate::keyboard::tiles(v),
        );
    }

    lighting::update(view, ui, v);
    let (hex, level_str) = crate::keyboard::current(v);
    let rgb = crate::keyboard::parse_rgb(&hex).unwrap_or([102, 238, 209]);
    let level = level_str.parse::<i32>().unwrap_or(100);
    ui.set_light_hex(hex.into());
    ui.set_light_color(Color::from_rgb_u8(rgb[0], rgb[1], rgb[2]));
    ui.set_light_r(i32::from(rgb[0]));
    ui.set_light_g(i32::from(rgb[1]));
    ui.set_light_b(i32::from(rgb[2]));
    ui.set_light_max(if v.route.1 == 0 {
        caps["maxBrightness"].as_i64().unwrap_or(255).clamp(1, 255) as i32
    } else {
        255
    });
    ui.set_light_level(level.clamp(0, ui.get_light_max()));

    let custom_swatches: Vec<ColorSwatchItem> = v
        .pref
        .custom_colors
        .iter()
        .filter_map(|hex| {
            let [r, g, b] = crate::keyboard::parse_rgb(hex)?;
            Some(ColorSwatchItem {
                hex: hex.as_str().into(),
                c: Color::from_rgb_u8(r, g, b),
                custom: true,
            })
        })
        .collect();
    set_model(
        ui.get_custom_swatches(),
        |m| ui.set_custom_swatches(m),
        custom_swatches,
    );
    ui.set_color_wheel_open(v.color_wheel_open);
    let (h, s, val) = color_wheel::rgb_to_hsv(rgb[0], rgb[1], rgb[2]);
    let wheel_val = if val < 0.15 { 1.0 } else { val };
    let (wx, wy) = color_wheel::marker_pos(rgb[0], rgb[1], rgb[2]);
    ui.set_color_wheel_x(wx);
    ui.set_color_wheel_y(wy);
    if v.color_wheel_open {
        let q = (wheel_val * 20.0).round().clamp(3.0, 20.0) as u8;
        let img = match &view.wheel_cache {
            Some((cached_q, cached_img)) if *cached_q == q => cached_img.clone(),
            _ => {
                let img = color_wheel::wheel_image(f32::from(q) / 20.0);
                view.wheel_cache = Some((q, img.clone()));
                img
            }
        };
        ui.set_color_wheel_image(img);
    }

    let display_hue = if s > 0.01 && val > 0.01 {
        h
    } else {
        v.picker_hue
    };
    ui.set_sv_x(s.clamp(0.0, 1.0));
    ui.set_sv_y((1.0 - val).clamp(0.0, 1.0));
    ui.set_hue_x((display_hue / 360.0).clamp(0.0, 1.0));
    let hue_img = match &view.hue_cache {
        Some(cached) => cached.clone(),
        None => {
            let img = color_wheel::hue_bar_image();
            view.hue_cache = Some(img.clone());
            img
        }
    };
    ui.set_hue_image(hue_img);
    let hq = (display_hue * 2.0).round().clamp(0.0, 720.0) as u16;
    let sv_img = match &view.sv_cache {
        Some((cached_h, cached_img)) if *cached_h == hq => cached_img.clone(),
        _ => {
            let img = color_wheel::sv_square_image(f32::from(hq) * 0.5);
            view.sv_cache = Some((hq, img.clone()));
            img
        }
    };
    ui.set_sv_image(sv_img);
}
