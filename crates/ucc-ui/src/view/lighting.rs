// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::{
    effects::{Frame, Rgb, Scene, PRESETS},
    keyboard,
};
use slint::{Color, Model};
use ucc_ui::{FxPreset, LightPanel};

fn color([r, g, b]: Rgb) -> Color {
    Color::from_rgb_u8(r, g, b)
}
pub(super) fn links(ui: &Shell, v: &Vm, p: &ucc_core::UccProfile) {
    let mut rows = vec![choice(
        v.t(Off),
        "link-light:",
        keyboard::linked(p).is_empty(),
    )];
    rows.extend(keyboard::saved(v).map(|r| {
        choice(
            string(&r["name"]),
            format!("link-light:{}", string(&r["id"])),
            r["id"] == keyboard::linked(p),
        )
    }));
    ui.set_link_name(keyboard::link_name(v, p).into());
    set_model(ui.get_link_options(), |m| ui.set_link_options(m), rows);
}
pub(super) fn update(view: &mut View, ui: &Shell, v: &Vm) {
    let tab = v.route.1;
    let frame = Frame::new(v);
    let s = &frame.scene;
    let mut current = SharedString::default();
    let catalog = Scene::catalog(tab)
        .iter()
        .map(|(code, _)| {
            let title = crate::effects::effect_title(tab, *code, v.pref.english).to_owned();
            if s.code == *code {
                current = title.clone().into()
            }
            choice(title, format!("fx:{code}"), s.code == *code)
        })
        .collect();
    let mut saved_name = v.t(LightingProfiles).into();
    let mut saved_id = SharedString::default();
    let mut saved: Vec<_> = keyboard::saved(v)
        .map(|r| {
            let id = string(&r["id"]);
            let active = v.draft.key_id == id;
            if active {
                saved_name = string(&r["name"]).into();
                saved_id = id.clone().into();
            }
            choice_removable(
                string(&r["name"]),
                format!("led-load:{id}"),
                active,
                format!("led-delete:{id}"),
            )
        })
        .collect();
    for i in 0..PRESETS.len() {
        let id = format!("preset:{i}");
        if v.pref
            .hidden_builtin_lighting_presets
            .iter()
            .any(|h| h == &id)
        {
            continue;
        }
        let title = format!(
            "{} · {}",
            v.t(Builtin),
            crate::effects::theme_title(i, v.pref.english)
        );
        let active = v.draft.key_id == id;
        if active {
            saved_name = title.clone().into();
            saved_id = id.clone().into();
        }
        saved.push(choice_removable(
            title,
            format!("led-preset:{i}"),
            active,
            format!("led-delete:{id}"),
        ));
    }
    let lb_current = keyboard::lightbar_mode(v, tab);
    let lb_modes: Vec<_> = keyboard::LIGHTBAR_MODES
        .iter()
        .enumerate()
        .map(|(i, m)| {
            choice(
                keyboard::lightbar_mode_label(m, v.pref.english),
                format!("lb-mode:{i}"),
                *m == lb_current,
            )
        })
        .collect();
    ui.set_fx(LightPanel {
        presets: list(
            PRESETS
                .iter()
                .enumerate()
                .map(|(i, (_, tones))| FxPreset {
                    name: crate::effects::theme_title(i, v.pref.english).into(),
                    tones: list(tones.map(color).to_vec()),
                    active: v.draft.key_id == format!("preset:{i}"),
                })
                .collect(),
        ),
        catalog: list(catalog),
        current,
        code: i32::from(s.code),
        speed: s.speed as i32,
        dir: s.dir as i32,
        colors: list(s.slots.map(color).to_vec()),
        cycle: s.cycle,
        slot: s.focus.map_or(-1, |i| i as i32),
        saved: list(saved),
        saved_name,
        saved_id,
        name: v.draft.value("led-name").into(),
        staged: v.draft.keymap.is_some()
            || v.draft.fields.contains_key("rgb0-0")
            || v.draft.fields.contains_key("level0-0")
            || (tab == 0 && s.code != 51 && Scene::is_hardware_supported(0, s.code)),
        picker: v.draft.dropper,
        hint: if tab == 0 && s.reactive() {
            v.t(FxTap)
        } else {
            ""
        }
        .into(),
        preview: !Scene::is_hardware_supported(tab, s.code),
        notice: v.t(if tab == 0 { FxPreview } else { FxBarPreview }).into(),
        has_hidden_builtins: !v.pref.hidden_builtin_lighting_presets.is_empty(),
        lb_notify: keyboard::lightbar_notify(v, tab),
        lb_modes: list(lb_modes),
        lb_mode: keyboard::lightbar_mode_label(&lb_current, v.pref.english).into(),
        lb_welcome: keyboard::lightbar_welcome(v, tab),
        lb_notify_label: if v.pref.english {
            "React to notifications"
        } else {
            "Реакция на уведомления"
        }
        .into(),
        lb_mode_label: if v.pref.english {
            "Notification mode"
        } else {
            "Режим уведомлений"
        }
        .into(),
        lb_welcome_label: if v.pref.english {
            "Welcome"
        } else {
            "Приветствие"
        }
        .into(),
        boot_flash_title: if v.pref.english {
            "Controller Flash (pre-OS boot)"
        } else {
            "Память контроллера (до загрузки ОС)"
        }
        .into(),
        boot_flash_info: keyboard::boot_flash_summary(v, tab).into(),
        boot_flash_save_label: if v.pref.english {
            "Save to Flash"
        } else {
            "Сохранить в память"
        }
        .into(),
        boot_flash_read_label: if v.pref.english {
            "Read (0x88)"
        } else {
            "Считать (0x88)"
        }
        .into(),
    });
    view.frame = Some(frame);
    view.advance_light(ui)
}
impl View {
    pub fn advance_light(&self, ui: &Shell) {
        let Some(f) = &self.frame else { return };
        if f.scene.code == 51 {
            return;
        }
        let t = f.scene.time();
        let colors = if f.tab == 0 {
            ui.get_tiles()
                .iter()
                .map(|k| color(f.sample(&k.title, k.x + k.w / 2., k.y + k.h / 2., t)))
                .collect()
        } else {
            (0..48)
                .map(|i| color(f.sample("", i as f32 / 47., 0.5, t)))
                .collect()
        };
        ui.set_fx_frame(list(colors));
    }
}
