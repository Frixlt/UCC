// SPDX-License-Identifier: GPL-3.0-or-later
//! Tier 1 register-accurate behavioral EC model (`Tier1EcModel`) over XRAM `0x0400..=0x0FFF`.
//!
//! Models exact XRAM register bitmasks, force-clear safety invariants, RamFan 1.5 table memory
//! (`0x0F00..=0x0F5F` including the `[0x0F5D=0xFD, 0x0F5E=0xC9, 0x0F5F=1..=7]` factory reload
//! handshake), `0x0743` cTGP/Dynamic Boost apply-latch semantics, Uniwill `0x1A` Custom mode +
//! AC-replug shadow (`0x07E8 BIT(5)`), strict monotonic `boot_ns` causality (`C08`), and
//! autonomous thermal override.

use crate::it5571::{
    ActuatorChange, TimestampedActuatorEvent, Xram, XRAM_REG_FAN_APPLIED_DUTY,
    XRAM_REG_FAN_TARGET_DUTY, XRAM_REG_PWUP_APPLIED, XRAM_REG_WMI_EVENT_CODE,
};
use crate::tier0_ec::{
    stock_auto_duty_raw, validate_charge_end_pct, validate_charge_start_pct, EcChargeMode,
    EcChargingState, EcFanControlMode, EcModelError, EcObservableState, EcPerfMode, EcPowerLimits,
    RamFanTable, DEFAULT_THERMAL_OVERRIDE_C, DEFAULT_THERMAL_RELEASE_C, EC_FAN_DUTY_MAX_RAW,
    EC_WMI_SAFETY_CODE, RAMFAN_TABLE_POINTS,
};

/// EC XRAM register addresses (`0x0400..=0x0FFF`).
pub mod ec_reg {
    pub const CPU_TEMP_C: u16 = 0x043E;
    pub const GPU_TEMP_C: u16 = 0x044F;
    pub const TCC_OFFSET_READ: u16 = 0x0463;
    pub const BATTERY_SOC_PCT: u16 = 0x04AB;
    pub const PWM_READBACK_CPU: u16 = 0x075B;
    pub const PWM_READBACK_GPU: u16 = 0x075C;
    pub const SWITCH_STATUS: u16 = 0x0768;
    pub const CTGP_LIVE_OFFSET: u16 = 0x0788;
    pub const DB_LIVE_WATTS: u16 = 0x07D5;

    pub const CUSTOM_MODE_LATCH: u16 = 0x0706;
    pub const UNIWILL_INIT_0: u16 = 0x0708;
    pub const UNIWILL_INIT_1: u16 = 0x0709;
    pub const CUSTOM_MODE_CTRL: u16 = 0x0726;
    pub const CUSTOM_MODE_ENABLE: u16 = 0x0727;
    pub const AP_OEM: u16 = 0x0741;
    pub const CTGP_DB_CTRL: u16 = 0x0743;
    pub const CTGP_WATTS: u16 = 0x0744;
    pub const DB_TPP_TARGET: u16 = 0x0745;
    pub const DB_MAX_TGP: u16 = 0x0746;
    pub const LIGHTBAR_AC_CTRL: u16 = 0x0748;
    pub const LIGHTBAR_AC_R: u16 = 0x0749;
    pub const LIGHTBAR_AC_G: u16 = 0x074A;
    pub const LIGHTBAR_AC_B: u16 = 0x074B;
    pub const FN_LOCK: u16 = 0x074E;
    pub const FAN_MANUAL_MODE: u16 = 0x0751;
    pub const PERF_MODE: u16 = 0x0752;
    pub const USB_SLEEP_WINLOCK: u16 = 0x0767;
    pub const LID_LOGO_R: u16 = 0x0769;
    pub const LID_LOGO_G: u16 = 0x076A;
    pub const LID_LOGO_B: u16 = 0x076B;
    pub const PL1_WATTS: u16 = 0x0783;
    pub const PL2_WATTS: u16 = 0x0784;
    pub const PL4_WATTS: u16 = 0x0785;
    pub const TCC_FAN_DEFAULT: u16 = 0x0786;
    pub const FAN_SWITCH_SPEED: u16 = 0x0787;
    pub const LID_LOGO_COMMIT: u16 = 0x078C;
    pub const CHARGE_MODE: u16 = 0x07A6;
    pub const LID_LOGO_BRIGHTNESS: u16 = 0x07AB;
    pub const CHARGE_CTRL: u16 = 0x07B9;
    pub const OEM_BYTE5: u16 = 0x07C5;
    pub const AP_OEM_6: u16 = 0x07C6;
    pub const LC_STATUS: u16 = 0x07C7;
    pub const CHARGE_PRIO: u16 = 0x07CC;
    pub const CHARGE_LIMIT_DOWN: u16 = 0x07D0;
    pub const LIGHTBAR_BAT_CTRL: u16 = 0x07E2;
    pub const LIGHTBAR_BAT_R: u16 = 0x07E3;
    pub const LIGHTBAR_BAT_G: u16 = 0x07E4;
    pub const LIGHTBAR_BAT_B: u16 = 0x07E5;
    pub const CUSTOM_MODE_AC_SHADOW: u16 = 0x07E8;
    pub const STORAGE_DRAIN_TIMER_LO: u16 = 0x07F4;
    pub const STORAGE_DRAIN_TARGET: u16 = 0x07F6;

    pub const RAMFAN_CPU_UP_BASE: u16 = 0x0F00;
    pub const RAMFAN_CPU_DOWN_BASE: u16 = 0x0F10;
    pub const RAMFAN_CPU_DUTY_BASE: u16 = 0x0F20;
    pub const RAMFAN_GPU_UP_BASE: u16 = 0x0F30;
    pub const RAMFAN_GPU_DOWN_BASE: u16 = 0x0F40;
    pub const RAMFAN_GPU_DUTY_BASE: u16 = 0x0F50;
    pub const RAMFAN_FACTORY_MAGIC_0: u16 = 0x0F5D;
    pub const RAMFAN_FACTORY_MAGIC_1: u16 = 0x0F5E;
    pub const RAMFAN_FACTORY_TRIGGER: u16 = 0x0F5F;
    pub const RAMFAN_END: u16 = 0x0F5F;
    /// Legacy direct IT5571 CPU PWM duty register (`DCR2`, outside XRAM).
    pub const LEGACY_PWM_CPU: u16 = 0x1804;
    /// Legacy direct IT5571 GPU PWM duty register (`DCR7`, outside XRAM).
    pub const LEGACY_PWM_GPU: u16 = 0x1809;
}

/// Register bitmasks & force-clear constants matching `validation.rs` and `n133mro62.toml`.
pub mod ec_bits {
    /// `0x0726`: `BIT(7)` Custom power loop + `BIT(3)` AC auto-boot.
    pub const CUSTOM_CTRL_MASK: u8 = 0x88;
    pub const CUSTOM_CTRL_LOOP_BIT: u8 = 1 << 7;
    /// `0x0727`: `BIT(6)` `CUME` (writable), `BIT(7)` `PL4D` (preserved).
    pub const CUSTOM_ENABLE_MASK: u8 = 0x40;
    pub const CUME_BIT: u8 = 1 << 6;
    pub const PL4D_BIT: u8 = 1 << 7;
    /// `0x0741`: `BIT(0,2,3)` writable; protects `BIT(5)` `FAN_ABNORMAL`.
    pub const AP_OEM_MASK: u8 = 0x0D;
    pub const AP_EXIST_BIT: u8 = 1 << 0;
    /// `0x0743`: `BIT(2)` cTGP enable, `BIT(1)` DB enable, `BIT(0)` apply trigger.
    pub const CTGP_DB_MASK: u8 = 0x07;
    pub const CTGP_ENABLE_BIT: u8 = 1 << 2;
    pub const DB_ENABLE_BIT: u8 = 1 << 1;
    pub const DB_APPLY_BIT: u8 = 1 << 0;
    /// `0x0751`: `BIT(7..4)` UFME/BOOST/HIGH/TBME; preserves `BIT(3..0)`.
    pub const FAN_MANUAL_MASK: u8 = 0xF0;
    pub const FAN_UFME_BIT: u8 = 1 << 7;
    pub const FAN_BOOST_BIT: u8 = 1 << 6;
    /// `0x07A6`: `BIT(5..4)` charge mode; preserves `BIT(3)` touchpad LED & others.
    pub const CHARGE_MODE_MASK: u8 = 0x30;
    pub const TOUCHPAD_LED_BIT: u8 = 1 << 3;
    /// `0x07B9`: `BIT(6..0)` threshold; `BIT(7)` `CHARGE_CTRL_REACHED` force-cleared on write.
    pub const CHARGE_CTRL_MASK: u8 = 0x7F;
    pub const CHARGE_CTRL_REACHED_BIT: u8 = 1 << 7;
    /// `0x07C5`: `BIT(7..5)` writable; `BIT(4)` thermal watchdog disable force-cleared!
    pub const OEM_BYTE5_MASK: u8 = 0xE0;
    pub const OEM_BYTE5_FORCE_CLEAR: u8 = 0x10;
    pub const SPLIT_TABLES_BIT: u8 = 1 << 7;
    /// `0x07C6`: `BIT(2..0)` writable; `BIT(2)` RamFan 1.5 latch.
    pub const AP_OEM_6_MASK: u8 = 0x07;
    pub const RAMFAN_LATCH_BIT: u8 = 1 << 2;
    /// `0x07C7`: `BIT(1)` `LC_CONNECTED` (RW); `BIT(4..2)` `PWUP` level (RO to host).
    pub const LC_STATUS_HOST_MASK: u8 = 0x02;
    pub const LC_CONNECTED_BIT: u8 = 1 << 1;
    pub const LC_PWUP_SHIFT: u8 = 2;
    pub const LC_PWUP_MASK: u8 = 0x07;
    /// `0x074E`: `BIT(4)` Fn Lock.
    pub const FN_LOCK_MASK: u8 = 0x10;
    /// `0x0767`: `BIT(4)` USB Sleep Charging + `BIT(1)` Touchpad toggle + `BIT(0)` WinLock trigger.
    pub const USB_SLEEP_WINLOCK_MASK: u8 = 0x13;
    /// `0x078C`: `BIT(4)` lid logo EC commit trigger.
    pub const LID_LOGO_COMMIT_MASK: u8 = 0x10;
    /// `0x07AB`: `BIT(7..5)` lid logo brightness + `BIT(0)` logo exists.
    pub const LID_LOGO_BRIGHTNESS_MASK: u8 = 0xE1;
    /// `0x07CC`: `BIT(7)` USB-C power priority (`CHARGE_PRIO`).
    pub const CHARGE_PRIO_MASK: u8 = 0x80;
    /// `0x07E8`: `BIT(5)` AC-replug shadow of `CUME`.
    pub const CUSTOM_AC_SHADOW_MASK: u8 = 0x20;
    pub const CUSTOM_AC_SHADOW_BIT: u8 = 1 << 5;
}

/// Returns `(write_mask, force_clear_mask)` for host writes to EC XRAM `addr`.
/// Returns `None` for read-only or forbidden registers (fail-closed).
#[must_use]
pub const fn host_register_masks(addr: u16) -> Option<(u8, u8)> {
    match addr {
        ec_reg::CUSTOM_MODE_LATCH | ec_reg::UNIWILL_INIT_0..=ec_reg::UNIWILL_INIT_1 => {
            Some((0xFF, 0x00))
        }
        ec_reg::CUSTOM_MODE_CTRL => Some((ec_bits::CUSTOM_CTRL_MASK, 0x00)),
        ec_reg::CUSTOM_MODE_ENABLE => Some((ec_bits::CUSTOM_ENABLE_MASK, 0x00)),
        ec_reg::AP_OEM => Some((ec_bits::AP_OEM_MASK, 0x00)),
        ec_reg::CTGP_DB_CTRL => Some((ec_bits::CTGP_DB_MASK, 0x00)),
        ec_reg::CTGP_WATTS | ec_reg::DB_TPP_TARGET | ec_reg::DB_MAX_TGP => Some((0xFF, 0x00)),
        ec_reg::LIGHTBAR_AC_CTRL..=ec_reg::LIGHTBAR_AC_B => Some((0xFF, 0x00)),
        ec_reg::FN_LOCK => Some((ec_bits::FN_LOCK_MASK, 0x00)),
        ec_reg::FAN_MANUAL_MODE => Some((ec_bits::FAN_MANUAL_MASK, 0x00)),
        ec_reg::PERF_MODE => Some((0xFF, 0x00)),
        ec_reg::USB_SLEEP_WINLOCK => Some((ec_bits::USB_SLEEP_WINLOCK_MASK, 0x00)),
        ec_reg::LID_LOGO_R..=ec_reg::LID_LOGO_B => Some((0xFF, 0x00)),
        ec_reg::PL1_WATTS..=ec_reg::FAN_SWITCH_SPEED => Some((0xFF, 0x00)),
        ec_reg::LID_LOGO_COMMIT => Some((ec_bits::LID_LOGO_COMMIT_MASK, 0x00)),
        ec_reg::CHARGE_MODE => Some((ec_bits::CHARGE_MODE_MASK, 0x00)),
        ec_reg::LID_LOGO_BRIGHTNESS => Some((ec_bits::LID_LOGO_BRIGHTNESS_MASK, 0x00)),
        ec_reg::CHARGE_CTRL => Some((ec_bits::CHARGE_CTRL_MASK, ec_bits::CHARGE_CTRL_REACHED_BIT)),
        ec_reg::OEM_BYTE5 => Some((ec_bits::OEM_BYTE5_MASK, ec_bits::OEM_BYTE5_FORCE_CLEAR)),
        ec_reg::AP_OEM_6 => Some((ec_bits::AP_OEM_6_MASK, 0x00)),
        ec_reg::LC_STATUS => Some((ec_bits::LC_STATUS_HOST_MASK, 0x00)),
        ec_reg::CHARGE_PRIO => Some((ec_bits::CHARGE_PRIO_MASK, 0x00)),
        ec_reg::CHARGE_LIMIT_DOWN => Some((0xFF, 0x00)),
        ec_reg::LIGHTBAR_BAT_CTRL..=ec_reg::LIGHTBAR_BAT_B => Some((0xFF, 0x00)),
        ec_reg::CUSTOM_MODE_AC_SHADOW => Some((ec_bits::CUSTOM_AC_SHADOW_MASK, 0x00)),
        ec_reg::STORAGE_DRAIN_TIMER_LO..=ec_reg::STORAGE_DRAIN_TARGET => Some((0xFF, 0x00)),
        XRAM_REG_FAN_TARGET_DUTY => Some((0xFF, 0x00)),
        ec_reg::RAMFAN_CPU_UP_BASE..=ec_reg::RAMFAN_END => Some((0xFF, 0x00)),
        ec_reg::LEGACY_PWM_CPU | ec_reg::LEGACY_PWM_GPU => Some((0xFF, 0x00)),
        _ => None,
    }
}

