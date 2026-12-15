// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::{effects::PRESETS, keyboard};
use ucc_core::UccProfile;
use ucc_ui::{Comparison, DeltaRow};
pub fn template(v: &Vm, n: usize) -> Option<UccProfile> {
    let name = PRESETS.get(n)?.0;
    if n == 5 {
        let mut copy: UccProfile =
            serde_json::from_value(v.get("GetActiveProfileJSON").clone()).ok()?;
        copy.name = name.into();
        return Some(copy);
    }
    let mut p = UccProfile::new(format!("template-{n}"), name);
    let mode = ["Silent", "Quiet", "Balanced", "Cool", "Freezy"][n];
    let source = array(v.get("GetFanProfileNames")).iter().find(|f| {
        f["name"]
            .as_str()
            .is_some_and(|s| s.trim_end_matches(" [Built-in]") == mode)
    });
    p.fan.fan_profile = source
        .and_then(|s| s["id"].as_str())
        .map_or_else(|| format!("fan-{}", mode.to_lowercase()), str::to_owned);
    let governor = if n < 3 { "powersave" } else { "performance" };
    if array(v.get("GetAvailableGovernors"))
        .iter()
        .any(|g| g == governor)
    {
        p.cpu.governor = governor.into();
    }
    let epp = [
        "power",
        "balance_power",
        "balance_performance",
        "performance",
        "performance",
    ][n];
    if array(v.get("GetAvailableEPPs")).iter().any(|g| g == epp) {
        p.cpu.energy_performance_preference = epp.into();
    }
    p.display.brightness = [40, 60, 70, 80, 90][n];
    p.display.use_brightness = true;
    Some(p)
}
pub fn source(v: &Vm, key: &str) -> Option<UccProfile> {
    if let Some(n) = key.strip_prefix("kit:") {
        return template(v, n.parse().ok()?);
    }
    let row = if key.is_empty() {
        v.get("GetActiveProfileJSON")
    } else {
        array(v.get("GetProfilesJSON"))
            .iter()
            .find(|p| p["id"] == key)?
    };
    serde_json::from_value(row.clone()).ok()
}
pub fn subject(v: &Vm) -> Option<UccProfile> {
    if let Some(n) = v.template {
        return template(v, n);
    }
    v.draft.build_profile().or_else(|| v.draft.profile.clone())
}
fn line(v: &Vm, p: &UccProfile) -> String {
    if !p.fan.table_cpu.is_empty() {
        return p
            .fan
            .table_cpu
            .iter()
            .enumerate()
            .map(|(i, f)| {
                format!(
                    "{}{} {}",
                    if i == 0 { "M" } else { "L" },
                    (f.temp.clamp(20, 100) - 20) * 2,
                    100 - i32::from(f.speed)
                )
            })
            .collect();
    }
    let name = v.fan_label(&p.fan.fan_profile);
    let (cpu, _, _) = builtin_preset_curves(name);
    mini_curve_path(&cpu)
}
pub fn update(v: &Vm, ui: &Shell) {
    let Some(a) = subject(v) else { return };
    let active_prof = source(v, "");
    let all_profiles = array(v.get("GetProfilesJSON"));

    let b = source(v, &v.comparison)
        .filter(|cand| cand.id != a.id || v.template.is_some())
        .or_else(|| active_prof.filter(|p| p.id != a.id))
        .or_else(|| {
            all_profiles.iter().find_map(|row| {
                let id = string(&row["id"]);
                (id != a.id).then(|| source(v, &id)).flatten()
            })
        })
        .or_else(|| (0..5).filter_map(|i| template(v, i)).find(|p| p.id != a.id))
        .unwrap_or_else(|| a.clone());

    let mut kits = vec![];
    for (i, (s, _)) in PRESETS.iter().enumerate() {
        kits.push(choice(*s, format!("template:{i}"), v.template == Some(i)));
    }
    let mut options = vec![];
    let active_id = v.get("GetActiveProfileJSON")["id"].as_str().unwrap_or("");
    for row in all_profiles {
        let id = string(&row["id"]);
        if v.template.is_none() && id == a.id {
            continue;
        }
        let name = string(&row["name"]);
        let title = if id == active_id {
            format!("{name} · {}", v.t(Active))
        } else {
            name
        };
        options.push(choice(title, format!("compare:{id}"), b.id == id));
    }
    for (i, (s, _)) in PRESETS.iter().take(5).enumerate() {
        let kit_id = format!("template-{i}");
        if a.id == kit_id {
            continue;
        }
        options.push(choice(
            format!("{} · {s}", v.t(Builtin)),
            format!("compare:kit:{i}"),
            b.id == kit_id,
        ));
    }

    let mut rows = vec![];
    let mut add = |name: &str, l: String, r: String| {
        rows.push(DeltaRow {
            label: name.into(),
            different: l != r,
            left: l.into(),
            right: r.into(),
        })
    };
    let watts = |w: Option<i32>| w.map_or_else(|| v.t(Automatic).into(), |x| format!("{x} W"));
    let mut limits = vec![];
    let mut other_limits = vec![];
    for (i, name) in ["PL1", "PL2", "PL4"].into_iter().enumerate() {
        let get = |p: &UccProfile| p.odm_power_limits.get(i).map(|w| *w as i32);
        limits.push(get(&a).unwrap_or(0));
        other_limits.push(get(&b).unwrap_or(0));
        add(name, watts(get(&a)), watts(get(&b)));
    }
    let gpu = |p: &UccProfile| {
        watts(
            p.nvidia_ctgp_offset
                .and_then(|d| v.gpu_ctgp_range().map(|(w, _, _)| w + d)),
        )
    };
    add("cTGP", gpu(&a), gpu(&b));
    add(
        "Dynamic Boost",
        watts(a.nvidia_dynamic_boost_w.map(i32::from)),
        watts(b.nvidia_dynamic_boost_w.map(i32::from)),
    );
    add(
        v.t(Cooling),
        v.fan_label(&a.fan.fan_profile).into(),
        v.fan_label(&b.fan.fan_profile).into(),
    );
    add("Governor", a.cpu.governor.clone(), b.cpu.governor.clone());
    add(
        "EPP",
        a.cpu.energy_performance_preference.clone(),
        b.cpu.energy_performance_preference.clone(),
    );
    add(
        v.t(Screenshot),
        format!("{}%", a.display.brightness),
        format!("{}%", b.display.brightness),
    );
    add(
        v.t(Backlight),
        keyboard::link_name(v, &a),
        keyboard::link_name(v, &b),
    );
    ui.set_comparison(Comparison {
        kits: list(kits),
        options: list(options),
        kit: v.template.is_some(),
        expanded: v.compare_open,
        title: a.name.clone().into(),
        other: b.name.clone().into(),
        rows: list(rows),
        limits: list(limits),
        other_limits: list(other_limits),
        curve: line(v, &a).into(),
        other_curve: line(v, &b).into(),
    });
}
