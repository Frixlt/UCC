// SPDX-License-Identifier: GPL-3.0-or-later
use super::dgpu::update_mux;
use super::helpers::{choice, list, set_model};
use super::routes::device_order;
use crate::{device_policy, model::*};
use serde_json::Value;
use slint::ModelRc;
use ucc_i18n::Message::*;
use ucc_ui::{Choice, DevicePolicyRow, LangOptionData, PolicyTripleRow, Shell};

pub(super) fn charging_profile_info(v: &Vm, id: &str) -> (String, &'static str) {
    match id {
        "high_capacity" | "standard" | "full" => {
            (v.t(ChargeHighCap).into(), v.t(ChargeHighCapDesc))
        }
        "balanced" => (v.t(ChargeBalanced).into(), v.t(ChargeBalancedDesc)),
        "stationary" => (v.t(ChargeStationary).into(), v.t(ChargeStationaryDesc)),
        _ => (
            if id.is_empty() {
                "—".into()
            } else {
                id.into()
            },
            "",
        ),
    }
}

pub(super) fn charging_priority_info(v: &Vm, id: &str) -> (String, &'static str) {
    match id {
        "performance" => (v.t(PriorityPerf).into(), v.t(PriorityPerfDesc)),
        "charge_battery" | "charging" | "battery" => {
            (v.t(PriorityCharge).into(), v.t(PriorityChargeDesc))
        }
        _ => (
            if id.is_empty() {
                "—".into()
            } else {
                id.into()
            },
            "",
        ),
    }
}

pub(super) fn build_cpu_policy_rows(v: &Vm) -> Vec<PolicyTripleRow> {
    let config = v.draft.policy.as_ref().unwrap_or(&Value::Null);
    let avail_gov = array(v.get("GetAvailableGovernors"));
    let avail_epp = array(v.get("GetAvailableEPPs"));
    [
        (
            "governor",
            "Governor",
            device_policy::VALID_GOVERNORS,
            avail_gov,
        ),
        ("epp", "EPP", device_policy::VALID_EPP, avail_epp),
        ("aspm", "PCIe ASPM", device_policy::VALID_ASPM, &[][..]),
    ]
    .into_iter()
    .map(|(k, lbl, allowed, advertised)| {
        let opts_for = |mode: &str, current: &str| -> ModelRc<Choice> {
            let vec: Vec<Choice> = allowed
                .iter()
                .copied()
                .filter(|val| {
                    !val.is_empty()
                        && (k == "aspm"
                            || advertised.is_empty()
                            || advertised.iter().any(|a| a == *val))
                })
                .map(|val| choice(val, format!("set-policy:{mode}:{k}:{val}"), val == current))
                .collect();
            list(vec)
        };
        let ac = string(&config["cpu"]["ac"][k]);
        let tc = string(&config["cpu"]["type_c"][k]);
        let bat = string(&config["cpu"]["bat"][k]);
        PolicyTripleRow {
            label: lbl.into(),
            opts_ac: opts_for("ac", &ac),
            val_ac: ac.into(),
            cmd_ac: format!("policy:ac:{k}").into(),
            opts_tc: opts_for("type_c", &tc),
            val_tc: tc.into(),
            cmd_tc: format!("policy:type_c:{k}").into(),
            opts_bat: opts_for("bat", &bat),
            val_bat: bat.into(),
            cmd_bat: format!("policy:bat:{k}").into(),
        }
    })
    .collect()
}

pub(super) fn build_device_rows(v: &Vm) -> Vec<DevicePolicyRow> {
    let config = v.draft.policy.as_ref().unwrap_or(&Value::Null);
    let mut devs: Vec<_> = array(&config["devices"]).iter().enumerate().collect();
    devs.sort_by_key(|(_, d)| device_order(d));
    devs.into_iter()
        .map(|(i, d)| {
            let ty = d["type"].as_str().unwrap_or("");
            let path = d["path"].as_str().unwrap_or("");
            let allowed: Vec<&str> = ["on", "auto", "off", "active", "inactive", "0", "1"]
                .into_iter()
                .filter(|val| device_policy::is_valid_value(ty, path, val))
                .collect();
            let opts_for = |mode: &str, current: &str| -> ModelRc<Choice> {
                list(
                    allowed
                        .iter()
                        .copied()
                        .map(|val| {
                            choice(val, format!("set-device:{i}:{mode}:{val}"), val == current)
                        })
                        .collect(),
                )
            };
            let ac = string(&d["ac_val"]);
            let tc = string(&d["type_c_val"]);
            let bat = string(&d["bat_val"]);
            DevicePolicyRow {
                name: string(&d["name"]).into(),
                sub: ty.into(),
                opts_ac: opts_for("ac", &ac),
                ac_val: ac.into(),
                cmd_ac: format!("device:{i}:ac").into(),
                opts_tc: opts_for("type_c", &tc),
                tc_val: tc.into(),
                cmd_tc: format!("device:{i}:type_c").into(),
                opts_bat: opts_for("bat", &bat),
                bat_val: bat.into(),
                cmd_bat: format!("device:{i}:bat").into(),
            }
        })
        .collect()
}