/// Applies atomic RMW `(cur & !write_mask & !force_clear) | (val & write_mask & !force_clear)`.
#[must_use]
pub const fn apply_rmw(cur: u8, write_mask: u8, force_clear_mask: u8, val: u8) -> u8 {
    ((cur & !write_mask) | (val & write_mask)) & !force_clear_mask
}

/// Tier 1 register-accurate EC behavioral model backed by [`Xram`] (`0x0400..=0x0FFF`).
#[derive(Debug, Clone)]
pub struct Tier1EcModel {
    xram: Xram,
    manual_cpu_duty_raw: u8,
    manual_gpu_duty_raw: u8,
    applied_cpu_duty_raw: u8,
    applied_gpu_duty_raw: u8,
    last_cpu_temp_c: u8,
    last_gpu_temp_c: u8,
    last_boot_ns: Option<u64>,
    ramfan_table: RamFanTable,
    ramfan_cpu_step: usize,
    ramfan_gpu_step: usize,
    pending_ramfan_magic_0: bool,
    pending_ramfan_magic_1: bool,
    pending_ramfan_trigger: Option<u8>,
    thermal_override_active: bool,
    thermal_override_c: u8,
    thermal_release_c: u8,
    applied_ctgp_enabled: bool,
    applied_ctgp_offset_w: u8,
    applied_db_enabled: bool,
    applied_db_max_tgp_w: u8,
    legacy_pwm_cpu: Option<u8>,
    legacy_pwm_gpu: Option<u8>,
}

impl Default for Tier1EcModel {
    fn default() -> Self {
        Self::new()
    }
}

impl Tier1EcModel {
    /// Creates a new Tier 1 EC model initialized to stock `Balanced` / `Auto` defaults in XRAM.
    #[must_use]
    pub fn new() -> Self {
        let mut xram = Xram::new();
        let _ = xram.write(ec_reg::PERF_MODE, EcPerfMode::Balanced.base_code());
        let _ = xram.write(ec_reg::PL1_WATTS, 55);
        let _ = xram.write(ec_reg::PL2_WATTS, 115);
        let _ = xram.write(ec_reg::PL4_WATTS, 175);
        let _ = xram.write(ec_reg::BATTERY_SOC_PCT, 50);

        let mut model = Self {
            xram,
            manual_cpu_duty_raw: 0,
            manual_gpu_duty_raw: 0,
            applied_cpu_duty_raw: 0,
            applied_gpu_duty_raw: 0,
            last_cpu_temp_c: 0,
            last_gpu_temp_c: 0,
            last_boot_ns: None,
            ramfan_table: RamFanTable::default(),
            ramfan_cpu_step: 0,
            ramfan_gpu_step: 0,
            pending_ramfan_magic_0: false,
            pending_ramfan_magic_1: false,
            pending_ramfan_trigger: None,
            thermal_override_active: false,
            thermal_override_c: DEFAULT_THERMAL_OVERRIDE_C,
            thermal_release_c: DEFAULT_THERMAL_RELEASE_C,
            applied_ctgp_enabled: false,
            applied_ctgp_offset_w: 0,
            applied_db_enabled: false,
            applied_db_max_tgp_w: 0,
            legacy_pwm_cpu: None,
            legacy_pwm_gpu: None,
        };
        let _ = model.write_ramfan_table_internal(&RamFanTable::default());
        model
    }

    /// Returns the last committed monotonic `boot_ns` timestamp, if any.
    #[must_use]
    pub const fn last_boot_ns(&self) -> Option<u64> {
        self.last_boot_ns
    }

    /// Returns `(override_c, release_c)` thermal override thresholds.
    #[must_use]
    pub const fn thermal_thresholds(&self) -> (u8, u8) {
        (self.thermal_override_c, self.thermal_release_c)
    }

    /// Configures thermal override `(override_c, release_c)`, requiring `release_c < override_c`.
    pub fn set_thermal_thresholds(
        &mut self,
        override_c: u8,
        release_c: u8,
    ) -> Result<(), EcModelError> {
        if release_c >= override_c || override_c == 0 {
            return Err(EcModelError::InvalidThermalThresholds {
                override_c,
                release_c,
            });
        }
        self.thermal_override_c = override_c;
        self.thermal_release_c = release_c;
        Ok(())
    }

    /// Returns a shared reference to the backing EC [`Xram`].
    #[must_use]
    pub fn xram(&self) -> &Xram {
        &self.xram
    }

    /// Reads one byte from EC XRAM (`0x0400..=0x0FFF`) or legacy direct PWM overlay (`0x1804`/`0x1809`).
    pub fn read_reg(&self, addr: u16) -> Result<u8, EcModelError> {
        match addr {
            ec_reg::LEGACY_PWM_CPU => Ok(self.legacy_pwm_cpu.unwrap_or(0)),
            ec_reg::LEGACY_PWM_GPU => Ok(self.legacy_pwm_gpu.unwrap_or(0)),
            _ => self
                .xram
                .read(addr)
                .map_err(|_| EcModelError::XramOutOfBounds { addr }),
        }
    }

    /// EC-internal latch of WMI event code into `0x0432` (used by [`crate::acpi_bridge::Inou0000AcpiBridge`]).
    pub(crate) fn latch_wmi_event_code(&mut self, code: u8) -> Result<(), EcModelError> {
        let _ = self
            .xram
            .write(XRAM_REG_WMI_EVENT_CODE, code)
            .map_err(|_| EcModelError::XramOutOfBounds {
                addr: XRAM_REG_WMI_EVENT_CODE,
            })?;
        Ok(())
    }

