// SPDX-License-Identifier: GPL-3.0-or-later
//! Extended Uniwill EC register features for [`UwccBackend`]:
//! AC Auto Boot (`0x0726 BIT(3)`), USB Type-C power priority (`0x07CC BIT(7)`),
//! Fan Switch Speed (`0x0787`), Battery-mode Lightbar (`0x07E2..=0x07E5`),
//! Touchpad EC toggle (`0x0767 BIT(1)` / `0x0768 BIT(1)`), Storage Drain (`0x07F4..=0x07F6`),
//! factory Turbo mode (`0x0751 BIT(4)`), AMD direct TCC (`80..=120 °C`),
//! EC activation handshake & volatile state re-apply (`0x00AB`/resume), and extended RO telemetry.

use super::{uwcc_ec_reg, UwccBackend};
use crate::platform::{PlatformBackend, PlatformError};
use serde::{Deserialize, Serialize};
use std::sync::atomic::Ordering;

pub(crate) mod ext_reg {
    pub const SYSTEM_ID: u16 = 0x0456;
    pub const SYSTEM_ID_HAS_GPU_BIT: u8 = 1 << 7;
    pub const EC_RUN_STATE: u16 = 0x06E6;
    pub const HWOC_708: u16 = 0x0708;
    pub const HWOC_709: u16 = 0x0709;
    pub const AC_AUTO_BOOT_BIT: u8 = 1 << 3;
    pub const FACTORY_GAMING_PL1: u16 = 0x0730;
    pub const FACTORY_OFFICE_PL1: u16 = 0x0734;
    pub const FACTORY_TAU_DEF: u16 = 0x0738;
    pub const SUPPORT_5_TYPEC_PRIO_BIT: u8 = 1 << 5;
    pub const CPU_VRM_CURRENT_LIMIT: u16 = 0x0753;
    pub const CPU_VRM_CURRENT_MAX: u16 = 0x0754;
    pub const TOUCHPAD_TRIGGER_BIT: u8 = 1 << 1;
    pub const TOUCHPAD_STATUS_BIT: u8 = 1 << 1;
    pub const FAN_SWITCH_SPEED: u16 = 0x0787;
    pub const GPU_DSTATE: u16 = 0x078B;
    pub const WHISPER_DISABLE_VAL: u8 = 0x40;
    pub const WHISPER_MASK: u8 = 0x60;
    pub const WHISPER_LEVEL_MASK: u8 = 0x03;
    pub const TYPEC_POWER_PRIO_BIT: u8 = 1 << 7;
    pub const SSD_TEMP_C: u16 = 0x07D1;
    pub const GPU_MODULE_ID: u16 = 0x07D2;
    pub const FACTORY_TCC_GAMING: u16 = 0x07D8;
    pub const FACTORY_TCC_OFFICE: u16 = 0x07D9;
    pub const FACTORY_TCC_TURBO: u16 = 0x07DA;
    pub const LIGHTBAR_BAT_CTRL: u16 = 0x07E2;
    pub const LIGHTBAR_BAT_R: u16 = 0x07E3;
    pub const LIGHTBAR_BAT_G: u16 = 0x07E4;
    pub const LIGHTBAR_BAT_B: u16 = 0x07E5;
    pub const STORAGE_DRAIN_MIN_HI: u16 = 0x07F4;
    pub const STORAGE_DRAIN_MIN_LO: u16 = 0x07F5;
    pub const STORAGE_DRAIN_TARGET_PCT: u16 = 0x07F6;
    pub const AMD_TCC_MIN_C: u8 = 80;
    pub const AMD_TCC_MAX_C: u8 = 120;
    pub const BAT_PRESENT_HEALTHY_MASK: u8 = 0x06;
}

/// USB Type-C power delivery priority (`0x07CC BIT(7)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TypeCPowerPriority {
    Charging,
    Performance,
}

/// Battery-mode RGB lightbar state (`0x07E2..=0x07E5`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LightbarBatteryState {
    pub enabled: bool,
    pub red: u8,
    pub green: u8,
    pub blue: u8,
}

/// Hardware battery storage drain / calibration timer (`0x07F4..=0x07F6`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageDrainState {
    pub remaining_minutes: u16,
    pub target_percent: u8,
}

