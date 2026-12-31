// SPDX-License-Identifier: GPL-3.0-or-later
//! Overflow helpers for profile actions (`choose-fan`, `state`, `cycle-state`).

use crate::{ipc::Call, model::*};

pub(super) fn choose_fan(vm: &mut Vm) -> Option<()> {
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
    Some(())
}

pub(super) fn set_state_call(arg: &str) -> Option<Call> {
    let (a, b) = arg.split_once(':')?;
    let key = parse_power_slot(a)
        .map(daemon_state_key)
        .unwrap_or(a)
        .to_string();
    Some(Call::Pair("SetStateMap", key, b.into()))
}

pub(super) fn cycle_state_call(vm: &Vm, arg: &str) -> Option<Call> {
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
    Some(Call::Pair("SetStateMap", key, next_id))
}
