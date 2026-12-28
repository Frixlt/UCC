// SPDX-License-Identifier: GPL-3.0-or-later
use super::Dispatch;
use crate::{
    ipc::{Call, Route},
    keyboard,
    model::Vm,
};

pub(super) fn handle(
    vm: &mut Vm,
    _cmd: &str,
    k: &str,
    arg: &str,
    call: &mut Option<Call>,
    _route: &mut Route,
) -> Dispatch {
    match handle_inner(vm, k, arg, call) {
        Some(d) => d,
        None => Dispatch::Invalid,
    }
}

fn handle_inner(vm: &mut Vm, k: &str, arg: &str, call: &mut Option<Call>) -> Option<Dispatch> {
    let num = || arg.parse::<usize>().ok();
    let idx = || arg.split_once(':');
    let hub = vm.route.0;
    let flag = arg == "1";
    match k {
        "layout" => vm.pref.iso = flag,
        "bar" => vm.selected = num()?.min(2),
        op if hub == 4
            && (op.starts_with("fx") || op.starts_with("led-") || op.starts_with("lb-")) =>
        {
            keyboard::controls(vm, op, arg, call)?
        }
        "link-light" if hub == 1 => keyboard::assign(vm, arg)?,
        "key" => keyboard::press(vm, num()?)?,
        "keys-clear" => vm.draft.zones.clear(),
        "keys-all" => vm.draft.zones = (0..keyboard::count(vm)).collect(),
        "swatch" => {
            keyboard::parse_rgb(arg)?;
            let suffix = keyboard::suffix(vm);
            vm.draft
                .fields
                .insert(format!("rgb{suffix}"), arg.to_ascii_uppercase());
            vm.draft.mark(4);
        }
        "rgb-slider" => {
            let (ch, val_s) = idx()?;
            let val = val_s.parse::<u8>().ok()?;
            let suffix = keyboard::suffix(vm);
            let cur = keyboard::current(vm).0;
            let mut rgb = keyboard::parse_rgb(&cur).unwrap_or([102, 238, 209]);
            match ch {
                "r" => rgb[0] = val,
                "g" => rgb[1] = val,
                "b" => rgb[2] = val,
                _ => return None,
            }
            vm.draft.fields.insert(
                format!("rgb{suffix}"),
                format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2]),
            );
            vm.draft.mark(4);
        }
        "brightness-slider" => {
            let val = num()?.min(keyboard::max_brightness(vm) as usize);
            let suffix = keyboard::suffix(vm);
            vm.draft
                .fields
                .insert(format!("level{suffix}"), val.to_string());
            vm.draft.mark(4);
        }
        "lights" => *call = Some(keyboard::write(vm)?),
        "boot-flash-save" => *call = Some(keyboard::save_boot_flash(vm)?),
        "boot-flash-read" => *call = Some(Call::Read("GetHardwareBootLightingJSON")),
        "toggle-wheel" => vm.color_wheel_open = !vm.color_wheel_open,
        "wheel-pick" => {
            let (xs, ys) = idx()?;
            let (nx, ny) = (xs.parse::<f32>().ok()?, ys.parse::<f32>().ok()?);
            let cur = keyboard::parse_rgb(&keyboard::current(vm).0).unwrap_or([102, 238, 209]);
            let (_, _, cur_v) = crate::color_wheel::rgb_to_hsv(cur[0], cur[1], cur[2]);
            let v = if cur_v < 0.15 { 1.0 } else { cur_v };
            let [r, g, b] = crate::color_wheel::pick_at(nx, ny, v)?;
            vm.picker_hue = crate::color_wheel::rgb_to_hsv(r, g, b).0;
            let suffix = keyboard::suffix(vm);
            vm.draft
                .fields
                .insert(format!("rgb{suffix}"), format!("#{r:02X}{g:02X}{b:02X}"));
            vm.draft.mark(4);
        }
        "sv-pick" => {
            let (xs, ys) = idx()?;
            let (nx, ny) = (xs.parse::<f32>().ok()?, ys.parse::<f32>().ok()?);
            let [r, g, b] = crate::color_wheel::pick_sv(nx, ny, vm.picker_hue)?;
            let suffix = keyboard::suffix(vm);
            vm.draft
                .fields
                .insert(format!("rgb{suffix}"), format!("#{r:02X}{g:02X}{b:02X}"));
            vm.draft.mark(4);
        }
        "hue-pick" => {
            let nx = arg.parse::<f32>().ok()?;
            let cur = keyboard::parse_rgb(&keyboard::current(vm).0).unwrap_or([102, 238, 209]);
            let (_, s, v) = crate::color_wheel::rgb_to_hsv(cur[0], cur[1], cur[2]);
            let sat = if s < 0.02 { 1.0 } else { s };
            let val = if v < 0.02 { 1.0 } else { v };
            let (hue, [r, g, b]) = crate::color_wheel::pick_hue(nx, sat, val)?;
            vm.picker_hue = hue;
            let suffix = keyboard::suffix(vm);
            vm.draft
                .fields
                .insert(format!("rgb{suffix}"), format!("#{r:02X}{g:02X}{b:02X}"));
            vm.draft.mark(4);
        }
        "save-swatch" => {
            let [r, g, b] = keyboard::parse_rgb(&keyboard::current(vm).0)?;
            let hex = format!("#{r:02X}{g:02X}{b:02X}");
            let builtin = [
                "#66EED1", "#8FB5FF", "#B193FF", "#FF839B", "#FFD06A", "#FFFFFF", "#000000",
            ];
            if !builtin.contains(&hex.as_str()) && !vm.pref.custom_colors.iter().any(|c| c == &hex)
            {
                if vm.pref.custom_colors.len() >= 8 {
                    vm.pref.custom_colors.remove(0);
                }
                vm.pref.custom_colors.push(hex);
            }
        }
        "remove-swatch" => {
            let hex = arg.to_ascii_uppercase();
            let before = vm.pref.custom_colors.len();
            vm.pref.custom_colors.retain(|c| c != &hex);
            if vm.pref.custom_colors.len() == before {
                return None;
            }
        }
        _ => return Some(Dispatch::Skip),
    }
    Some(Dispatch::Handled)
}