/// Factory EC power preset triplet (`PL1`/`PL2`/`PL4`, W) + optional D-state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FactoryPowerPreset {
    pub pl1_w: u16,
    pub pl2_w: u16,
    pub pl4_w: u16,
    pub dstate: u8,
}

/// Extended read-only EC diagnostic telemetry (`0x06E6`, `0x0730..0x0738`, `0x0753..0x0754`,
/// `0x078B`, `0x07A7..0x07AA`, `0x07D1`, `0x07D8..0x07DA`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct EcDiagnosticsTelemetry {
    pub ec_run_state: Option<u8>,
    pub cpu_vrm_current_limit_a: Option<u8>,
    pub cpu_vrm_current_max_a: Option<u8>,
    pub ssd_temp_c: Option<u8>,
    pub gpu_dstate: Option<u8>,
    pub factory_tau_sec: Option<u8>,
    pub factory_gaming: Option<FactoryPowerPreset>,
    pub factory_office: Option<FactoryPowerPreset>,
    pub factory_turbo: Option<FactoryPowerPreset>,
    pub factory_tcc_gaming_raw: Option<u8>,
    pub factory_tcc_office_raw: Option<u8>,
    pub factory_tcc_turbo_raw: Option<u8>,
}

fn read_opt_ec(backend: &UwccBackend, addr: u16) -> Option<u8> {
    backend
        .transport
        .ec_read(addr)
        .ok()
        .filter(|&v| v != u8::MAX)
}

fn read_factory_preset(backend: &UwccBackend, base: u16) -> Option<FactoryPowerPreset> {
    let pl1 = read_opt_ec(backend, base)?;
    let pl2 = read_opt_ec(backend, base + 1)?;
    let pl4_raw = read_opt_ec(backend, base + 2)?;
    let dstate = read_opt_ec(backend, base + 3).unwrap_or(0);
    let pl4_w = if backend.pl4_doubled {
        u16::from(pl4_raw) * 2
    } else {
        u16::from(pl4_raw)
    };
    Some(FactoryPowerPreset {
        pl1_w: u16::from(pl1),
        pl2_w: u16::from(pl2),
        pl4_w,
        dstate,
    })
}

impl UwccBackend {
    /// Checks EC dGPU presence via `0x07D2` (`GPU_MODULE_ID`) or `0x0456 BIT(7)` (`SYSTEM_ID`).
    pub fn has_discrete_gpu_ec(&self) -> Result<bool, PlatformError> {
        self.require_ec()?;
        if let Some(mod_id) = read_opt_ec(self, ext_reg::GPU_MODULE_ID) {
            if (mod_id & 0x1F) != 0 {
                return Ok(true);
            }
        }
        Ok((self.read_ec_ctrl(ext_reg::SYSTEM_ID)? & ext_reg::SYSTEM_ID_HAS_GPU_BIT) != 0)
    }

    /// Reads AC Auto Boot (`0x0726 BIT(3)`).
    pub fn read_ac_auto_boot(&self) -> Result<bool, PlatformError> {
        self.require_ec()?;
        Ok((self.read_ec_ctrl(uwcc_ec_reg::CUSTOM_MODE_CTRL)? & ext_reg::AC_AUTO_BOOT_BIT) != 0)
    }

    /// Sets AC Auto Boot (`0x0726 BIT(3)`) strictly via RMW, preserving thermal protection bits.
    pub fn set_ac_auto_boot(&self, enabled: bool) -> Result<(), PlatformError> {
        self.require_ec()?;
        let ec_guard = self.lock_ec_rmw();
        let (s, c) = if enabled {
            (ext_reg::AC_AUTO_BOOT_BIT, 0)
        } else {
            (0, ext_reg::AC_AUTO_BOOT_BIT)
        };
        self.rmw_ec_bits_locked(&ec_guard, uwcc_ec_reg::CUSTOM_MODE_CTRL, s, c)
    }

    /// Checks whether EC advertises USB Type-C power priority (`0x0742 BIT(5)`).
    pub fn supports_type_c_power_priority(&self) -> bool {
        self.require_ec().is_ok()
            && read_opt_ec(self, uwcc_ec_reg::LED_VENDOR_742)
                .is_some_and(|v| (v & ext_reg::SUPPORT_5_TYPEC_PRIO_BIT) != 0)
    }