    /// Writes a register as the host (enforcing allowlist, RMW masks, force-clear, value bounds,
    /// RamFan validation/handshake, `0x0743` apply-latch, and monotonic `boot_ns`).
    pub fn write_host_reg(
        &mut self,
        addr: u16,
        val: u8,
        boot_ns: u64,
    ) -> Result<Vec<TimestampedActuatorEvent>, EcModelError> {
        self.validate_boot_ns(boot_ns)?;
        let cur = self.read_reg(addr)?;
        let (write_mask, force_clear_mask) =
            host_register_masks(addr).ok_or(EcModelError::ReadOnlyOrForbiddenRegister { addr })?;

        let is_factory_magic = (addr == ec_reg::RAMFAN_FACTORY_MAGIC_0 && val == 0xFD)
            || (addr == ec_reg::RAMFAN_FACTORY_MAGIC_1 && val == 0xC9);

        // Value-level validation matching hardware contract (`kernel/uwcc-rs/src/validation.rs`).
        match addr {
            ec_reg::CTGP_WATTS if val == 0xFF => {
                return Err(EcModelError::InvalidRegisterValue { addr, value: val });
            }
            ec_reg::DB_MAX_TGP if val > 100 => {
                return Err(EcModelError::InvalidRegisterValue { addr, value: val });
            }
            ec_reg::PERF_MODE => {
                let _ = EcPerfMode::from_code(val)?;
            }
            ec_reg::PL1_WATTS..=ec_reg::PL4_WATTS if val == 0 || val == 0xFF => {
                return Err(EcModelError::InvalidRegisterValue { addr, value: val });
            }
            ec_reg::TCC_FAN_DEFAULT
                if (val & 0x7F) > 40 && !((val & 0x7F) >= 80 && (val & 0x7F) <= 120) =>
            {
                return Err(EcModelError::InvalidRegisterValue { addr, value: val });
            }
            ec_reg::CHARGE_MODE => {
                let _ = EcChargeMode::from_bits(val)?;
            }
            ec_reg::CHARGE_CTRL => {
                let end = val & ec_bits::CHARGE_CTRL_MASK;
                validate_charge_end_pct(end)?;
                let start = self.read_reg_unchecked(ec_reg::CHARGE_LIMIT_DOWN);
                validate_charge_start_pct(start, end)?;
            }
            ec_reg::CHARGE_LIMIT_DOWN => {
                let end = self.read_reg_unchecked(ec_reg::CHARGE_CTRL) & ec_bits::CHARGE_CTRL_MASK;
                validate_charge_start_pct(val, end)?;
            }
            ec_reg::STORAGE_DRAIN_TARGET if val > 100 => {
                return Err(EcModelError::InvalidRegisterValue { addr, value: val });
            }
            ec_reg::LEGACY_PWM_CPU | ec_reg::LEGACY_PWM_GPU if val > EC_FAN_DUTY_MAX_RAW => {
                return Err(EcModelError::FanDutyOutOfRange {
                    raw_duty: val,
                    max_duty: EC_FAN_DUTY_MAX_RAW,
                });
            }
            XRAM_REG_FAN_TARGET_DUTY if val > EC_FAN_DUTY_MAX_RAW => {
                return Err(EcModelError::FanDutyOutOfRange {
                    raw_duty: val,
                    max_duty: EC_FAN_DUTY_MAX_RAW,
                });
            }
            ec_reg::RAMFAN_CPU_DUTY_BASE..=ec_reg::RAMFAN_END
                if !is_factory_magic
                    && ((ec_reg::RAMFAN_CPU_DUTY_BASE..ec_reg::RAMFAN_GPU_UP_BASE)
                        .contains(&addr)
                        || (ec_reg::RAMFAN_GPU_DUTY_BASE..=ec_reg::RAMFAN_END).contains(&addr))
                    && val > EC_FAN_DUTY_MAX_RAW =>
            {
                return Err(EcModelError::FanDutyOutOfRange {
                    raw_duty: val,
                    max_duty: EC_FAN_DUTY_MAX_RAW,
                });
            }
            _ => {}
        }

        let next = apply_rmw(cur, write_mask, force_clear_mask, val);

        // Enforce thermal override safety: while active, host cannot re-arm manual/RamFan, drop boost, or lower legacy PWM.
        let effective_next = if self.thermal_override_active {
            match addr {
                ec_reg::FAN_MANUAL_MODE => (next & !ec_bits::FAN_UFME_BIT) | ec_bits::FAN_BOOST_BIT,
                ec_reg::AP_OEM_6 => next & !ec_bits::RAMFAN_LATCH_BIT,
                ec_reg::LEGACY_PWM_CPU | ec_reg::LEGACY_PWM_GPU => EC_FAN_DUTY_MAX_RAW,
                _ => next,
            }
        } else {
            next
        };

        if addr == ec_reg::LEGACY_PWM_CPU || addr == ec_reg::LEGACY_PWM_GPU {
            if addr == ec_reg::LEGACY_PWM_CPU {
                self.legacy_pwm_cpu = Some(effective_next);
            } else {
                self.legacy_pwm_gpu = Some(effective_next);
            }
            self.last_boot_ns = Some(boot_ns);
            let mut events = Vec::new();
            if effective_next != cur {
                events.push(TimestampedActuatorEvent {
                    boot_ns,
                    change: ActuatorChange::XramWrite {
                        addr,
                        old_value: cur,
                        new_value: effective_next,
                    },
                });
            }
            return Ok(events);
        }

        // Check whether this write completes the `[0x0F5D=0xFD, 0x0F5E=0xC9, 0x0F5F=1..=7]`
        // factory RamFan table reload handshake (in any of the 6 write orders, without
        // poisoning live XRAM gpu.duty_raw[13..=14] with > 200 magic bytes).
        let completes_factory_reload = matches!(
            addr,
            ec_reg::RAMFAN_FACTORY_MAGIC_0
                | ec_reg::RAMFAN_FACTORY_MAGIC_1
                | ec_reg::RAMFAN_FACTORY_TRIGGER
        ) && {
            let m0_ready = if addr == ec_reg::RAMFAN_FACTORY_MAGIC_0 {
                effective_next == 0xFD
            } else {
                self.pending_ramfan_magic_0
            };
            let m1_ready = if addr == ec_reg::RAMFAN_FACTORY_MAGIC_1 {
                effective_next == 0xC9
            } else {
                self.pending_ramfan_magic_1
            };
            let trig = if addr == ec_reg::RAMFAN_FACTORY_TRIGGER {
                effective_next
            } else {
                self.pending_ramfan_trigger.unwrap_or(0)
            };
            m0_ready && m1_ready && (1..=7).contains(&trig)
        };

        // Validate full candidate RamFan table on live edits while 0x07C6 BIT(2) is latched
        // (prevents both AllZeroFanTable and hysteresis/sentinel corruption).
        let ramfan_latched =
            (self.read_reg_unchecked(ec_reg::AP_OEM_6) & ec_bits::RAMFAN_LATCH_BIT) != 0;
        let is_latched_factory_trigger = ramfan_latched
            && !completes_factory_reload
            && addr == ec_reg::RAMFAN_FACTORY_TRIGGER
            && (1..=7).contains(&effective_next)
            && (self.pending_ramfan_magic_0
                || self.pending_ramfan_magic_1
                // When step 15 is >= 90 C (or unused 0xFF sentinel), a 1..=7 write to 0x0F5F
                // while latched cannot be a valid SAFE-HW-003 duty and stages factory reload.
                || self.ramfan_table.gpu.up_temp_c[15] >= 90);
        if ramfan_latched
            && !completes_factory_reload
            && !is_factory_magic
            && !is_latched_factory_trigger
            && (ec_reg::RAMFAN_CPU_UP_BASE..=ec_reg::RAMFAN_END).contains(&addr)
        {
            let off = usize::from(addr - ec_reg::RAMFAN_CPU_UP_BASE);
            if off < 48 {
                let mut channel = self.ramfan_table.cpu.clone();
                match off {
                    0..=15 => channel.up_temp_c[off] = effective_next,
                    16..=31 => channel.down_temp_c[off - 16] = effective_next,
                    _ => channel.duty_raw[off - 32] = effective_next,
                }
                channel.validate()?;
            } else {
                let mut channel = self.ramfan_table.gpu.clone();
                match off {
                    48..=63 => channel.up_temp_c[off - 48] = effective_next,
                    64..=79 => channel.down_temp_c[off - 64] = effective_next,
                    _ => channel.duty_raw[off - 80] = effective_next,
                }
                channel.validate()?;
            }
        }

        // Validate full RamFan table before allowing host to latch 0x07C6 BIT(2).
        if addr == ec_reg::AP_OEM_6
            && !self.thermal_override_active
            && (effective_next & ec_bits::RAMFAN_LATCH_BIT) != 0
        {
            self.ramfan_table.validate()?;
        }

        if addr == ec_reg::RAMFAN_FACTORY_MAGIC_0 {
            if effective_next == 0xFD {
                self.pending_ramfan_magic_0 = true;
            } else {
                self.pending_ramfan_magic_0 = false;
                self.pending_ramfan_magic_1 = false;
                self.pending_ramfan_trigger = None;
            }
        } else if addr == ec_reg::RAMFAN_FACTORY_MAGIC_1 {
            if effective_next == 0xC9 {
                self.pending_ramfan_magic_1 = true;
            } else {
                self.pending_ramfan_magic_0 = false;
                self.pending_ramfan_magic_1 = false;
                self.pending_ramfan_trigger = None;
            }
        } else if addr == ec_reg::RAMFAN_FACTORY_TRIGGER {
            if (1..=7).contains(&effective_next) {
                self.pending_ramfan_trigger = Some(effective_next);
            } else {
                self.pending_ramfan_magic_0 = false;
                self.pending_ramfan_magic_1 = false;
                self.pending_ramfan_trigger = None;
            }
        } else if (ec_reg::RAMFAN_CPU_UP_BASE..ec_reg::RAMFAN_FACTORY_MAGIC_0).contains(&addr) {
            self.pending_ramfan_magic_0 = false;
            self.pending_ramfan_magic_1 = false;
            self.pending_ramfan_trigger = None;
        }
        if !is_factory_magic && !is_latched_factory_trigger {
            let _ = self
                .xram
                .write(addr, effective_next)
                .map_err(|_| EcModelError::XramOutOfBounds { addr })?;
            if (ec_reg::RAMFAN_CPU_UP_BASE..=ec_reg::RAMFAN_END).contains(&addr) {
                let off = usize::from(addr - ec_reg::RAMFAN_CPU_UP_BASE);
                match off {
                    0..=15 => self.ramfan_table.cpu.up_temp_c[off] = effective_next,
                    16..=31 => self.ramfan_table.cpu.down_temp_c[off - 16] = effective_next,
                    32..=47 => self.ramfan_table.cpu.duty_raw[off - 32] = effective_next,
                    48..=63 => self.ramfan_table.gpu.up_temp_c[off - 48] = effective_next,
                    64..=79 => self.ramfan_table.gpu.down_temp_c[off - 64] = effective_next,
                    80..=95 => self.ramfan_table.gpu.duty_raw[off - 80] = effective_next,
                    _ => {}
                }
            }
        }
        self.last_boot_ns = Some(boot_ns);

        let mut events = Vec::new();
        if addr == ec_reg::CHARGE_CTRL || addr == ec_reg::CHARGE_LIMIT_DOWN {
            self.recompute_charge_inhibit_in_xram();
            let final_val = self.read_reg_unchecked(addr);
            if final_val != cur {
                events.push(TimestampedActuatorEvent {
                    boot_ns,
                    change: ActuatorChange::XramWrite {
                        addr,
                        old_value: cur,
                        new_value: final_val,
                    },
                });
            }
        } else if addr == ec_reg::USB_SLEEP_WINLOCK && (effective_next & 0x01) != 0 {
            // EC pulse-toggles SWITCH_STATUS (0x0768 BIT(0)) and self-clears 0x0767 BIT(0).
            let sw = self.read_reg_unchecked(ec_reg::SWITCH_STATUS);
            let _ = self.xram.write(ec_reg::SWITCH_STATUS, sw ^ 0x01);
            let final_val = effective_next & !0x01;
            let _ = self.xram.write(addr, final_val);
            if final_val != cur {
                events.push(TimestampedActuatorEvent {
                    boot_ns,
                    change: ActuatorChange::XramWrite {
                        addr,
                        old_value: cur,
                        new_value: final_val,
                    },
                });
            }
        } else if addr == ec_reg::CTGP_DB_CTRL && (effective_next & ec_bits::DB_APPLY_BIT) != 0 {
            // EC self-clears DB_APPLY_BIT (BIT(0)) in XRAM after latching Dynamic Boost.
            let final_val = effective_next & !ec_bits::DB_APPLY_BIT;
            let _ = self.xram.write(addr, final_val);
            if final_val != cur {
                events.push(TimestampedActuatorEvent {
                    boot_ns,
                    change: ActuatorChange::XramWrite {
                        addr,
                        old_value: cur,
                        new_value: final_val,
                    },
                });
            }
        } else if !completes_factory_reload
            && !is_factory_magic
            && !is_latched_factory_trigger
            && effective_next != cur
        {
            events.push(TimestampedActuatorEvent {
                boot_ns,
                change: ActuatorChange::XramWrite {
                    addr,
                    old_value: cur,
                    new_value: effective_next,
                },
            });
        }

        // Side-effects of specific register writes.
        if completes_factory_reload {
            self.pending_ramfan_magic_0 = false;
            self.pending_ramfan_magic_1 = false;
            self.pending_ramfan_trigger = None;
            self.write_ramfan_table_internal(&RamFanTable::default())?;
            self.ramfan_cpu_step = 0;
            self.ramfan_gpu_step = 0;
            let final_val = self.read_reg_unchecked(addr);
            if final_val != cur {
                events.push(TimestampedActuatorEvent {
                    boot_ns,
                    change: ActuatorChange::XramWrite {
                        addr,
                        old_value: cur,
                        new_value: final_val,
                    },
                });
            }
            if ramfan_latched {
                let (target_cpu, target_gpu) = self.compute_current_fan_targets();
                self.apply_fan_duties_into(target_cpu, target_gpu, boot_ns, &mut events);
            }
        } else {
            match addr {
                ec_reg::CTGP_DB_CTRL => {
                    self.applied_ctgp_enabled = (effective_next & ec_bits::CTGP_ENABLE_BIT) != 0;
                    if self.applied_ctgp_enabled {
                        self.applied_ctgp_offset_w = self.read_reg_unchecked(ec_reg::CTGP_WATTS);
                        let _ = self
                            .xram
                            .write(ec_reg::CTGP_LIVE_OFFSET, self.applied_ctgp_offset_w);
                    } else {
                        let _ = self.xram.write(ec_reg::CTGP_LIVE_OFFSET, 0);
                    }
                    if (effective_next & ec_bits::DB_APPLY_BIT) != 0 {
                        let tpp = self.read_reg_unchecked(ec_reg::DB_TPP_TARGET);
                        let db_w = self.read_reg_unchecked(ec_reg::DB_MAX_TGP);
                        if (effective_next & ec_bits::DB_ENABLE_BIT) != 0 && db_w > 0 && tpp != 0 {
                            self.applied_db_enabled = true;
                            self.applied_db_max_tgp_w = db_w;
                        } else {
                            self.applied_db_enabled = false;
                            self.applied_db_max_tgp_w = 0;
                        }
                        let _ = self
                            .xram
                            .write(ec_reg::DB_LIVE_WATTS, self.applied_db_max_tgp_w);
                    }
                }
                ec_reg::TCC_FAN_DEFAULT => {
                    if (effective_next & 0x80) != 0 {
                        let _ = self
                            .xram
                            .write(ec_reg::TCC_OFFSET_READ, effective_next & 0x7F);
                    } else {
                        let _ = self.xram.write(ec_reg::TCC_OFFSET_READ, 0x00);
                    }
                }
                ec_reg::FAN_MANUAL_MODE | ec_reg::AP_OEM_6 => {
                    if addr == ec_reg::AP_OEM_6
                        && (cur & ec_bits::RAMFAN_LATCH_BIT) == 0
                        && (effective_next & ec_bits::RAMFAN_LATCH_BIT) != 0
                    {
                        self.ramfan_cpu_step = 0;
                        self.ramfan_gpu_step = 0;
                    }
                    let (target_cpu, target_gpu) = self.compute_current_fan_targets();
                    self.apply_fan_duties_into(target_cpu, target_gpu, boot_ns, &mut events);
                }
                ec_reg::OEM_BYTE5 if ramfan_latched => {
                    let (target_cpu, target_gpu) = self.compute_current_fan_targets();
                    self.apply_fan_duties_into(target_cpu, target_gpu, boot_ns, &mut events);
                }
                ec_reg::RAMFAN_CPU_UP_BASE..=ec_reg::RAMFAN_END
                    if ramfan_latched && !is_factory_magic && !is_latched_factory_trigger =>
                {
                    let (target_cpu, target_gpu) = self.compute_current_fan_targets();
                    self.apply_fan_duties_into(target_cpu, target_gpu, boot_ns, &mut events);
                }
                XRAM_REG_FAN_TARGET_DUTY => {
                    self.manual_cpu_duty_raw = effective_next;
                    self.manual_gpu_duty_raw = effective_next;
                    let (target_cpu, target_gpu) = self.compute_current_fan_targets();
                    self.apply_fan_duties_into(target_cpu, target_gpu, boot_ns, &mut events);
                }
                _ => {}
            }
        }

        Ok(events)
    }

    /// Sets manual fan duty directly on CPU and GPU channels (`0..=200` raw) and latches `0x0751 BIT(7)`.
    pub fn set_manual_fan_duties(
        &mut self,
        cpu_duty_raw: u8,
        gpu_duty_raw: u8,
        boot_ns: u64,
    ) -> Result<Vec<TimestampedActuatorEvent>, EcModelError> {
        self.validate_boot_ns(boot_ns)?;
        if cpu_duty_raw > EC_FAN_DUTY_MAX_RAW {
            return Err(EcModelError::FanDutyOutOfRange {
                raw_duty: cpu_duty_raw,
                max_duty: EC_FAN_DUTY_MAX_RAW,
            });
        }
        if gpu_duty_raw > EC_FAN_DUTY_MAX_RAW {
            return Err(EcModelError::FanDutyOutOfRange {
                raw_duty: gpu_duty_raw,
                max_duty: EC_FAN_DUTY_MAX_RAW,
            });
        }
        self.last_boot_ns = Some(boot_ns);
        self.manual_cpu_duty_raw = cpu_duty_raw;
        self.manual_gpu_duty_raw = gpu_duty_raw;
        let _ = self.xram.write(XRAM_REG_FAN_TARGET_DUTY, cpu_duty_raw);
        if self.thermal_override_active {
            return Ok(Vec::new());
        }
        // Assert UFME (0x0751 BIT(7)) before clearing RamFan latch (0x07C6 BIT(2)) so
        // RamFan15 -> Manual never transiently bounces through Auto duties.
        let mut evs = Vec::new();
        let fm_cur = self.read_reg_unchecked(ec_reg::FAN_MANUAL_MODE);
        let fm_next = apply_rmw(
            fm_cur,
            ec_bits::FAN_MANUAL_MASK,
            0,
            fm_cur | ec_bits::FAN_UFME_BIT,
        );
        if fm_next != fm_cur {
            let _ = self.xram.write(ec_reg::FAN_MANUAL_MODE, fm_next);
            evs.push(TimestampedActuatorEvent {
                boot_ns,
                change: ActuatorChange::XramWrite {
                    addr: ec_reg::FAN_MANUAL_MODE,
                    old_value: fm_cur,
                    new_value: fm_next,
                },
            });
        }
        let (target_cpu, target_gpu) = self.compute_current_fan_targets();
        self.apply_fan_duties_into(target_cpu, target_gpu, boot_ns, &mut evs);
        let ap6_cur = self.read_reg_unchecked(ec_reg::AP_OEM_6);
        let ap6_next = apply_rmw(
            ap6_cur,
            ec_bits::AP_OEM_6_MASK,
            0,
            ap6_cur & !ec_bits::RAMFAN_LATCH_BIT,
        );
        if ap6_next != ap6_cur {
            let _ = self.xram.write(ec_reg::AP_OEM_6, ap6_next);
            evs.push(TimestampedActuatorEvent {
                boot_ns,
                change: ActuatorChange::XramWrite {
                    addr: ec_reg::AP_OEM_6,
                    old_value: ap6_cur,
                    new_value: ap6_next,
                },
            });
        }
        Ok(evs)
    }

