// SPDX-License-Identifier: GPL-3.0-or-later
//! Client proxies for `com.uniwill.uccd` and `de.uniwill.uccd`.

pub mod primary {
    use std::collections::HashMap;
    use zbus::zvariant::OwnedValue;

    #[zbus::proxy(
        interface = "com.uniwill.uccd",
        default_service = "com.uniwill.uccd",
        default_path = "/com/uniwill/uccd"
    )]
    pub trait Uccd {
        #[zbus(signal)]
        fn profile_changed(
            &self,
            profile_id: String,
            keyboard_profile_id: String,
            fan_profile_id: String,
        ) -> zbus::Result<()>;

        #[zbus(signal)]
        fn mode_reapply_pending_changed(&self, pending: bool) -> zbus::Result<()>;

        #[zbus(signal)]
        fn power_state_changed(&self, state: String) -> zbus::Result<()>;

        #[zbus(signal)]
        fn power_policy_changed(&self, json: String) -> zbus::Result<()>;

        #[zbus(signal)]
        fn power_device_status_changed(&self, json: String) -> zbus::Result<()>;

        #[zbus(signal)]
        fn lightbar_settings_changed(&self, json: String) -> zbus::Result<()>;

        #[zbus(signal)]
        fn water_cooler_status_changed(&self, status: String) -> zbus::Result<()>;

        // Methods (161: 137 legacy + 21 v2 EC + 3 dGPU tuning)
        #[zbus(name = "GetDeviceName")]
        fn get_device_name(&self) -> zbus::Result<String>;

        #[zbus(name = "GetSystemInfoJSON")]
        fn get_system_info_json(&self) -> zbus::Result<String>;

        #[zbus(name = "IsDeviceSupported")]
        fn is_device_supported(&self) -> zbus::Result<bool>;

        #[zbus(name = "GetDisplayModesJSON")]
        fn get_display_modes_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetIsX11")]
        fn get_is_x11(&self) -> zbus::Result<bool>;

        #[zbus(name = "TuxedoWmiAvailable")]
        fn tuxedo_wmi_available(&self) -> zbus::Result<bool>;

        #[zbus(name = "FanHwmonAvailable")]
        fn fan_hwmon_available(&self) -> zbus::Result<bool>;

        #[zbus(name = "UccdVersion")]
        fn uccd_version(&self) -> zbus::Result<String>;

        #[zbus(name = "GetFanDataCPU")]
        fn get_fan_data_cpu(&self) -> zbus::Result<HashMap<String, OwnedValue>>;

        #[zbus(name = "GetFanDataGPU1")]
        fn get_fan_data_gpu1(&self) -> zbus::Result<HashMap<String, OwnedValue>>;

        #[zbus(name = "GetFanDataGPU2")]
        fn get_fan_data_gpu2(&self) -> zbus::Result<HashMap<String, OwnedValue>>;

        #[zbus(name = "WebcamSWAvailable")]
        fn webcam_sw_available(&self) -> zbus::Result<bool>;

        #[zbus(name = "GetWebcamSWStatus")]
        fn get_webcam_sw_status(&self) -> zbus::Result<bool>;

        #[zbus(name = "SetWebcam")]
        fn set_webcam(&self, enabled: bool) -> zbus::Result<bool>;

        #[zbus(name = "GetForceYUV420OutputSwitchAvailable")]
        fn get_force_yuv420_output_switch_available(&self) -> zbus::Result<bool>;

        #[zbus(name = "GetDisplayBrightness")]
        fn get_display_brightness(&self) -> zbus::Result<i32>;

        #[zbus(name = "GetKeyboardBacklightControlSupported")]
        fn get_keyboard_backlight_control_supported(&self) -> zbus::Result<bool>;

        #[zbus(name = "SetDisplayBrightness")]
        fn set_display_brightness(&self, brightness: i32) -> zbus::Result<bool>;

        #[zbus(name = "SetDisplayRefreshRate")]
        fn set_display_refresh_rate(&self, display: &str, refresh_rate: i32) -> zbus::Result<bool>;

        #[zbus(name = "GetDGpuInfoValuesJSON")]
        fn get_dgpu_info_values_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetIGpuInfoValuesJSON")]
        fn get_igpu_info_values_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetCpuPowerValuesJSON")]
        fn get_cpu_power_values_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetPrimeState")]
        fn get_prime_state(&self) -> zbus::Result<String>;

        #[zbus(name = "ConsumeModeReapplyPending")]
        fn consume_mode_reapply_pending(&self) -> zbus::Result<bool>;

        #[zbus(name = "GetActiveProfileJSON")]
        fn get_active_profile_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetPowerState")]
        fn get_power_state(&self) -> zbus::Result<String>;

        #[zbus(name = "GetPowerPolicyJSON")]
        fn get_power_policy_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetPowerDeviceSettingsJSON")]
        fn get_power_device_settings_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetPowerDeviceStatusJSON")]
        fn get_power_device_status_json(&self) -> zbus::Result<String>;

        #[zbus(name = "SetPowerDeviceSettingsJSON")]
        fn set_power_device_settings_json(&self, json: &str) -> zbus::Result<bool>;

        #[zbus(name = "ScanPowerDevices")]
        fn scan_power_devices(&self) -> zbus::Result<bool>;

        #[zbus(name = "GetLightbarSettingsJSON")]
        fn get_lightbar_settings_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetLightbarStatusJSON")]
        fn get_lightbar_status_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetDriverHealthJSON")]
        fn get_driver_health_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetMuxStateJSON")]
        fn get_mux_state_json(&self) -> zbus::Result<String>;

        #[zbus(name = "SetMuxBootMode")]
        fn set_mux_boot_mode(&self, mode: &str) -> zbus::Result<bool>;

        #[zbus(name = "GetHardwareBootLightingJSON")]
        fn get_hardware_boot_lighting_json(&self) -> zbus::Result<String>;

        #[zbus(name = "SetLightbarSettingsJSON")]
        fn set_lightbar_settings_json(&self, json: &str) -> zbus::Result<bool>;

        #[zbus(name = "SaveHardwareBootLightingJSON")]
        fn save_hardware_boot_lighting_json(&self, json: &str) -> zbus::Result<bool>;

        #[zbus(name = "TriggerLightbarAnimation")]
        fn trigger_lightbar_animation(&self, force: bool) -> zbus::Result<bool>;

        #[zbus(name = "TriggerLightbarNotification")]
        fn trigger_lightbar_notification(&self, dnd_active: bool) -> zbus::Result<bool>;

        #[zbus(name = "SetManualPowerMode")]
        fn set_manual_power_mode(&self, mode_val: &str) -> zbus::Result<bool>;

        #[zbus(name = "RegisterPowerRequest")]
        fn register_power_request(
            &self,
            name: &str,
            reason: &str,
            mode_val: &str,
        ) -> zbus::Result<bool>;

        #[zbus(name = "UnregisterPowerRequest")]
        fn unregister_power_request(&self, name: &str) -> zbus::Result<bool>;

        #[zbus(name = "SetTempProfile")]
        fn set_temp_profile(&self, profile_name: &str) -> zbus::Result<bool>;

        #[zbus(name = "SetActiveProfile")]
        fn set_active_profile(&self, id: &str) -> zbus::Result<bool>;

        #[zbus(name = "ApplyProfile")]
        fn apply_profile(&self, profile_json: &str) -> zbus::Result<bool>;

        #[zbus(name = "GetProfilesJSON")]
        fn get_profiles_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetCustomProfilesJSON")]
        fn get_custom_profiles_json(&self) -> zbus::Result<String>;

        #[zbus(name = "SetFanProfileCPU")]
        fn set_fan_profile_cpu(&self, points_json: &str) -> zbus::Result<bool>;

        #[zbus(name = "SetFanProfileDGPU")]
        fn set_fan_profile_dgpu(&self, points_json: &str) -> zbus::Result<bool>;

        #[zbus(name = "ApplyFanProfiles")]
        fn apply_fan_profiles(&self, fan_profiles_json: &str) -> zbus::Result<bool>;

        #[zbus(name = "RevertFanProfiles")]
        fn revert_fan_profiles(&self) -> zbus::Result<bool>;

        #[zbus(name = "HasTemporaryFanCurves")]
        fn has_temporary_fan_curves(&self) -> zbus::Result<bool>;

        #[zbus(name = "GetDefaultProfilesJSON")]
        fn get_default_profiles_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetCpuFrequencyLimitsJSON")]
        fn get_cpu_frequency_limits_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetDefaultValuesProfileJSON")]
        fn get_default_values_profile_json(&self) -> zbus::Result<String>;

        #[zbus(name = "AddCustomProfile")]
        fn add_custom_profile(&self, profile_json: &str) -> zbus::Result<bool>;

        #[zbus(name = "SaveCustomProfile")]
        fn save_custom_profile(&self, profile_json: &str) -> zbus::Result<bool>;

        #[zbus(name = "DeleteCustomProfile")]
        fn delete_custom_profile(&self, profile_id: &str) -> zbus::Result<bool>;

        #[zbus(name = "UpdateCustomProfile")]
        fn update_custom_profile(&self, profile_json: &str) -> zbus::Result<bool>;

        #[zbus(name = "GetFanProfile")]
        fn get_fan_profile(&self, name: &str) -> zbus::Result<String>;

        #[zbus(name = "GetFanProfileNames")]
        fn get_fan_profile_names(&self) -> zbus::Result<String>;

        #[zbus(name = "SetFanProfile")]
        fn set_fan_profile(&self, name: &str, json: &str) -> zbus::Result<bool>;

        #[zbus(name = "GetSettingsJSON")]
        fn get_settings_json(&self) -> zbus::Result<String>;

        #[zbus(name = "SetStateMap")]
        fn set_state_map(&self, state: &str, profile_id: &str) -> zbus::Result<bool>;

        #[zbus(name = "SetBatchStateMap")]
        fn set_batch_state_map(&self, state_map_json: &str) -> zbus::Result<bool>;

        #[zbus(name = "ODMProfilesAvailable")]
        fn odm_profiles_available(&self) -> zbus::Result<Vec<String>>;

        #[zbus(name = "ODMPowerLimitsJSON")]
        fn odm_power_limits_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetKeyboardBacklightCapabilitiesJSON")]
        fn get_keyboard_backlight_capabilities_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetKeyboardBacklightStatesJSON")]
        fn get_keyboard_backlight_states_json(&self) -> zbus::Result<String>;

        #[zbus(name = "SetKeyboardBacklightStatesJSON")]
        fn set_keyboard_backlight_states_json(
            &self,
            keyboard_backlight_states_json: &str,
        ) -> zbus::Result<bool>;

        #[zbus(name = "GetCustomKeyboardProfilesJSON")]
        fn get_custom_keyboard_profiles_json(&self) -> zbus::Result<String>;

        #[zbus(name = "SaveCustomKeyboardProfile")]
        fn save_custom_keyboard_profile(
            &self,
            id: &str,
            name: &str,
            json: &str,
        ) -> zbus::Result<bool>;

        #[zbus(name = "DeleteCustomKeyboardProfile")]
        fn delete_custom_keyboard_profile(&self, id: &str) -> zbus::Result<bool>;

        #[zbus(name = "GetCustomFanProfilesJSON")]
        fn get_custom_fan_profiles_json(&self) -> zbus::Result<String>;

        #[zbus(name = "SaveCustomFanProfile")]
        fn save_custom_fan_profile(&self, id: &str, name: &str, json: &str) -> zbus::Result<bool>;

        #[zbus(name = "DeleteCustomFanProfile")]
        fn delete_custom_fan_profile(&self, id: &str) -> zbus::Result<bool>;

        #[zbus(name = "GetFansMinSpeed")]
        fn get_fans_min_speed(&self) -> zbus::Result<i32>;

        #[zbus(name = "GetFansOffAvailable")]
        fn get_fans_off_available(&self) -> zbus::Result<bool>;

        #[zbus(name = "GetChargingProfilesAvailable")]
        fn get_charging_profiles_available(&self) -> zbus::Result<String>;

        #[zbus(name = "GetCurrentChargingProfile")]
        fn get_current_charging_profile(&self) -> zbus::Result<String>;

        #[zbus(name = "SetChargingProfile")]
        fn set_charging_profile(&self, profile_descriptor: &str) -> zbus::Result<bool>;

        #[zbus(name = "GetChargingPrioritiesAvailable")]
        fn get_charging_priorities_available(&self) -> zbus::Result<String>;

        #[zbus(name = "GetCurrentChargingPriority")]
        fn get_current_charging_priority(&self) -> zbus::Result<String>;

        #[zbus(name = "SetChargingPriority")]
        fn set_charging_priority(&self, priority_descriptor: &str) -> zbus::Result<bool>;

        #[zbus(name = "GetChargeStartAvailableThresholds")]
        fn get_charge_start_available_thresholds(&self) -> zbus::Result<String>;

        #[zbus(name = "GetChargeEndAvailableThresholds")]
        fn get_charge_end_available_thresholds(&self) -> zbus::Result<String>;

        #[zbus(name = "GetChargeStartThreshold")]
        fn get_charge_start_threshold(&self) -> zbus::Result<i32>;

        #[zbus(name = "GetChargeEndThreshold")]
        fn get_charge_end_threshold(&self) -> zbus::Result<i32>;

        #[zbus(name = "SetChargeStartThreshold")]
        fn set_charge_start_threshold(&self, value: i32) -> zbus::Result<bool>;

        #[zbus(name = "SetChargeEndThreshold")]
        fn set_charge_end_threshold(&self, value: i32) -> zbus::Result<bool>;

        #[zbus(name = "GetChargeType")]
        fn get_charge_type(&self) -> zbus::Result<String>;

        #[zbus(name = "SetChargeType")]
        fn set_charge_type(&self, type_val: &str) -> zbus::Result<bool>;

        #[zbus(name = "GetFnLockSupported")]
        fn get_fn_lock_supported(&self) -> zbus::Result<bool>;

        #[zbus(name = "GetFnLockStatus")]
        fn get_fn_lock_status(&self) -> zbus::Result<bool>;

        #[zbus(name = "SetFnLockStatus")]
        fn set_fn_lock_status(&self, status: bool) -> zbus::Result<()>;

        #[zbus(name = "SetSensorDataCollectionStatus")]
        fn set_sensor_data_collection_status(&self, status: bool) -> zbus::Result<()>;

        #[zbus(name = "GetSensorDataCollectionStatus")]
        fn get_sensor_data_collection_status(&self) -> zbus::Result<bool>;

        #[zbus(name = "SetDGpuD0Metrics")]
        fn set_dgpu_d0_metrics(&self, status: bool) -> zbus::Result<()>;

        #[zbus(name = "GetNVIDIAPowerCTRLDefaultPowerLimit")]
        fn get_nvidia_power_ctrl_default_power_limit(&self) -> zbus::Result<i32>;

        #[zbus(name = "GetNVIDIAPowerCTRLMaxPowerLimit")]
        fn get_nvidia_power_ctrl_max_power_limit(&self) -> zbus::Result<i32>;

        #[zbus(name = "GetNVIDIAPowerCTRLAvailable")]
        fn get_nvidia_power_ctrl_available(&self) -> zbus::Result<bool>;

        #[zbus(name = "SetNVIDIAPowerOffset")]
        fn set_nvidia_power_offset(&self, offset: i32) -> zbus::Result<bool>;

        #[zbus(name = "GetAvailableGovernors")]
        fn get_available_governors(&self) -> zbus::Result<String>;

        #[zbus(name = "GetAvailableEPPs")]
        fn get_available_epps(&self) -> zbus::Result<String>;

        #[zbus(name = "GetCpuCoreCount")]
        fn get_cpu_core_count(&self) -> zbus::Result<i32>;

        #[zbus(name = "GetCpuTopologyJSON")]
        fn get_cpu_topology_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetWaterCoolerAvailable")]
        fn get_water_cooler_available(&self) -> zbus::Result<bool>;

        #[zbus(name = "GetWaterCoolerConnected")]
        fn get_water_cooler_connected(&self) -> zbus::Result<bool>;

        #[zbus(name = "GetWaterCoolerFanSpeed")]
        fn get_water_cooler_fan_speed(&self) -> zbus::Result<i32>;

        #[zbus(name = "GetWaterCoolerPumpLevel")]
        fn get_water_cooler_pump_level(&self) -> zbus::Result<i32>;

        #[zbus(name = "EnableWaterCooler")]
        fn enable_water_cooler(&self, enable: bool) -> zbus::Result<bool>;

        #[zbus(name = "IsWaterCoolerEnabled")]
        fn is_water_cooler_enabled(&self) -> zbus::Result<bool>;

        #[zbus(name = "SetWaterCoolerFanSpeed")]
        fn set_water_cooler_fan_speed(&self, duty_cycle_percent: i32) -> zbus::Result<bool>;

        #[zbus(name = "SetWaterCoolerPumpVoltage")]
        fn set_water_cooler_pump_voltage(&self, voltage: i32) -> zbus::Result<bool>;

        #[zbus(name = "SetWaterCoolerLEDColor")]
        fn set_water_cooler_led_color(
            &self,
            red: i32,
            green: i32,
            blue: i32,
            mode_val: i32,
        ) -> zbus::Result<bool>;

        #[zbus(name = "TurnOffWaterCoolerLED")]
        fn turn_off_water_cooler_led(&self) -> zbus::Result<bool>;

        #[zbus(name = "TurnOffWaterCoolerFan")]
        fn turn_off_water_cooler_fan(&self) -> zbus::Result<bool>;

        #[zbus(name = "TurnOffWaterCoolerPump")]
        fn turn_off_water_cooler_pump(&self) -> zbus::Result<bool>;

        #[zbus(name = "IsWaterCoolerAutoControlEnabled")]
        fn is_water_cooler_auto_control_enabled(&self) -> zbus::Result<bool>;

        #[zbus(name = "SetWaterCoolerAutoControl")]
        fn set_water_cooler_auto_control(&self, enabled: bool) -> zbus::Result<bool>;

        #[zbus(name = "GetWaterCoolerSupported")]
        fn get_water_cooler_supported(&self) -> zbus::Result<bool>;

        #[zbus(name = "GetCTGPAdjustmentSupported")]
        fn get_ctgp_adjustment_supported(&self) -> zbus::Result<bool>;

        #[zbus(name = "GetHwpDynamicBoostSupported")]
        fn get_hwp_dynamic_boost_supported(&self) -> zbus::Result<bool>;

        #[zbus(name = "GetMonitorDataSince")]
        fn get_monitor_data_since(&self, since_timestamp_ms: i64) -> zbus::Result<Vec<u8>>;

        #[zbus(name = "SetMonitorHistoryHorizon")]
        fn set_monitor_history_horizon(&self, seconds: i32) -> zbus::Result<()>;

        #[zbus(name = "GetMonitorHistoryHorizon")]
        fn get_monitor_history_horizon(&self) -> zbus::Result<i32>;

        #[zbus(name = "GetCpuFrequencyMHz")]
        fn get_cpu_frequency_mhz(&self) -> zbus::Result<i32>;

        #[zbus(name = "GetModeButtonAction")]
        fn get_mode_button_action(&self) -> zbus::Result<String>;

        #[zbus(name = "SetModeButtonAction")]
        fn set_mode_button_action(&self, action: &str) -> zbus::Result<bool>;

        #[zbus(name = "GetHotkeyActionsJSON")]
        fn get_hotkey_actions_json(&self) -> zbus::Result<String>;

        #[zbus(name = "SetHotkeyAction")]
        fn set_hotkey_action(&self, key: &str, action: &str) -> zbus::Result<bool>;

        #[zbus(name = "GetLightbarPowerLimitPercent")]
        fn get_lightbar_power_limit_percent(&self) -> zbus::Result<i32>;

        #[zbus(name = "SetLightbarPowerLimitPercent")]
        fn set_lightbar_power_limit_percent(&self, percent: i32) -> zbus::Result<bool>;

        #[zbus(name = "GetCapabilitiesJSON")]
        fn get_capabilities_json(&self) -> zbus::Result<String>;

        #[zbus(name = "ExecuteActionJSON")]
        fn execute_action_json(&self, request_json: &str) -> zbus::Result<String>;

        #[zbus(name = "GetActiveLeasesJSON")]
        fn get_active_leases_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetDiagnosticsJSON")]
        fn get_diagnostics_json(&self) -> zbus::Result<String>;

        // Phase 2 EcExtendedFeatures + cpu_load_l2 (21) + NVIDIA dGPU tuning (3) = 24 primary-only methods
        #[zbus(name = "GetEcExtendedStatusJSON")]
        fn get_ec_extended_status_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetEcDiagnosticsJSON")]
        fn get_ec_diagnostics_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetCpuLoadL2JSON")]
        fn get_cpu_load_l2_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetHasDiscreteGpuEc")]
        fn get_has_discrete_gpu_ec(&self) -> zbus::Result<bool>;

        #[zbus(name = "GetWinKeyLock")]
        fn get_win_key_lock(&self) -> zbus::Result<bool>;

        #[zbus(name = "SetWinKeyLock")]
        fn set_win_key_lock(&self, locked: bool) -> zbus::Result<bool>;

        #[zbus(name = "GetTouchpadLocked")]
        fn get_touchpad_locked(&self) -> zbus::Result<bool>;

        #[zbus(name = "SetTouchpadLocked")]
        fn set_touchpad_locked(&self, locked: bool) -> zbus::Result<bool>;

        #[zbus(name = "GetTypeCPowerPriority")]
        fn get_type_c_power_priority(&self) -> zbus::Result<String>;

        #[zbus(name = "SetTypeCPowerPriority")]
        fn set_type_c_power_priority(&self, priority: &str) -> zbus::Result<bool>;

        #[zbus(name = "GetAcAutoBoot")]
        fn get_ac_auto_boot(&self) -> zbus::Result<bool>;

        #[zbus(name = "SetAcAutoBoot")]
        fn set_ac_auto_boot(&self, enabled: bool) -> zbus::Result<bool>;

        #[zbus(name = "GetLightbarBatteryStateJSON")]
        fn get_lightbar_battery_state_json(&self) -> zbus::Result<String>;

        #[zbus(name = "SetLightbarBatteryStateJSON")]
        fn set_lightbar_battery_state_json(&self, json: &str) -> zbus::Result<bool>;

        #[zbus(name = "GetStorageDrainJSON")]
        fn get_storage_drain_json(&self) -> zbus::Result<String>;

        #[zbus(name = "SetStorageDrainJSON")]
        fn set_storage_drain_json(&self, json: &str) -> zbus::Result<bool>;

        #[zbus(name = "GetFanSwitchSpeedJSON")]
        fn get_fan_switch_speed_json(&self) -> zbus::Result<String>;

        #[zbus(name = "SetFanSwitchSpeed")]
        fn set_fan_switch_speed(&self, enabled: bool, level: u8) -> zbus::Result<bool>;

        #[zbus(name = "GetTccTargetTempAmd")]
        fn get_tcc_target_temp_amd(&self) -> zbus::Result<i32>;

        #[zbus(name = "SetTccTargetTempAmd")]
        fn set_tcc_target_temp_amd(&self, temp_c: i32) -> zbus::Result<bool>;

        #[zbus(name = "SetTurboMode0x1A")]
        fn set_turbo_mode_0x1a(&self) -> zbus::Result<bool>;

        #[zbus(name = "GetDGpuTuningJSON")]
        fn get_dgpu_tuning_json(&self) -> zbus::Result<String>;

        #[zbus(name = "SetDGpuTuningJSON")]
        fn set_dgpu_tuning_json(&self, payload: &str) -> zbus::Result<bool>;

        #[zbus(name = "ResetDGpuTuning")]
        fn reset_dgpu_tuning(&self) -> zbus::Result<bool>;
    }
}

