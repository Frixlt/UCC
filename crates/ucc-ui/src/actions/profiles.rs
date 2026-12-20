// SPDX-License-Identifier: GPL-3.0-or-later
use super::{io, Dispatch};
use crate::{
    device_policy,
    ipc::{Call, Route},
    keyboard,
    model::*,
    view,
};
use ucc_i18n::Message::*;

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
        "pro" => vm.pro = flag,
        "editor-tab" => vm.editor_subtab = num()?.min(1),
        "pin" => {
            if arg.is_empty() {
                return None;
            }
            if let Some(pos) = vm.pref.pinned_profiles.iter().position(|id| id == arg) {
                vm.pref.pinned_profiles.remove(pos);
            } else {
                vm.pref.pinned_profiles.push(arg.to_string());
            }
        }
        "discard" => vm.restore(hub),
        "activate" => *call = Some(Call::Text("SetActiveProfile", "id", arg.into())),
        "clone" | "pick" | "import" => {
            if vm.draft.dirty.contains(&1) {
                vm.message = Some(Protect);
                return None;
            }
            let mut p = match k {
                "pick" => serde_json::from_value(
                    array(vm.get("GetProfilesJSON"))
                        .iter()
                        .find(|p| p["id"] == arg)?
                        .clone(),
                )
                .ok()?,
                "import" => {
                    ucc_dbus::validate_profile_json(&io::read_file(vm.draft.value("path"))?).ok()?
                }
                _ => vm.draft.build_profile()?,
            };
            if k != "pick" {
                p.id = fresh_id();
                if k == "clone" {
                    p.name = format!("{} +", p.name)
                }
                vm.draft.mark(1)
            }
            vm.draft.load_profile(p);
            vm.template = None;
        }
        "template" => {
            let i = num()?;
            view::catalog::template(vm, i)?;
            vm.template = Some(i);
            vm.compare_open = true;
        }
        "template-close" => {
            vm.template = None;
            vm.compare_open = false;
        }
        "template-use" => {
            if vm.draft.dirty.contains(&1) {
                vm.message = Some(Protect);
                return None;
            }
            let mut p = view::catalog::template(vm, vm.template?)?;
            p.id = fresh_id();
            vm.draft.load_profile(p);
            vm.draft.mark(1);
            vm.template = None;
            vm.compare_open = false;
        }
        "compare-toggle" => vm.compare_open = !vm.compare_open,
        "compare" => {
            view::catalog::source(vm, arg)?;
            vm.comparison = arg.into();
            vm.compare_open = true;
        }
        "new-profile-toggle" => {
            vm.new_profile_open = !vm.new_profile_open;
            if vm.new_profile_open {
                if vm.new_profile_base.is_empty() {
                    vm.new_profile_base = vm
                        .draft
                        .profile
                        .as_ref()
                        .map(|p| p.id.clone())
                        .or_else(|| {
                            array(vm.get("GetProfilesJSON"))
                                .first()
                                .and_then(|p| p["id"].as_str())
                                .map(String::from)
                        })
                        .unwrap_or_default();
                }
                if vm.draft.value("new-profile-name").is_empty() {
                    let base_name = array(vm.get("GetProfilesJSON"))
                        .iter()
                        .find(|p| p["id"] == vm.new_profile_base)
                        .and_then(|p| p["name"].as_str())
                        .or_else(|| vm.draft.profile.as_ref().map(|p| p.name.as_str()))
                        .unwrap_or("Profile");
                    vm.draft
                        .fields
                        .insert("new-profile-name".into(), format!("{base_name} +"));
                }
            }
        }
        "set-profile-base" => {
            vm.new_profile_base = arg.to_string();
            let base_name = view::catalog::source(vm, arg)?.name;
            vm.draft
                .fields
                .insert("new-profile-name".into(), format!("{base_name} +"));
        }
        "create-profile" => {
            if vm.draft.dirty.contains(&1) {
                vm.message = Some(Protect);
                return None;
            }
            let base_id = if vm.new_profile_base.is_empty() {
                vm.draft
                    .profile
                    .as_ref()
                    .map(|p| p.id.clone())
                    .unwrap_or_default()
            } else {
                vm.new_profile_base.clone()
            };
            let mut p = view::catalog::source(vm, &base_id)?;
            vm.template = None;
            p.id = fresh_id();
            let custom_name = vm.draft.value("new-profile-name").trim();
            if !custom_name.is_empty() {
                p.name = custom_name.to_string();
            } else {
                p.name = format!("{} +", p.name);
            }
            let s = serde_json::to_string(&p).ok()?;
            ucc_dbus::validate_profile_json(&s).ok()?;
            vm.new_profile_open = false;
            vm.draft.fields.remove("new-profile-name");
            vm.draft.load_profile(p);
            *call = Some(Call::Profile {
                method: "SaveCustomProfile",
                json: s,
                keys: None,
            });
        }
        "delete-profile" => {
            let id = if arg.is_empty() {
                vm.draft.profile.as_ref()?.id.clone()
            } else {
                arg.into()
            };
            vm.ask_removal(false, &id)?;
        }
        "restore-builtin-profiles" => vm.pref.hidden_builtin_profiles.clear(),
        "restore-builtin-lights" => vm.pref.hidden_builtin_lighting_presets.clear(),
        "toggle-wc" => {
            let p = vm.draft.profile.as_mut()?;
            p.fan.auto_control_wc = !p.fan.auto_control_wc;
            vm.draft.mark(1);
        }
        "toggle-profile-kb" => {
            if vm.draft.value("keys").is_empty() {
                let cap = keyboard::max_brightness(vm);
                vm.draft
                    .fields
                    .insert("keys".into(), ((cap * 50) / 100).to_string());
            } else {
                vm.draft.fields.insert("keys".into(), String::new());
            }
            vm.draft.mark(1);
        }
        "keys-pct" => {
            let pct = num()?.min(100) as i32;
            let max = vm.get("GetKeyboardBacklightCapabilitiesJSON")["maxBrightness"]
                .as_i64()
                .unwrap_or(255)
                .clamp(1, 255) as i32;
            let raw = (pct * max + 50) / 100;
            vm.draft.fields.insert("keys".into(), raw.to_string());
            vm.draft.mark(1);
        }
        "profile-boost" => {
            let (lo, hi) = vm.boost_range()?;
            let value = match arg {
                "default" => None,
                _ => Some(arg.parse::<u8>().ok().filter(|w| (lo..=hi).contains(w))?),
            };
            vm.draft.profile.as_mut()?.nvidia_dynamic_boost_w = value;
            vm.draft.mark(1);
        }
        "toggle-ctgp" => {
            vm.draft.profile.as_ref()?;
            if vm.draft.value("ctgp").is_empty() {
                vm.draft.fields.insert("ctgp".into(), "0".into());
                if let Some(p) = vm.draft.profile.as_mut() {
                    p.nvidia_ctgp_offset = Some(0);
                }
            } else {
                vm.draft.fields.insert("ctgp".into(), String::new());
                if let Some(p) = vm.draft.profile.as_mut() {
                    p.nvidia_ctgp_offset = None;
                }
            }
            vm.draft.mark(1);
        }
        "ctgp-slider" => {
            let target_w = arg.parse::<i32>().ok()?;
            let (def_w, min_w, max_w) = vm.gpu_ctgp_range()?;
            let clamped_w = target_w.clamp(min_w, max_w);
            let offset = (clamped_w - def_w).clamp(
                ucc_core::profile::NVIDIA_CTGP_OFFSET_MIN,
                ucc_core::profile::NVIDIA_CTGP_OFFSET_MAX,
            );
            vm.draft.fields.insert("ctgp".into(), offset.to_string());
            if let Some(p) = vm.draft.profile.as_mut() {
                p.nvidia_ctgp_offset = Some(offset);
            }
            vm.draft.mark(1);
        }
        "toggle-pl" => {
            let hw = vm.hw_power_limits();
            let p = vm.draft.profile.as_ref()?;
            if p.odm_power_limits.is_empty() {
                let v0 = 45u32.min(hw[0]);
                let v1 = 75u32.max(v0).min(hw[1]);
                let v2 = 115u32.max(v1).min(hw[2]);
                vm.draft.fields.insert("pl0".into(), v0.to_string());
                vm.draft.fields.insert("pl1".into(), v1.to_string());
                vm.draft.fields.insert("pl2".into(), v2.to_string());
                if let Some(pm) = vm.draft.profile.as_mut() {
                    pm.odm_power_limits = vec![v0, v1, v2];
                }
            } else {
                vm.draft.fields.insert("pl0".into(), String::new());
                vm.draft.fields.insert("pl1".into(), String::new());
                vm.draft.fields.insert("pl2".into(), String::new());
                if let Some(pm) = vm.draft.profile.as_mut() {
                    pm.odm_power_limits.clear();
                }
            }
            vm.draft.mark(1);
        }
        "pl-slider" => {
            let (i_str, val_s) = idx()?;
            let i = i_str.parse::<usize>().ok()?;
            let hw = vm.hw_power_limits();
            if i >= 3 {
                return None;
            }
            let v = val_s.parse::<u32>().ok()?.clamp(5, hw[i]);
            let mut vals = [
                vm.draft
                    .value("pl0")
                    .parse::<u32>()
                    .unwrap_or(45)
                    .min(hw[0]),
                vm.draft
                    .value("pl1")
                    .parse::<u32>()
                    .unwrap_or(75)
                    .min(hw[1]),
                vm.draft
                    .value("pl2")
                    .parse::<u32>()
                    .unwrap_or(115)
                    .min(hw[2]),
            ];
            vals[i] = v;
            for j in (0..i).rev() {
                vals[j] = vals[j].min(vals[j + 1]).min(hw[j]);
            }
            for j in (i + 1)..3 {
                vals[j] = vals[j].max(vals[j - 1]).min(hw[j]);
            }
            for (j, val) in vals.iter().enumerate() {
                vm.draft.fields.insert(format!("pl{j}"), val.to_string());
            }
            if let Some(p) = vm.draft.profile.as_mut() {
                p.odm_power_limits = vals.to_vec();
            }
            vm.draft.mark(1);
        }
        "cycle-profile-gov" => {
            let p = vm.draft.profile.as_ref()?;
            let cur = vm
                .draft
                .fields
                .get("governor")
                .map(String::as_str)
                .unwrap_or(&p.cpu.governor);
            let opts = &device_policy::VALID_GOVERNORS[1..];
            let nxt = opts
                .iter()
                .position(|s| *s == cur)
                .map_or(0, |i| (i + 1) % opts.len());
            vm.draft.fields.insert("governor".into(), opts[nxt].into());
            vm.draft.mark(1);
        }
        "cycle-profile-epp" => {
            let p = vm.draft.profile.as_ref()?;
            let cur = vm
                .draft
                .fields
                .get("epp")
                .map(String::as_str)
                .unwrap_or(&p.cpu.energy_performance_preference);
            let opts = &device_policy::VALID_EPP[1..];
            let nxt = opts
                .iter()
                .position(|s| *s == cur)
                .map_or(0, |i| (i + 1) % opts.len());
            vm.draft.fields.insert("epp".into(), opts[nxt].into());
            vm.draft.mark(1);
        }
        "set-profile-gov" => {
            if !device_policy::VALID_GOVERNORS[1..].contains(&arg) {
                return None;
            }
            vm.draft.profile.as_ref()?;
            vm.draft.fields.insert("governor".into(), arg.into());
            vm.draft.mark(1);
        }
        "set-profile-epp" => {
            if !device_policy::VALID_EPP[1..].contains(&arg) {
                return None;
            }
            vm.draft.profile.as_ref()?;
            vm.draft.fields.insert("epp".into(), arg.into());
            vm.draft.mark(1);
        }
        "set-fan" => {
            let resolved = vm
                .fan_entry(arg)
                .and_then(|f| f["id"].as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(arg)
                .to_string();
            let p = vm.draft.profile.as_mut()?;
            p.fan.fan_profile = resolved;
            vm.draft.mark(1);
        }
        "save-profile" | "export" => {
            let mut p = vm.draft.build_profile()?;
            if let Some(max) =
                vm.get("GetKeyboardBacklightCapabilitiesJSON")["maxBrightness"].as_u64()
            {
                if profile_brightness(&p).is_some_and(|n| u64::from(n) > max) {
                    return None;
                }
            }
            let custom = array(vm.get("GetCustomProfilesJSON"))
                .iter()
                .any(|entry| entry["id"] == p.id);
            if k == "save-profile"
                && !custom
                && array(vm.get("GetProfilesJSON"))
                    .iter()
                    .any(|entry| entry["id"] == p.id)
            {
                p.id = fresh_id();
                p.name.push_str(" +");
            }
            let mut keys = None;
            if let Some(level) = profile_brightness(&p).filter(|level| {
                vm.draft.profile.as_ref().and_then(profile_brightness) != Some(*level)
            }) {
                let data = keyboard::preset(vm, &p, level)?;
                p.keyboard.keyboard_profile_data = data.clone();
                if k == "save-profile" {
                    let id = fresh_id();
                    p.keyboard.keyboard_profile_id = id.clone();
                    p.selected_keyboard_profile = Some(id.clone());
                    keys = Some(Box::new(Call::SaveKeys(
                        id,
                        format!("{} · LED", p.name),
                        data,
                    )));
                }
            }
            let s = serde_json::to_string(&p).ok()?;
            ucc_dbus::validate_profile_json(&s).ok()?;
            if k == "export" {
                io::write_file_new_atomic(vm.draft.value("path"), s.as_bytes())?;
                vm.message = Some(Done)
            } else {
                *call = Some(Call::Profile {
                    method: if custom {
                        "UpdateCustomProfile"
                    } else {
                        "SaveCustomProfile"
                    },
                    json: s,
                    keys,
                });
            }
        }
        "core" => vm.select_cores(arg)?,
        "choose-fan" => {
            let entries: Vec<(String, String)> = vm
                .fan_catalog()
                .filter_map(|f| {
                    let id = f["id"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .or_else(|| f["name"].as_str())?
                        .to_string();
                    let name = f["name"].as_str().unwrap_or(&id).to_string();
                    Some((id, name))
                })
                .collect();
            if entries.is_empty() {
                return None;
            }
            let p = vm.draft.profile.as_mut()?;
            let i = entries
                .iter()
                .position(|(id, _)| id == &p.fan.fan_profile)
                .or_else(|| {
                    entries
                        .iter()
                        .position(|(_, name)| name == &p.fan.fan_profile)
                })
                .map_or(0, |i| (i + 1) % entries.len());
            p.fan.fan_profile = entries[i].0.clone();
            vm.draft.mark(1);
        }
        "state" => {
            let (a, b) = idx()?;
            let key = parse_power_slot(a)
                .map(daemon_state_key)
                .unwrap_or(a)
                .to_string();
            *call = Some(Call::Pair("SetStateMap", key, b.into()))
        }
        "cycle-state" => {
            let profiles = array(vm.get("GetProfilesJSON"));
            if profiles.is_empty() {
                return None;
            }
            let slot = parse_power_slot(arg)?;
            let key = daemon_state_key(slot).to_string();
            let cur = read_state_map_entry(&vm.get("GetSettingsJSON")["stateMap"], slot);
            let pos = profiles
                .iter()
                .position(|p| p["id"] == *cur)
                .map_or(0, |i| (i + 1) % profiles.len());
            let next_id = profiles[pos]["id"].as_str()?.to_string();
            *call = Some(Call::Pair("SetStateMap", key, next_id));
        }
        _ => return Some(Dispatch::Skip),
    }
    Some(Dispatch::Handled)
}
