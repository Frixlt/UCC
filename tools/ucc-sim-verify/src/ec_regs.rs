// SPDX-License-Identifier: GPL-3.0-or-later
//! Uniwill EC register and GPU power validation model (Phase 0a-Clock / Phase 1).
//!
//! Enforces hardware safety invariants for:
//! - `0x07A6`: Battery charge mode (mask `0x30`, preserving `BIT(3)` touchpad LED and other bits)
//! - `0x07B9`: Charge end threshold (`0 | 20..=100`, never writing back `BIT(7)` status flag)
//! - `0x07D0`: Charge start threshold (`0 | 20..=95`, active `end > 0` and `end >= start + 5` per `SAFE-HW-008`)
//! - `0x07C5`: OEM Byte 5 (`BIT(4)` hardware thermal-disable strictly forbidden)
//! - `0x0743`: cTGP / Dynamic Boost control (`BIT(2)` = `0x04` for cTGP-only, never `0x05`)
//! - `PWBT`: NVIDIA NPCF Base TGP in `1/8 W` units (`0..=2400`, i.e. `0..=300 W`)
//! - `PWDB`: NVIDIA NPCF Dynamic Boost in `1/8 W` units (`0..=800`, i.e. `0..=100 W`)
//! - `PWUP`: Power/performance profile index (`0..=7`)

/// EC register addresses.
pub mod reg {
    pub const CTGP_DB_CTRL: u16 = 0x0743;
    pub const BATTERY_CHARGE_MODE: u16 = 0x07A6;
    pub const CHARGE_END_THRESHOLD: u16 = 0x07B9;
    pub const CHARGE_START_THRESHOLD: u16 = 0x07D0;
    pub const OEM_BYTE5: u16 = 0x07C5;
}

/// Bitmask constants for validated EC registers.
pub mod mask {
    /// `0x07A6` BITS(5:4): battery charge mode (`0x00`, `0x10`, `0x20`).
    /// Must NEVER include `BIT(3)` (`0x08`), which is the touchpad LED state.
    pub const CHARGE_MODE_07A6: u8 = 0x30;
    /// `0x07A6` BIT(3): touchpad indicator bit that must be preserved across RMW.
    pub const TOUCHPAD_LED_07A6: u8 = 0x08;
    /// `0x07B9` BIT(7): read-only `CHARGE_CTRL_REACHED` status bit.
    pub const CHARGE_CTRL_REACHED_BIT7: u8 = 0x80;
    /// `0x07C5` BIT(4): EC hardware thermal-protection disable bit (FORBIDDEN).
    pub const THERMAL_DISABLE_07C5_BIT4: u8 = 0x10;
    /// `0x0743` BIT(0): Dynamic Boost apply trigger.
    pub const DB_APPLY_BIT0: u8 = 0x01;
    /// `0x0743` BIT(1): Dynamic Boost enable flag.
    pub const DB_ENABLE_BIT1: u8 = 0x02;
    /// `0x0743` BIT(2): cTGP software override latch.
    pub const CTGP_LATCH_BIT2: u8 = 0x04;
    /// Valid bits in `0x0743` (`BITS(2:0)`).
    pub const CTGP_DB_VALID_BITS: u8 = 0x07;
}

/// Scaling and range limits for GPU power & profile controls.
pub mod limits {
    pub const CHARGE_END_MIN_NONZERO: u8 = 20;
    pub const CHARGE_END_MAX: u8 = 100;
    pub const CHARGE_START_MIN_NONZERO: u8 = 20;
    pub const CHARGE_START_MAX: u8 = 95;
    /// Minimum hysteresis gap between active `0x07D0` start and `0x07B9` end thresholds (`SAFE-HW-008`).
    pub const CHARGE_MIN_HYSTERESIS_PCT: u8 = 5;
    /// `300 W * 8 = 2400` in `1/8 W` units.
    pub const PWBT_MAX_EIGHTH_WATTS: u16 = 2400;
    /// `100 W * 8 = 800` in `1/8 W` units.
    pub const PWDB_MAX_EIGHTH_WATTS: u16 = 800;
    /// `PWUP` discrete power profile index `0..=7`.
    pub const PWUP_MAX_INDEX: u8 = 7;
}

/// Battery charge mode encoded into `0x07A6` (`BITS(5:4)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChargeMode07A6 {
    HighCapacity = 0x00,
    Balanced = 0x10,
    Stationary = 0x20,
}

impl ChargeMode07A6 {
    #[must_use]
    pub const fn bits(self) -> u8 {
        self as u8
    }

    #[must_use]
    pub const fn from_index(idx: u8) -> Self {
        match idx % 3 {
            0 => Self::HighCapacity,
            1 => Self::Balanced,
            _ => Self::Stationary,
        }
    }
}