pub mod legacy {
    use std::collections::HashMap;
    use zbus::zvariant::OwnedValue;

    #[zbus::proxy(
        interface = "de.uniwill.uccd",
        default_service = "de.uniwill.uccd",
        default_path = "/de/uniwill/uccd"
    )]
    pub trait UccdLegacy {
        #[zbus(signal)]
        fn profile_changed(
            &self,
            profile_id: String,
            keyboard_profile_id: String,
            fan_profile_id: String,
        ) -> zbus::Result<()>;

        #[zbus(signal)]
        fn mode_reapply_pending_changed(&self, pending: bool) -> zbus::Result<()>;

        #[zbus(signal)]
        fn power_state_changed(&self, state: String) -> zbus::Result<()>;

        #[zbus(signal)]
        fn power_policy_changed(&self, json: String) -> zbus::Result<()>;

        #[zbus(signal)]
        fn power_device_status_changed(&self, json: String) -> zbus::Result<()>;

        #[zbus(signal)]
        fn lightbar_settings_changed(&self, json: String) -> zbus::Result<()>;

        #[zbus(signal)]
        fn water_cooler_status_changed(&self, status: String) -> zbus::Result<()>;

        // Methods (137)
        #[zbus(name = "GetDeviceName")]
        fn get_device_name(&self) -> zbus::Result<String>;

        #[zbus(name = "GetSystemInfoJSON")]
        fn get_system_info_json(&self) -> zbus::Result<String>;

        #[zbus(name = "IsDeviceSupported")]
        fn is_device_supported(&self) -> zbus::Result<bool>;

        #[zbus(name = "GetDisplayModesJSON")]
        fn get_display_modes_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetIsX11")]
        fn get_is_x11(&self) -> zbus::Result<bool>;

        #[zbus(name = "TuxedoWmiAvailable")]
        fn tuxedo_wmi_available(&self) -> zbus::Result<bool>;

        #[zbus(name = "FanHwmonAvailable")]
        fn fan_hwmon_available(&self) -> zbus::Result<bool>;

        #[zbus(name = "UccdVersion")]
        fn uccd_version(&self) -> zbus::Result<String>;

        #[zbus(name = "GetFanDataCPU")]
        fn get_fan_data_cpu(&self) -> zbus::Result<HashMap<String, OwnedValue>>;

        #[zbus(name = "GetFanDataGPU1")]
        fn get_fan_data_gpu1(&self) -> zbus::Result<HashMap<String, OwnedValue>>;

        #[zbus(name = "GetFanDataGPU2")]
        fn get_fan_data_gpu2(&self) -> zbus::Result<HashMap<String, OwnedValue>>;

        #[zbus(name = "WebcamSWAvailable")]
        fn webcam_sw_available(&self) -> zbus::Result<bool>;

        #[zbus(name = "GetWebcamSWStatus")]
        fn get_webcam_sw_status(&self) -> zbus::Result<bool>;

        #[zbus(name = "SetWebcam")]
        fn set_webcam(&self, enabled: bool) -> zbus::Result<bool>;

        #[zbus(name = "GetForceYUV420OutputSwitchAvailable")]
        fn get_force_yuv420_output_switch_available(&self) -> zbus::Result<bool>;

        #[zbus(name = "GetDisplayBrightness")]
        fn get_display_brightness(&self) -> zbus::Result<i32>;

        #[zbus(name = "GetKeyboardBacklightControlSupported")]
        fn get_keyboard_backlight_control_supported(&self) -> zbus::Result<bool>;

        #[zbus(name = "SetDisplayBrightness")]
        fn set_display_brightness(&self, brightness: i32) -> zbus::Result<bool>;

        #[zbus(name = "SetDisplayRefreshRate")]
        fn set_display_refresh_rate(&self, display: &str, refresh_rate: i32) -> zbus::Result<bool>;

        #[zbus(name = "GetDGpuInfoValuesJSON")]
        fn get_dgpu_info_values_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetIGpuInfoValuesJSON")]
        fn get_igpu_info_values_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetCpuPowerValuesJSON")]
        fn get_cpu_power_values_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetPrimeState")]
        fn get_prime_state(&self) -> zbus::Result<String>;

        #[zbus(name = "ConsumeModeReapplyPending")]
        fn consume_mode_reapply_pending(&self) -> zbus::Result<bool>;

        #[zbus(name = "GetActiveProfileJSON")]
        fn get_active_profile_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetPowerState")]
        fn get_power_state(&self) -> zbus::Result<String>;

        #[zbus(name = "GetPowerPolicyJSON")]
        fn get_power_policy_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetPowerDeviceSettingsJSON")]
        fn get_power_device_settings_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetPowerDeviceStatusJSON")]
        fn get_power_device_status_json(&self) -> zbus::Result<String>;

        #[zbus(name = "SetPowerDeviceSettingsJSON")]
        fn set_power_device_settings_json(&self, json: &str) -> zbus::Result<bool>;

        #[zbus(name = "ScanPowerDevices")]
        fn scan_power_devices(&self) -> zbus::Result<bool>;

        #[zbus(name = "GetLightbarSettingsJSON")]
        fn get_lightbar_settings_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetLightbarStatusJSON")]
        fn get_lightbar_status_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetDriverHealthJSON")]
        fn get_driver_health_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetMuxStateJSON")]
        fn get_mux_state_json(&self) -> zbus::Result<String>;

        #[zbus(name = "SetMuxBootMode")]
        fn set_mux_boot_mode(&self, mode: &str) -> zbus::Result<bool>;

        #[zbus(name = "GetHardwareBootLightingJSON")]
        fn get_hardware_boot_lighting_json(&self) -> zbus::Result<String>;

        #[zbus(name = "SetLightbarSettingsJSON")]
        fn set_lightbar_settings_json(&self, json: &str) -> zbus::Result<bool>;

        #[zbus(name = "SaveHardwareBootLightingJSON")]
        fn save_hardware_boot_lighting_json(&self, json: &str) -> zbus::Result<bool>;

        #[zbus(name = "TriggerLightbarAnimation")]
        fn trigger_lightbar_animation(&self, force: bool) -> zbus::Result<bool>;

        #[zbus(name = "TriggerLightbarNotification")]
        fn trigger_lightbar_notification(&self, dnd_active: bool) -> zbus::Result<bool>;

        #[zbus(name = "SetManualPowerMode")]
        fn set_manual_power_mode(&self, mode_val: &str) -> zbus::Result<bool>;

        #[zbus(name = "RegisterPowerRequest")]
        fn register_power_request(
            &self,
            name: &str,
            reason: &str,
            mode_val: &str,
        ) -> zbus::Result<bool>;

        #[zbus(name = "UnregisterPowerRequest")]
        fn unregister_power_request(&self, name: &str) -> zbus::Result<bool>;

        #[zbus(name = "SetTempProfile")]
        fn set_temp_profile(&self, profile_name: &str) -> zbus::Result<bool>;

        #[zbus(name = "SetActiveProfile")]
        fn set_active_profile(&self, id: &str) -> zbus::Result<bool>;

        #[zbus(name = "ApplyProfile")]
        fn apply_profile(&self, profile_json: &str) -> zbus::Result<bool>;

        #[zbus(name = "GetProfilesJSON")]
        fn get_profiles_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetCustomProfilesJSON")]
        fn get_custom_profiles_json(&self) -> zbus::Result<String>;

        #[zbus(name = "SetFanProfileCPU")]
        fn set_fan_profile_cpu(&self, points_json: &str) -> zbus::Result<bool>;

        #[zbus(name = "SetFanProfileDGPU")]
        fn set_fan_profile_dgpu(&self, points_json: &str) -> zbus::Result<bool>;

        #[zbus(name = "ApplyFanProfiles")]
        fn apply_fan_profiles(&self, fan_profiles_json: &str) -> zbus::Result<bool>;

        #[zbus(name = "RevertFanProfiles")]
        fn revert_fan_profiles(&self) -> zbus::Result<bool>;

        #[zbus(name = "HasTemporaryFanCurves")]
        fn has_temporary_fan_curves(&self) -> zbus::Result<bool>;

        #[zbus(name = "GetDefaultProfilesJSON")]
        fn get_default_profiles_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetCpuFrequencyLimitsJSON")]
        fn get_cpu_frequency_limits_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetDefaultValuesProfileJSON")]
        fn get_default_values_profile_json(&self) -> zbus::Result<String>;

        #[zbus(name = "AddCustomProfile")]
        fn add_custom_profile(&self, profile_json: &str) -> zbus::Result<bool>;

        #[zbus(name = "SaveCustomProfile")]
        fn save_custom_profile(&self, profile_json: &str) -> zbus::Result<bool>;

        #[zbus(name = "DeleteCustomProfile")]
        fn delete_custom_profile(&self, profile_id: &str) -> zbus::Result<bool>;

        #[zbus(name = "UpdateCustomProfile")]
        fn update_custom_profile(&self, profile_json: &str) -> zbus::Result<bool>;

        #[zbus(name = "GetFanProfile")]
        fn get_fan_profile(&self, name: &str) -> zbus::Result<String>;

        #[zbus(name = "GetFanProfileNames")]
        fn get_fan_profile_names(&self) -> zbus::Result<String>;

        #[zbus(name = "SetFanProfile")]
        fn set_fan_profile(&self, name: &str, json: &str) -> zbus::Result<bool>;

        #[zbus(name = "GetSettingsJSON")]
        fn get_settings_json(&self) -> zbus::Result<String>;

        #[zbus(name = "SetStateMap")]
        fn set_state_map(&self, state: &str, profile_id: &str) -> zbus::Result<bool>;

        #[zbus(name = "SetBatchStateMap")]
        fn set_batch_state_map(&self, state_map_json: &str) -> zbus::Result<bool>;

        #[zbus(name = "ODMProfilesAvailable")]
        fn odm_profiles_available(&self) -> zbus::Result<Vec<String>>;

        #[zbus(name = "ODMPowerLimitsJSON")]
        fn odm_power_limits_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetKeyboardBacklightCapabilitiesJSON")]
        fn get_keyboard_backlight_capabilities_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetKeyboardBacklightStatesJSON")]
        fn get_keyboard_backlight_states_json(&self) -> zbus::Result<String>;

        #[zbus(name = "SetKeyboardBacklightStatesJSON")]
        fn set_keyboard_backlight_states_json(
            &self,
            keyboard_backlight_states_json: &str,
        ) -> zbus::Result<bool>;

        #[zbus(name = "GetCustomKeyboardProfilesJSON")]
        fn get_custom_keyboard_profiles_json(&self) -> zbus::Result<String>;

        #[zbus(name = "SaveCustomKeyboardProfile")]
        fn save_custom_keyboard_profile(
            &self,
            id: &str,
            name: &str,
            json: &str,
        ) -> zbus::Result<bool>;

        #[zbus(name = "DeleteCustomKeyboardProfile")]
        fn delete_custom_keyboard_profile(&self, id: &str) -> zbus::Result<bool>;

        #[zbus(name = "GetCustomFanProfilesJSON")]
        fn get_custom_fan_profiles_json(&self) -> zbus::Result<String>;

        #[zbus(name = "SaveCustomFanProfile")]
        fn save_custom_fan_profile(&self, id: &str, name: &str, json: &str) -> zbus::Result<bool>;

        #[zbus(name = "DeleteCustomFanProfile")]
        fn delete_custom_fan_profile(&self, id: &str) -> zbus::Result<bool>;

        #[zbus(name = "GetFansMinSpeed")]
        fn get_fans_min_speed(&self) -> zbus::Result<i32>;

        #[zbus(name = "GetFansOffAvailable")]
        fn get_fans_off_available(&self) -> zbus::Result<bool>;

        #[zbus(name = "GetChargingProfilesAvailable")]
        fn get_charging_profiles_available(&self) -> zbus::Result<String>;

        #[zbus(name = "GetCurrentChargingProfile")]
        fn get_current_charging_profile(&self) -> zbus::Result<String>;

        #[zbus(name = "SetChargingProfile")]
        fn set_charging_profile(&self, profile_descriptor: &str) -> zbus::Result<bool>;

        #[zbus(name = "GetChargingPrioritiesAvailable")]
        fn get_charging_priorities_available(&self) -> zbus::Result<String>;

        #[zbus(name = "GetCurrentChargingPriority")]
        fn get_current_charging_priority(&self) -> zbus::Result<String>;

        #[zbus(name = "SetChargingPriority")]
        fn set_charging_priority(&self, priority_descriptor: &str) -> zbus::Result<bool>;

        #[zbus(name = "GetChargeStartAvailableThresholds")]
        fn get_charge_start_available_thresholds(&self) -> zbus::Result<String>;

        #[zbus(name = "GetChargeEndAvailableThresholds")]
        fn get_charge_end_available_thresholds(&self) -> zbus::Result<String>;

        #[zbus(name = "GetChargeStartThreshold")]
        fn get_charge_start_threshold(&self) -> zbus::Result<i32>;

        #[zbus(name = "GetChargeEndThreshold")]
        fn get_charge_end_threshold(&self) -> zbus::Result<i32>;

        #[zbus(name = "SetChargeStartThreshold")]
        fn set_charge_start_threshold(&self, value: i32) -> zbus::Result<bool>;

        #[zbus(name = "SetChargeEndThreshold")]
        fn set_charge_end_threshold(&self, value: i32) -> zbus::Result<bool>;

        #[zbus(name = "GetChargeType")]
        fn get_charge_type(&self) -> zbus::Result<String>;

        #[zbus(name = "SetChargeType")]
        fn set_charge_type(&self, type_val: &str) -> zbus::Result<bool>;

        #[zbus(name = "GetFnLockSupported")]
        fn get_fn_lock_supported(&self) -> zbus::Result<bool>;

        #[zbus(name = "GetFnLockStatus")]
        fn get_fn_lock_status(&self) -> zbus::Result<bool>;

        #[zbus(name = "SetFnLockStatus")]
        fn set_fn_lock_status(&self, status: bool) -> zbus::Result<()>;

        #[zbus(name = "SetSensorDataCollectionStatus")]
        fn set_sensor_data_collection_status(&self, status: bool) -> zbus::Result<()>;

        #[zbus(name = "GetSensorDataCollectionStatus")]
        fn get_sensor_data_collection_status(&self) -> zbus::Result<bool>;

        #[zbus(name = "SetDGpuD0Metrics")]
        fn set_dgpu_d0_metrics(&self, status: bool) -> zbus::Result<()>;

        #[zbus(name = "GetNVIDIAPowerCTRLDefaultPowerLimit")]
        fn get_nvidia_power_ctrl_default_power_limit(&self) -> zbus::Result<i32>;

        #[zbus(name = "GetNVIDIAPowerCTRLMaxPowerLimit")]
        fn get_nvidia_power_ctrl_max_power_limit(&self) -> zbus::Result<i32>;

        #[zbus(name = "GetNVIDIAPowerCTRLAvailable")]
        fn get_nvidia_power_ctrl_available(&self) -> zbus::Result<bool>;

        #[zbus(name = "SetNVIDIAPowerOffset")]
        fn set_nvidia_power_offset(&self, offset: i32) -> zbus::Result<bool>;

        #[zbus(name = "GetAvailableGovernors")]
        fn get_available_governors(&self) -> zbus::Result<String>;

        #[zbus(name = "GetAvailableEPPs")]
        fn get_available_epps(&self) -> zbus::Result<String>;

        #[zbus(name = "GetCpuCoreCount")]
        fn get_cpu_core_count(&self) -> zbus::Result<i32>;

        #[zbus(name = "GetCpuTopologyJSON")]
        fn get_cpu_topology_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetWaterCoolerAvailable")]
        fn get_water_cooler_available(&self) -> zbus::Result<bool>;

        #[zbus(name = "GetWaterCoolerConnected")]
        fn get_water_cooler_connected(&self) -> zbus::Result<bool>;

        #[zbus(name = "GetWaterCoolerFanSpeed")]
        fn get_water_cooler_fan_speed(&self) -> zbus::Result<i32>;

        #[zbus(name = "GetWaterCoolerPumpLevel")]
        fn get_water_cooler_pump_level(&self) -> zbus::Result<i32>;

        #[zbus(name = "EnableWaterCooler")]
        fn enable_water_cooler(&self, enable: bool) -> zbus::Result<bool>;

        #[zbus(name = "IsWaterCoolerEnabled")]
        fn is_water_cooler_enabled(&self) -> zbus::Result<bool>;

        #[zbus(name = "SetWaterCoolerFanSpeed")]
        fn set_water_cooler_fan_speed(&self, duty_cycle_percent: i32) -> zbus::Result<bool>;

        #[zbus(name = "SetWaterCoolerPumpVoltage")]
        fn set_water_cooler_pump_voltage(&self, voltage: i32) -> zbus::Result<bool>;

        #[zbus(name = "SetWaterCoolerLEDColor")]
        fn set_water_cooler_led_color(
            &self,
            red: i32,
            green: i32,
            blue: i32,
            mode_val: i32,
        ) -> zbus::Result<bool>;

        #[zbus(name = "TurnOffWaterCoolerLED")]
        fn turn_off_water_cooler_led(&self) -> zbus::Result<bool>;

        #[zbus(name = "TurnOffWaterCoolerFan")]
        fn turn_off_water_cooler_fan(&self) -> zbus::Result<bool>;

        #[zbus(name = "TurnOffWaterCoolerPump")]
        fn turn_off_water_cooler_pump(&self) -> zbus::Result<bool>;

        #[zbus(name = "IsWaterCoolerAutoControlEnabled")]
        fn is_water_cooler_auto_control_enabled(&self) -> zbus::Result<bool>;

        #[zbus(name = "SetWaterCoolerAutoControl")]
        fn set_water_cooler_auto_control(&self, enabled: bool) -> zbus::Result<bool>;

        #[zbus(name = "GetWaterCoolerSupported")]
        fn get_water_cooler_supported(&self) -> zbus::Result<bool>;

        #[zbus(name = "GetCTGPAdjustmentSupported")]
        fn get_ctgp_adjustment_supported(&self) -> zbus::Result<bool>;

        #[zbus(name = "GetHwpDynamicBoostSupported")]
        fn get_hwp_dynamic_boost_supported(&self) -> zbus::Result<bool>;

        #[zbus(name = "GetMonitorDataSince")]
        fn get_monitor_data_since(&self, since_timestamp_ms: i64) -> zbus::Result<Vec<u8>>;

        #[zbus(name = "SetMonitorHistoryHorizon")]
        fn set_monitor_history_horizon(&self, seconds: i32) -> zbus::Result<()>;

        #[zbus(name = "GetMonitorHistoryHorizon")]
        fn get_monitor_history_horizon(&self) -> zbus::Result<i32>;

        #[zbus(name = "GetCpuFrequencyMHz")]
        fn get_cpu_frequency_mhz(&self) -> zbus::Result<i32>;

        #[zbus(name = "GetModeButtonAction")]
        fn get_mode_button_action(&self) -> zbus::Result<String>;

        #[zbus(name = "SetModeButtonAction")]
        fn set_mode_button_action(&self, action: &str) -> zbus::Result<bool>;

        #[zbus(name = "GetHotkeyActionsJSON")]
        fn get_hotkey_actions_json(&self) -> zbus::Result<String>;

        #[zbus(name = "SetHotkeyAction")]
        fn set_hotkey_action(&self, key: &str, action: &str) -> zbus::Result<bool>;

        #[zbus(name = "GetLightbarPowerLimitPercent")]
        fn get_lightbar_power_limit_percent(&self) -> zbus::Result<i32>;

        #[zbus(name = "SetLightbarPowerLimitPercent")]
        fn set_lightbar_power_limit_percent(&self, percent: i32) -> zbus::Result<bool>;

        #[zbus(name = "GetCapabilitiesJSON")]
        fn get_capabilities_json(&self) -> zbus::Result<String>;

        #[zbus(name = "ExecuteActionJSON")]
        fn execute_action_json(&self, request_json: &str) -> zbus::Result<String>;

        #[zbus(name = "GetActiveLeasesJSON")]
        fn get_active_leases_json(&self) -> zbus::Result<String>;

        #[zbus(name = "GetDiagnosticsJSON")]
        fn get_diagnostics_json(&self) -> zbus::Result<String>;
    }
}

