// SPDX-License-Identifier: GPL-3.0-or-later
//! Describe edits using the saved state and drafts, independent of the visible page.
use crate::{
    keyboard,
    model::{array, Draft, Vm, MODES},
    settings::HUBS,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use ucc_i18n::Message::*;
use ucc_ui::PendingChangeItem;

fn delta(out: &mut Vec<String>, name: &str, old: &str, new: &str) {
    if old != new {
        let show = |s: &str| {
            if s.is_empty() {
                "—".to_string()
            } else {
                s.to_string()
            }
        };
        out.push(format!("{name} {} → {}", show(old), show(new)));
    }
}

fn profile(v: &Vm) -> Vec<String> {
    let d = &v.draft;
    let (Some(p), Some(base)) = (&d.profile, &d.original_profile) else {
        return vec![];
    };
    let mut before = Draft::default();
    before.load_profile_with(base.clone(), v.get("GetCustomKeyboardProfilesJSON"));
    let mut out = vec![];
    for (key, label) in [
        ("name", v.t(ProfileName)),
        ("display", v.t(Screenshot)),
        ("keys", v.t(KeysLevel)),
        ("pl0", "PL1"),
        ("pl1", "PL2"),
        ("pl2", "PL4"),
        ("ctgp", "cTGP"),
    ] {
        delta(&mut out, label, before.value(key), d.value(key));
    }
    for (key, label, old, cur) in [
        ("governor", "Governor", &base.cpu.governor, &p.cpu.governor),
        (
            "epp",
            "EPP",
            &base.cpu.energy_performance_preference,
            &p.cpu.energy_performance_preference,
        ),
    ] {
        delta(&mut out, label, old, d.fields.get(key).unwrap_or(cur));
    }
    delta(
        &mut out,
        v.t(Fans),
        v.fan_label(&base.fan.fan_profile),
        v.fan_label(&p.fan.fan_profile),
    );
    let flag = |x| v.t(if x { On } else { Off });
    delta(
        &mut out,
        v.t(CoolerShort),
        flag(base.fan.auto_control_wc),
        flag(p.fan.auto_control_wc),
    );
    let cores = |ids: &Option<Vec<u32>>| {
        ids.as_ref().map_or_else(
            || v.t(All).to_owned(),
            |set| {
                set.iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            },
        )
    };
    delta(
        &mut out,
        v.t(LogicalCpus),
        &cores(&base.cpu.enabled_cores),
        &cores(&p.cpu.enabled_cores),
    );
    if out.is_empty()
        && !array(v.get("GetProfilesJSON"))
            .iter()
            .any(|o| o["id"] == p.id)
    {
        out.push(format!("{} · {}", v.t(NewProfile), p.name));
    }
    out
}

fn cooling(v: &Vm) -> Vec<String> {
    let mut out = vec![];
    let (Some(a), Some(b)) = (&v.draft.original_fans, &v.draft.fans) else {
        return out;
    };
    for (name, old, new) in [
        ("CPU", &a.table_cpu, &b.table_cpu),
        ("dGPU", &a.table_gpu, &b.table_gpu),
        (
            v.t(CoolerShort),
            &a.table_water_cooler_fan,
            &b.table_water_cooler_fan,
        ),
    ] {
        let old_map: BTreeMap<i32, u8> = old.iter().map(|p| (p.temp, p.speed)).collect();
        let new_map: BTreeMap<i32, u8> = new.iter().map(|p| (p.temp, p.speed)).collect();
        let temps: BTreeSet<i32> = old_map.keys().chain(new_map.keys()).copied().collect();
        for temp in temps {
            let before = old_map
                .get(&temp)
                .map(|s| format!("{s}%"))
                .unwrap_or_default();
            let after = new_map
                .get(&temp)
                .map(|s| format!("{s}%"))
                .unwrap_or_default();
            delta(&mut out, &format!("{name} {temp} °C"), &before, &after);
        }
    }
    let voltage = |level: u8| {
        [v.t(Off), "7 V", "8 V", "11 V"]
            .get(level as usize)
            .copied()
            .unwrap_or("—")
    };
    let old_pump: BTreeMap<i32, u8> = a.table_pump.iter().map(|p| (p.temp, p.speed)).collect();
    let new_pump: BTreeMap<i32, u8> = b.table_pump.iter().map(|p| (p.temp, p.speed)).collect();
    let pump_temps: BTreeSet<i32> = old_pump.keys().chain(new_pump.keys()).copied().collect();
    for temp in pump_temps {
        let before = old_pump.get(&temp).map(|&s| voltage(s)).unwrap_or_default();
        let after = new_pump.get(&temp).map(|&s| voltage(s)).unwrap_or_default();
        delta(&mut out, &format!("{} {temp} °C", v.t(Pump)), before, after);
    }
    out
}

fn policy(v: &Vm) -> Vec<String> {
    let mut out = vec![];
    let Some(new) = &v.draft.policy else {
        return out;
    };
    let old = v.get("GetPowerDeviceSettingsJSON");
    let flag = |val: &Value| v.t(if val == true { On } else { Off });
    delta(
        &mut out,
        v.t(PowerPolicyEnabled),
        flag(&old["enabled"]),
        flag(&new["enabled"]),
    );
    delta(
        &mut out,
        v.t(Wake),
        flag(&old["lid"]["wakeOnlyLidAndKeyboard"]),
        flag(&new["lid"]["wakeOnlyLidAndKeyboard"]),
    );
    for (m, caption) in MODES.into_iter().zip(["AC", "Type-C", v.t(Battery)]) {
        for (key, field) in [("governor", "Governor"), ("epp", "EPP"), ("aspm", "ASPM")] {
            delta(
                &mut out,
                &format!("{caption} {field}"),
                old["cpu"][m][key].as_str().unwrap_or(""),
                new["cpu"][m][key].as_str().unwrap_or(""),
            );
        }
        for item in array(&new["devices"]) {
            let key = format!("{m}_val");
            let prior = array(&old["devices"])
                .iter()
                .find(|r| r["path"] == item["path"])
                .unwrap_or(&Value::Null);
            delta(
                &mut out,
                &format!("{} {caption}", item["name"].as_str().unwrap_or("USB")),
                prior[&key].as_str().unwrap_or(""),
                item[&key].as_str().unwrap_or(""),
            );
        }
    }
    out
}

// Reverting a control to its saved value should clear its pending indicator.
pub fn reconcile(v: &mut Vm) {
    if v.draft.dirty.contains(&1) && v.draft.profile.is_some() && profile(v).is_empty() {
        v.draft.dirty.remove(&1);
    }
    if v.draft.dirty.contains(&3) && v.draft.policy.is_some() && policy(v).is_empty() {
        v.draft.dirty.remove(&3);
    }
    if v.draft.dirty.contains(&4) && v.route.0 == 4 {
        let key = keyboard::suffix(v);
        let (rgb, level) = keyboard::baseline(v, v.route.1, v.selected);
        for (prefix, old) in [("rgb", rgb), ("level", level)] {
            let name = format!("{prefix}{key}");
            let matches_old = match (prefix, v.draft.fields.get(&name)) {
                ("rgb", Some(cur)) => {
                    keyboard::parse_rgb(cur).is_some()
                        && keyboard::parse_rgb(cur) == keyboard::parse_rgb(&old)
                }
                (_, Some(cur)) => cur == &old,
                _ => false,
            };
            if !old.is_empty() && matches_old {
                v.draft.fields.remove(&name);
            }
        }
        if !v
            .draft
            .fields
            .keys()
            .any(|k| k.starts_with("rgb") || k.starts_with("level"))
        {
            v.draft.dirty.remove(&4);
        }
    }
}

pub fn pending(v: &Vm) -> Vec<PendingChangeItem> {
    let mut rows = vec![];
    for &hub in &v.draft.dirty {
        if hub == 4 {
            for (tab, mode) in [(0, 0), (1, 0), (1, 1), (1, 2), (2, 0)] {
                let key = format!("{tab}-{mode}");
                let rgb = v.draft.fields.get(&format!("rgb{key}"));
                let level = v.draft.fields.get(&format!("level{key}"));
                if rgb.is_none() && level.is_none() {
                    continue;
                }
                let mut out = vec![];
                let section = v.t([Keyboard, Bar, Logo][tab]);
                if tab == 0 {
                    out.push(format!(
                        "{} {} / {}",
                        v.t(Selected),
                        v.draft.zones.len(),
                        keyboard::count(v)
                    ));
                } else if tab == 1 {
                    out.push(["AC", "Type-C", v.t(Battery)][mode].to_string());
                }
                let (old_color, old_level) = keyboard::baseline(v, tab, mode);
                for (value, label, old) in [
                    (level, v.t(Brightness), old_level),
                    (rgb, v.t(ColorName), old_color),
                ] {
                    if let Some(value) = value {
                        if old.is_empty() {
                            out.push(format!("{label} {value}"))
                        } else {
                            delta(&mut out, label, &old, value)
                        }
                    }
                }
                rows.push(PendingChangeItem {
                    hub: 4,
                    section: section.into(),
                    detail: out.join("  ·  ").into(),
                    jump_cmd: format!("jump-light:{key}").into(),
                    discard_cmd: format!("discard-light:{key}").into(),
                });
            }
            continue;
        }
        let details = match hub {
            1 => profile(v),
            2 => cooling(v),
            3 => policy(v),
            _ => vec![],
        };
        let tab = if hub == 2
            && v.draft
                .original_fans
                .as_ref()
                .zip(v.draft.fans.as_ref())
                .is_some_and(|(a, b)| a.table_pump != b.table_pump)
        {
            2
        } else {
            0
        };
        rows.push(PendingChangeItem {
            hub: hub as i32,
            section: v.t(HUBS[hub]).into(),
            detail: details.join("  ·  ").into(),
            jump_cmd: format!("jump:{hub}:{tab}").into(),
            discard_cmd: format!("discard-hub:{hub}").into(),
        });
    }
    rows
}