    /// Reads USB Type-C power priority (`0x07CC BIT(7)`).
    pub fn read_type_c_power_priority(&self) -> Result<TypeCPowerPriority, PlatformError> {
        self.require_ec()?;
        let val = self.read_ec_ctrl(uwcc_ec_reg::PD_PORT_STATUS)?;
        Ok(if (val & ext_reg::TYPEC_POWER_PRIO_BIT) != 0 {
            TypeCPowerPriority::Performance
        } else {
            TypeCPowerPriority::Charging
        })
    }

    /// Sets USB Type-C power priority (`0x07CC BIT(7)`) strictly via RMW.
    pub fn set_type_c_power_priority(
        &self,
        priority: TypeCPowerPriority,
    ) -> Result<(), PlatformError> {
        self.require_ec()?;
        let ec_guard = self.lock_ec_rmw();
        let (s, c) = match priority {
            TypeCPowerPriority::Performance => (ext_reg::TYPEC_POWER_PRIO_BIT, 0),
            TypeCPowerPriority::Charging => (0, ext_reg::TYPEC_POWER_PRIO_BIT),
        };
        self.rmw_ec_bits_locked(&ec_guard, uwcc_ec_reg::PD_PORT_STATUS, s, c)
    }

    /// Reads Fan Switch Speed (`0x0787`): `(enabled, level 0..=127)`.
    pub fn read_fan_switch_speed(&self) -> Result<(bool, u8), PlatformError> {
        self.require_ec()?;
        let raw = self.read_ec_ctrl(ext_reg::FAN_SWITCH_SPEED)?;
        Ok(((raw & 0x80) != 0, raw & 0x7F))
    }

    /// Sets Fan Switch Speed (`0x0787`). Writing `(false, 0)` safely restores EC default (`0x00`).
    pub fn set_fan_switch_speed(&self, enabled: bool, level: u8) -> Result<(), PlatformError> {
        self.require_ec()?;
        if level > 0x7F {
            return Err(PlatformError::InvalidArgument(
                "fan switch speed level must be 0..=127",
            ));
        }
        let raw = if enabled { 0x80 | level } else { 0x00 };
        if raw != 0 {
            let _ = self.ensure_deadman_claimed()?;
        }
        self.transport.ec_write(ext_reg::FAN_SWITCH_SPEED, raw)
    }

    /// Reads battery-mode RGB lightbar state (`0x07E2..=0x07E5`).
    pub fn read_lightbar_battery_state(&self) -> Result<LightbarBatteryState, PlatformError> {
        self.require_ec()?;
        let ctrl = self.read_ec_ctrl(ext_reg::LIGHTBAR_BAT_CTRL)?;
        Ok(LightbarBatteryState {
            enabled: (ctrl & 0x01) != 0 && (ctrl & 0x04) == 0,
            red: self.read_ec_ctrl(ext_reg::LIGHTBAR_BAT_R)?,
            green: self.read_ec_ctrl(ext_reg::LIGHTBAR_BAT_G)?,
            blue: self.read_ec_ctrl(ext_reg::LIGHTBAR_BAT_B)?,
        })
    }

    /// Enables or disables battery-mode lightbar (`0x07E2` RMW: `BIT(0)` app exists, `BIT(2)` S0 off).
    pub fn set_lightbar_battery_power(&self, enabled: bool) -> Result<(), PlatformError> {
        self.require_ec()?;
        let ec_guard = self.lock_ec_rmw();
        let (s, c) = if enabled { (0x01, 0x04) } else { (0x05, 0x00) };
        self.rmw_ec_bits_locked(&ec_guard, ext_reg::LIGHTBAR_BAT_CTRL, s, c)
    }