pub use legacy::UccdLegacyProxy;
pub use primary::UccdProxy;

use std::future::Future;
use std::time::Duration;

/// Default per-call timeout for read RPCs made via [`UccdProxy`] / [`crate::ec_ext_dbus::UccdEcExtClient`].
pub const DEFAULT_PROXY_RPC_TIMEOUT: Duration = Duration::from_secs(12);

/// Default per-call timeout for mutating RPCs made via [`UccdProxy`] / [`crate::ec_ext_dbus::UccdEcExtClient`].
pub const DEFAULT_PROXY_WRITE_TIMEOUT: Duration = Duration::from_secs(45);

/// Wraps an arbitrary D-Bus proxy future in a per-call timeout.
pub async fn call_with_timeout<T, F>(timeout: Duration, fut: F) -> zbus::Result<T>
where
    F: Future<Output = zbus::Result<T>>,
{
    match tokio::time::timeout(timeout, fut).await {
        Ok(res) => res,
        Err(_) => Err(zbus::Error::Failure(format!(
            "D-Bus call timed out after {}s",
            timeout.as_secs()
        ))),
    }
}

/// Wraps a read D-Bus proxy future in [`DEFAULT_PROXY_RPC_TIMEOUT`].
pub async fn call_with_default_timeout<T, F>(fut: F) -> zbus::Result<T>
where
    F: Future<Output = zbus::Result<T>>,
{
    call_with_timeout(DEFAULT_PROXY_RPC_TIMEOUT, fut).await
}

