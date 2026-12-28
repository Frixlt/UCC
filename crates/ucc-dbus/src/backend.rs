// SPDX-License-Identifier: GPL-3.0-or-later
//! Backend trait defining the business logic for UCC D-Bus methods.

pub use crate::default_backend::DefaultUccdBackend;
use std::collections::HashMap;
use zbus::zvariant::OwnedValue;

/// Backend trait covering all 161 D-Bus methods (137 legacy/M16 + 21 v2 EC + 3 dGPU tuning).
pub trait UccdBackend: Send + Sync + 'static {
    fn get_device_name(&self) -> String {
        "ucc-rusted Laptop".to_string()
    }
    fn get_system_info_json(&self) -> String {
        "{}".to_string()
    }
    fn is_device_supported(&self) -> bool {
        true
    }
    fn get_display_modes_json(&self) -> String {
        "[]".to_string()
    }
    fn get_is_x11(&self) -> bool {
        false
    }
    fn tuxedo_wmi_available(&self) -> bool {
        true
    }
    fn fan_hwmon_available(&self) -> bool {
        true
    }
    fn uccd_version(&self) -> String {
        env!("CARGO_PKG_VERSION").to_string()
    }
    fn get_fan_data_cpu(&self) -> HashMap<String, OwnedValue> {
        HashMap::new()
    }
    fn get_fan_data_gpu1(&self) -> HashMap<String, OwnedValue> {
        HashMap::new()
    }
    fn get_fan_data_gpu2(&self) -> HashMap<String, OwnedValue> {
        HashMap::new()
    }
    fn webcam_sw_available(&self) -> bool {
        false
    }
    fn get_webcam_sw_status(&self) -> bool {
        false
    }
    fn set_webcam(&self, _enabled: bool) -> bool {
        true
    }
    fn get_force_yuv420_output_switch_available(&self) -> bool {
        false
    }
    fn get_display_brightness(&self) -> i32 {
        100
    }
    fn get_keyboard_backlight_control_supported(&self) -> bool {
        true
    }
    fn set_display_brightness(&self, _brightness: i32) -> bool {
        true
    }
    fn set_display_refresh_rate(&self, _display: &str, _refresh_rate: i32) -> bool {
        false
    }
    fn get_dgpu_info_values_json(&self) -> String {
        "{}".to_string()
    }
    fn get_igpu_info_values_json(&self) -> String {
        "{}".to_string()
    }
    fn get_cpu_power_values_json(&self) -> String {
        "{}".to_string()
    }
    fn get_prime_state(&self) -> String {
        "integrated".to_string()
    }
    fn consume_mode_reapply_pending(&self) -> bool {
        false
    }
    fn get_active_profile_json(&self) -> String {
        "{}".to_string()
    }
    fn get_power_state(&self) -> String {
        "power_ac".to_string()
    }
    fn get_power_policy_json(&self) -> String {
        "{}".to_string()
    }
    fn get_power_device_settings_json(&self) -> String {
        "{}".to_string()
    }
    fn get_power_device_status_json(&self) -> String {
        "{}".to_string()
    }
    fn set_power_device_settings_json(&self, _json: &str) -> bool {
        true
    }
    fn scan_power_devices(&self) -> bool {
        true
    }
    fn get_lightbar_settings_json(&self) -> String {
        "{}".to_string()
    }
    fn get_lightbar_status_json(&self) -> String {
        "{}".to_string()
    }
    fn get_hardware_boot_lighting_json(&self) -> String {
        "{}".to_string()
    }
    fn save_hardware_boot_lighting_json(&self, _json: &str) -> bool {
        false
    }
    fn get_driver_health_json(&self) -> String {
        "{}".to_string()
    }
    fn get_mux_state_json(&self) -> String {
        r#"{"available":false}"#.to_string()
    }
    fn set_mux_boot_mode(&self, _mode: &str) -> bool {
        false
    }
    fn set_lightbar_settings_json(&self, _json: &str) -> bool {
        true
    }
    fn trigger_lightbar_animation(&self, _force: bool) -> bool {
        true
    }
    fn trigger_lightbar_notification(&self, dnd_active: bool) -> bool {
        if dnd_active {
            false
        } else {
            self.trigger_lightbar_animation(false)
        }
    }
    fn set_manual_power_mode(&self, _mode_val: &str) -> bool {
        true
    }
    fn register_power_request(&self, _name: &str, _reason: &str, _mode_val: &str) -> bool {
        true
    }
    fn register_power_request_with_sender(
        &self,
        _sender: &str,
        name: &str,
        reason: &str,
        mode_val: &str,
    ) -> bool {
        self.register_power_request(name, reason, mode_val)
    }
    fn unregister_power_request(&self, _name: &str) -> bool {
        true
    }
    fn unregister_power_request_with_sender(&self, _sender: &str, name: &str) -> bool {
        self.unregister_power_request(name)
    }
    fn set_temp_profile(&self, _profile_name: &str) -> bool {
        true
    }
    fn set_active_profile(&self, _id: &str) -> bool {
        true
    }
    fn apply_profile(&self, profile_json: &str) -> bool {
        if let Ok(profile) = serde_json::from_str::<ucc_core::profile::UccProfile>(profile_json) {
            profile.validate().is_ok()
        } else {
            false
        }
    }
    fn get_profiles_json(&self) -> String {
        "[]".to_string()
    }
    fn get_custom_profiles_json(&self) -> String {
        "[]".to_string()
    }
    fn set_fan_profile_cpu(&self, _points_json: &str) -> bool {
        true
    }
    fn set_fan_profile_dgpu(&self, _points_json: &str) -> bool {
        true
    }
    fn apply_fan_profiles(&self, _fan_profiles_json: &str) -> bool {
        true
    }
    fn revert_fan_profiles(&self) -> bool {
        true
    }
    fn has_temporary_fan_curves(&self) -> bool {
        false
    }
    fn get_default_profiles_json(&self) -> String {
        "[]".to_string()
    }
    fn get_cpu_frequency_limits_json(&self) -> String {
        "{}".to_string()
    }
    fn get_default_values_profile_json(&self) -> String {
        "{}".to_string()
    }
    fn add_custom_profile(&self, _profile_json: &str) -> bool {
        true
    }
    fn save_custom_profile(&self, _profile_json: &str) -> bool {
        true
    }
    fn delete_custom_profile(&self, _profile_id: &str) -> bool {
        true
    }
    fn update_custom_profile(&self, _profile_json: &str) -> bool {
        true
    }
    fn get_fan_profile(&self, _name: &str) -> String {
        "{}".to_string()
    }
    fn get_fan_profile_names(&self) -> String {
        "[]".to_string()
    }
    fn set_fan_profile(&self, _name: &str, _json: &str) -> bool {
        true
    }
    fn get_settings_json(&self) -> String {
        "{}".to_string()
    }
    fn set_state_map(&self, _state: &str, _profile_id: &str) -> bool {
        true
    }
    fn set_batch_state_map(&self, _state_map_json: &str) -> bool {
        true
    }
    fn odm_profiles_available(&self) -> Vec<String> {
        Vec::new()
    }
    fn odm_power_limits_json(&self) -> String {
        "[]".to_string()
    }
    fn get_keyboard_backlight_capabilities_json(&self) -> String {
        "{}".to_string()
    }
    fn get_keyboard_backlight_states_json(&self) -> String {
        "[]".to_string()
    }
    fn set_keyboard_backlight_states_json(&self, _keyboard_backlight_states_json: &str) -> bool {
        true
    }
    fn get_custom_keyboard_profiles_json(&self) -> String {
        "[]".to_string()
    }
    fn save_custom_keyboard_profile(&self, _id: &str, _name: &str, _json: &str) -> bool {
        true
    }
    fn delete_custom_keyboard_profile(&self, _id: &str) -> bool {
        true
    }
    fn get_custom_fan_profiles_json(&self) -> String {
        "[]".to_string()
    }
    fn save_custom_fan_profile(&self, _id: &str, _name: &str, _json: &str) -> bool {
        true
    }
    fn delete_custom_fan_profile(&self, _id: &str) -> bool {
        true
    }
    fn get_fans_min_speed(&self) -> i32 {
        0
    }
    fn get_fans_off_available(&self) -> bool {
        false
    }
    fn get_charging_profiles_available(&self) -> String {
        "[]".to_string()
    }
    fn get_current_charging_profile(&self) -> String {
        "balanced".to_string()
    }
    fn set_charging_profile(&self, _profile_descriptor: &str) -> bool {
        true
    }
    fn get_charging_priorities_available(&self) -> String {
        "[]".to_string()
    }
    fn get_current_charging_priority(&self) -> String {
        "balanced".to_string()
    }
    fn set_charging_priority(&self, _priority_descriptor: &str) -> bool {
        true
    }
    fn get_charge_start_available_thresholds(&self) -> String {
        "[]".to_string()
    }
    fn get_charge_end_available_thresholds(&self) -> String {
        "[]".to_string()
    }
    fn get_charge_start_threshold(&self) -> i32 {
        -1
    }
    fn get_charge_end_threshold(&self) -> i32 {
        -1
    }
    fn set_charge_start_threshold(&self, _value: i32) -> bool {
        true
    }
    fn set_charge_end_threshold(&self, _value: i32) -> bool {
        true
    }
    fn get_charge_type(&self) -> String {
        "Standard".to_string()
    }
    fn set_charge_type(&self, _type_val: &str) -> bool {
        true
    }
    fn get_fn_lock_supported(&self) -> bool {
        false
    }
    fn get_fn_lock_status(&self) -> bool {
        false
    }
    fn set_fn_lock_status(&self, _status: bool) -> Result<(), String> {
        Ok(())
    }
    fn set_sensor_data_collection_status(&self, _status: bool) -> Result<(), String> {
        Ok(())
    }
    fn get_sensor_data_collection_status(&self) -> bool {
        false
    }
    fn set_dgpu_d0_metrics(&self, _status: bool) -> Result<(), String> {
        Ok(())
    }
    fn get_nvidia_power_ctrl_default_power_limit(&self) -> i32 {
        0
    }
    fn get_nvidia_power_ctrl_max_power_limit(&self) -> i32 {
        0
    }
    fn get_nvidia_power_ctrl_available(&self) -> bool {
        false
    }
    fn set_nvidia_power_offset(&self, _offset: i32) -> bool {
        true
    }
    fn get_available_governors(&self) -> String {
        "[]".to_string()
    }
    fn get_available_epps(&self) -> String {
        "[]".to_string()
    }
    fn get_cpu_core_count(&self) -> i32 {
        1
    }
    fn get_cpu_topology_json(&self) -> String {
        "[]".to_string()
    }
    fn get_water_cooler_available(&self) -> bool {
        false
    }
    fn get_water_cooler_connected(&self) -> bool {
        false
    }
    fn get_water_cooler_fan_speed(&self) -> i32 {
        0
    }
    fn get_water_cooler_pump_level(&self) -> i32 {
        0
    }
    fn enable_water_cooler(&self, _enable: bool) -> bool {
        true
    }
    fn is_water_cooler_enabled(&self) -> bool {
        false
    }
    fn set_water_cooler_fan_speed(&self, _duty_cycle_percent: i32) -> bool {
        true
    }
    fn set_water_cooler_pump_voltage(&self, _voltage: i32) -> bool {
        true
    }
    fn set_water_cooler_led_color(
        &self,
        _red: i32,
        _green: i32,
        _blue: i32,
        _mode_val: i32,
    ) -> bool {
        true
    }
    fn turn_off_water_cooler_led(&self) -> bool {
        true
    }
    fn turn_off_water_cooler_fan(&self) -> bool {
        true
    }
    fn turn_off_water_cooler_pump(&self) -> bool {
        true
    }
    fn is_water_cooler_auto_control_enabled(&self) -> bool {
        false
    }
    fn set_water_cooler_auto_control(&self, _enabled: bool) -> bool {
        true
    }
    fn get_water_cooler_supported(&self) -> bool {
        false
    }
    fn get_ctgp_adjustment_supported(&self) -> bool {
        false
    }
    fn get_hwp_dynamic_boost_supported(&self) -> bool {
        false
    }
    fn get_monitor_data_since(&self, _since_timestamp_ms: i64) -> Vec<u8> {
        Vec::new()
    }
    fn set_monitor_history_horizon(&self, _seconds: i32) -> Result<(), String> {
        Ok(())
    }
    fn get_monitor_history_horizon(&self) -> i32 {
        60
    }
    fn get_cpu_frequency_mhz(&self) -> i32 {
        0
    }
    fn get_mode_button_action(&self) -> String {
        "firmware".to_string()
    }
    fn set_mode_button_action(&self, _action: String) -> bool {
        false
    }

    fn get_hotkey_actions_json(&self) -> String {
        "{}".to_string()
    }

    fn set_hotkey_action(&self, _key: String, _action: String) -> bool {
        false
    }

    fn get_lightbar_power_limit_percent(&self) -> i32 {
        i32::from(ucc_core::DEFAULT_LIGHTBAR_POWER_LIMIT_PERCENT)
    }

    fn set_lightbar_power_limit_percent(&self, _percent: i32) -> bool {
        false
    }
    fn on_client_disconnected(&self, _sender: &str) {}

    /// Lock-only fast eviction of in-memory session leases and power requests for a departed
    /// caller, without synchronous hardware reconciliation (safe to call directly from D-Bus
    /// async handlers without saturating offload lanes or Tokio's blocking pool).
    fn revoke_disconnected_client_fast(&self, sender: &str) {
        self.on_client_disconnected(sender);
    }

    /// Additive M16 method (`GetCapabilitiesJSON`): lock-free capability snapshot DTO.
    fn get_capabilities_json(&self) -> String {
        let dto = ucc_contracts::GetCapabilitiesResponseDto::from_snapshot(
            ucc_contracts::CapabilitySnapshot::default(),
        );
        serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string())
    }

    /// Additive M16 method (`ExecuteActionJSON`): unified typed action execution DTO.
    fn execute_action_json(
        &self,
        _request_json: &str,
        _caller: &str,
        _uid: Option<u32>,
        _granted: ucc_contracts::PrivilegeLevel,
        _is_named_pipe: bool,
    ) -> String {
        let dto = ucc_contracts::ExecuteActionResponseDto {
            contract_version: ucc_contracts::CONTRACT_VERSION,
            correlation_id: 0,
            outcome: ucc_contracts::ActionOutcome::Rejected(
                ucc_contracts::ActionError::non_retryable(
                    ucc_contracts::ActionErrorCode::UnsupportedInVersion,
                    "ExecuteActionJSON requires a live M16 daemon backend",
                ),
            ),
        };
        serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string())
    }

    /// Additive M16 method (`ExecuteActionJSON`) with remaining monotonic server-side budget
    /// propagated from transport ingress (`#56`, `C06`).
    fn execute_action_json_with_remaining_budget(
        &self,
        request_json: &str,
        caller: &str,
        uid: Option<u32>,
        granted: ucc_contracts::PrivilegeLevel,
        is_named_pipe: bool,
        remaining_budget: Option<std::time::Duration>,
    ) -> String {
        if remaining_budget.is_some_and(|rem| rem.is_zero()) {
            let dto = ucc_contracts::ExecuteActionResponseDto {
                contract_version: ucc_contracts::CONTRACT_VERSION,
                correlation_id: 0,
                outcome: ucc_contracts::ActionOutcome::CancelledBeforeExecution,
            };
            return serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string());
        }
        self.execute_action_json(request_json, caller, uid, granted, is_named_pipe)
    }

    /// Variant of [`Self::execute_action_json`] that propagates BOTH the absolute ingress
    /// monotonic `deadline` (`Instant`) and the remaining budget (`Duration`) so the backend
    /// enforces the exact single ingress deadline through admission and hardware dispatch without
    /// re-anchoring to a fresh clock reading (`#56`).
    ///
    /// Callers using an independent mock clock epoch from the backend should pass
    /// `deadline: None, remaining_budget: Some(rem)`.
    #[allow(clippy::too_many_arguments)]
    fn execute_action_json_with_deadline(
        &self,
        request_json: &str,
        caller: &str,
        uid: Option<u32>,
        granted: ucc_contracts::PrivilegeLevel,
        is_named_pipe: bool,
        deadline: Option<std::time::Instant>,
        remaining_budget: Option<std::time::Duration>,
    ) -> String {
        let effective_remaining = remaining_budget.or_else(|| {
            let now = crate::clock::MonotonicClock::now(&crate::clock::RealDbusClock);
            deadline.map(|dl| dl.saturating_duration_since(now))
        });
        self.execute_action_json_with_remaining_budget(
            request_json,
            caller,
            uid,
            granted,
            is_named_pipe,
            effective_remaining,
        )
    }

    /// Additive M16 method (`GetActiveLeasesJSON`): active leases DTO redacted for `viewer`.
    fn get_active_leases_json(&self, _viewer: &str, _viewer_uid: Option<u32>) -> String {
        let dto = ucc_contracts::GetActiveLeasesResponseDto {
            contract_version: ucc_contracts::CONTRACT_VERSION,
            generation: 0,
            leases: Vec::new(),
        };
        serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string())
    }

    /// Additive M16 method (`GetDiagnosticsJSON`): lock-free diagnostics DTO (0 dGPU wakeups).
    fn get_diagnostics_json(&self) -> String {
        let dto = ucc_contracts::GetDiagnosticsResponseDto {
            contract_version: ucc_contracts::CONTRACT_VERSION,
            lifecycle: ucc_contracts::LifecycleState::Running,
            ownership: ucc_contracts::OwnershipState::Free,
            thermal_safety: "normal".to_string(),
            transition_status: "converged".to_string(),
            arbiter_epoch: 0,
            published_revision: 0,
            domain_health: std::collections::BTreeMap::new(),
            active_lease_count: 0,
            freshness: ucc_contracts::DiagnosticsFreshnessDto::default(),
            mode_reapply_pending: false,
            durability_unknown: false,
        };
        serde_json::to_string(&dto).unwrap_or_else(|_| "{}".to_string())
    }

    // Phase 2 `EcExtendedFeatures` + `cpu_load_l2` endpoints (`com.uniwill.uccd` only).
    fn get_ec_extended_status_json(&self) -> String {
        "{}".to_string()
    }
    fn get_ec_diagnostics_json(&self) -> String {
        "{}".to_string()
    }
    fn get_cpu_load_l2_json(&self) -> String {
        "{}".to_string()
    }
    fn get_has_discrete_gpu_ec(&self) -> bool {
        false
    }
    fn get_win_key_lock(&self) -> bool {
        false
    }
    fn set_win_key_lock(&self, _locked: bool) -> bool {
        false
    }
    fn get_touchpad_locked(&self) -> bool {
        false
    }
    fn set_touchpad_locked(&self, _locked: bool) -> bool {
        false
    }
    fn get_type_c_power_priority(&self) -> String {
        "unsupported".to_string()
    }
    fn set_type_c_power_priority(&self, _priority: &str) -> bool {
        false
    }
    fn get_ac_auto_boot(&self) -> bool {
        false
    }
    fn set_ac_auto_boot(&self, _enabled: bool) -> bool {
        false
    }
    fn get_lightbar_battery_state_json(&self) -> String {
        "{}".to_string()
    }
    fn set_lightbar_battery_state_json(&self, _json: &str) -> bool {
        false
    }
    fn get_storage_drain_json(&self) -> String {
        "{}".to_string()
    }
    fn set_storage_drain_json(&self, _json: &str) -> bool {
        false
    }
    fn get_fan_switch_speed_json(&self) -> String {
        "{}".to_string()
    }
    fn set_fan_switch_speed(&self, _enabled: bool, _level: u8) -> bool {
        false
    }
    fn get_tcc_target_temp_amd(&self) -> i32 {
        -1
    }
    fn set_tcc_target_temp_amd(&self, _temp_c: i32) -> bool {
        false
    }
    fn set_turbo_mode_0x1a(&self) -> bool {
        false
    }

    // NVIDIA GPU tuning & undervolting endpoints (`com.uniwill.uccd` only).
    fn get_dgpu_tuning_json(&self) -> String {
        r#"{"supported":false}"#.to_string()
    }
    fn set_dgpu_tuning_json(&self, _payload: &str) -> bool {
        false
    }
    fn reset_dgpu_tuning(&self) -> bool {
        false
    }
}