    /// Restores EC firmware automatic fan control (symmetric with `Tier0EcModel::restore_fans_auto`).
    pub fn restore_fans_auto(
        &mut self,
        cpu_temp_c: u8,
        gpu_temp_c: u8,
        boot_ns: u64,
    ) -> Result<Vec<TimestampedActuatorEvent>, EcModelError> {
        self.validate_boot_ns(boot_ns)?;
        let mut evs = Vec::new();

        // Update AP_OEM_6 and FAN_MANUAL_MODE directly in XRAM before step_thermal() so
        // fan duties are computed once against the fresh (cpu_temp_c, gpu_temp_c) instead
        // of transiently applying stale/zero temperatures.
        let ap6_cur = self.read_reg_unchecked(ec_reg::AP_OEM_6);
        let ap6_next = ap6_cur & !ec_bits::AP_OEM_6_MASK;
        if ap6_next != ap6_cur {
            let _ = self.xram.write(ec_reg::AP_OEM_6, ap6_next);
            evs.push(TimestampedActuatorEvent {
                boot_ns,
                change: ActuatorChange::XramWrite {
                    addr: ec_reg::AP_OEM_6,
                    old_value: ap6_cur,
                    new_value: ap6_next,
                },
            });
        }

        let fm_cur = self.read_reg_unchecked(ec_reg::FAN_MANUAL_MODE);
        let fm_next = if self.thermal_override_active {
            (fm_cur & !ec_bits::FAN_MANUAL_MASK) | ec_bits::FAN_BOOST_BIT
        } else {
            fm_cur & !ec_bits::FAN_MANUAL_MASK
        };
        if fm_next != fm_cur {
            let _ = self.xram.write(ec_reg::FAN_MANUAL_MODE, fm_next);
            evs.push(TimestampedActuatorEvent {
                boot_ns,
                change: ActuatorChange::XramWrite {
                    addr: ec_reg::FAN_MANUAL_MODE,
                    old_value: fm_cur,
                    new_value: fm_next,
                },
            });
        }

        self.last_boot_ns = Some(boot_ns);
        self.step_thermal_into(boot_ns, cpu_temp_c, gpu_temp_c, &mut evs);
        Ok(evs)
    }

    /// Loads a validated 96-byte RamFan 1.5 table into `0x0F00..=0x0F5F`, sets `0x07C5 BIT(7)`,
    /// and latches `0x07C6 BIT(2)`.
    pub fn load_ramfan_table(
        &mut self,
        table: &RamFanTable,
        split_tables: bool,
        boot_ns: u64,
    ) -> Result<Vec<TimestampedActuatorEvent>, EcModelError> {
        self.validate_boot_ns(boot_ns)?;
        table.validate()?;
        self.last_boot_ns = Some(boot_ns);
        self.write_ramfan_table_internal(table)?;
        self.pending_ramfan_magic_0 = false;
        self.pending_ramfan_magic_1 = false;
        self.pending_ramfan_trigger = None;
        self.ramfan_cpu_step = 0;
        self.ramfan_gpu_step = 0;

        let mut events = Vec::new();
        // Update OEM_BYTE5, AP_OEM_6, and FAN_MANUAL_MODE atomically without evaluating
        // stale temperatures, matching Tier0EcModel::set_ramfan_table (evaluated on next step_thermal).
        let oem5_cur = self.read_reg_unchecked(ec_reg::OEM_BYTE5);
        let oem5_next = apply_rmw(
            oem5_cur,
            ec_bits::OEM_BYTE5_MASK,
            ec_bits::OEM_BYTE5_FORCE_CLEAR,
            if split_tables {
                oem5_cur | ec_bits::SPLIT_TABLES_BIT
            } else {
                oem5_cur & !ec_bits::SPLIT_TABLES_BIT
            },
        );
        if oem5_next != oem5_cur {
            let _ = self.xram.write(ec_reg::OEM_BYTE5, oem5_next);
            events.push(TimestampedActuatorEvent {
                boot_ns,
                change: ActuatorChange::XramWrite {
                    addr: ec_reg::OEM_BYTE5,
                    old_value: oem5_cur,
                    new_value: oem5_next,
                },
            });
        }

        let ap6_cur = self.read_reg_unchecked(ec_reg::AP_OEM_6);
        let ap6_next = if self.thermal_override_active {
            ap6_cur & !ec_bits::RAMFAN_LATCH_BIT
        } else {
            ap6_cur | ec_bits::RAMFAN_LATCH_BIT
        };
        if ap6_next != ap6_cur {
            let _ = self.xram.write(ec_reg::AP_OEM_6, ap6_next);
            events.push(TimestampedActuatorEvent {
                boot_ns,
                change: ActuatorChange::XramWrite {
                    addr: ec_reg::AP_OEM_6,
                    old_value: ap6_cur,
                    new_value: ap6_next,
                },
            });
        }

        let fm_cur = self.read_reg_unchecked(ec_reg::FAN_MANUAL_MODE);
        let fm_next = if self.thermal_override_active {
            (fm_cur & !ec_bits::FAN_UFME_BIT) | ec_bits::FAN_BOOST_BIT
        } else {
            fm_cur & !ec_bits::FAN_UFME_BIT
        };
        if fm_next != fm_cur {
            let _ = self.xram.write(ec_reg::FAN_MANUAL_MODE, fm_next);
            events.push(TimestampedActuatorEvent {
                boot_ns,
                change: ActuatorChange::XramWrite {
                    addr: ec_reg::FAN_MANUAL_MODE,
                    old_value: fm_cur,
                    new_value: fm_next,
                },
            });
        }
        Ok(events)
    }

    /// EC-internal update of `0x0727 BIT(7)` (`PL4D`, read-only to host).
    pub fn set_ec_pl4_double_scale(&mut self, enabled: bool) {
        let cur = self.read_reg_unchecked(ec_reg::CUSTOM_MODE_ENABLE);
        let next = if enabled {
            cur | ec_bits::PL4D_BIT
        } else {
            cur & !ec_bits::PL4D_BIT
        };
        let _ = self.xram.write(ec_reg::CUSTOM_MODE_ENABLE, next);
    }

    /// EC-internal update of `0x07A6 BIT(3)` (touchpad LED bit, preserved across host writes).
    pub fn set_ec_touchpad_led_bit(&mut self, lit: bool) {
        let cur = self.read_reg_unchecked(ec_reg::CHARGE_MODE);
        let next = if lit {
            cur | ec_bits::TOUCHPAD_LED_BIT
        } else {
            cur & !ec_bits::TOUCHPAD_LED_BIT
        };
        let _ = self.xram.write(ec_reg::CHARGE_MODE, next);
    }

    /// EC-internal update of battery SoC (`0x04AB`), recomputing `0x07B9 BIT(7)` inhibit status.
    pub fn set_ec_battery_soc(&mut self, soc_pct: u8) {
        let _ = self.xram.write(ec_reg::BATTERY_SOC_PCT, soc_pct.min(100));
        self.recompute_charge_inhibit_in_xram();
    }

    /// EC-internal update of `PWUP` boost level (`0x07C7 BIT(4:2)` + `0x0431`).
    pub fn set_ec_pwup_level(
        &mut self,
        level: u8,
        boot_ns: u64,
    ) -> Result<Vec<TimestampedActuatorEvent>, EcModelError> {
        self.validate_boot_ns(boot_ns)?;
        if level > 7 {
            return Err(EcModelError::InvalidPwupLevel { level });
        }
        self.last_boot_ns = Some(boot_ns);
        let cur = self.read_reg_unchecked(ec_reg::LC_STATUS);
        let prev_level = (cur >> ec_bits::LC_PWUP_SHIFT) & ec_bits::LC_PWUP_MASK;
        let next = (cur & !0x1C) | ((level & 0x07) << ec_bits::LC_PWUP_SHIFT);
        let _ = self.xram.write(ec_reg::LC_STATUS, next);
        let _ = self.xram.write(XRAM_REG_PWUP_APPLIED, level);

        let mut events = Vec::new();
        if prev_level != level {
            events.push(TimestampedActuatorEvent {
                boot_ns,
                change: ActuatorChange::PowerLevel { level },
            });
        }
        Ok(events)
    }

    /// Simulates AC adapter replug: clears `CUME` (`0x0727 BIT(6)`) if `0x07E8 BIT(5)` is 0.
    pub fn on_ac_replug(&mut self) {
        let shadow = self.read_reg_unchecked(ec_reg::CUSTOM_MODE_AC_SHADOW);
        if (shadow & ec_bits::CUSTOM_AC_SHADOW_BIT) == 0 {
            let cur_en = self.read_reg_unchecked(ec_reg::CUSTOM_MODE_ENABLE);
            let _ = self
                .xram
                .write(ec_reg::CUSTOM_MODE_ENABLE, cur_en & !ec_bits::CUME_BIT);
            let cur_ctrl = self.read_reg_unchecked(ec_reg::CUSTOM_MODE_CTRL);
            let _ = self.xram.write(
                ec_reg::CUSTOM_MODE_CTRL,
                cur_ctrl & !ec_bits::CUSTOM_CTRL_LOOP_BIT,
            );
        }
    }

    /// Steps autonomous EC thermal control using `(cpu_temp_c, gpu_temp_c)` at `boot_ns`.
    pub fn step_thermal(
        &mut self,
        boot_ns: u64,
        cpu_temp_c: u8,
        gpu_temp_c: u8,
    ) -> Result<Vec<TimestampedActuatorEvent>, EcModelError> {
        self.check_boot_ns(boot_ns)?;
        let mut events = Vec::new();
        self.step_thermal_into(boot_ns, cpu_temp_c, gpu_temp_c, &mut events);
        Ok(events)
    }

    fn step_thermal_into(
        &mut self,
        boot_ns: u64,
        cpu_temp_c: u8,
        gpu_temp_c: u8,
        events: &mut Vec<TimestampedActuatorEvent>,
    ) {
        self.last_cpu_temp_c = cpu_temp_c;
        self.last_gpu_temp_c = gpu_temp_c;
        let _ = self.xram.write(ec_reg::CPU_TEMP_C, cpu_temp_c);
        let _ = self.xram.write(ec_reg::GPU_TEMP_C, gpu_temp_c);

        let max_temp = cpu_temp_c.max(gpu_temp_c);
        let watchdog_enabled =
            (self.read_reg_unchecked(ec_reg::OEM_BYTE5) & ec_bits::OEM_BYTE5_FORCE_CLEAR) == 0;

        if watchdog_enabled && max_temp >= self.thermal_override_c {
            let newly_engaged = !self.thermal_override_active;
            self.thermal_override_active = true;
            let fm = self.read_reg_unchecked(ec_reg::FAN_MANUAL_MODE);
            let _ = self.xram.write(
                ec_reg::FAN_MANUAL_MODE,
                (fm & !ec_bits::FAN_UFME_BIT) | ec_bits::FAN_BOOST_BIT,
            );
            let ap6 = self.read_reg_unchecked(ec_reg::AP_OEM_6);
            let _ = self
                .xram
                .write(ec_reg::AP_OEM_6, ap6 & !ec_bits::RAMFAN_LATCH_BIT);
            if newly_engaged {
                events.reserve(
                    usize::from(self.applied_cpu_duty_raw != EC_FAN_DUTY_MAX_RAW)
                        + usize::from(self.applied_gpu_duty_raw != EC_FAN_DUTY_MAX_RAW)
                        + 1,
                );
            }
            self.apply_fan_duties_into(EC_FAN_DUTY_MAX_RAW, EC_FAN_DUTY_MAX_RAW, boot_ns, events);
            if newly_engaged {
                let _ = self.xram.write(XRAM_REG_WMI_EVENT_CODE, EC_WMI_SAFETY_CODE);
                events.push(TimestampedActuatorEvent {
                    boot_ns,
                    change: ActuatorChange::WmiEventLatch {
                        code: EC_WMI_SAFETY_CODE,
                    },
                });
            }
            return;
        }

        if self.thermal_override_active && max_temp <= self.thermal_release_c {
            self.thermal_override_active = false;
            let fm = self.read_reg_unchecked(ec_reg::FAN_MANUAL_MODE);
            let _ = self
                .xram
                .write(ec_reg::FAN_MANUAL_MODE, fm & !ec_bits::FAN_BOOST_BIT);
        }

        let (target_cpu, target_gpu) = self.compute_current_fan_targets();
        self.apply_fan_duties_into(target_cpu, target_gpu, boot_ns, events);
    }

    /// Extracts canonical [`EcObservableState`] directly from XRAM + latched state.
    #[must_use]
    pub fn observe(&self) -> EcObservableState {
        let cume = (self.read_reg_unchecked(ec_reg::CUSTOM_MODE_ENABLE) & ec_bits::CUME_BIT) != 0;
        let custom_loop = (self.read_reg_unchecked(ec_reg::CUSTOM_MODE_CTRL)
            & ec_bits::CUSTOM_CTRL_LOOP_BIT)
            != 0;
        let perf_mode = if cume && custom_loop {
            EcPerfMode::Custom0x1a
        } else {
            EcPerfMode::from_code(self.read_reg_unchecked(ec_reg::PERF_MODE))
                .unwrap_or(EcPerfMode::Balanced)
        };

        let charge_reg = self.read_reg_unchecked(ec_reg::CHARGE_MODE);
        let charge_ctrl = self.read_reg_unchecked(ec_reg::CHARGE_CTRL);
        let oem5 = self.read_reg_unchecked(ec_reg::OEM_BYTE5);
        let lc_status = self.read_reg_unchecked(ec_reg::LC_STATUS);
        let fm = self.read_reg_unchecked(ec_reg::FAN_MANUAL_MODE);

        EcObservableState {
            perf_mode,
            custom_ac_shadow: (self.read_reg_unchecked(ec_reg::CUSTOM_MODE_AC_SHADOW)
                & ec_bits::CUSTOM_AC_SHADOW_BIT)
                != 0,
            ap_exist: (self.read_reg_unchecked(ec_reg::AP_OEM) & ec_bits::AP_EXIST_BIT) != 0,
            fan_mode: self.current_fan_mode(),
            fan_boost: (fm & ec_bits::FAN_BOOST_BIT) != 0,
            split_tables: (oem5 & ec_bits::SPLIT_TABLES_BIT) != 0,
            cpu_fan_duty_raw: if self.thermal_override_active {
                self.applied_cpu_duty_raw
            } else {
                self.legacy_pwm_cpu.unwrap_or(self.applied_cpu_duty_raw)
            },
            gpu_fan_duty_raw: if self.thermal_override_active {
                self.applied_gpu_duty_raw
            } else {
                self.legacy_pwm_gpu.unwrap_or(self.applied_gpu_duty_raw)
            },
            thermal_watchdog_enabled: (oem5 & ec_bits::OEM_BYTE5_FORCE_CLEAR) == 0,
            thermal_override_active: self.thermal_override_active,
            power: EcPowerLimits {
                pl1_w: self.read_reg_unchecked(ec_reg::PL1_WATTS),
                pl2_w: self.read_reg_unchecked(ec_reg::PL2_WATTS),
                pl4_w: self.read_reg_unchecked(ec_reg::PL4_WATTS),
                pl4_double_scale: (self.read_reg_unchecked(ec_reg::CUSTOM_MODE_ENABLE)
                    & ec_bits::PL4D_BIT)
                    != 0,
                ctgp_enabled: self.applied_ctgp_enabled,
                ctgp_offset_w: self.applied_ctgp_offset_w,
                dynamic_boost_enabled: self.applied_db_enabled,
                dynamic_boost_w: self.applied_db_max_tgp_w,
            },
            charging: EcChargingState {
                mode: EcChargeMode::from_bits(charge_reg).unwrap_or(EcChargeMode::Normal),
                start_threshold_pct: self.read_reg_unchecked(ec_reg::CHARGE_LIMIT_DOWN),
                end_threshold_pct: charge_ctrl & ec_bits::CHARGE_CTRL_MASK,
                limit_reached: (charge_ctrl & ec_bits::CHARGE_CTRL_REACHED_BIT) != 0,
                touchpad_led_bit: (charge_reg & ec_bits::TOUCHPAD_LED_BIT) != 0,
            },
            pwup_level: (lc_status >> ec_bits::LC_PWUP_SHIFT) & ec_bits::LC_PWUP_MASK,
            lc_connected: (lc_status & ec_bits::LC_CONNECTED_BIT) != 0,
        }
    }

