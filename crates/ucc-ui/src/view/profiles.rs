// SPDX-License-Identifier: GPL-3.0-or-later
use super::catalog;
use super::helpers::{choice, list, set_model};
use super::lighting;
use super::settings::build_cpu_policy_rows;
use crate::{device_policy, model::*};
use serde_json::Value;
use slint::SharedString;
use ucc_i18n::Message::*;
use ucc_ui::{Choice, CoreClusterData, CoreSingleData, ProfileListItem, Shell};

pub(super) fn update_profiles(ui: &Shell, v: &Vm) {
    catalog::update(v, ui);
    let t = |m| v.t(m);
    let active = v.get("GetActiveProfileJSON");
    let active_id = active["id"].as_str().unwrap_or("");
    let all_profiles = array(v.get("GetProfilesJSON"));
    let custom_ids: Vec<&str> = array(v.get("GetCustomProfilesJSON"))
        .iter()
        .filter_map(|p| p["id"].as_str())
        .collect();

    let mut visible_profiles: Vec<&Value> = all_profiles
        .iter()
        .filter(|p| {
            let id = p["id"].as_str().unwrap_or("");
            custom_ids.contains(&id) || !v.pref.hidden_builtin_profiles.iter().any(|h| h == id)
        })
        .collect();

    visible_profiles.sort_by_key(|r| custom_ids.contains(&r["id"].as_str().unwrap_or_default()));
    let q = v.profile_search.trim().to_lowercase();
    let list_items: Vec<ProfileListItem> = visible_profiles
        .iter()
        .filter(|p| q.is_empty() || string(&p["name"]).to_lowercase().contains(&q))
        .map(|p| {
            let id = string(&p["id"]);
            let name = string(&p["name"]);
            let is_custom = custom_ids.contains(&id.as_str());
            let is_active = id == active_id;
            let is_selected = v.draft.profile.as_ref().is_some_and(|d| d.id == id);
            let is_pinned = v.pref.pinned_profiles.iter().any(|x| x == &id);
            let sub = format!(
                "{}{}",
                if is_active {
                    format!("● {} · ", t(ActiveWord))
                } else {
                    String::new()
                },
                t(if is_custom { Custom } else { Builtin })
            );
            ProfileListItem {
                id: id.into(),
                name: name.into(),
                sub: sub.into(),
                active: is_active,
                selected: is_selected,
                pinned: is_pinned,
                builtin: !is_custom,
            }
        })
        .collect();

    ui.set_catalog_count(format!("{} / {}", list_items.len(), visible_profiles.len()).into());
    ui.set_profile_search(v.profile_search.clone().into());
    set_model(
        ui.get_profile_items(),
        |m| ui.set_profile_items(m),
        list_items,
    );

    let selected_id = v
        .draft
        .profile
        .as_ref()
        .map(|p| p.id.as_str())
        .unwrap_or(active_id);
    let base_id = if v.new_profile_base.is_empty() {
        selected_id
    } else {
        v.new_profile_base.as_str()
    };
    let mut base_choices: Vec<Choice> = all_profiles
        .iter()
        .filter_map(|p| {
            let id = p["id"].as_str()?;
            let name = string(&p["name"]);
            Some(choice(
                name,
                format!("set-profile-base:{id}"),
                id == base_id,
            ))
        })
        .collect();
    base_choices.extend(
        crate::effects::PRESETS
            .iter()
            .enumerate()
            .map(|(i, (n, _))| {
                choice(
                    format!("{} · {n}", t(Builtin)),
                    format!("set-profile-base:kit:{i}"),
                    base_id == format!("kit:{i}"),
                )
            }),
    );
    let base_name = catalog::source(v, base_id).map_or_else(|| t(Automatic).into(), |p| p.name);
    ui.set_profile_new_open(v.new_profile_open);
    ui.set_profile_new_name(v.draft.value("new-profile-name").into());
    ui.set_profile_base_name(base_name.into());
    set_model(
        ui.get_profile_base_choices(),
        |m| ui.set_profile_base_choices(m),
        base_choices,
    );
    ui.set_profile_can_delete(!visible_profiles.is_empty());
    ui.set_profile_has_hidden_builtins(!v.pref.hidden_builtin_profiles.is_empty());

    if let Some(p) = &v.draft.profile {
        lighting::links(ui, v, p);
        ui.set_edit_id(p.id.clone().into());
        ui.set_edit_name(v.draft.value("name").into());
        ui.set_edit_builtin(!custom_ids.contains(&p.id.as_str()));
        ui.set_edit_pinned(v.pref.pinned_profiles.iter().any(|x| x == &p.id));
        ui.set_edit_active(p.id == active_id);
        ui.set_editor_subtab(v.editor_subtab as i32);
        ui.set_pro_mode(v.pro);
        ui.set_fan_preset_name(v.fan_label(&p.fan.fan_profile).into());

        let mut fan_choices: Vec<Choice> = v
            .visible_builtins()
            .filter_map(|f| {
                let id = f["id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .or_else(|| f["name"].as_str())?;
                let name = f["name"].as_str().unwrap_or(id);
                Some(choice(
                    name,
                    format!("set-fan:{id}"),
                    v.fan_same(f, &p.fan.fan_profile),
                ))
            })
            .collect();
        fan_choices.extend(
            array(v.get("GetCustomFanProfilesJSON"))
                .iter()
                .filter_map(|f| {
                    let id = f["id"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .or_else(|| f["name"].as_str())?;
                    let name = f["name"].as_str().unwrap_or(id);
                    Some(choice(
                        name,
                        format!("set-fan:{id}"),
                        v.fan_same(f, &p.fan.fan_profile),
                    ))
                }),
        );
        set_model(
            ui.get_fan_preset_choices(),
            |m| ui.set_fan_preset_choices(m),
            fan_choices,
        );

        ui.set_profile_auto_wc(p.fan.auto_control_wc);
        ui.set_profile_display(
            v.draft
                .value("display")
                .parse::<i32>()
                .unwrap_or(65)
                .clamp(0, 100),
        );
        let ref_mode = v
            .draft
            .fields
            .get("refresh_mode")
            .and_then(|s| ucc_core::DisplayRefreshRateMode::parse_str(s))
            .unwrap_or_else(|| p.display.effective_refresh_rate_mode());
        let cur_hz = v
            .draft
            .value("refresh_hz")
            .parse::<i32>()
            .ok()
            .filter(|&hz| (1..=1000).contains(&hz))
            .unwrap_or_else(|| {
                if p.display.refresh_rate > 0 {
                    p.display.refresh_rate
                } else {
                    v.available_refresh_rates(-1).first().copied().unwrap_or(60)
                }
            });
        let hz_choices: Vec<Choice> = v
            .available_refresh_rates(cur_hz)
            .into_iter()
            .map(|hz| {
                choice(
                    format!("{hz} Hz"),
                    format!("set-refresh-hz:{hz}"),
                    hz == cur_hz,
                )
            })
            .collect();
        ui.set_profile_refresh_mode(ref_mode.as_str().into());
        ui.set_profile_refresh_hz_label(format!("{cur_hz} Hz").into());
        set_model(
            ui.get_profile_refresh_hz_choices(),
            |m| ui.set_profile_refresh_hz_choices(m),
            hz_choices,
        );
        let kb_str = v.draft.value("keys");
        let kb_max = v.get("GetKeyboardBacklightCapabilitiesJSON")["maxBrightness"]
            .as_i64()
            .unwrap_or(0) as i32;
        ui.set_profile_kb_max(kb_max.max(0));
        ui.set_profile_kb_on(!kb_str.is_empty());
        let kb_val = kb_str.parse::<i32>().unwrap_or(120).clamp(0, kb_max.max(1));
        ui.set_profile_kb_val(kb_val);
        let kb_pct = if kb_max > 0 {
            ((kb_val * 100 + kb_max / 2) / kb_max).clamp(0, 100)
        } else {
            0
        };
        ui.set_profile_kb_pct(kb_pct);

        let (lo, hi) = v
            .boost_range()
            .map_or((0, 0), |(lo, hi)| (i32::from(lo), i32::from(hi)));
        ui.set_profile_boost_min(lo);
        ui.set_profile_boost_max(hi);
        ui.set_profile_boost_val(p.nvidia_dynamic_boost_w.map_or(-1, i32::from));
        let pl_max = v.hw_power_limits();
        ui.set_profile_pl1_max(pl_max[0] as i32);
        ui.set_profile_pl2_max(pl_max[1] as i32);
        ui.set_profile_pl4_max(pl_max[2] as i32);
        let has_pl = !v.draft.value("pl0").is_empty();
        ui.set_profile_has_pl(has_pl);
        ui.set_profile_pl1(
            v.draft
                .value("pl0")
                .parse::<i32>()
                .unwrap_or(45)
                .clamp(5, pl_max[0] as i32),
        );
        ui.set_profile_pl2(
            v.draft
                .value("pl1")
                .parse::<i32>()
                .unwrap_or(75)
                .clamp(5, pl_max[1] as i32),
        );
        ui.set_profile_pl4(
            v.draft
                .value("pl2")
                .parse::<i32>()
                .unwrap_or(115)
                .clamp(5, pl_max[2] as i32),
        );
        if let Some((def_w, min_w, max_w)) = v.gpu_ctgp_range() {
            let ctgp_text = v.draft.value("ctgp");
            let ctgp_active = !ctgp_text.is_empty();
            let offset = ctgp_text.parse::<i32>().unwrap_or(0);
            ui.set_profile_ctgp_supported(true);
            ui.set_profile_ctgp_base(def_w);
            ui.set_profile_ctgp_min(min_w);
            ui.set_profile_ctgp_max(max_w);
            ui.set_profile_ctgp_active(ctgp_active);
            ui.set_profile_ctgp_val((def_w + offset).clamp(min_w, max_w));
        } else {
            ui.set_profile_ctgp_supported(false);
        }
        let cur_gov = v
            .draft
            .fields
            .get("governor")
            .unwrap_or(&p.cpu.governor)
            .as_str();
        let avail_govs = array(v.get("GetAvailableGovernors"));
        let gov_choices: Vec<Choice> = device_policy::VALID_GOVERNORS[1..]
            .iter()
            .copied()
            .filter(|val| avail_govs.is_empty() || avail_govs.iter().any(|a| a == *val))
            .map(|val| choice(val, format!("set-profile-gov:{val}"), val == cur_gov))
            .collect();
        ui.set_profile_gov(cur_gov.into());
        set_model(
            ui.get_profile_gov_choices(),
            |m| ui.set_profile_gov_choices(m),
            gov_choices,
        );

        let cur_epp = v
            .draft
            .fields
            .get("epp")
            .unwrap_or(&p.cpu.energy_performance_preference)
            .as_str();
        let avail_epps = array(v.get("GetAvailableEPPs"));
        let epp_choices: Vec<Choice> = device_policy::VALID_EPP[1..]
            .iter()
            .copied()
            .filter(|val| avail_epps.is_empty() || avail_epps.iter().any(|a| a == *val))
            .map(|val| choice(val, format!("set-profile-epp:{val}"), val == cur_epp))
            .collect();
        ui.set_profile_epp(cur_epp.into());
        set_model(
            ui.get_profile_epp_choices(),
            |m| ui.set_profile_epp_choices(m),
            epp_choices,
        );
        ui.set_json_path(v.draft.value("path").into());

        // CPU Cores (sorted numerically P0..P7, then E L2 #8..#11)
        let topo = v.get("GetCpuTopologyJSON");
        let all_groups = groups(topo);
        let locked: Vec<u32> = array(topo)
            .iter()
            .filter(|c| c["hotpluggable"] == false)
            .filter_map(|c| c["id"].as_u64().and_then(|id| u32::try_from(id).ok()))
            .collect();
        let is_enabled = |id: u32| p.cpu.enabled_cores.as_ref().is_none_or(|a| a.contains(&id));
        let mut p_cores = Vec::new();
        let mut e_clusters = Vec::new();
        let mut total_cores = 0usize;
        let mut on_cores = 0usize;
        for (gname, ids) in all_groups {
            total_cores += ids.len();
            let cluster_on = ids.iter().filter(|&&id| is_enabled(id)).count();
            on_cores += cluster_on;
            if ids.len() == 1 && gname.starts_with('P') {
                let id = ids[0];
                let l2 = gname
                    .split_once("L2 ")
                    .and_then(|(_, n)| n.parse::<i32>().ok())
                    .unwrap_or(-1);
                p_cores.push(CoreSingleData {
                    id: id as i32,
                    l2,
                    enabled: is_enabled(id),
                    locked: locked.contains(&id),
                });
            } else {
                let cores: Vec<CoreSingleData> = ids
                    .iter()
                    .map(|&id| CoreSingleData {
                        id: id as i32,
                        l2: 0,
                        enabled: is_enabled(id),
                        locked: locked.contains(&id),
                    })
                    .collect();
                let all_on = cluster_on == ids.len();
                e_clusters.push(CoreClusterData {
                    title: gname.replace("L2 ", "L2 #").into(),
                    ratio: format!("{cluster_on}/{}", ids.len()).into(),
                    toggle_label: t(if all_on { ClearAll } else { SelectAll }).into(),
                    toggle_cmd: format!("core:group:{gname}").into(),
                    all_on,
                    cores: list(cores),
                });
            }
        }
        ui.set_cores_summary(format!("{on_cores} / {total_cores}").into());
        set_model(ui.get_p_cores(), |m| ui.set_p_cores(m), p_cores);
        set_model(ui.get_e_clusters(), |m| ui.set_e_clusters(m), e_clusters);
    }

    // Auto switching (canonical PowerSlot / uccd ProfileState keys with legacy read fallback)
    let state_map = &v.get("GetSettingsJSON")["stateMap"];
    let name_for_id = |id: &Value| -> SharedString {
        if id.is_null() || id.as_str().is_some_and(str::is_empty) {
            return t(DefaultOpt).into();
        }
        all_profiles
            .iter()
            .find(|p| p["id"] == *id)
            .map(|p| string(&p["name"]).into())
            .unwrap_or_else(|| string(id).into())
    };
    let assign_choices_for = |slot: PowerSlot| -> Vec<Choice> {
        let key = daemon_state_key(slot);
        let cur = read_state_map_entry(state_map, slot).as_str().unwrap_or("");
        let mut opts = vec![choice(
            t(DefaultOpt),
            format!("state:{key}:"),
            cur.is_empty(),
        )];
        for p in &visible_profiles {
            if let Some(pid) = p["id"].as_str() {
                opts.push(choice(
                    string(&p["name"]),
                    format!("state:{key}:{pid}"),
                    pid == cur,
                ));
            }
        }
        opts
    };
    ui.set_assign_ac(name_for_id(read_state_map_entry(state_map, PowerSlot::Ac)));
    ui.set_assign_tc(name_for_id(read_state_map_entry(
        state_map,
        PowerSlot::TypeC,
    )));
    ui.set_assign_bat(name_for_id(read_state_map_entry(
        state_map,
        PowerSlot::Battery,
    )));
    ui.set_assign_wc(name_for_id(read_state_map_entry(
        state_map,
        PowerSlot::WaterCooler,
    )));
    set_model(
        ui.get_assign_ac_choices(),
        |m| ui.set_assign_ac_choices(m),
        assign_choices_for(PowerSlot::Ac),
    );
    set_model(
        ui.get_assign_tc_choices(),
        |m| ui.set_assign_tc_choices(m),
        assign_choices_for(PowerSlot::TypeC),
    );
    set_model(
        ui.get_assign_bat_choices(),
        |m| ui.set_assign_bat_choices(m),
        assign_choices_for(PowerSlot::Battery),
    );
    set_model(
        ui.get_assign_wc_choices(),
        |m| ui.set_assign_wc_choices(m),
        assign_choices_for(PowerSlot::WaterCooler),
    );
    ui.set_assign_now_source(ui.get_power());
    ui.set_assign_now_profile(active["name"].as_str().unwrap_or("—").into());

    let mut cmp_h = Vec::new();
    let mut cmp_g = Vec::new();
    let mut cmp_e = Vec::new();
    let mut cmp_f = Vec::new();
    let mut cmp_d = Vec::new();
    for (label, slot) in [
        ("AC", PowerSlot::Ac),
        ("Type-C", PowerSlot::TypeC),
        (t(Battery), PowerSlot::Battery),
    ] {
        let target_id = read_state_map_entry(state_map, slot);
        if let Some(prof) = all_profiles
            .iter()
            .find(|p| p["id"] == *target_id)
            .or_else(|| all_profiles.first())
        {
            cmp_h.push(format!("{label}: {}", string(&prof["name"])).into());
            cmp_g.push(string(&prof["cpu"]["governor"]).into());
            cmp_e.push(string(&prof["cpu"]["energyPerformancePreference"]).into());
            cmp_f.push(
                v.fan_label(prof["fan"]["fanProfile"].as_str().unwrap_or(""))
                    .into(),
            );
            cmp_d.push(format!("{}%", prof["display"]["brightness"].as_u64().unwrap_or(65)).into());
        }
    }
    set_model(
        ui.get_compare_headers(),
        |m| ui.set_compare_headers(m),
        cmp_h,
    );
    set_model(ui.get_compare_govs(), |m| ui.set_compare_govs(m), cmp_g);
    set_model(ui.get_compare_epps(), |m| ui.set_compare_epps(m), cmp_e);
    set_model(ui.get_compare_fans(), |m| ui.set_compare_fans(m), cmp_f);
    set_model(
        ui.get_compare_displays(),
        |m| ui.set_compare_displays(m),
        cmp_d,
    );

    ui.set_policy_dirty(v.draft.dirty.contains(&3));
    ui.set_active_power_col(string(&v.get("GetPowerPolicyJSON")["real_power_source"]).into());
    set_model(
        ui.get_cpu_policy_rows(),
        |m| ui.set_cpu_policy_rows(m),
        build_cpu_policy_rows(v),
    );

    ui.set_gate_status(
        t(if Feature::Rapl.advertised(v.get("GetCapabilitiesJSON")) {
            Advertised
        } else {
            Unsupported
        })
        .into(),
    );
}
