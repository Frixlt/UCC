// SPDX-License-Identifier: GPL-3.0-or-later
//! Typed DTOs for `uccd` JSON payloads consumed by `ucc-ui` (Phase 3 migration off untyped `Value`).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CpuLoadDto {
    #[serde(rename = "t")]
    pub timestamp_ms: i64,
    pub avg: i32,
    pub cores: BTreeMap<String, i32>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CpuTopologyCoreDto {
    pub id: u32,
    #[serde(rename = "type")]
    pub core_type: String,
    pub l2_id: Option<u64>,
    pub l2_cache_id: Option<u64>,
    pub cluster_id: Option<u64>,
    pub cluster_cpus: Option<String>,
    pub die_id: Option<u64>,
    pub package_id: Option<u64>,
    pub hotpluggable: bool,
}

impl CpuTopologyCoreDto {
    pub fn resolved_l2_id(&self) -> Option<u64> {
        self.l2_id.or(self.l2_cache_id).or(self.cluster_id)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FanSampleDto {
    pub speed_percent: Option<f64>,
    pub speed_rpm: Option<u32>,
    pub temp: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SystemInfoDto {
    pub device_name: String,
    pub board_name: String,
    pub bios_version: String,
    pub kernel_version: String,
    pub uccd_version: String,
    pub cpu_model: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PowerStateDto {
    pub on_battery: bool,
    pub active_profile_id: String,
    pub active_profile_name: String,
    pub manual_mode: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BatteryCellInfoDto {
    pub charge_percent: Option<f64>,
    pub status: String,
    pub voltage_mv: Option<u32>,
    pub current_ma: Option<i32>,
    pub cell_voltages_mv: Vec<u32>,
}

pub fn decode_dto<T: for<'de> Deserialize<'de>>(value: &Value) -> Option<T> {
    serde_json::from_value(value.clone()).ok()
}

pub fn decode_dto_str<T: for<'de> Deserialize<'de>>(raw: &str) -> Option<T> {
    serde_json::from_str(raw).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn decodes_topology_and_resolves_l2_alias() {
        let raw = r#"[{"id":0,"type":"P","l2Id":0,"hotpluggable":false},{"id":8,"type":"E","l2CacheId":8,"hotpluggable":true}]"#;
        let cores: Vec<CpuTopologyCoreDto> = decode_dto_str(raw).expect("topology dto");
        assert_eq!(cores.len(), 2);
        assert_eq!(cores[0].resolved_l2_id(), Some(0));
        assert_eq!(cores[1].resolved_l2_id(), Some(8));
        assert!(cores[1].hotpluggable);
    }

    #[test]
    fn decodes_cpu_load_and_battery_dtos() {
        let load: CpuLoadDto =
            decode_dto(&json!({"t": 1234, "avg": 42, "cores": {"0": 40, "1": 44}}))
                .expect("cpu load dto");
        assert_eq!(load.timestamp_ms, 1234);
        assert_eq!(load.avg, 42);
        assert_eq!(load.cores.get("1"), Some(&44));

        let bat: BatteryCellInfoDto = decode_dto(&json!({
            "chargePercent": 87.5,
            "status": "Discharging",
            "voltageMv": 15800,
            "cellVoltagesMv": [3950, 3951, 3949, 3950]
        }))
        .expect("battery dto");
        assert_eq!(bat.cell_voltages_mv.len(), 4);
        assert_eq!(bat.status, "Discharging");
    }
}
