// SPDX-License-Identifier: GPL-3.0-or-later
//! Typed view of v2 `EcExtendedFeatures` state derived from `Vm.data`.

use super::Vm;
use serde_json::Value;
use std::collections::BTreeMap;

/// Snapshot of v2 EC extended controls with safe fallbacks when offline or in mock mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EcControlsState {
    pub win_key_lock: bool,
    pub touchpad_locked: bool,
    pub type_c_priority: String,
    pub ac_auto_boot: bool,
    pub lightbar_power_limit_pct: i32,
    pub lightbar_battery_enabled: bool,
    pub lightbar_battery_rgb: [u8; 3],
    pub storage_drain_active: bool,
    pub storage_drain_minutes: u16,
    pub storage_drain_target_pct: u8,
    pub fan_switch_enabled: bool,
    pub fan_switch_level: u8,
    pub tcc_target_temp_amd: Option<i32>,
    pub diagnostics: BTreeMap<String, String>,
}

impl Default for EcControlsState {
    fn default() -> Self {
        Self {
            win_key_lock: false,
            touchpad_locked: false,
            type_c_priority: "unsupported".into(),
            ac_auto_boot: false,
            lightbar_power_limit_pct: 100,
            lightbar_battery_enabled: false,
            lightbar_battery_rgb: [0, 120, 200],
            storage_drain_active: false,
            storage_drain_minutes: 0,
            storage_drain_target_pct: 50,
            fan_switch_enabled: false,
            fan_switch_level: 0,
            tcc_target_temp_amd: None,
            diagnostics: BTreeMap::new(),
        }
    }
}

impl Vm {
    /// Derives typed v2 EC state from the latest daemon snapshot.
    pub fn ec_state(&self) -> EcControlsState {
        let mut st = EcControlsState::default();
        if let Some(b) = self.get("GetWinKeyLock").as_bool() {
            st.win_key_lock = b;
        }
        if let Some(b) = self.get("GetTouchpadLocked").as_bool() {
            st.touchpad_locked = b;
        }
        if let Some(s) = self.get("GetTypeCPowerPriority").as_str() {
            if matches!(s, "charging" | "performance" | "unsupported") {
                st.type_c_priority = s.to_owned();
            }
        }
        if let Some(b) = self.get("GetAcAutoBoot").as_bool() {
            st.ac_auto_boot = b;
        }
        if let Some(pct) = self.get("GetLightbarPowerLimitPercent").as_i64() {
            st.lightbar_power_limit_pct = pct.clamp(0, 100) as i32;
        }
        let lb = self.get("GetLightbarBatteryStateJSON");
        if let Some(b) = lb.get("enabled").and_then(Value::as_bool) {
            st.lightbar_battery_enabled = b;
        }
        for (i, ch) in ["red", "green", "blue"].iter().enumerate() {
            if let Some(v) = lb.get(*ch).and_then(Value::as_u64) {
                st.lightbar_battery_rgb[i] = v.min(200) as u8;
            }
        }
        let drain = self.get("GetStorageDrainJSON");
        if let Some(mins) = drain
            .get("remaining_minutes")
            .or_else(|| drain.get("minutes"))
            .and_then(Value::as_u64)
        {
            st.storage_drain_minutes = mins.min(u16::MAX as u64) as u16;
            st.storage_drain_active = st.storage_drain_minutes > 0;
        }
        if let Some(pct) = drain
            .get("target_percent")
            .or_else(|| drain.get("targetPercent"))
            .and_then(Value::as_u64)
        {
            st.storage_drain_target_pct = pct.min(100) as u8;
        }
        let fs = self.get("GetFanSwitchSpeedJSON");
        if let Some(b) = fs.get("enabled").and_then(Value::as_bool) {
            st.fan_switch_enabled = b;
        }
        if let Some(lvl) = fs.get("level").and_then(Value::as_u64) {
            st.fan_switch_level = lvl.min(127) as u8;
        }
        if let Some(temp) = self.get("GetTccTargetTempAmd").as_i64() {
            let temp = temp as i32;
            if (80..=120).contains(&temp) {
                st.tcc_target_temp_amd = Some(temp);
            }
        }
        if let Some(obj) = self.get("GetEcDiagnosticsJSON").as_object() {
            for (k, v) in obj {
                let text = match v {
                    Value::String(s) => s.clone(),
                    Value::Null => continue,
                    other => other.to_string(),
                };
                st.diagnostics.insert(k.clone(), text);
            }
        }
        st
    }
}
