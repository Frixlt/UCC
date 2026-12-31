// SPDX-License-Identifier: GPL-3.0-or-later
use super::{array, groups, lookup_group, Vm};
use serde_json::Value;

impl Vm {
    pub fn hw_power_limits(&self) -> [u32; 3] {
        let mut out = [210u32, 210, 420];
        let arr = array(self.get("ODMPowerLimitsJSON"));
        for (i, slot) in out.iter_mut().enumerate() {
            if let Some(val) = arr
                .get(i)
                .and_then(|v| v["max"].as_u64().or_else(|| v.as_u64()))
                .and_then(|n| u32::try_from(n).ok())
                .filter(|&n| (15..=500).contains(&n))
            {
                *slot = val.min(420);
            }
        }
        out
    }

    pub fn fans_min_speed(&self) -> u8 {
        self.get("GetSystemInfoJSON")["fansMinSpeed"]
            .as_u64()
            .and_then(|v| u8::try_from(v.min(100)).ok())
            .unwrap_or(20)
    }

    pub fn fans_off_available(&self) -> bool {
        self.get("GetSystemInfoJSON")["fansOffAvailable"]
            .as_bool()
            .unwrap_or(true)
    }

    pub fn boost_range(&self) -> Option<(u8, u8)> {
        let limits = self.get("GetSystemInfoJSON")["dynamicBoostRangeW"].as_array()?;
        let [lo, hi] = limits.as_slice() else {
            return None;
        };
        let lo = u8::try_from(lo.as_u64()?).ok()?;
        let hi = hi.as_u64()?.min(25) as u8;
        (lo < hi).then_some((lo, hi))
    }

    pub fn gpu_ctgp_range(&self) -> Option<(i32, i32, i32)> {
        if self.get("GetCTGPAdjustmentSupported") != true
            || self.get("GetNVIDIAPowerCTRLAvailable") != true
        {
            return None;
        }
        let def_w =
            i32::try_from(self.get("GetNVIDIAPowerCTRLDefaultPowerLimit").as_i64()?).ok()?;
        let max_hw = i32::try_from(self.get("GetNVIDIAPowerCTRLMaxPowerLimit").as_i64()?).ok()?;
        if def_w <= 0 || max_hw < def_w {
            return None;
        }
        let min_w = (def_w + ucc_core::profile::NVIDIA_CTGP_OFFSET_MIN).max(0);
        let max_w = (def_w + ucc_core::profile::NVIDIA_CTGP_OFFSET_MAX).min(max_hw);
        (min_w < max_w).then_some((def_w, min_w, max_w))
    }

    pub fn available_refresh_rates(&self, current_hz: i32) -> Vec<i32> {
        let mut rates: Vec<i32> = array(&self.get("GetDisplayModesJSON")["displayModes"])
            .iter()
            .flat_map(|m| array(&m["refreshRates"]))
            .filter_map(|v| {
                v.as_i64()
                    .and_then(|n| i32::try_from(n).ok())
                    .filter(|&hz| (1..=1000).contains(&hz))
            })
            .collect();
        if rates.is_empty() {
            rates = vec![60, 120, 144, 165, 240];
        }
        if (1..=1000).contains(&current_hz) && !rates.contains(&current_hz) {
            rates.push(current_hz);
        }
        rates.sort_unstable();
        rates.dedup();
        rates
    }

    pub fn visible_builtins(&self) -> impl Iterator<Item = &Value> {
        array(self.get("GetFanProfileNames")).iter().filter(|f| {
            !self
                .pref
                .hidden_builtin_fan_profiles
                .iter()
                .any(|h| f["id"] == *h || f["name"] == *h)
        })
    }

    pub fn fan_catalog(&self) -> impl Iterator<Item = &Value> {
        self.visible_builtins()
            .chain(array(self.get("GetCustomFanProfilesJSON")))
    }

    pub fn fan_templates(&self) -> impl Iterator<Item = &Value> {
        array(self.get("GetFanProfileNames"))
            .iter()
            .chain(array(self.get("GetCustomFanProfilesJSON")))
    }

    pub fn fan_base(&self) -> Option<&Value> {
        self.fan_templates()
            .find(|f| f["id"] == self.new_fan_base)
            .or_else(|| {
                self.fan_templates()
                    .find(|f| f["name"] == self.new_fan_base)
            })
            .or_else(|| self.fan_templates().find(|f| f["id"] == "fan-balanced"))
            .or_else(|| self.fan_templates().next())
    }

    pub fn fan_entry(&self, key: &str) -> Option<&Value> {
        if key.is_empty() {
            return None;
        }
        array(self.get("GetCustomFanProfilesJSON"))
            .iter()
            .chain(array(self.get("GetFanProfileNames")))
            .find(|f| f["id"] == key)
            .or_else(|| {
                array(self.get("GetCustomFanProfilesJSON"))
                    .iter()
                    .chain(array(self.get("GetFanProfileNames")))
                    .find(|f| f["name"] == key)
            })
    }

    pub fn fan_label<'a>(&'a self, key: &'a str) -> &'a str {
        self.fan_entry(key)
            .and_then(|f| f["name"].as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(key)
    }

    pub fn fan_same(&self, entry: &Value, key: &str) -> bool {
        if key.is_empty() {
            return false;
        }
        if !entry["id"].is_null() && entry["id"] == key {
            return true;
        }
        self.fan_entry(key)
            .is_some_and(|e| !e["id"].is_null() && e["id"] == entry["id"])
            || entry["name"] == key
    }

    pub fn select_cores(&mut self, key: &str) -> Option<()> {
        let raw = self.get("GetCpuTopologyJSON");
        let map = groups(raw);
        let ids: Vec<_> = map.iter().flat_map(|(_, v)| v.iter().copied()).collect();
        let locked: Vec<_> = array(raw)
            .iter()
            .filter(|v| v["hotpluggable"] == false)
            .filter_map(|v| v["id"].as_u64().and_then(|id| u32::try_from(id).ok()))
            .collect();
        let p = self.draft.profile.as_mut()?;
        let mut set = p.cpu.enabled_cores.clone().unwrap_or_else(|| ids.clone());
        match key {
            "all" => set = ids,
            "P" | "E" => {
                set = map
                    .iter()
                    .filter(|(k, _)| k.starts_with(key))
                    .flat_map(|(_, v)| v.iter().copied())
                    .collect()
            }
            _ => {
                let group = if let Some(group_key) = key.strip_prefix("group:") {
                    lookup_group(&map, group_key).cloned()?
                } else if let Some(row) = lookup_group(&map, key) {
                    row.clone()
                } else {
                    vec![key.parse().ok()?]
                };
                if group.iter().all(|i| set.contains(i)) {
                    set.retain(|id| !group.contains(id))
                } else {
                    set.extend(group)
                }
            }
        }
        set.extend(locked);
        set.sort_unstable();
        set.dedup();
        if set.is_empty() {
            return None;
        }
        let mut cpu = p.cpu.clone();
        cpu.enabled_cores = Some(set);
        cpu.online_cores = None;
        cpu.validate(&p.odm_power_limits).ok()?;
        p.cpu = cpu;
        self.draft.mark(1);
        Some(())
    }
}