    /// Sets battery-mode lightbar RGB (`0x07E3..=0x07E5`, `0..=200` PWM).
    pub fn set_lightbar_battery_rgb(
        &self,
        red: u8,
        green: u8,
        blue: u8,
    ) -> Result<(), PlatformError> {
        self.require_ec()?;
        if red > 200 || green > 200 || blue > 200 {
            return Err(PlatformError::InvalidArgument(
                "lightbar battery RGB channels must be 0..=200",
            ));
        }
        let _ec_guard = self.lock_ec_rmw();
        self.transport.ec_write(ext_reg::LIGHTBAR_BAT_R, red)?;
        self.transport.ec_write(ext_reg::LIGHTBAR_BAT_G, green)?;
        self.transport.ec_write(ext_reg::LIGHTBAR_BAT_B, blue)
    }

    /// Reads hardware touchpad enabled status via `0x0768 BIT(1)` (`1` = disabled/locked on EC).
    pub fn read_touchpad_enabled(&self) -> Result<bool, PlatformError> {
        self.require_ec()?;
        Ok((self.read_ec_ctrl(uwcc_ec_reg::WIN_LOCK)? & ext_reg::TOUCHPAD_STATUS_BIT) == 0)
    }

    /// Toggles hardware touchpad state via `0x0767 BIT(1)` pulse if current state differs.
    pub fn set_touchpad_enabled(&self, enabled: bool) -> Result<(), PlatformError> {
        self.require_ec()?;
        let ec_guard = self.lock_ec_rmw();
        let currently_enabled =
            (self.read_ec_ctrl(uwcc_ec_reg::WIN_LOCK)? & ext_reg::TOUCHPAD_STATUS_BIT) == 0;
        if currently_enabled == enabled {
            return Ok(());
        }
        self.rmw_ec_bits_locked(
            &ec_guard,
            uwcc_ec_reg::WIN_LOCK_TRIGGER,
            ext_reg::TOUCHPAD_TRIGGER_BIT,
            0,
        )
    }

    /// Reads active battery storage drain timer & target percent (`0x07F4..=0x07F6`).
    pub fn read_storage_drain(&self) -> Result<StorageDrainState, PlatformError> {
        self.require_ec()?;
        let hi = self.read_ec_ctrl(ext_reg::STORAGE_DRAIN_MIN_HI)?;
        let lo = self.read_ec_ctrl(ext_reg::STORAGE_DRAIN_MIN_LO)?;
        Ok(StorageDrainState {
            remaining_minutes: u16::from_be_bytes([hi, lo]),
            target_percent: self.read_ec_ctrl(ext_reg::STORAGE_DRAIN_TARGET_PCT)?,
        })
    }

    /// Starts hardware storage drain (`0x07F6 -> 0x07F4 -> 0x07F5` strict write order).
    /// Requires healthy battery present (`0x0490 & 0x06 == 0x06`) and `target_percent <= 100`.
    pub fn start_storage_drain(
        &self,
        minutes: u16,
        target_percent: u8,
    ) -> Result<(), PlatformError> {
        self.require_ec()?;
        if minutes == 0 || target_percent > 100 {
            return Err(PlatformError::InvalidArgument(
                "storage drain requires minutes > 0 and target_percent 0..=100",
            ));
        }
        let pwr = self.read_ec_ctrl(uwcc_ec_reg::POWER_SOURCE_STATUS)?;
        if (pwr & ext_reg::BAT_PRESENT_HEALTHY_MASK) != ext_reg::BAT_PRESENT_HEALTHY_MASK {
            return Err(PlatformError::Unavailable);
        }
        let _ec_guard = self.lock_ec_rmw();
        let [hi, lo] = minutes.to_be_bytes();
        self.transport
            .ec_write(ext_reg::STORAGE_DRAIN_TARGET_PCT, target_percent)?;
        self.transport.ec_write(ext_reg::STORAGE_DRAIN_MIN_HI, hi)?;
        self.transport.ec_write(ext_reg::STORAGE_DRAIN_MIN_LO, lo)
    }

    /// Stops hardware storage drain (`0x07F5 = 0 -> 0x07F4 = 0` strict write order).
    pub fn stop_storage_drain(&self) -> Result<(), PlatformError> {
        self.require_ec()?;
        let _ec_guard = self.lock_ec_rmw();
        self.transport.ec_write(ext_reg::STORAGE_DRAIN_MIN_LO, 0)?;
        self.transport.ec_write(ext_reg::STORAGE_DRAIN_MIN_HI, 0)
    }