/// Validation errors for EC registers and GPU power commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EcValidationError {
    /// Write to `0x07A6` modified bits outside mask `0x30` or used reserved `0x30`.
    InvalidChargeMode07A6 { old: u8, new: u8 },
    /// `0x07B9` charge end threshold not in `0 | 20..=100` or attempted to set `BIT(7)`.
    InvalidChargeEnd07B9(u8),
    /// `0x07D0` charge start threshold not in `0 | 20..=95`.
    InvalidChargeStart07D0(u8),
    /// Charge start/end pair violated `SAFE-HW-008`: whenever `start > 0`, `end` must be non-zero
    /// and satisfy `end >= start + 5` (`CHARGE_MIN_HYSTERESIS_PCT`).
    InvalidChargeThresholdPair { start: u8, end: u8 },
    /// Attempted to set `0x07C5 BIT(4)` (hardware thermal protection disable).
    ThermalDisableForbidden(u8),
    /// Invalid `0x0743` cTGP/DB control write (e.g. reserved bits or `0x05` on cTGP-only).
    InvalidCtgpDb0743(u8),
    /// `PWBT` value exceeded `0..=2400` (`1/8 W`).
    PwbtOutOfRange(u16),
    /// `PWDB` value exceeded `0..=800` (`1/8 W`).
    PwdbOutOfRange(u16),
    /// `PWUP` value exceeded `0..=7`.
    PwupOutOfRange(u8),
}

/// Performs a safe RMW on `0x07A6` using mask `0x30`, preserving all other bits.
#[must_use]
pub const fn rmw_charge_mode_07a6(current_reg: u8, mode: ChargeMode07A6) -> u8 {
    (current_reg & !mask::CHARGE_MODE_07A6) | (mode.bits() & mask::CHARGE_MODE_07A6)
}

/// Validates a proposed transition `(old -> new)` on register `0x07A6`.
pub const fn validate_charge_mode_07a6_transition(
    old: u8,
    new: u8,
) -> Result<u8, EcValidationError> {
    let changed_outside_mask = (old ^ new) & !mask::CHARGE_MODE_07A6;
    let mode_bits = new & mask::CHARGE_MODE_07A6;
    if changed_outside_mask != 0 || mode_bits == 0x30 {
        return Err(EcValidationError::InvalidChargeMode07A6 { old, new });
    }
    Ok(new)
}

/// Validates a raw byte write to `0x07B9` (`0 | 20..=100`, with `BIT(7)` strictly 0).
pub const fn validate_charge_end_07b9(raw_value: u8) -> Result<u8, EcValidationError> {
    if (raw_value & mask::CHARGE_CTRL_REACHED_BIT7) != 0 {
        return Err(EcValidationError::InvalidChargeEnd07B9(raw_value));
    }
    if raw_value == 0
        || (raw_value >= limits::CHARGE_END_MIN_NONZERO && raw_value <= limits::CHARGE_END_MAX)
    {
        Ok(raw_value)
    } else {
        Err(EcValidationError::InvalidChargeEnd07B9(raw_value))
    }
}

/// Validates a raw byte write to `0x07D0` (`0 | 20..=95`).
pub const fn validate_charge_start_07d0(raw_value: u8) -> Result<u8, EcValidationError> {
    if raw_value == 0
        || (raw_value >= limits::CHARGE_START_MIN_NONZERO && raw_value <= limits::CHARGE_START_MAX)
    {
        Ok(raw_value)
    } else {
        Err(EcValidationError::InvalidChargeStart07D0(raw_value))
    }
}

/// Validates a `(start, end)` charge threshold pair (`0x07D0` / `0x07B9`),
/// enforcing individual bounds, rejecting orphaned `(start > 0, end == 0)`, and requiring
/// `end >= start + CHARGE_MIN_HYSTERESIS_PCT` (`5%`, `SAFE-HW-008`) whenever `start > 0`.
pub const fn validate_charge_thresholds_pair(
    start: u8,
    end: u8,
) -> Result<(u8, u8), EcValidationError> {
    if let Err(e) = validate_charge_start_07d0(start) {
        return Err(e);
    }
    if let Err(e) = validate_charge_end_07b9(end) {
        return Err(e);
    }
    if start > 0 && (end == 0 || end < start.saturating_add(limits::CHARGE_MIN_HYSTERESIS_PCT)) {
        return Err(EcValidationError::InvalidChargeThresholdPair { start, end });
    }
    Ok((start, end))
}

/// Validates a write to `0x07C5`: `BIT(4)` (hardware thermal disable) must NEVER be set.
pub const fn validate_oem_byte5_07c5(new_value: u8) -> Result<u8, EcValidationError> {
    if (new_value & mask::THERMAL_DISABLE_07C5_BIT4) != 0 {
        return Err(EcValidationError::ThermalDisableForbidden(new_value));
    }
    Ok(new_value)
}

/// Computes `0x0743` RMW value for cTGP-only latch (updates ONLY `BIT(2)` = `0x04`,
/// preserving existing `BITS(7:3)` and `BIT(0)`/`BIT(1)` Dynamic Boost state, matching production backends).
#[must_use]
pub const fn rmw_ctgp_only_0743(current_reg: u8, enable: bool) -> u8 {
    if enable {
        current_reg | mask::CTGP_LATCH_BIT2
    } else {
        current_reg & !mask::CTGP_LATCH_BIT2
    }
}

