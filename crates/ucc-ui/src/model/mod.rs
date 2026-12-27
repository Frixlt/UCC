// SPDX-License-Identifier: GPL-3.0-or-later
mod curve_points;
mod curves;
mod draft;
mod ec_controls;
mod profiles;
mod state;
mod telemetry;

#[cfg(test)]
pub use self::curves::{fan_floor, MAX_EC_CURVE_POINTS, MAX_WATERCOOLER_CURVE_POINTS};
pub use self::{
    curves::{
        hw_fan_floor, max_curve_points_for_channel, thermal_floor, CurvePointOp, CurvePointPrompt,
        CURVE_TEMP_MAX, CURVE_TEMP_MIN,
    },
    draft::{profile_brightness, Draft},
    state::{EventSeverity, NotificationEvent, RespawnSnapshot, Vm},
};

use serde_json::Value;
use std::collections::BTreeMap;
pub use ucc_core::schema_v2::PowerSlot;
use ucc_core::SafePumpVoltage as Pump;

pub const FAN_ALPHA: f32 = 0.45;
pub const PUMPS: [Pump; 4] = [Pump::Off, Pump::V7, Pump::V8, Pump::V11];
pub const MODES: [&str; 3] = [
    ucc_core::ProfileState::Ac.mode_name(),
    ucc_core::ProfileState::TypeC.mode_name(),
    ucc_core::ProfileState::Bat.mode_name(),
];

/// Parses any legacy or canonical `stateMap` key into a [`PowerSlot`].
pub fn parse_power_slot(key: &str) -> Option<PowerSlot> {
    match key {
        "power_ac" | "ac" => Some(PowerSlot::Ac),
        "power_type_c" | "type_c" | "power_typec" | "typec" => Some(PowerSlot::TypeC),
        "power_bat" | "bat" | "power_battery" | "battery" => Some(PowerSlot::Battery),
        "power_wc" | "wc" | "power_water_cooler" | "water_cooler" => Some(PowerSlot::WaterCooler),
        _ => None,
    }
}

/// Returns the canonical `stateMap` wire key expected by `uccd` (`ProfileState::as_str`).
pub const fn daemon_state_key(slot: PowerSlot) -> &'static str {
    match slot {
        PowerSlot::Ac => ucc_core::ProfileState::Ac.as_str(),
        PowerSlot::TypeC => ucc_core::ProfileState::TypeC.as_str(),
        PowerSlot::Battery => ucc_core::ProfileState::Bat.as_str(),
        PowerSlot::WaterCooler => ucc_core::ProfileState::Wc.as_str(),
    }
}

/// Reads a `stateMap` entry accepting canonical `uccd` (`power_*`), `PowerSlot` (`battery`/`water_cooler`),
/// and legacy short (`bat`/`wc`) keys.
pub fn read_state_map_entry(state_map: &Value, slot: PowerSlot) -> &Value {
    let candidates: &[&str] = match slot {
        PowerSlot::Ac => &["power_ac", "ac"],
        PowerSlot::TypeC => &["power_type_c", "type_c", "power_typec", "typec"],
        PowerSlot::Battery => &["power_bat", "battery", "bat"],
        PowerSlot::WaterCooler => &["power_wc", "water_cooler", "wc"],
    };
    for &key in candidates {
        if let Some(v) = state_map.get(key) {
            if !v.is_null() {
                return v;
            }
        }
    }
    &Value::Null
}

#[derive(Copy, Clone)]
pub enum Feature {
    Plugins,
    Input,
    Automation,
    Rapl,
}

impl Feature {
    pub fn id(self) -> &'static str {
        match self {
            Self::Plugins => "plugins",
            Self::Input => "input",
            Self::Automation => "automation",
            Self::Rapl => "rapl_pid",
        }
    }

    pub fn advertised(self, data: &Value) -> bool {
        let Ok(dto) =
            serde_json::from_value::<ucc_contracts::GetCapabilitiesResponseDto>(data.clone())
        else {
            return false;
        };
        dto.snapshot.entries.values().any(|e| {
            e.supported
                && e.availability.is_available()
                && e.id.as_str().split('.').any(|p| p == self.id())
        })
    }
}

pub fn array(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}

pub fn string(v: &Value) -> String {
    match v {
        Value::Null => "—".into(),
        Value::String(s) => s.clone(),
        _ => v.to_string(),
    }
}

/// Groups CPU logical IDs by `(core_type, l2_id)` sorted by core rank and lowest logical core ID.
pub fn groups(topology: &Value) -> Vec<(String, Vec<u32>)> {
    let mut map = BTreeMap::<(u8, u64, String), Vec<u32>>::new();
    for row in array(topology) {
        let Some(id) = row["id"].as_u64().and_then(|i| u32::try_from(i).ok()) else {
            continue;
        };
        let kind = row["type"].as_str().unwrap_or("CPU");
        let rank = match kind {
            "P" => 0,
            "E" => 1,
            _ => 2,
        };
        let l2 = row
            .get("l2Id")
            .or_else(|| row.get("l2CacheId"))
            .or_else(|| row.get("clusterId"))
            .and_then(Value::as_u64);
        let (bucket, key) = match l2 {
            Some(cache) => (cache, format!("{kind} · L2 {cache}")),
            None if kind == "P" => (u64::from(id), kind.to_string()),
            None => (u64::MAX, kind.to_string()),
        };
        map.entry((rank, bucket, key)).or_default().push(id);
    }
    let mut grouped: Vec<_> = map
        .into_iter()
        .map(|((rank, _, label), mut ids)| {
            ids.sort_unstable();
            (rank, label, ids)
        })
        .collect();
    grouped.sort_by_key(|(rank, _, ids)| (*rank, ids.first().copied().unwrap_or(u32::MAX)));
    grouped
        .into_iter()
        .map(|(_, label, ids)| (label, ids))
        .collect()
}

pub fn lookup_group<'a>(groups: &'a [(String, Vec<u32>)], key: &str) -> Option<&'a Vec<u32>> {
    groups.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

// Local monotonic-ish unique ID timestamp fallback when no UUID crate is used.
#[allow(clippy::disallowed_methods)]
fn current_unix_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

pub fn fresh_id() -> String {
    format!("ucc-{}", current_unix_nanos())
}
