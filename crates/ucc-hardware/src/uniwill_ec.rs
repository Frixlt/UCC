// SPDX-License-Identifier: GPL-3.0-or-later
//! Canonical Uniwill EC register addresses, bitmasks, and masked RMW helpers shared across
//! Linux `/dev/uwcc` (`uwcc::mod`, `uwcc::ramfan`) and Windows `wmiacpi.sys` (`windows_wmi`).

use crate::platform::PlatformError;

/// Canonical Uniwill EC register map shared by Linux and Windows backends.
pub mod reg {
    pub const FAN_MANUAL_MODE: u16 = 0x0751;
    pub const FAN_MANUAL_MODE_BIT: u8 = 1 << 7;
    pub const FAN_BOOST: u16 = 0x0751;
    pub const FAN_BOOST_BIT: u8 = 1 << 6;
    pub const CPU_FAN_DUTY: u16 = 0x1804;
    pub const GPU_FAN_DUTY: u16 = 0x1809;
    pub const CPU_TEMP_C: u16 = 0x043E;
    pub const GPU_TEMP_C: u16 = 0x044F;
    pub const PERF_MODE: u16 = 0x0752;
    pub const AP_OEM: u16 = 0x0741;
    pub const AP_OEM_ENABLE_MANUAL_CTRL_BIT: u8 = 1 << 0;
    pub const CUSTOM_MODE_ENABLE: u16 = 0x0727;
    pub const CUSTOM_MODE_CUME_BIT: u8 = 1 << 6;
    pub const CUSTOM_MODE_PL4D_BIT: u8 = 1 << 7;
    pub const PL1_WATTS: u16 = 0x0783;
    pub const PL2_WATTS: u16 = 0x0784;
    pub const PL4_WATTS: u16 = 0x0785;
    pub const CTGP_DB_CTRL: u16 = 0x0743;
    pub const CTGP_DB_GENERAL_ENABLE_BIT: u8 = 1 << 0;
    pub const CTGP_DB_DB_ENABLE_BIT: u8 = 1 << 1;
    pub const CTGP_DB_CTGP_ENABLE_BIT: u8 = 1 << 2;
    pub const CTGP_OFFSET_WATTS: u16 = 0x0744;
    pub const DB_TPP_TARGET: u16 = 0x0745;
    pub const DYNAMIC_BOOST_WATTS: u16 = 0x0746;
    pub const FN_LOCK: u16 = 0x074E;
    pub const FN_LOCK_BIT: u8 = 1 << 4;
    pub const WEBCAM_SWITCH: u16 = 0x0761;
    pub const LIGHTBAR_POWER: u16 = 0x0748;
    pub const LIGHTBAR_APP_EXISTS_BIT: u8 = 1 << 0;
    pub const LIGHTBAR_S0_OFF_BIT: u8 = 1 << 2;
    pub const CHARGE_START_THRESHOLD: u16 = 0x07D0;
    pub const CHARGE_END_THRESHOLD: u16 = 0x07B9;
    pub const CHARGE_END_MASK: u8 = 0x7F;
}

/// Maps logical TDP channel index (`0 = PL1`, `1 = PL2`, `2 = PL4`) to its Uniwill EC address.
#[inline]
pub(crate) fn tdp_reg(idx: usize) -> Result<u16, PlatformError> {
    match idx {
        0 => Ok(reg::PL1_WATTS),
        1 => Ok(reg::PL2_WATTS),
        2 => Ok(reg::PL4_WATTS),
        _ => Err(PlatformError::InvalidArgument("Invalid TDP channel index")),
    }
}

/// Performs a masked read-modify-write on an EC byte, skipping the write when unchanged.
///
/// Computes `(prev & !clear_mask) | set_mask` and returns the previous byte `prev`.
#[inline]
pub(crate) fn rmw_ec_byte<R, W>(
    read: R,
    write: W,
    addr: u16,
    set_mask: u8,
    clear_mask: u8,
) -> Result<u8, PlatformError>
where
    R: FnOnce(u16) -> Result<u8, PlatformError>,
    W: FnOnce(u16, u8) -> Result<(), PlatformError>,
{
    let prev = read(addr)?;
    // Reject 0xFF (unmapped EC register / transient bus-fault sentinel) fail-closed so a
    // bit-clear RMW never writes back `0xFF & !clear_mask` and asserts reserved/control bits.
    if prev == u8::MAX {
        return Err(PlatformError::Unavailable);
    }
    let next = (prev & !clear_mask) | set_mask;
    if next != prev {
        write(addr, next)?;
    }
    Ok(prev)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rc043_rmw_ec_byte_rejects_0xff_without_writing() {
        let mut wrote = false;
        let res = rmw_ec_byte(
            |_| Ok(u8::MAX),
            |_, _| {
                wrote = true;
                Ok(())
            },
            0x07C6,
            0,
            0x04,
        );
        assert!(matches!(res, Err(PlatformError::Unavailable)));
        assert!(
            !wrote,
            "rmw_ec_byte must never write back on 0xFF bus-fault read"
        );
    }
}