/// Computes `0x0743` RMW value for Dynamic Boost update (`BIT(0)` apply trigger + `BIT(1)` enable),
/// preserving `BITS(7:3)` and `BIT(2)` matching production backends.
#[must_use]
pub const fn rmw_dynamic_boost_0743(current_reg: u8, enable_db: bool) -> u8 {
    if enable_db {
        current_reg | mask::DB_APPLY_BIT0 | mask::DB_ENABLE_BIT1
    } else {
        (current_reg | mask::DB_APPLY_BIT0) & !mask::DB_ENABLE_BIT1
    }
}

/// Validates a `0x0743` write for cTGP-only mode: upper bits `BITS(7:3)` and Dynamic Boost bits
/// (`BIT(0)`, `BIT(1)`) must be preserved unchanged across a cTGP-only RMW (catches `0x00 -> 0x05`
/// `BUG-03` while permitting `0x03 -> 0x07` and preserving existing `BITS(7:3)`).
pub const fn validate_ctgp_only_0743(old: u8, new: u8) -> Result<u8, EcValidationError> {
    if ((old ^ new) & !mask::CTGP_LATCH_BIT2) != 0 {
        return Err(EcValidationError::InvalidCtgpDb0743(new));
    }
    Ok(new)
}

/// Validates a `0x0743` write for general cTGP/DB register semantics:
/// upper reserved bits `BITS(7:3)` must be preserved unchanged from `old` to `new`.
pub const fn validate_ctgp_db_0743(old: u8, new: u8) -> Result<u8, EcValidationError> {
    if ((old ^ new) & !mask::CTGP_DB_VALID_BITS) != 0 {
        return Err(EcValidationError::InvalidCtgpDb0743(new));
    }
    Ok(new)
}

/// Validates `PWBT` (Base TGP) in `1/8 W` units (`0..=2400`).
pub const fn validate_pwbt_eighth_watts(eighth_watts: u16) -> Result<u16, EcValidationError> {
    if eighth_watts <= limits::PWBT_MAX_EIGHTH_WATTS {
        Ok(eighth_watts)
    } else {
        Err(EcValidationError::PwbtOutOfRange(eighth_watts))
    }
}

/// Validates `PWDB` (Dynamic Boost) in `1/8 W` units (`0..=800`).
pub const fn validate_pwdb_eighth_watts(eighth_watts: u16) -> Result<u16, EcValidationError> {
    if eighth_watts <= limits::PWDB_MAX_EIGHTH_WATTS {
        Ok(eighth_watts)
    } else {
        Err(EcValidationError::PwdbOutOfRange(eighth_watts))
    }
}

/// Validates `PWUP` power profile index (`0..=7`).
pub const fn validate_pwup(index: u8) -> Result<u8, EcValidationError> {
    if index <= limits::PWUP_MAX_INDEX {
        Ok(index)
    } else {
        Err(EcValidationError::PwupOutOfRange(index))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_ctgp_db_0743_preserves_upper_bits_and_rejects_clobber() {
        assert_eq!(validate_ctgp_db_0743(0xA0, 0xA7), Ok(0xA7));
        assert_eq!(validate_ctgp_db_0743(0xF8, 0xFB), Ok(0xFB));
        assert_eq!(
            validate_ctgp_db_0743(0xA0, 0x20),
            Err(EcValidationError::InvalidCtgpDb0743(0x20))
        );
        assert_eq!(
            validate_ctgp_db_0743(0x00, 0x08),
            Err(EcValidationError::InvalidCtgpDb0743(0x08))
        );
    }

    #[test]
    fn validate_charge_thresholds_pair_enforces_orphaned_start_and_hysteresis() {
        assert_eq!(validate_charge_thresholds_pair(0, 0), Ok((0, 0)));
        assert_eq!(validate_charge_thresholds_pair(0, 80), Ok((0, 80)));
        assert_eq!(validate_charge_thresholds_pair(75, 80), Ok((75, 80)));
        assert_eq!(validate_charge_thresholds_pair(95, 100), Ok((95, 100)));
        // Orphaned start > 0 with end == 0 must be rejected.
        assert_eq!(
            validate_charge_thresholds_pair(50, 0),
            Err(EcValidationError::InvalidChargeThresholdPair { start: 50, end: 0 })
        );
        // Hysteresis < 5% (SAFE-HW-008) must be rejected.
        assert_eq!(
            validate_charge_thresholds_pair(76, 80),
            Err(EcValidationError::InvalidChargeThresholdPair { start: 76, end: 80 })
        );
        assert_eq!(
            validate_charge_thresholds_pair(95, 99),
            Err(EcValidationError::InvalidChargeThresholdPair { start: 95, end: 99 })
        );
    }
}