pub(super) fn update_settings(ui: &Shell, v: &Vm, backend: &str, opaque: bool, side_eff: i32) {
    let p = &v.pref;

    ui.set_highlight_lang(v.highlight);
    ui.set_lang_filter(v.lang_filter.clone().into());
    let q = v.lang_filter.trim().to_lowercase();
    let langs = [
        (
            "RU",
            "Русский",
            "Russian",
            !p.english,
            "lang:0",
            "ru russian русский",
        ),
        (
            "EN",
            "English",
            "Английский",
            p.english,
            "lang:1",
            "en english английский",
        ),
    ];
    let lang_rows: Vec<LangOptionData> = langs
        .into_iter()
        .filter(|(_, nat, oth, _, _, hay)| {
            q.is_empty()
                || nat.to_lowercase().contains(&q)
                || oth.to_lowercase().contains(&q)
                || hay.contains(&q)
        })
        .map(|(tag, nat, oth, active, cmd, _)| LangOptionData {
            tag: tag.into(),
            native: nat.into(),
            other: oth.into(),
            active,
            cmd: cmd.into(),
        })
        .collect();
    set_model(ui.get_languages(), |m| ui.set_languages(m), lang_rows);

    let eff_theme = p.effective_theme(v.system_dark);
    ui.set_theme_idx(eff_theme);
    ui.set_theme_auto(p.theme_auto);
    ui.set_renderer_mode(p.renderer_mode);
    ui.set_renderer_battery_eco(p.renderer_battery_eco);
    let r_lbl = v.t(RenderRestartHint).replace("{0}", v.active_renderer);
    ui.set_active_renderer_label(r_lbl.split('.').next().unwrap_or("").into());
    ui.set_motion_mode(p.motion);
    ui.set_motion_battery_save(p.motion_battery_save);
    ui.set_recorder(v.recorder);
    ui.set_qt_path(v.draft.value("qt").into());

    ui.set_window_level(p.window);
    ui.set_side_level(side_eff);
    ui.set_linked_side(p.linked_side);
    ui.set_density_idx(p.density);
    ui.set_tint_idx(p.tint);
    ui.set_blur_idx(if backend.is_empty() { 2 } else { p.blur_mode });
    ui.set_compositor_name(backend.into());
    let c_eff = if opaque || eff_theme >= 2 {
        100
    } else {
        (p.window + [5, 10, 15, 100][p.density.clamp(0, 3) as usize]).min(100)
    };
    let w_eff = if opaque || eff_theme >= 2 {
        100
    } else {
        p.window
    };
    let s_eff = if opaque || eff_theme >= 2 {
        100
    } else {
        side_eff
    };
    ui.set_effective_alpha(format!("{w_eff}% / {s_eff}% / {c_eff}%").into());

    update_mux(ui, v);
    let hk_rows: Vec<PolicyTripleRow> = ucc_core::VALID_HOTKEY_IDS
        .iter()
        .filter_map(|&key| {
            let val = v.get("GetHotkeyActionsJSON").get(key)?;
            let cur = string(val);
            let opts: Vec<Choice> = ucc_core::VALID_HOTKEY_ACTIONS
                .iter()
                .copied()
                .map(|act| choice(act, format!("set-hotkey:{key}:{act}"), act == cur))
                .collect();
            Some(PolicyTripleRow {
                label: key.into(),
                opts_ac: list(opts),
                val_ac: cur.into(),
                cmd_ac: format!("hotkey:{key}").into(),
                opts_tc: Default::default(),
                val_tc: Default::default(),
                cmd_tc: Default::default(),
                opts_bat: Default::default(),
                val_bat: Default::default(),
                cmd_bat: Default::default(),
            })
        })
        .collect();
    set_model(ui.get_hotkey_rows(), |m| ui.set_hotkey_rows(m), hk_rows);
    set_model(
        ui.get_ec_rows(),
        |m| ui.set_ec_rows(m),
        super::ec_controls::build_ec_control_rows(v),
    );
    set_model(
        ui.get_ec_actions(),
        |m| ui.set_ec_actions(m),
        super::ec_controls::build_ec_quick_actions(v),
    );
}
