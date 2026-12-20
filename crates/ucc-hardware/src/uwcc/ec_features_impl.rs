// SPDX-License-Identifier: GPL-3.0-or-later
//! [`EcExtendedFeatures`] trait implementation for [`UwccBackend`].

use super::UwccBackend;
use crate::ec_ext::{
    EcDiagnosticsTelemetry, EcExtendedFeatures, LightbarBatteryState, StorageDrainState,
    TypeCPowerPriority,
};
use crate::platform::PlatformError;

impl EcExtendedFeatures for UwccBackend {
    fn has_discrete_gpu_ec(&self) -> Result<bool, PlatformError> {
        UwccBackend::has_discrete_gpu_ec(self)
    }

    fn read_ac_auto_boot(&self) -> Result<bool, PlatformError> {
        UwccBackend::read_ac_auto_boot(self)
    }

    fn set_ac_auto_boot(&self, enabled: bool) -> Result<(), PlatformError> {
        UwccBackend::set_ac_auto_boot(self, enabled)
    }

    fn supports_type_c_power_priority(&self) -> bool {
        UwccBackend::supports_type_c_power_priority(self)
    }

    fn read_type_c_power_priority(&self) -> Result<TypeCPowerPriority, PlatformError> {
        UwccBackend::read_type_c_power_priority(self)
    }

    fn set_type_c_power_priority(&self, priority: TypeCPowerPriority) -> Result<(), PlatformError> {
        UwccBackend::set_type_c_power_priority(self, priority)
    }

    fn read_fan_switch_speed(&self) -> Result<(bool, u8), PlatformError> {
        UwccBackend::read_fan_switch_speed(self)
    }

    fn set_fan_switch_speed(&self, enabled: bool, level: u8) -> Result<(), PlatformError> {
        UwccBackend::set_fan_switch_speed(self, enabled, level)
    }

    fn read_lightbar_battery_state(&self) -> Result<LightbarBatteryState, PlatformError> {
        UwccBackend::read_lightbar_battery_state(self)
    }

    fn set_lightbar_battery_power(&self, enabled: bool) -> Result<(), PlatformError> {
        UwccBackend::set_lightbar_battery_power(self, enabled)
    }

    fn set_lightbar_battery_rgb(&self, red: u8, green: u8, blue: u8) -> Result<(), PlatformError> {
        UwccBackend::set_lightbar_battery_rgb(self, red, green, blue)
    }

    fn read_touchpad_enabled(&self) -> Result<bool, PlatformError> {
        UwccBackend::read_touchpad_enabled(self)
    }

    fn set_touchpad_enabled(&self, enabled: bool) -> Result<(), PlatformError> {
        UwccBackend::set_touchpad_enabled(self, enabled)
    }

    fn read_storage_drain(&self) -> Result<StorageDrainState, PlatformError> {
        UwccBackend::read_storage_drain(self)
    }

    fn start_storage_drain(&self, minutes: u16, target_percent: u8) -> Result<(), PlatformError> {
        UwccBackend::start_storage_drain(self, minutes, target_percent)
    }

    fn stop_storage_drain(&self) -> Result<(), PlatformError> {
        UwccBackend::stop_storage_drain(self)
    }

    fn set_turbo_mode_0x1a(&self) -> Result<(), PlatformError> {
        UwccBackend::set_turbo_mode_0x1a(self)
    }

    fn read_tcc_target_temp_amd(&self) -> Result<u8, PlatformError> {
        UwccBackend::read_tcc_target_temp_amd(self)
    }

    fn set_tcc_target_temp_amd(&self, temp_c: u8) -> Result<(), PlatformError> {
        UwccBackend::set_tcc_target_temp_amd(self, temp_c)
    }

    fn activate_ec_handshake(&self, activation_ack: bool) -> Result<bool, PlatformError> {
        UwccBackend::activate_ec_handshake(self, activation_ack)
    }

    fn reapply_volatile_ec_state(
        &self,
        charging_profile: Option<&str>,
        charge_end_threshold: Option<u8>,
        type_c_priority: Option<TypeCPowerPriority>,
    ) -> Result<(), PlatformError> {
        UwccBackend::reapply_volatile_ec_state(
            self,
            charging_profile,
            charge_end_threshold,
            type_c_priority,
        )
    }

    fn read_extended_ec_telemetry(&self) -> Result<EcDiagnosticsTelemetry, PlatformError> {
        UwccBackend::read_extended_ec_telemetry(self)
    }
}