    /// Activates factory Turbo mode (`0x0751 BIT(4)` `TBME` with `CUME = 0` and custom fan disarmed)
    /// on Uniwill `0x1A` chassis, separate from Custom mode (`CUME = 1`).
    pub fn set_turbo_mode_0x1a(&self) -> Result<(), PlatformError> {
        self.require_ec()?;
        if !self.is_chassis_0x1a() {
            return Err(PlatformError::Unsupported(
                "factory Turbo mode requires Uniwill 0x1A chassis",
            ));
        }
        let mut targets_guard = self
            .manual_fan_targets
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.ramfan
            .with_state_and_ec_lock(|ramfan_state, ec_guard| {
                self.rmw_ec_bits_locked(
                    ec_guard,
                    uwcc_ec_reg::AP_OEM_6,
                    0,
                    uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT,
                )?;
                self.rmw_ec_bits_locked(
                    ec_guard,
                    uwcc_ec_reg::CUSTOM_MODE_ENABLE,
                    0,
                    uwcc_ec_reg::CUSTOM_MODE_CUME_BIT,
                )?;
                let _ = self.rmw_ec_bits_locked(
                    ec_guard,
                    uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW,
                    0,
                    uwcc_ec_reg::CUSTOM_MODE_AC_SHADOW_BIT,
                );
                self.rmw_ec_bits_locked(
                    ec_guard,
                    uwcc_ec_reg::CUSTOM_MODE_CTRL,
                    0,
                    uwcc_ec_reg::CUSTOM_MODE_CTRL_BIT,
                )?;
                let clear_bits = uwcc_ec_reg::FAN_MODE_USER_BIT
                    | uwcc_ec_reg::FAN_MODE_HIGH_BIT
                    | uwcc_ec_reg::FAN_MODE_BOOST_BIT;
                self.rmw_ec_bits_locked(
                    ec_guard,
                    uwcc_ec_reg::FAN_MANUAL_MODE,
                    uwcc_ec_reg::FAN_MODE_TURBO_BIT,
                    clear_bits,
                )?;
                *targets_guard = [None, None];
                self.explicit_fan_boost.store(false, Ordering::Release);
                ramfan_state.clear_cached_state(true, true);
                Ok(())
            })
    }

    /// Reads AMD direct CPU temperature target (`0x0463 & 0x7F`, `80..=120 °C`).
    pub fn read_tcc_target_temp_amd(&self) -> Result<u8, PlatformError> {
        self.require_ec()?;
        let val = self.read_ec_ctrl(uwcc_ec_reg::TCC_OFFSET_READ)? & 0x7F;
        if !(ext_reg::AMD_TCC_MIN_C..=ext_reg::AMD_TCC_MAX_C).contains(&val) {
            return Err(PlatformError::Unavailable);
        }
        Ok(val)
    }

    /// Sets AMD direct CPU temperature target (`0x0786 = 0x80 | temp_c`, `80..=120 °C`).
    pub fn set_tcc_target_temp_amd(&self, temp_c: u8) -> Result<(), PlatformError> {
        self.require_ec()?;
        if !(ext_reg::AMD_TCC_MIN_C..=ext_reg::AMD_TCC_MAX_C).contains(&temp_c) {
            return Err(PlatformError::InvalidArgument(
                "AMD direct TCC temperature must be 80..=120 C",
            ));
        }
        self.write_tcc_reg_compat(uwcc_ec_reg::TCC_OFFSET_ENABLE_BIT | temp_c)
    }