/// Returns `true` when `err` indicates a `NoReply` timeout where a mutating RPC
/// may already have been received and started executing on the daemon side.
pub fn is_no_reply_error(err: &zbus::Error) -> bool {
    match err {
        zbus::Error::FDO(fdo) => matches!(fdo.as_ref(), zbus::fdo::Error::NoReply(_)),
        _ => err.to_string().contains("NoReply"),
    }
}

/// Returns `true` when `err` indicates a dropped connection or vanished daemon owner
/// where creating a fresh connection/proxy and retrying once may recover.
pub fn is_disconnect_error(err: &zbus::Error) -> bool {
    match err {
        zbus::Error::InputOutput(_) => true,
        zbus::Error::FDO(fdo) => matches!(
            fdo.as_ref(),
            zbus::fdo::Error::ServiceUnknown(_)
                | zbus::fdo::Error::NameHasNoOwner(_)
                | zbus::fdo::Error::Disconnected(_)
                | zbus::fdo::Error::NoReply(_)
        ),
        _ => {
            let msg = err.to_string();
            msg.contains("disconnected")
                || msg.contains("Broken pipe")
                || msg.contains("Connection reset")
                || msg.contains("NoReply")
                || msg.contains("NameHasNoOwner")
        }
    }
}

/// Returns `true` when reconnecting and retrying once after `err` is safe.
/// Non-idempotent calls (`idempotent == false`) must never auto-retry on `NoReply`.
pub fn should_retry_on_reconnect(err: &zbus::Error, idempotent: bool) -> bool {
    if !is_disconnect_error(err) {
        return false;
    }
    if is_no_reply_error(err) {
        return idempotent;
    }
    true
}

