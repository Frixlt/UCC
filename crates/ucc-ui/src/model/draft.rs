// SPDX-License-Identifier: GPL-3.0-or-later
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use ucc_core::{FanProfile, UccProfile};

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Draft {
    pub fields: BTreeMap<String, String>,
    pub original_profile: Option<UccProfile>,
    pub original_fans: Option<FanProfile>,
    pub profile: Option<UccProfile>,
    pub fans: Option<FanProfile>,
    pub policy: Option<Value>,
    pub zones: BTreeSet<usize>,
    pub keymap: Option<Vec<Value>>,
    pub key_id: String,
    pub dropper: bool,
    pub scenes: [crate::effects::Scene; 3],
    pub dirty: BTreeSet<usize>,
    pub revision: u64,
}

impl Draft {
    pub fn mark(&mut self, hub: usize) {
        if hub == 2 && self.fans == self.original_fans {
            self.dirty.remove(&hub);
        } else {
            self.dirty.insert(hub);
        }
        self.revision += 1;
    }

    pub fn value(&self, k: &str) -> &str {
        self.fields.get(k).map(String::as_str).unwrap_or_default()
    }

    pub fn load_profile(&mut self, p: UccProfile) {
        self.fields.remove("governor");
        self.fields.remove("epp");
        self.fields.insert("name".into(), p.name.clone());
        self.fields
            .insert("display".into(), p.display.brightness.to_string());
        self.fields.insert(
            "refresh_mode".into(),
            p.display.effective_refresh_rate_mode().as_str().into(),
        );
        self.fields.insert(
            "refresh_hz".into(),
            if p.display.refresh_rate > 0 {
                p.display.refresh_rate.to_string()
            } else {
                String::new()
            },
        );
        self.fields.insert(
            "keys".into(),
            profile_brightness(&p)
                .map(|v| v.to_string())
                .unwrap_or_default(),
        );
        for i in 0..3 {
            self.fields.insert(
                format!("pl{i}"),
                p.odm_power_limits
                    .get(i)
                    .map(u32::to_string)
                    .unwrap_or_default(),
            );
        }
        self.fields.insert(
            "ctgp".into(),
            p.nvidia_ctgp_offset
                .map(|v| v.to_string())
                .unwrap_or_default(),
        );
        self.original_profile = Some(p.clone());
        self.profile = Some(p);
    }

    pub fn build_profile(&self) -> Option<UccProfile> {
        let mut p = self.profile.clone()?;
        if let Some(value) = self.fields.get("governor") {
            p.cpu.governor = value.clone()
        }
        if let Some(value) = self.fields.get("epp") {
            p.cpu.energy_performance_preference = value.clone()
        }
        p.name = self.value("name").trim().into();
        if p.name.is_empty() {
            return None;
        }
        let display = self.value("display").parse().ok()?;
        if display != p.display.brightness {
            p.display.use_brightness = true;
            p.display.brightness = display
        }
        if let Some(mode_str) = self.fields.get("refresh_mode") {
            let mode = ucc_core::DisplayRefreshRateMode::parse_str(mode_str)?;
            p.display.refresh_rate_mode = Some(mode);
            match mode {
                ucc_core::DisplayRefreshRateMode::Off => {
                    p.display.use_ref_rate = false;
                }
                ucc_core::DisplayRefreshRateMode::Notify
                | ucc_core::DisplayRefreshRateMode::Force => {
                    let hz: i32 = self.value("refresh_hz").parse().ok()?;
                    if !(1..=1000).contains(&hz) {
                        return None;
                    }
                    p.display.use_ref_rate = true;
                    p.display.refresh_rate = hz;
                }
            }
        }
        if !self.value("keys").is_empty() {
            let level = self.value("keys").parse::<u8>().ok()?;
            p.keyboard.use_brightness = true;
            p.keyboard.brightness = Some(((u32::from(level) * 100 + 127) / 255).min(100) as u8);
            if profile_brightness(&p) != Some(level) {
                let mut data = if p.keyboard.keyboard_profile_data.is_empty() {
                    json!({})
                } else {
                    serde_json::from_str(&p.keyboard.keyboard_profile_data).ok()?
                };
                if data.is_array() {
                    data = json!({"states":data})
                }
                if let Some(rows) = data.get_mut("states").and_then(Value::as_array_mut) {
                    for row in rows {
                        row.as_object_mut()?
                            .insert("brightness".into(), json!(level));
                    }
                }
                data.as_object_mut()?
                    .insert("brightness".into(), json!(level));
                p.keyboard.keyboard_profile_data = data.to_string();
            }
        } else {
            p.keyboard.use_brightness = false;
            p.keyboard.brightness = None;
            if !p.keyboard.keyboard_profile_data.is_empty() {
                p.keyboard.keyboard_profile_data.clear();
            }
        }
        p.odm_power_limits.clear();
        for i in 0..3 {
            let text = self.value(&format!("pl{i}"));
            if text.is_empty() {
                continue;
            }
            if i != p.odm_power_limits.len() {
                return None;
            }
            p.odm_power_limits.push(text.parse().ok()?);
        }
        let ctgp_text = self.value("ctgp");
        if ctgp_text.is_empty() {
            p.nvidia_ctgp_offset = None;
        } else {
            let offset: i32 = ctgp_text.parse().ok()?;
            ucc_core::profile::validate_nvidia_ctgp_offset(offset).ok()?;
            p.nvidia_ctgp_offset = Some(offset);
        }
        p.validate().ok()?;
        Some(p)
    }
}

pub fn profile_brightness(p: &UccProfile) -> Option<u8> {
    if let Ok(v) = serde_json::from_str::<Value>(&p.keyboard.keyboard_profile_data) {
        if let Some(raw) = v["brightness"]
            .as_u64()
            .or_else(|| v["states"][0]["brightness"].as_u64())
            .or_else(|| v[0]["brightness"].as_u64())
            .and_then(|i| i.try_into().ok())
        {
            return Some(raw);
        }
    }
    if p.keyboard.use_brightness {
        if let Some(pct) = p.keyboard.brightness {
            return Some(((u32::from(pct.min(100)) * 255 + 50) / 100).min(255) as u8);
        }
    }
    None
}