    fn validate_boot_ns(&self, boot_ns: u64) -> Result<(), EcModelError> {
        if let Some(prev_ns) = self.last_boot_ns {
            if boot_ns < prev_ns {
                return Err(EcModelError::NonMonotonicTimestamp {
                    prev_ns,
                    given_ns: boot_ns,
                });
            }
        }
        Ok(())
    }

    fn check_boot_ns(&mut self, boot_ns: u64) -> Result<(), EcModelError> {
        self.validate_boot_ns(boot_ns)?;
        self.last_boot_ns = Some(boot_ns);
        Ok(())
    }

    fn read_reg_unchecked(&self, addr: u16) -> u8 {
        self.xram.read(addr).unwrap_or(0)
    }

    fn current_fan_mode(&self) -> EcFanControlMode {
        let fm = self.read_reg_unchecked(ec_reg::FAN_MANUAL_MODE);
        let ap6 = self.read_reg_unchecked(ec_reg::AP_OEM_6);
        if (fm & ec_bits::FAN_UFME_BIT) != 0 {
            EcFanControlMode::Manual
        } else if (ap6 & ec_bits::RAMFAN_LATCH_BIT) != 0 {
            EcFanControlMode::RamFan15
        } else {
            EcFanControlMode::Auto
        }
    }

    fn compute_current_fan_targets(&mut self) -> (u8, u8) {
        let fm = self.read_reg_unchecked(ec_reg::FAN_MANUAL_MODE);
        let fan_boost = (fm & ec_bits::FAN_BOOST_BIT) != 0;
        if self.thermal_override_active || fan_boost {
            return (EC_FAN_DUTY_MAX_RAW, EC_FAN_DUTY_MAX_RAW);
        }
        let max_temp = self.last_cpu_temp_c.max(self.last_gpu_temp_c);
        match self.current_fan_mode() {
            EcFanControlMode::Auto => {
                let d = stock_auto_duty_raw(max_temp);
                (d, d)
            }
            EcFanControlMode::Manual => (self.manual_cpu_duty_raw, self.manual_gpu_duty_raw),
            EcFanControlMode::RamFan15 => {
                let split =
                    (self.read_reg_unchecked(ec_reg::OEM_BYTE5) & ec_bits::SPLIT_TABLES_BIT) != 0;
                let (cpu_step, cpu_duty) = self
                    .ramfan_table
                    .cpu
                    .evaluate(self.last_cpu_temp_c, self.ramfan_cpu_step);
                self.ramfan_cpu_step = cpu_step;
                if split {
                    let (gpu_step, gpu_duty) = self
                        .ramfan_table
                        .gpu
                        .evaluate(self.last_gpu_temp_c, self.ramfan_gpu_step);
                    self.ramfan_gpu_step = gpu_step;
                    (cpu_duty, gpu_duty)
                } else {
                    (cpu_duty, cpu_duty)
                }
            }
        }
    }

    fn recompute_charge_inhibit_in_xram(&mut self) {
        let cur = self.read_reg_unchecked(ec_reg::CHARGE_CTRL);
        let end = cur & ec_bits::CHARGE_CTRL_MASK;
        let was_reached = (cur & ec_bits::CHARGE_CTRL_REACHED_BIT) != 0;
        let start = self.read_reg_unchecked(ec_reg::CHARGE_LIMIT_DOWN);
        let soc = self.read_reg_unchecked(ec_reg::BATTERY_SOC_PCT);
        let reached = if end == 0 {
            false
        } else if soc >= end {
            true
        } else if start != 0 {
            was_reached && soc > start
        } else {
            false
        };
        let next = if reached {
            end | ec_bits::CHARGE_CTRL_REACHED_BIT
        } else {
            end
        };
        let _ = self.xram.write(ec_reg::CHARGE_CTRL, next);
    }

    fn write_ramfan_slice(
        &mut self,
        base: u16,
        bytes: &[u8; RAMFAN_TABLE_POINTS],
    ) -> Result<(), EcModelError> {
        for (i, &val) in bytes.iter().enumerate() {
            let off =
                u16::try_from(i).map_err(|_| EcModelError::XramOutOfBounds { addr: u16::MAX })?;
            let addr = base
                .checked_add(off)
                .ok_or(EcModelError::XramOutOfBounds { addr: u16::MAX })?;
            self.xram
                .write(addr, val)
                .map_err(|_| EcModelError::XramOutOfBounds { addr })?;
        }
        Ok(())
    }

    fn write_ramfan_table_internal(&mut self, table: &RamFanTable) -> Result<(), EcModelError> {
        self.write_ramfan_slice(ec_reg::RAMFAN_CPU_UP_BASE, &table.cpu.up_temp_c)?;
        self.write_ramfan_slice(ec_reg::RAMFAN_CPU_DOWN_BASE, &table.cpu.down_temp_c)?;
        self.write_ramfan_slice(ec_reg::RAMFAN_CPU_DUTY_BASE, &table.cpu.duty_raw)?;
        self.write_ramfan_slice(ec_reg::RAMFAN_GPU_UP_BASE, &table.gpu.up_temp_c)?;
        self.write_ramfan_slice(ec_reg::RAMFAN_GPU_DOWN_BASE, &table.gpu.down_temp_c)?;
        self.write_ramfan_slice(ec_reg::RAMFAN_GPU_DUTY_BASE, &table.gpu.duty_raw)?;
        self.ramfan_table = table.clone();
        Ok(())
    }