    /// Runs Uniwill EC activation handshake (`0x0709=0x05`, `0x0708=0x01`, `0x0741` `AP_EXIST` +
    /// optional `BIT(2)` ACK) and clears NVIDIA Whisper Mode (`0x07C5`/`0x07C6`).
    pub fn activate_ec_handshake(&self, activation_ack: bool) -> Result<bool, PlatformError> {
        self.require_ec()?;
        let ec_guard = self.lock_ec_rmw();
        let _ = self.transport.ec_write(ext_reg::HWOC_709, 0x05);
        let _ = self.transport.ec_write(ext_reg::HWOC_708, 0x01);
        let (s, c) = if activation_ack {
            (
                uwcc_ec_reg::AP_OEM_ENABLE_MANUAL_CTRL_BIT | uwcc_ec_reg::AP_OEM_ACTIVATION_ACK_BIT,
                0,
            )
        } else {
            (
                uwcc_ec_reg::AP_OEM_ENABLE_MANUAL_CTRL_BIT,
                uwcc_ec_reg::AP_OEM_ACTIVATION_ACK_BIT,
            )
        };
        self.rmw_ec_bits_locked(&ec_guard, uwcc_ec_reg::AP_OEM, s, c)?;
        let _ = self.rmw_ec_bits_locked(
            &ec_guard,
            uwcc_ec_reg::OEM_BYTE5,
            ext_reg::WHISPER_DISABLE_VAL,
            ext_reg::WHISPER_MASK & !ext_reg::WHISPER_DISABLE_VAL,
        );
        if (self.read_ec_ctrl(uwcc_ec_reg::AP_OEM_6).unwrap_or(0) & ext_reg::WHISPER_LEVEL_MASK)
            != 0
        {
            let _ = self.rmw_ec_bits_locked(
                &ec_guard,
                uwcc_ec_reg::AP_OEM_6,
                0,
                ext_reg::WHISPER_LEVEL_MASK,
            );
        }
        let ack_val = self.read_ec_ctrl(uwcc_ec_reg::AP_OEM)?;
        Ok(if activation_ack {
            (ack_val & 0x05) == 0x01
        } else {
            (ack_val & 0x01) == 0x01
        })
    }

    /// Re-applies volatile EC battery/Type-C state (`0x07A6`, `0x07B9`, `0x07CC`) after `resume`
    /// or WMI `0x00AB` (`DC_ADAPTER_CHANGED`).
    pub fn reapply_volatile_ec_state(
        &self,
        charging_profile: Option<&str>,
        charge_end_threshold: Option<u8>,
        type_c_priority: Option<TypeCPowerPriority>,
    ) -> Result<(), PlatformError> {
        self.require_ec()?;
        if let Some(profile) = charging_profile {
            let _ = self.set_charging_profile(profile);
        }
        if let Some(end) = charge_end_threshold {
            let _ = self.set_charge_thresholds(0, end);
        }
        if let Some(prio) = type_c_priority {
            let _ = self.set_type_c_power_priority(prio);
        }
        Ok(())
    }

    /// Reads extended read-only EC diagnostic telemetry (`0x06E6`, `0x0753..0x0754`, `0x07D1`,
    /// `0x078B`, factory power/TCC presets).
    pub fn read_extended_ec_telemetry(&self) -> Result<EcDiagnosticsTelemetry, PlatformError> {
        self.require_ec()?;
        Ok(EcDiagnosticsTelemetry {
            ec_run_state: read_opt_ec(self, ext_reg::EC_RUN_STATE),
            cpu_vrm_current_limit_a: read_opt_ec(self, ext_reg::CPU_VRM_CURRENT_LIMIT),
            cpu_vrm_current_max_a: read_opt_ec(self, ext_reg::CPU_VRM_CURRENT_MAX),
            ssd_temp_c: read_opt_ec(self, ext_reg::SSD_TEMP_C),
            gpu_dstate: read_opt_ec(self, ext_reg::GPU_DSTATE),
            factory_tau_sec: read_opt_ec(self, ext_reg::FACTORY_TAU_DEF),
            factory_gaming: read_factory_preset(self, ext_reg::FACTORY_GAMING_PL1),
            factory_office: read_factory_preset(self, ext_reg::FACTORY_OFFICE_PL1),
            factory_turbo: self
                .ramfan_supported
                .then(|| read_factory_preset(self, uwcc_ec_reg::TDP_FACTORY_PL1_MAX))
                .flatten(),
            factory_tcc_gaming_raw: read_opt_ec(self, ext_reg::FACTORY_TCC_GAMING),
            factory_tcc_office_raw: read_opt_ec(self, ext_reg::FACTORY_TCC_OFFICE),
            factory_tcc_turbo_raw: read_opt_ec(self, ext_reg::FACTORY_TCC_TURBO),
        })
    }
}