/// Builds a fresh [`UccdProxy`] bound to the default `com.uniwill.uccd` service and path.
pub async fn connect_uccd_proxy(conn: &zbus::Connection) -> zbus::Result<UccdProxy<'static>> {
    UccdProxy::builder(conn).build().await
}

/// Opens a fresh system D-Bus connection and builds a [`UccdProxy`].
pub async fn reconnect_uccd_proxy() -> zbus::Result<(zbus::Connection, UccdProxy<'static>)> {
    let conn = zbus::Connection::system().await?;
    let proxy = connect_uccd_proxy(&conn).await?;
    Ok((conn, proxy))
}

/// Opens a fresh system D-Bus connection, builds a [`UccdProxy`], and invokes `resubscribe`
/// so callers re-attach signal streams to the newly created proxy after a reconnect.
pub async fn reconnect_and_resubscribe<S, F, Fut>(
    resubscribe: F,
) -> zbus::Result<(zbus::Connection, UccdProxy<'static>, S)>
where
    F: FnOnce(UccdProxy<'static>) -> Fut,
    Fut: Future<Output = zbus::Result<S>>,
{
    let (conn, proxy) = reconnect_uccd_proxy().await?;
    let sub = resubscribe(proxy.clone()).await?;
    Ok((conn, proxy, sub))
}

/// Executes an operation against `proxy` with a per-call timeout, reconnecting once if the
/// initial attempt fails with a retry-safe disconnect error.
///
/// Conservative default: treats `op` as non-idempotent (`idempotent = false`), so `NoReply`
/// errors are never auto-retried after dispatch. Use [`call_read_with_reconnect`] or
/// [`call_with_reconnect_mode`] with `idempotent = true` for safe idempotent reads.
pub async fn call_with_reconnect<T, F, Fut>(
    conn: &mut zbus::Connection,
    proxy: &mut UccdProxy<'static>,
    timeout: Duration,
    op: F,
) -> zbus::Result<T>
where
    F: FnMut(&UccdProxy<'static>) -> Fut,
    Fut: Future<Output = zbus::Result<T>>,
{
    call_with_reconnect_mode(conn, proxy, timeout, false, op).await
}

/// Executes an idempotent read operation against `proxy` with a per-call timeout, reconnecting
/// once on any disconnect error including `NoReply`.
pub async fn call_read_with_reconnect<T, F, Fut>(
    conn: &mut zbus::Connection,
    proxy: &mut UccdProxy<'static>,
    timeout: Duration,
    op: F,
) -> zbus::Result<T>
where
    F: FnMut(&UccdProxy<'static>) -> Fut,
    Fut: Future<Output = zbus::Result<T>>,
{
    call_with_reconnect_mode(conn, proxy, timeout, true, op).await
}

/// Executes an operation against `proxy` with explicit idempotency control for `NoReply` retries.
pub async fn call_with_reconnect_mode<T, F, Fut>(
    conn: &mut zbus::Connection,
    proxy: &mut UccdProxy<'static>,
    timeout: Duration,
    idempotent: bool,
    mut op: F,
) -> zbus::Result<T>
where
    F: FnMut(&UccdProxy<'static>) -> Fut,
    Fut: Future<Output = zbus::Result<T>>,
{
    match call_with_timeout(timeout, op(proxy)).await {
        Ok(val) => Ok(val),
        Err(err) if should_retry_on_reconnect(&err, idempotent) => {
            let (new_conn, new_proxy) = reconnect_uccd_proxy().await?;
            *conn = new_conn;
            *proxy = new_proxy;
            call_with_timeout(timeout, op(proxy)).await
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
async fn retry_with_policy<T, F, Fut, R, RFut>(
    timeout: Duration,
    idempotent: bool,
    mut op: F,
    mut reconnect: R,
) -> zbus::Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = zbus::Result<T>>,
    R: FnMut() -> RFut,
    RFut: Future<Output = zbus::Result<()>>,
{
    match call_with_timeout(timeout, op()).await {
        Ok(val) => Ok(val),
        Err(err) if should_retry_on_reconnect(&err, idempotent) => {
            reconnect().await?;
            call_with_timeout(timeout, op()).await
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod timeout_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn call_with_timeout_returns_error_on_deadline() {
        let err = call_with_timeout(Duration::from_millis(20), async {
            std::future::pending::<()>().await;
            Ok::<_, zbus::Error>(())
        })
        .await
        .expect_err("timed out call must fail");
        assert!(err.to_string().contains("timed out"), "got: {err}");
    }

    #[test]
    fn is_disconnect_error_matches_transport_and_owner_loss() {
        let err = zbus::Error::FDO(Box::new(zbus::fdo::Error::NameHasNoOwner(
            "no owner".to_string(),
        )));
        assert!(is_disconnect_error(&err));
        let denied = zbus::Error::FDO(Box::new(zbus::fdo::Error::AccessDenied(
            "denied".to_string(),
        )));
        assert!(!is_disconnect_error(&denied));
    }

    #[test]
    fn should_retry_on_reconnect_blocks_no_reply_for_mutators() {
        let no_reply = zbus::Error::FDO(Box::new(zbus::fdo::Error::NoReply(
            "message did not receive a reply".to_string(),
        )));
        assert!(is_no_reply_error(&no_reply));
        assert!(!should_retry_on_reconnect(&no_reply, false));
        assert!(should_retry_on_reconnect(&no_reply, true));

        let no_owner = zbus::Error::FDO(Box::new(zbus::fdo::Error::NameHasNoOwner(
            "no owner".to_string(),
        )));
        assert!(!is_no_reply_error(&no_owner));
        assert!(should_retry_on_reconnect(&no_owner, false));
        assert!(should_retry_on_reconnect(&no_owner, true));
    }

    #[tokio::test]
    async fn mutator_does_not_retry_on_no_reply() {
        let calls = AtomicUsize::new(0);
        let reconnects = AtomicUsize::new(0);
        let res: zbus::Result<()> = retry_with_policy(
            Duration::from_secs(1),
            false,
            || {
                calls.fetch_add(1, Ordering::SeqCst);
                async {
                    Err(zbus::Error::FDO(Box::new(zbus::fdo::Error::NoReply(
                        "timed out waiting for reply".to_string(),
                    ))))
                }
            },
            || {
                reconnects.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }
            },
        )
        .await;
        assert!(res.is_err());
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "mutator must not retry on NoReply"
        );
        assert_eq!(reconnects.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn idempotent_read_retries_once_on_no_reply() {
        let calls = AtomicUsize::new(0);
        let reconnects = AtomicUsize::new(0);
        let res = retry_with_policy(
            Duration::from_secs(1),
            true,
            || {
                let attempt = calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    if attempt == 0 {
                        Err(zbus::Error::FDO(Box::new(zbus::fdo::Error::NoReply(
                            "timed out waiting for reply".to_string(),
                        ))))
                    } else {
                        Ok(42)
                    }
                }
            },
            || {
                reconnects.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }
            },
        )
        .await
        .expect("idempotent read should recover after one reconnect");
        assert_eq!(res, 42);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(reconnects.load(Ordering::SeqCst), 1);
    }
}