    fn apply_fan_duties_into(
        &mut self,
        cpu_duty_raw: u8,
        gpu_duty_raw: u8,
        boot_ns: u64,
        events: &mut Vec<TimestampedActuatorEvent>,
    ) {
        if self.applied_cpu_duty_raw != cpu_duty_raw {
            self.applied_cpu_duty_raw = cpu_duty_raw;
            let _ = self.xram.write(XRAM_REG_FAN_APPLIED_DUTY, cpu_duty_raw);
            let _ = self.xram.write(ec_reg::PWM_READBACK_CPU, cpu_duty_raw);
            events.push(TimestampedActuatorEvent {
                boot_ns,
                change: ActuatorChange::FanDuty {
                    channel: 0,
                    raw_duty: cpu_duty_raw,
                },
            });
        }
        if self.applied_gpu_duty_raw != gpu_duty_raw {
            self.applied_gpu_duty_raw = gpu_duty_raw;
            let _ = self.xram.write(ec_reg::PWM_READBACK_GPU, gpu_duty_raw);
            events.push(TimestampedActuatorEvent {
                boot_ns,
                change: ActuatorChange::FanDuty {
                    channel: 1,
                    raw_duty: gpu_duty_raw,
                },
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tier0_ec::Tier0EcModel;

    #[test]
    fn tier1_register_rmw_masks_boundaries_and_safety_force_clears() {
        let mut ec = Tier1EcModel::new();

        // 0x07A6: charge mode (0x30) preserves BIT(3) touchpad LED and rejects 0x30.
        ec.set_ec_touchpad_led_bit(true);
        assert_eq!(
            ec.write_host_reg(ec_reg::CHARGE_MODE, 0x30, 100),
            Err(EcModelError::InvalidChargeModeBits { raw: 0x30 })
        );
        ec.write_host_reg(ec_reg::CHARGE_MODE, 0x20, 200)
            .expect("silent mode");
        assert_eq!(
            ec.read_reg(ec_reg::CHARGE_MODE).unwrap(),
            0x20 | ec_bits::TOUCHPAD_LED_BIT
        );

        // 0x07B9: exact boundaries 0, 19 (err), 20 (ok), 100 (ok), 101 (err).
        assert!(ec.write_host_reg(ec_reg::CHARGE_CTRL, 19, 300).is_err());
        assert!(ec.write_host_reg(ec_reg::CHARGE_CTRL, 101, 300).is_err());
        ec.write_host_reg(ec_reg::CHARGE_CTRL, 0x80, 350).unwrap();
        ec.set_ec_battery_soc(100);
        assert_eq!(ec.read_reg(ec_reg::CHARGE_CTRL).unwrap(), 0);
        ec.write_host_reg(ec_reg::CHARGE_CTRL, 0x80 | 20, 400)
            .unwrap();
        assert_eq!(
            ec.read_reg(ec_reg::CHARGE_CTRL).unwrap(),
            20 | ec_bits::CHARGE_CTRL_REACHED_BIT
        );

        // 0x07C5: BIT(4) thermal watchdog disable is strictly force-cleared.
        ec.write_host_reg(ec_reg::OEM_BYTE5, 0xF0, 500)
            .expect("write OEM_BYTE5");
        assert_eq!(
            ec.read_reg(ec_reg::OEM_BYTE5).unwrap() & ec_bits::OEM_BYTE5_FORCE_CLEAR,
            0
        );
        assert!(ec.observe().thermal_watchdog_enabled);

        // 0x0727: BIT(7) PL4D preserved; AC replug without shadow drops CUME.
        ec.set_ec_pl4_double_scale(true);
        ec.write_host_reg(ec_reg::CUSTOM_MODE_CTRL, ec_bits::CUSTOM_CTRL_LOOP_BIT, 600)
            .unwrap();
        ec.write_host_reg(ec_reg::CUSTOM_MODE_ENABLE, ec_bits::CUME_BIT, 600)
            .unwrap();
        assert_eq!(ec.observe().perf_mode, EcPerfMode::Custom0x1a);
        ec.on_ac_replug();
        assert_eq!(ec.observe().perf_mode, EcPerfMode::Balanced);
        assert_eq!(
            ec.read_reg(ec_reg::CUSTOM_MODE_ENABLE).unwrap(),
            ec_bits::PL4D_BIT
        );

        // Forbidden register fails closed.
        assert_eq!(
            ec.write_host_reg(0x0762, 0x01, 700),
            Err(EcModelError::ReadOnlyOrForbiddenRegister { addr: 0x0762 })
        );
    }

    #[test]
    fn tier1_0743_apply_latch_and_ramfan_factory_handshake_and_all_zero_guard() {
        let mut ec = Tier1EcModel::new();

        // 0x0743: setting DB_ENABLE_BIT without DB_APPLY_BIT does NOT enable DB.
        ec.write_host_reg(ec_reg::DB_TPP_TARGET, 0xFF, 100).unwrap();
        ec.write_host_reg(ec_reg::DB_MAX_TGP, 25, 100).unwrap();
        ec.write_host_reg(ec_reg::CTGP_DB_CTRL, ec_bits::DB_ENABLE_BIT, 100)
            .unwrap();
        assert!(!ec.observe().power.dynamic_boost_enabled);

        // Pulsing DB_APPLY_BIT | DB_ENABLE_BIT latches DB = 25 W.
        ec.write_host_reg(
            ec_reg::CTGP_DB_CTRL,
            ec_bits::DB_ENABLE_BIT | ec_bits::DB_APPLY_BIT,
            200,
        )
        .unwrap();
        assert!(ec.observe().power.dynamic_boost_enabled);
        assert_eq!(ec.observe().power.dynamic_boost_w, 25);

        // cTGP-only write (BIT(2) only, BIT(0) == 0) does NOT disable latched DB.
        ec.write_host_reg(ec_reg::CTGP_WATTS, 15, 300).unwrap();
        ec.write_host_reg(ec_reg::CTGP_DB_CTRL, ec_bits::CTGP_ENABLE_BIT, 300)
            .unwrap();
        assert!(ec.observe().power.ctgp_enabled);
        assert_eq!(ec.observe().power.ctgp_offset_w, 15);
        assert!(ec.observe().power.dynamic_boost_enabled);

        // Pulsing DB_APPLY_BIT with DB_ENABLE_BIT == 0 disables DB.
        ec.write_host_reg(ec_reg::CTGP_DB_CTRL, ec_bits::DB_APPLY_BIT, 400)
            .unwrap();
        assert!(!ec.observe().power.dynamic_boost_enabled);
        assert_eq!(ec.observe().power.dynamic_boost_w, 0);

        // Raw XRAM all-zero RamFan table cannot be latched via 0x07C6 BIT(2).
        for i in 0u16..16u16 {
            ec.write_host_reg(ec_reg::RAMFAN_CPU_DUTY_BASE + i, 0, 500)
                .unwrap();
        }
        assert_eq!(
            ec.write_host_reg(ec_reg::AP_OEM_6, ec_bits::RAMFAN_LATCH_BIT, 600),
            Err(EcModelError::AllZeroFanTable)
        );

        // Factory-table reload handshake [0x0F5D=0xFD, 0x0F5E=0xC9, 0x0F5F=1] restores defaults!
        ec.write_host_reg(ec_reg::RAMFAN_FACTORY_MAGIC_0, 0xFD, 700)
            .unwrap();
        ec.write_host_reg(ec_reg::RAMFAN_FACTORY_MAGIC_1, 0xC9, 700)
            .unwrap();
        ec.write_host_reg(ec_reg::RAMFAN_FACTORY_TRIGGER, 1, 700)
            .unwrap();
        ec.write_host_reg(ec_reg::AP_OEM_6, ec_bits::RAMFAN_LATCH_BIT, 800)
            .expect("factory reload restored valid non-zero table");
        assert_eq!(ec.observe().fan_mode, EcFanControlMode::RamFan15);
    }

    #[test]
    fn differential_parity_tier0_vs_tier1_across_full_lifecycle() {
        let mut t0 = Tier0EcModel::new();
        let mut t1 = Tier1EcModel::new();
        assert_eq!(t0.observe(), t1.observe());

        // 1. Enable AP_EXIST + Custom 0x1A mode with AC shadow.
        t0.set_ap_exist(true);
        t0.set_perf_mode(EcPerfMode::Custom0x1a, true);
        t1.write_host_reg(ec_reg::AP_OEM, ec_bits::AP_EXIST_BIT, 1_000)
            .unwrap();
        t1.write_host_reg(ec_reg::PERF_MODE, 3, 1_000).unwrap();
        t1.write_host_reg(
            ec_reg::CUSTOM_MODE_CTRL,
            ec_bits::CUSTOM_CTRL_LOOP_BIT,
            1_000,
        )
        .unwrap();
        t1.write_host_reg(ec_reg::CUSTOM_MODE_ENABLE, ec_bits::CUME_BIT, 1_000)
            .unwrap();
        t1.write_host_reg(
            ec_reg::CUSTOM_MODE_AC_SHADOW,
            ec_bits::CUSTOM_AC_SHADOW_BIT,
            1_000,
        )
        .unwrap();
        assert_eq!(t0.observe(), t1.observe());

        t0.on_ac_replug();
        t1.on_ac_replug();
        assert_eq!(t0.observe(), t1.observe());

        // 2. TDP + cTGP + Dynamic Boost.
        t0.set_tdp_limits(65, 130, 200, true);
        t0.set_ctgp(true, 25);
        t0.set_dynamic_boost(true, 25);
        t1.set_ec_pl4_double_scale(true);
        t1.write_host_reg(ec_reg::PL1_WATTS, 65, 2_000).unwrap();
        t1.write_host_reg(ec_reg::PL2_WATTS, 130, 2_000).unwrap();
        t1.write_host_reg(ec_reg::PL4_WATTS, 200, 2_000).unwrap();
        t1.write_host_reg(ec_reg::CTGP_WATTS, 25, 2_000).unwrap();
        t1.write_host_reg(ec_reg::DB_TPP_TARGET, 0xFF, 2_000)
            .unwrap();
        t1.write_host_reg(ec_reg::DB_MAX_TGP, 25, 2_000).unwrap();
        t1.write_host_reg(
            ec_reg::CTGP_DB_CTRL,
            ec_bits::CTGP_ENABLE_BIT | ec_bits::DB_ENABLE_BIT | ec_bits::DB_APPLY_BIT,
            2_000,
        )
        .unwrap();
        assert_eq!(t0.observe(), t1.observe());

        // 3. Battery charging: touchpad LED bit preserved, 0x07B9 limit reached at 80%.
        t0.set_touchpad_led_bit(true);
        t0.set_charge_mode(EcChargeMode::Moderate);
        t0.set_charge_end_threshold(80).unwrap();
        t0.set_battery_soc(85);
        t1.set_ec_touchpad_led_bit(true);
        t1.write_host_reg(ec_reg::CHARGE_MODE, EcChargeMode::Moderate.to_bits(), 3_000)
            .unwrap();
        t1.write_host_reg(ec_reg::CHARGE_CTRL, 80, 3_000).unwrap();
        t1.set_ec_battery_soc(85);
        assert_eq!(t0.observe(), t1.observe());

        // 4. Liquid cooler + PWUP level 5.
        let ev0 = t0.set_liquid_cooler(true, 5, 4_000).unwrap();
        t1.write_host_reg(ec_reg::LC_STATUS, ec_bits::LC_CONNECTED_BIT, 4_000)
            .unwrap();
        let ev1 = t1.set_ec_pwup_level(5, 4_000).unwrap();
        assert_eq!(ev0, ev1);
        assert_eq!(t0.observe(), t1.observe());

        // 5. RamFan 1.5 split curves.
        let table = RamFanTable::default();
        t0.set_ramfan_table(table.clone(), true).unwrap();
        t1.load_ramfan_table(&table, true, 5_000).unwrap();
        let r0 = t0.step_thermal(6_000, 70, 50).unwrap();
        let r1 = t1.step_thermal(6_000, 70, 50).unwrap();
        assert_eq!(r0, r1);
        assert_eq!(t0.observe(), t1.observe());

        // 6. Manual fan duty -> Overheat -> Autonomous EC Thermal Override (C08).
        let _ = t0.set_manual_fan_duty(40, 40, 7_000).unwrap();
        let _ = t1.set_manual_fan_duties(40, 40, 7_000).unwrap();
        assert_eq!(t0.observe(), t1.observe());

        let ov0 = t0.step_thermal(8_000, 97, 72).unwrap();
        let ov1 = t1.step_thermal(8_000, 97, 72).unwrap();
        assert_eq!(ov0, ov1);
        assert_eq!(t0.observe(), t1.observe());

        // Host attempts to clear boost during overheat -> both Tier0 and Tier1 stay locked!
        let _ = t0.set_fan_boost(false, 8_500).unwrap();
        let _ = t1
            .write_host_reg(ec_reg::FAN_MANUAL_MODE, 0x00, 8_500)
            .unwrap();
        assert_eq!(t0.observe(), t1.observe());
        assert!(t1.observe().fan_boost);

        // 7. Cooldown release below hysteresis threshold.
        let cd0 = t0.step_thermal(9_000, 80, 65).unwrap();
        let cd1 = t1.step_thermal(9_000, 80, 65).unwrap();
        assert_eq!(cd0, cd1);
        assert_eq!(t0.observe(), t1.observe());
        assert!(!t1.observe().thermal_override_active);
    }

    #[test]
    fn tier1_live_wired_into_inou0000_acpi_bridge_end_to_end() {
        use crate::acpi_bridge::{
            Inou0000AcpiBridge, WMI_EVENT_GUID_ABBC0F72, WMI_EVENT_HWOC, WMI_EVENT_SAFETY,
        };

        let mut bridge = Inou0000AcpiBridge::with_tier1_ec(Tier1EcModel::new());
        bridge.set_boot_ns(10_000);

        // ECRR sees live Tier1EcModel initial PERF_MODE = 2.
        assert_eq!(bridge.ecrr(ec_reg::PERF_MODE).unwrap(), 2);

        // ECRW enforces Tier1EcModel safety: 0x07C5 BIT(4) is force-cleared!
        bridge.ecrw(ec_reg::OEM_BYTE5, 0xF0).unwrap();
        assert_eq!(
            bridge.ecrr(ec_reg::OEM_BYTE5).unwrap() & ec_bits::OEM_BYTE5_FORCE_CLEAR,
            0
        );

        // PWUP updates live Tier1EcModel observe().pwup_level and emits WMI 0x00C2.
        bridge.set_boot_ns(12_000);
        assert_eq!(bridge.pwup(4).unwrap(), 4);
        assert_eq!(bridge.backend().observe().pwup_level, 4);
        let evs = bridge.drain_wmi_events();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].event_code, WMI_EVENT_HWOC);

        // Live overheat on Tier1EcModel flows cleanly into bridge WMI queue.
        let actuator_events = bridge
            .backend_mut()
            .step_thermal(15_500, 96, 80)
            .expect("overheat");
        let wmi_events = bridge
            .ingest_actuator_events(&actuator_events)
            .expect("ingest thermal override WMI events");
        assert_eq!(wmi_events.len(), 1);
        assert_eq!(wmi_events[0].guid, WMI_EVENT_GUID_ABBC0F72);
        assert_eq!(wmi_events[0].boot_ns, 15_500);
        assert_eq!(wmi_events[0].q_code, 0x66);
        assert_eq!(wmi_events[0].event_code, WMI_EVENT_SAFETY);
    }
    #[test]
    fn tier1_exhaustive_0400_0fff_parity_with_n133mro62_ssot() {
        // Exhaustive check over XRAM 0x0400..=0x0FFF against `specs/hardware/uniwill/n133mro62.toml`.
        for addr in 0x0400u16..=0x0FFFu16 {
            let expected = match addr {
                // Clean-room 8051 stub manual duty register (shared with cleanroom_ec_8051.asm)
                XRAM_REG_FAN_TARGET_DUTY => Some((0xFF, 0x00)),
                // RMW rules from n133mro62.toml
                0x0726 => Some((0x88, 0x00)),
                0x0727 => Some((0x40, 0x00)),
                0x0741 => Some((0x0D, 0x00)),
                0x0743 => Some((0x07, 0x00)),
                0x074E => Some((0x10, 0x00)),
                0x0751 => Some((0xF0, 0x00)),
                0x0767 => Some((0x13, 0x00)),
                0x078C => Some((0x10, 0x00)),
                0x07A6 => Some((0x30, 0x00)),
                0x07AB => Some((0xE1, 0x00)),
                0x07B9 => Some((0x7F, 0x80)),
                0x07C5 => Some((0xE0, 0x10)),
                0x07C6 => Some((0x07, 0x00)),
                0x07C7 => Some((0x02, 0x00)),
                0x07CC => Some((0x80, 0x00)),
                0x07E8 => Some((0x20, 0x00)),
                // Full-byte writable ranges from n133mro62.toml
                0x0706
                | 0x0708..=0x0709
                | 0x0744..=0x0746
                | 0x0748..=0x074B
                | 0x0752
                | 0x0769..=0x076B
                | 0x0783..=0x0787
                | 0x07D0
                | 0x07E2..=0x07E5
                | 0x07F4..=0x07F6
                | 0x0F00..=0x0F5F => Some((0xFF, 0x00)),
                _ => None,
            };
            assert_eq!(
                host_register_masks(addr),
                expected,
                "SSOT parity mismatch at XRAM 0x{addr:04X}"
            );
        }

        // Cross-check directly against live `specs/hardware/uniwill/n133mro62.toml` so SSOT drift fails immediately.
        let ssot_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../specs/hardware/uniwill/n133mro62.toml");
        let ssot_text = std::fs::read_to_string(&ssot_path)
            .expect("read specs/hardware/uniwill/n133mro62.toml");
        let parse_hex_u16 = |s: &str| -> u16 {
            let trimmed = s.trim().trim_start_matches("0x").trim_start_matches("0X");
            u16::from_str_radix(trimmed, 16).expect("valid hex u16 in n133mro62.toml")
        };
        let mut ssot_writable = std::collections::BTreeSet::<u16>::new();
        let mut ssot_rmw = std::collections::BTreeMap::<u16, (u8, u8)>::new();
        let mut section = "";
        let mut cur_start: Option<u16> = None;
        let mut cur_end: Option<u16> = None;
        let mut cur_addr: Option<u16> = None;
        let mut cur_wmask: Option<u8> = None;
        let mut cur_fclear: Option<u8> = None;
        let flush = |sec: &str,
                     s: &mut Option<u16>,
                     e: &mut Option<u16>,
                     a: &mut Option<u16>,
                     wm: &mut Option<u8>,
                     fc: &mut Option<u8>,
                     wset: &mut std::collections::BTreeSet<u16>,
                     rmap: &mut std::collections::BTreeMap<u16, (u8, u8)>| {
            if sec == "ec_write_range" {
                if let (Some(st), Some(en)) = (s.take(), e.take()) {
                    for addr in st..=en {
                        if (0x0400..=0x0FFF).contains(&addr) {
                            wset.insert(addr);
                        }
                    }
                }
            } else if sec == "ec_rmw_rule" {
                if let (Some(addr), Some(w), Some(f)) = (a.take(), wm.take(), fc.take()) {
                    if (0x0400..=0x0FFF).contains(&addr) {
                        rmap.insert(addr, (w, f));
                    }
                }
            }
            *s = None;
            *e = None;
            *a = None;
            *wm = None;
            *fc = None;
        };
        for raw_line in ssot_text.lines() {
            let line = raw_line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            if line.starts_with("[[") || line.starts_with('[') {
                flush(
                    section,
                    &mut cur_start,
                    &mut cur_end,
                    &mut cur_addr,
                    &mut cur_wmask,
                    &mut cur_fclear,
                    &mut ssot_writable,
                    &mut ssot_rmw,
                );
                section = line.trim_matches(|c| c == '[' || c == ']');
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                let k = k.trim();
                let v = v.trim();
                match (section, k) {
                    ("ec_write_range", "start") => cur_start = Some(parse_hex_u16(v)),
                    ("ec_write_range", "end") => cur_end = Some(parse_hex_u16(v)),
                    ("ec_rmw_rule", "addr") => cur_addr = Some(parse_hex_u16(v)),
                    ("ec_rmw_rule", "write_mask") => cur_wmask = Some(parse_hex_u16(v) as u8),
                    ("ec_rmw_rule", "force_clear_mask") => {
                        cur_fclear = Some(parse_hex_u16(v) as u8)
                    }
                    _ => {}
                }
            }
        }
        flush(
            section,
            &mut cur_start,
            &mut cur_end,
            &mut cur_addr,
            &mut cur_wmask,
            &mut cur_fclear,
            &mut ssot_writable,
            &mut ssot_rmw,
        );
        assert!(
            !ssot_writable.is_empty() && !ssot_rmw.is_empty(),
            "parsed n133mro62.toml must contain ec_write_range and ec_rmw_rule entries"
        );
        for addr in 0x0400u16..=0x0FFFu16 {
            if addr == XRAM_REG_FAN_TARGET_DUTY {
                continue;
            }
            let expected_from_toml = if let Some(&masks) = ssot_rmw.get(&addr) {
                Some(masks)
            } else if ssot_writable.contains(&addr) {
                Some((0xFF, 0x00))
            } else {
                None
            };
            assert_eq!(
                host_register_masks(addr),
                expected_from_toml,
                "live n133mro62.toml parity mismatch at XRAM 0x{addr:04X}"
            );
        }

        // Verify all forbidden/RO ranges in n133mro62.toml (within XRAM 0x0400..=0x0FFF) are strictly rejected.
        let mut ec = Tier1EcModel::new();
        for forbidden in [
            0x043E, 0x044F, 0x0454, 0x0464, 0x0465, 0x046C, 0x046D, 0x047D, 0x0740, 0x0753, 0x0759,
            0x075A, 0x075B, 0x075C, 0x0762, 0x0765, 0x0766, 0x0768, 0x0770, 0x077D, 0x077E, 0x077F,
            0x0780, 0x0781, 0x07A4, 0x07A5, 0x07C3, 0x07F8, 0x07FD, 0x07FF, 0x0800, 0x0AFF, 0x0DFF,
            0x0F60, 0x0FA0,
        ] {
            assert_eq!(
                ec.write_host_reg(forbidden, 0xFF, 1_000),
                Err(EcModelError::ReadOnlyOrForbiddenRegister { addr: forbidden })
            );
        }

        // Verify the newly added peripheral RMW masks preserve untouched bits.
        ec.xram.write(0x074E, 0xEF).unwrap();
        ec.write_host_reg(0x074E, 0xFF, 2_000).unwrap();
        assert_eq!(ec.read_reg(0x074E).unwrap(), 0xFF);
        ec.write_host_reg(0x074E, 0x00, 3_000).unwrap();
        assert_eq!(ec.read_reg(0x074E).unwrap(), 0xEF);

        ec.xram.write(0x07AB, 0x1E).unwrap();
        ec.write_host_reg(0x07AB, 0xE1, 4_000).unwrap();
        assert_eq!(ec.read_reg(0x07AB).unwrap(), 0xFF);
        ec.write_host_reg(0x07AB, 0x00, 5_000).unwrap();
        assert_eq!(ec.read_reg(0x07AB).unwrap(), 0x1E);
    }
    #[test]
    fn tier1_wave2_hw_order_factory_reload_readback_mirrors_and_hysteresis_parity() {
        let mut ec = Tier1EcModel::new();
        // Hardware order factory reload: 0x0F5F first, then 0x0F5D=0xFD, then 0x0F5E=0xC9.
        ec.write_host_reg(ec_reg::RAMFAN_CPU_DUTY_BASE, 123, 1_000)
            .unwrap();
        ec.write_host_reg(ec_reg::RAMFAN_FACTORY_TRIGGER, 2, 1_100)
            .unwrap();
        ec.write_host_reg(ec_reg::RAMFAN_FACTORY_MAGIC_0, 0xFD, 1_200)
            .unwrap();
        ec.write_host_reg(ec_reg::RAMFAN_FACTORY_MAGIC_1, 0xC9, 1_300)
            .unwrap();
        assert_eq!(
            ec.read_reg(ec_reg::RAMFAN_CPU_DUTY_BASE).unwrap(),
            RamFanTable::default().cpu.duty_raw[0]
        );

        // Live latched RamFan hysteresis corruption must fail closed.
        ec.load_ramfan_table(&RamFanTable::default(), true, 1_400)
            .unwrap();
        assert!(matches!(
            ec.write_host_reg(ec_reg::RAMFAN_CPU_DOWN_BASE + 1, 90, 1_500),
            Err(EcModelError::InvalidRamFanHysteresis { step: 1, .. })
        ));

        // PWM readback mirrors 0x075B / 0x075C update on manual duty.
        ec.set_manual_fan_duties(110, 150, 1_600).unwrap();
        assert_eq!(ec.read_reg(ec_reg::PWM_READBACK_CPU).unwrap(), 110);
        assert_eq!(ec.read_reg(ec_reg::PWM_READBACK_GPU).unwrap(), 150);

        // cTGP/DB live mirrors 0x0788 / 0x07D5, TCC 0x0786->0x0463, WinLock 0x0767->0x0768.
        ec.write_host_reg(ec_reg::CTGP_WATTS, 15, 1_700).unwrap();
        ec.write_host_reg(ec_reg::DB_TPP_TARGET, 140, 1_710)
            .unwrap();
        ec.write_host_reg(ec_reg::DB_MAX_TGP, 25, 1_720).unwrap();
        ec.write_host_reg(ec_reg::CTGP_DB_CTRL, 0x07, 1_730)
            .unwrap();
        assert_eq!(ec.read_reg(ec_reg::CTGP_LIVE_OFFSET).unwrap(), 15);
        assert_eq!(ec.read_reg(ec_reg::DB_LIVE_WATTS).unwrap(), 25);

        ec.write_host_reg(ec_reg::TCC_FAN_DEFAULT, 0x80 | 12, 1_740)
            .unwrap();
        assert_eq!(ec.read_reg(ec_reg::TCC_OFFSET_READ).unwrap(), 12);

        ec.write_host_reg(ec_reg::USB_SLEEP_WINLOCK, 0x01, 1_750)
            .unwrap();
        assert_eq!(ec.read_reg(ec_reg::SWITCH_STATUS).unwrap() & 0x01, 1);
        assert_eq!(ec.read_reg(ec_reg::USB_SLEEP_WINLOCK).unwrap() & 0x01, 0);

        // Deferred load_ramfan_table hysteresis parity with Tier0EcModel.
        let mut t0 = Tier0EcModel::new();
        let mut t1 = Tier1EcModel::new();
        t0.step_thermal(1_000, 70, 50).unwrap();
        t1.step_thermal(1_000, 70, 50).unwrap();
        t0.set_ramfan_table(RamFanTable::default(), true).unwrap();
        t1.load_ramfan_table(&RamFanTable::default(), true, 1_500)
            .unwrap();
        assert_eq!(t0.observe(), t1.observe());
        t0.step_thermal(2_000, 66, 50).unwrap();
        t1.step_thermal(2_000, 66, 50).unwrap();
        assert_eq!(t0.observe(), t1.observe());
    }
    #[test]
    fn tier1_wave3_latched_ramfan_factory_reload_succeeds_and_recomputes_duty() {
        let mut ec = Tier1EcModel::new();
        ec.step_thermal(1_000, 70, 50).unwrap();
        let mut custom = RamFanTable::default();
        for i in 0..RAMFAN_TABLE_POINTS {
            custom.cpu.duty_raw[i] = 180;
            custom.gpu.duty_raw[i] = 180;
        }
        ec.load_ramfan_table(&custom, true, 1_100).unwrap();
        ec.step_thermal(1_200, 70, 50).unwrap();
        assert_eq!(ec.observe().cpu_fan_duty_raw, 180);

        // Hardware-order factory reload while 0x07C6 BIT(2) is actively latched.
        ec.write_host_reg(ec_reg::RAMFAN_FACTORY_TRIGGER, 2, 1_300)
            .unwrap();
        ec.write_host_reg(ec_reg::RAMFAN_FACTORY_MAGIC_0, 0xFD, 1_400)
            .unwrap();
        let reload_evs = ec
            .write_host_reg(ec_reg::RAMFAN_FACTORY_MAGIC_1, 0xC9, 1_500)
            .unwrap();
        assert_eq!(
            ec.read_reg(ec_reg::RAMFAN_CPU_DUTY_BASE).unwrap(),
            RamFanTable::default().cpu.duty_raw[0]
        );
        assert!(reload_evs
            .iter()
            .any(|e| matches!(e.change, ActuatorChange::FanDuty { channel: 0, .. })));
        assert_ne!(ec.observe().cpu_fan_duty_raw, 180);
    }

    #[test]
    fn tier1_wave4_aborted_ramfan_handshake_clears_stale_trigger() {
        let mut ec = Tier1EcModel::new();
        ec.step_thermal(1_000, 70, 50).unwrap();
        let mut custom = RamFanTable::default();
        for i in 0..RAMFAN_TABLE_POINTS {
            custom.cpu.duty_raw[i] = 180;
            custom.gpu.duty_raw[i] = 180;
        }
        ec.load_ramfan_table(&custom, true, 1_100).unwrap();
        ec.step_thermal(1_200, 70, 50).unwrap();
        assert_eq!(ec.observe().cpu_fan_duty_raw, 180);

        // Partial handshake armed, then aborted by overwriting MAGIC_0 with non-magic value.
        ec.write_host_reg(ec_reg::RAMFAN_FACTORY_MAGIC_0, 0xFD, 1_300)
            .unwrap();
        ec.write_host_reg(ec_reg::RAMFAN_FACTORY_TRIGGER, 2, 1_400)
            .unwrap();
        ec.write_host_reg(ec_reg::RAMFAN_FACTORY_MAGIC_0, 180, 1_500)
            .unwrap();

        // Subsequent magic writes without a fresh trigger must NOT fire a stale reload.
        ec.write_host_reg(ec_reg::RAMFAN_FACTORY_MAGIC_0, 0xFD, 1_600)
            .unwrap();
        let evs = ec
            .write_host_reg(ec_reg::RAMFAN_FACTORY_MAGIC_1, 0xC9, 1_700)
            .unwrap();
        assert_eq!(ec.read_reg(ec_reg::RAMFAN_CPU_DUTY_BASE).unwrap(), 180);
        assert_eq!(ec.observe().cpu_fan_duty_raw, 180);
        assert!(evs.is_empty());
    }

    #[test]
    fn latched_ramfan_factory_reload_trigger_first_order_succeeds_without_corrupting_duty() {
        let mut ec = Tier1EcModel::new();
        let mut custom = RamFanTable::default();
        custom.cpu.duty_raw[0] = 66;
        custom.gpu.duty_raw[15] = 190;
        ec.write_ramfan_table_internal(&custom)
            .expect("write table");
        ec.write_host_reg(ec_reg::AP_OEM_6, ec_bits::RAMFAN_LATCH_BIT, 200)
            .expect("latch ramfan");

        // Trigger-first order while latched: 0x0F5F = 1 before 0x0F5D / 0x0F5E.
        ec.write_host_reg(ec_reg::RAMFAN_FACTORY_TRIGGER, 1, 300)
            .expect("trigger first while latched must stage without UnsafeHighTempFanDuty");
        assert_eq!(ec.ramfan_table.gpu.duty_raw[15], 190);

        ec.write_host_reg(ec_reg::RAMFAN_FACTORY_MAGIC_0, 0xFD, 400)
            .expect("magic 0");
        ec.write_host_reg(ec_reg::RAMFAN_FACTORY_MAGIC_1, 0xC9, 500)
            .expect("magic 1 completes reload");
        assert_eq!(ec.ramfan_table, RamFanTable::default());
    }

    #[test]
    fn aborted_ramfan_factory_handshake_does_not_retrigger_from_stale_xram() {
        let mut ec = Tier1EcModel::new();
        let mut custom = RamFanTable::default();
        custom.cpu.duty_raw[0] = 77;
        ec.write_ramfan_table_internal(&custom)
            .expect("write table");

        // Unlatched trigger write sets XRAM[0x0F5F] = 2 and stages pending_ramfan_trigger.
        ec.write_host_reg(ec_reg::RAMFAN_FACTORY_TRIGGER, 2, 200)
            .expect("stage trigger");
        // Aborting write to 0x0F5D clears pending_ramfan_trigger.
        ec.write_host_reg(ec_reg::RAMFAN_FACTORY_MAGIC_0, 0x00, 300)
            .expect("abort magic 0");
        // Subsequent magic bytes without a fresh trigger must NOT reload from stale XRAM[0x0F5F].
        ec.write_host_reg(ec_reg::RAMFAN_FACTORY_MAGIC_0, 0xFD, 400)
            .expect("magic 0");
        ec.write_host_reg(ec_reg::RAMFAN_FACTORY_MAGIC_1, 0xC9, 500)
            .expect("magic 1");
        assert_eq!(ec.ramfan_table.cpu.duty_raw[0], 77);
    }

    #[test]
    fn ramfan_factory_handshake_aborted_clears_all_three_latches() {
        let mut ec = Tier1EcModel::new();
        // Stage magic 0 and magic 1, then abort with an unrelated RamFan table write.
        ec.write_host_reg(ec_reg::RAMFAN_FACTORY_MAGIC_0, 0xFD, 1_000)
            .unwrap();
        ec.write_host_reg(ec_reg::RAMFAN_FACTORY_MAGIC_1, 0xC9, 2_000)
            .unwrap();
        ec.write_host_reg(ec_reg::RAMFAN_CPU_UP_BASE, 55, 3_000)
            .unwrap();
        // Writing trigger 1 now must NOT complete a stale factory reload.
        assert_eq!(ec.read_reg_unchecked(ec_reg::RAMFAN_CPU_UP_BASE), 55);
        ec.write_host_reg(ec_reg::RAMFAN_FACTORY_TRIGGER, 1, 4_000)
            .unwrap();
        assert_eq!(ec.read_reg_unchecked(ec_reg::RAMFAN_CPU_UP_BASE), 55);
    }

    #[test]
    fn ramfan_latched_low_duty_at_0f5f_not_swallowed_when_step15_below_90c() {
        let mut ec = Tier1EcModel::new();
        // Build a valid table where GPU step 15 has up_temp_c = 85 (< 90) and an earlier step has >= 90.
        let mut table = RamFanTable::default();
        // Build a valid 16-step GPU table with up_temp_c[15] = 85 (< 90).
        for i in 0..16 {
            table.gpu.up_temp_c[i] = 40 + (i as u8) * 3;
            table.gpu.down_temp_c[i] = 35 + (i as u8) * 3;
            table.gpu.duty_raw[i] = 40 + (i as u8) * 6;
        }
        ec.write_ramfan_table_internal(&table).unwrap();
        ec.write_host_reg(ec_reg::AP_OEM_6, ec_bits::RAMFAN_LATCH_BIT, 2_000)
            .unwrap();
        // Writing duty = 5 to 0x0F5F with no magic pending and active up_temp_c[15] = 85 (< 90)
        // must NOT be silently swallowed as a factory trigger: SAFE-HW-003 rejects effective
        // duty 5 (< 60 raw / 30%) at 90 C.
        let err = ec
            .write_host_reg(ec_reg::RAMFAN_FACTORY_TRIGGER, 5, 3_000)
            .expect_err("SAFE-HW-003 must reject effective duty < 60 at 90 C");
        assert!(matches!(
            err,
            EcModelError::UnsafeHighTempFanDuty {
                step: 15,
                temp_c: 90,
                raw_duty: 5,
                min_duty: 60
            }
        ));
        // A SAFE-HW-003-compliant duty write to 0x0F5F persists and emits an event.
        let events = ec
            .write_host_reg(ec_reg::RAMFAN_FACTORY_TRIGGER, 64, 4_000)
            .unwrap();
        assert_eq!(ec.read_reg_unchecked(ec_reg::RAMFAN_FACTORY_TRIGGER), 64);
        assert!(!events.is_empty());
    }

    #[test]
    fn tier1_charge_start_07d0_validation_and_tier0_hysteresis_parity() {
        let mut t0 = Tier0EcModel::new();
        let mut t1 = Tier1EcModel::new();

        // Orphaned start > 0 with end == 0 must fail closed on Tier 1 just like Tier 0.
        assert!(t1
            .write_host_reg(ec_reg::CHARGE_LIMIT_DOWN, 50, 1_000)
            .is_err());
        assert!(t1
            .write_host_reg(ec_reg::CHARGE_LIMIT_DOWN, 19, 1_000)
            .is_err());
        assert!(t1
            .write_host_reg(ec_reg::CHARGE_LIMIT_DOWN, 96, 1_000)
            .is_err());

        // Set 0x07B9 = 80%, then verify SAFE-HW-008 >= 5% hysteresis on 0x07D0.
        t0.set_charge_end_threshold(80).unwrap();
        t1.write_host_reg(ec_reg::CHARGE_CTRL, 80, 2_000).unwrap();
        assert!(t1
            .write_host_reg(ec_reg::CHARGE_LIMIT_DOWN, 80, 2_100)
            .is_err());
        assert!(t1
            .write_host_reg(ec_reg::CHARGE_LIMIT_DOWN, 76, 2_200)
            .is_err());
        t0.set_charge_start_threshold(75).unwrap();
        t1.write_host_reg(ec_reg::CHARGE_LIMIT_DOWN, 75, 2_300)
            .unwrap();
        assert_eq!(t0.observe(), t1.observe());

        // Lower 0x07D0 to 60%; lowering 0x07B9 below start + 5% (64, 60, 0) must fail closed.
        t0.set_charge_start_threshold(60).unwrap();
        t1.write_host_reg(ec_reg::CHARGE_LIMIT_DOWN, 60, 2_400)
            .unwrap();
        assert!(t1.write_host_reg(ec_reg::CHARGE_CTRL, 64, 2_500).is_err());
        assert!(t1.write_host_reg(ec_reg::CHARGE_CTRL, 60, 2_600).is_err());
        assert!(t1.write_host_reg(ec_reg::CHARGE_CTRL, 0, 2_700).is_err());
        assert_eq!(t0.observe(), t1.observe());

        // Verify Tier 0 vs Tier 1 observe() parity across the 60%..80% hysteresis band.
        for soc in [55u8, 70, 80, 70, 61, 60, 75, 80] {
            t0.set_battery_soc(soc);
            t1.set_ec_battery_soc(soc);
            assert_eq!(t0.observe(), t1.observe(), "parity mismatch at SoC={soc}%");
        }

        // Disabling 0x07D0 = 0 restores direct 0x07B9 threshold check.
        t0.set_charge_start_threshold(0).unwrap();
        t1.write_host_reg(ec_reg::CHARGE_LIMIT_DOWN, 0, 3_000)
            .unwrap();
        t0.set_battery_soc(79);
        t1.set_ec_battery_soc(79);
        assert_eq!(t0.observe(), t1.observe());
        assert!(!t1.observe().charging.limit_reached);
    }

    #[test]
    fn tier1_rc_a3_09_write_fan_table_skipping_down0_latches_and_steps_cleanly() {
        let mut ec = Tier1EcModel::new();
        // Default EC XRAM seeds DownT[0] (0x0F10 / 0x0F40) = 36 C.
        assert_eq!(ec.read_reg_unchecked(ec_reg::RAMFAN_CPU_DOWN_BASE), 36);
        assert_eq!(ec.read_reg_unchecked(ec_reg::RAMFAN_GPU_DOWN_BASE), 36);

        // Simulate production `write_fan_table` writing an `encode_fan_table` shifted curve
        // (including a 0 C floor point) while intentionally skipping DownT[0] (index 0).
        let up: [u8; 16] = [
            0, 50, 70, 80, 90, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        ];
        let down: [u8; 16] = [
            0xFF, 0, 46, 66, 76, 86, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        ];
        let duty: [u8; 16] = [
            20, 40, 80, 120, 170, 170, 170, 170, 170, 170, 170, 170, 170, 170, 170, 170,
        ];

        for (up_base, down_base, duty_base) in [
            (
                ec_reg::RAMFAN_CPU_UP_BASE,
                ec_reg::RAMFAN_CPU_DOWN_BASE,
                ec_reg::RAMFAN_CPU_DUTY_BASE,
            ),
            (
                ec_reg::RAMFAN_GPU_UP_BASE,
                ec_reg::RAMFAN_GPU_DOWN_BASE,
                ec_reg::RAMFAN_GPU_DUTY_BASE,
            ),
        ] {
            for i in 0u16..16 {
                ec.write_host_reg(up_base + i, up[usize::from(i)], 1_000)
                    .unwrap();
                if i > 0 {
                    ec.write_host_reg(down_base + i, down[usize::from(i)], 1_000)
                        .unwrap();
                }
                ec.write_host_reg(duty_base + i, duty[usize::from(i)], 1_000)
                    .unwrap();
            }
        }

        // DownT[0] remains untouched at 36 C.
        assert_eq!(ec.read_reg_unchecked(ec_reg::RAMFAN_CPU_DOWN_BASE), 36);
        assert_eq!(ec.read_reg_unchecked(ec_reg::RAMFAN_GPU_DOWN_BASE), 36);

        // Enable split CPU/GPU tables (`0x07C5 BIT(7)`) as `apply_curve_with_ec_lock` does.
        ec.write_host_reg(ec_reg::OEM_BYTE5, ec_bits::SPLIT_TABLES_BIT, 1_500)
            .unwrap();

        // Latching 0x07C6 BIT(2) must succeed and evaluate the shifted curve cleanly.
        ec.write_host_reg(ec_reg::AP_OEM_6, ec_bits::RAMFAN_LATCH_BIT, 2_000)
            .expect("shifted RamFan 1.5 curve with untouched DownT[0] must latch");
        assert_eq!(ec.observe().fan_mode, EcFanControlMode::RamFan15);

        ec.step_thermal(3_000, 80, 90).unwrap();
        assert_eq!(ec.observe().cpu_fan_duty_raw, 120);
        assert_eq!(ec.observe().gpu_fan_duty_raw, 170);

        // Hysteresis drop check: GPU stays at step 4 (170) at 87 C, drops to step 3 (120) at 86 C.
        ec.step_thermal(4_000, 80, 87).unwrap();
        assert_eq!(ec.observe().gpu_fan_duty_raw, 170);
        ec.step_thermal(5_000, 80, 86).unwrap();
        assert_eq!(ec.observe().gpu_fan_duty_raw, 120);
    }

    #[test]
    fn tier1_write_host_reg_value_bounds_match_kernel_validation() {
        let mut ec = Tier1EcModel::new();
        let mut t = 1_000u64;
        let mut next_ts = || {
            t += 100;
            t
        };

        // 0x0744 cTGP watts: 0xFF rejected, valid accepted.
        assert_eq!(
            ec.write_host_reg(ec_reg::CTGP_WATTS, 0xFF, next_ts()),
            Err(EcModelError::InvalidRegisterValue {
                addr: ec_reg::CTGP_WATTS,
                value: 0xFF,
            })
        );
        assert!(ec.write_host_reg(ec_reg::CTGP_WATTS, 25, next_ts()).is_ok());

        // 0x0746 Dynamic Boost max TGP: > 100 rejected, 100 accepted.
        assert_eq!(
            ec.write_host_reg(ec_reg::DB_MAX_TGP, 101, next_ts()),
            Err(EcModelError::InvalidRegisterValue {
                addr: ec_reg::DB_MAX_TGP,
                value: 101,
            })
        );
        assert!(ec
            .write_host_reg(ec_reg::DB_MAX_TGP, 100, next_ts())
            .is_ok());

        // 0x0783..=0x0785 PL1/PL2/PL4: 0 and 0xFF rejected, valid accepted.
        for addr in ec_reg::PL1_WATTS..=ec_reg::PL4_WATTS {
            for bad in [0u8, 0xFFu8] {
                assert_eq!(
                    ec.write_host_reg(addr, bad, next_ts()),
                    Err(EcModelError::InvalidRegisterValue { addr, value: bad })
                );
            }
            assert!(ec.write_host_reg(addr, 65, next_ts()).is_ok());
        }

        // 0x0786 TCC/fan default: (val & 0x7F) in 41..=79 or > 120 rejected; 0..=40 & 80..=120 accepted.
        for bad in [41u8, 79u8, 121u8, 0x80 | 41, 0x80 | 121] {
            assert_eq!(
                ec.write_host_reg(ec_reg::TCC_FAN_DEFAULT, bad, next_ts()),
                Err(EcModelError::InvalidRegisterValue {
                    addr: ec_reg::TCC_FAN_DEFAULT,
                    value: bad,
                })
            );
        }
        for ok in [0u8, 15u8, 40u8, 80u8, 120u8, 0x80 | 15, 0x80 | 100] {
            assert!(ec
                .write_host_reg(ec_reg::TCC_FAN_DEFAULT, ok, next_ts())
                .is_ok());
        }

        // 0x07F6 storage drain target: > 100 rejected, 0 and 100 accepted.
        assert_eq!(
            ec.write_host_reg(ec_reg::STORAGE_DRAIN_TARGET, 101, next_ts()),
            Err(EcModelError::InvalidRegisterValue {
                addr: ec_reg::STORAGE_DRAIN_TARGET,
                value: 101,
            })
        );
        assert!(ec
            .write_host_reg(ec_reg::STORAGE_DRAIN_TARGET, 0, next_ts())
            .is_ok());
        assert!(ec
            .write_host_reg(ec_reg::STORAGE_DRAIN_TARGET, 100, next_ts())
            .is_ok());
    }

    #[test]
    fn tier1_legacy_direct_pwm_registers_work_and_enforce_bounds() {
        let mut ec = Tier1EcModel::new();
        assert_eq!(ec.read_reg(ec_reg::LEGACY_PWM_CPU), Ok(0));
        assert_eq!(ec.read_reg(ec_reg::LEGACY_PWM_GPU), Ok(0));

        let evs = ec
            .write_host_reg(ec_reg::LEGACY_PWM_CPU, 120, 1_000)
            .unwrap();
        assert_eq!(evs.len(), 1);
        assert_eq!(ec.read_reg(ec_reg::LEGACY_PWM_CPU), Ok(120));

        let evs = ec
            .write_host_reg(ec_reg::LEGACY_PWM_GPU, 200, 1_100)
            .unwrap();
        assert_eq!(evs.len(), 1);
        assert_eq!(ec.read_reg(ec_reg::LEGACY_PWM_GPU), Ok(200));
        assert_eq!(ec.observe().cpu_fan_duty_raw, 120);
        assert_eq!(ec.observe().gpu_fan_duty_raw, 200);

        // Out-of-bounds (> 200) must fail without modifying the stored register value.
        assert_eq!(
            ec.write_host_reg(ec_reg::LEGACY_PWM_CPU, 201, 1_200),
            Err(EcModelError::FanDutyOutOfRange {
                raw_duty: 201,
                max_duty: EC_FAN_DUTY_MAX_RAW,
            })
        );
        assert_eq!(ec.read_reg(ec_reg::LEGACY_PWM_CPU), Ok(120));
        assert_eq!(
            ec.write_host_reg(ec_reg::LEGACY_PWM_GPU, 255, 1_300),
            Err(EcModelError::FanDutyOutOfRange {
                raw_duty: 255,
                max_duty: EC_FAN_DUTY_MAX_RAW,
            })
        );
        assert_eq!(ec.read_reg(ec_reg::LEGACY_PWM_GPU), Ok(200));

        // During autonomous thermal override, writes to 0x1804 cannot lower fan duty.
        ec.step_thermal(2_000, 97, 72).unwrap();
        assert!(ec.observe().thermal_override_active);
        let _ = ec
            .write_host_reg(ec_reg::LEGACY_PWM_CPU, 40, 2_100)
            .unwrap();
        assert_eq!(ec.read_reg(ec_reg::LEGACY_PWM_CPU), Ok(EC_FAN_DUTY_MAX_RAW));
        assert_eq!(ec.observe().cpu_fan_duty_raw, EC_FAN_DUTY_MAX_RAW);
    }
}
