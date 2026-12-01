// SPDX-License-Identifier: GPL-2.0-only
//! Strict `no_std` EC/SMRW/PWUP address, bounds, and permission validation.
//!
//! Shared between the `uwcc-rs` kernel module and host-side unit tests.

/// Maximum payload length for `UWCC_IOC_SMRW` (matches `UWCC_SMRW_MAX_LEN`).
pub(crate) const UWCC_SMRW_MAX_LEN: u16 = 64;

/// Maximum addressable byte size of the Uniwill SMRW factory limits table (8-bit REOF offset).
pub(crate) const UWCC_SMRW_TABLE_LIMIT: u16 = 0x0100;

/// Maximum allowed `PWUP` boost level (3-bit `0x07C7 BIT(4..2)` field).
pub(crate) const UWCC_PWUP_MAX_LEVEL: u32 = 7;

/// `UWCC_IOC_GPU_POWER` op: NVIDIA NPCF Base TGP (`PWBT`).
pub(crate) const UWCC_GPU_POWER_OP_BASE_TGP: u32 = 1;

/// `UWCC_IOC_GPU_POWER` op: NVIDIA NPCF Dynamic Boost (`PWDB`).
pub(crate) const UWCC_GPU_POWER_OP_DYNAMIC_BOOST: u32 = 2;

/// Maximum permitted `PWBT` value in `1/8 W` units (`300 W * 8 = 2400`, matches `NPCF.ACBT`).
pub(crate) const UWCC_PWBT_MAX_WATTS: u32 = 2400;

/// Maximum permitted `PWDB` value in `1/8 W` units (`100 W * 8 = 800`, matches `NPCF.AMAT`).
pub(crate) const UWCC_PWDB_MAX_WATTS: u32 = 800;

/// Maximum raw PWM duty value for IT5571 hardware `DCR2`/`DCR7` (`0x1804`/`0x1809`, `CTR = 200`).
pub(crate) const UWCC_FAN_DUTY_MAX_RAW: u8 = 200;

/// Minimum valid BIOS MUX boot mode (`MXDM`).
pub(crate) const UWCC_MUX_MODE_MIN: u32 = 1;

/// Maximum valid BIOS MUX boot mode (`MXDM`).
pub(crate) const UWCC_MUX_MODE_MAX: u32 = 4;

/// Minimum readable Uniwill EC register address.
pub(crate) const EC_READ_ADDR_MIN: u16 = 0x0400;

/// Maximum readable Uniwill EC register address.
pub(crate) const EC_READ_ADDR_MAX: u16 = 0x18FF;

/// Validation error returned before any ACPI/EC call is dispatched.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum ValidationError {
    /// Register address or table offset is outside permitted bounds.
    OutOfBounds,
    /// Target EC register is read-only or not on the explicit write allowlist.
    ReadOnlyOrForbidden,
    /// Invalid buffer length (e.g. `0` or `> 64` for SMRW).
    InvalidLength,
    /// Invalid parameter value (e.g. `PWUP` enable > 1 or level > 7).
    InvalidArgument,
    /// Caller lacks write file descriptor mode or `CAP_SYS_ADMIN`.
    PermissionDenied,
}

impl ValidationError {
    /// Converts a validation error into the corresponding negative Linux errno.
    #[inline]
    pub(crate) const fn to_errno(self) -> i32 {
        match self {
            Self::OutOfBounds => -34,         // -ERANGE
            Self::ReadOnlyOrForbidden => -13, // -EACCES
            Self::InvalidLength => -22,       // -EINVAL
            Self::InvalidArgument => -22,     // -EINVAL
            Self::PermissionDenied => -1,     // -EPERM
        }
    }
}

/// Returns `true` if `addr` is within the readable Uniwill EC register space.
#[inline]
pub(crate) const fn is_valid_ec_read_addr(addr: u16) -> bool {
    addr >= EC_READ_ADDR_MIN && addr <= EC_READ_ADDR_MAX
}

/// Returns `true` if `addr` is on the explicit allowlist of safe writable EC registers.
///
/// Read-only sensor registers (`0x043E` CPU temp, `0x044F` GPU temp,
/// `0x0464`/`0x0465` and `0x046C`/`0x046D` tachometer RPM), read-only chassis
/// identity (`0x0740` `EC_ADDR_PROJECT_ID`), dangerous VRM/BIOS/OEM registers
/// (`0x0753`, `0x0762`, `0x07A4`, `0x07A5`), read-only PWM readback (`0x075B`/`0x075C`),
/// read-only capability masks (`0x0765`/`0x0766`), read-only ROMID (`0x0770..=0x077D`),
/// low firmware/BIOS registers (`< 0x0400`), and unmapped regions are strictly rejected.
#[inline]
pub(crate) const fn is_valid_ec_write_addr(addr: u16) -> bool {
    match addr {
        // Uniwill 0x1A EC activation / Custom mode init (0x0706 CUSTOM_MODE, 0x0708..=0x0709)
        0x0706 | 0x0708 | 0x0709 => true,
        // Uniwill 0x1A Custom power mode control (0x0726) & CUME enable (0x0727);
        // kernel enforces atomic RMW masks via `ec_write_mask()`.
        0x0726 | 0x0727 => true,
        // AP_OEM manual control latch (0x0741) & cTGP/DB controls (0x0743..=0x0746, incl. DB_MAX_TGP)
        0x0741 | 0x0743..=0x0746 => true,
        // Lightbar AC control & RGB registers (0x0748..=0x074B) and Fn Lock (0x074E, RMW BIT(4))
        0x0748..=0x074B | 0x074E => true,
        // Manual fan mode / perf controls (0x0751, 0x0752); excludes dangerous 0x0753 (VRM limit)
        // and read-only PWM 0x075B/0x075C
        0x0751 | 0x0752 => true,
        // USB sleep charging / trigger clear (0x0767) and lid logo RGB (0x0769..=0x076B);
        // excludes dangerous 0x0762 and read-only 0x0765/0x0766 (SUPPORT_1/2) & 0x0768 (SWITCH_STATUS)
        0x0767 | 0x0769..=0x076B => true,
        // Upstream Uniwill TDP limits (0x0783 PL1, 0x0784 PL2, 0x0785 PL4), TCC/fan default (0x0786),
        // FAN_SWITCH_SPEED (0x0787), and lid logo EC commit trigger (0x078C);
        // excludes read-only ROMID (0x0770..=0x077D)
        0x0783..=0x0787 | 0x078C => true,
        // Battery mode (0x07A6), lid logo brightness (0x07AB), OEM byte 5 (0x07C5),
        // AP_OEM_6 (0x07C6 fan curve latch), and liquid-cooler status (0x07C7);
        // excludes dangerous 0x07A4 (RO BIOS) and 0x07A5 (OEM_3)
        0x07A6 | 0x07AB | 0x07C5..=0x07C7 => true,
        // Battery charge threshold (0x07B9 CHARGE_CTRL), priority (0x07CC CHARGE_PRIO),
        // and lower charge threshold (0x07D0 CHARGE_LIMIT_DOWN)
        0x07B9 | 0x07CC | 0x07D0 => true,
        // Battery-mode lightbar control & RGB registers (0x07E2..=0x07E5) and
        // AC-replug shadow of CUME (0x07E8, RMW BIT(5) = 0x20)
        0x07E2..=0x07E5 | 0x07E8 => true,
        // RamFan 1.5 96-byte 16-point CPU/GPU curve tables + factory table handshake (0x0F5D..=0x0F5F)
        0x0F00..=0x0F5F => true,
        // Legacy Uniwill CPU/GPU fan duty registers
        0x1804 | 0x1809 => true,
        _ => false,
    }
}

/// Returns the kernel-enforced atomic RMW write bitmask for EC register `addr`.
///
/// Only bits set to `1` in the returned mask may be modified by userspace writes;
/// all `0` bits are strictly preserved via atomic read-modify-write under `uwcc_ec_lock`.
/// Returns `0x00` for addresses outside the write allowlist.
#[inline]
pub(crate) const fn ec_write_mask(addr: u16) -> u8 {
    match addr {
        // ONLY BIT(7) Custom mode + BIT(3) AC auto-boot; preserve bits 4..6 thermal protection.
        0x0726 => 0x88,
        // ONLY BIT(6) CUME; strictly preserve BIT(7) PL4D and all other bits.
        0x0727 => 0x40,
        // BIT(0) AP_EXIST, BIT(2) activation ACK, BIT(3) reactive kbd; preserve BIT(5) FAN_ABNORMAL.
        0x0741 => 0x0D,
        // ONLY BIT(2..0) cTGP/DB enable flags.
        0x0743 => 0x07,
        // ONLY BIT(4) Fn Lock.
        0x074E => 0x10,
        // ONLY BIT(7..4) (UFME/BOOST/HIGH/TBME); preserve BIT(3..0) against concurrent EC RMW.
        0x0751 => 0xF0,
        // ONLY BIT(4) USB Sleep Charging + BIT(0) WinLock trigger; preserve active EC trigger flags BIT(7,5,3,2,1).
        0x0767 => 0x11,
        // ONLY BIT(4) lid logo commit trigger; preserve BIT(7..5) level/mode and BIT(3..0) EC status flags.
        0x078C => 0x10,
        // ONLY BIT(5..4) battery charging profile (0x00/0x10/0x20); preserve BIT(6) EC inhibit,
        // BIT(3), BIT(1), and BIT(0) SCI 0xB0 trigger on N133MRO62.
        0x07A6 => 0x30,
        // BIT(7..5) lid logo brightness + BIT(0) logo exists; preserve BIT(4..1).
        0x07AB => 0xE1,
        // Allow bits 6..0 (charge threshold); BIT(7) CHARGE_CTRL_REACHED is force-cleared to 0.
        0x07B9 => 0x7F,
        // ONLY BIT(7..5) (split tables / Whisper Mode / lid logo); BIT(4) fan safety disable is
        // force-cleared to 0 and undocumented BIT(3..0) are preserved via atomic RMW.
        0x07C5 => 0xE0,
        // ONLY BIT(2) fan-curve latch + BIT(1..0) whisper level;
        // strictly preserve BIT(6) X6AR power-button and BIT(3..4).
        0x07C6 => 0x07,
        // ONLY BIT(1) LC_CONNECTED; preserve EC-published RO BIT(4..2) OC power level.
        0x07C7 => 0x02,
        // ONLY BIT(7) USB-C power priority.
        0x07CC => 0x80,
        // ONLY BIT(5) AC-replug shadow of CUME (prevents AC reconnect from dropping Custom mode).
        0x07E8 => 0x20,
        _ if is_valid_ec_write_addr(addr) => 0xFF,
        _ => 0x00,
    }
}

/// Returns the kernel-enforced bitmask of bits that MUST always be cleared to `0` on write.
///
/// Unlike preserved bits in `ec_write_mask()` (which keep their prior EC value), bits set in
/// `ec_write_clear_mask()` are unconditionally forced to `0` even if they were `1` in the
/// current EC register value:
/// - `0x07B9 BIT(7)` (`CHARGE_CTRL_REACHED`): EC status flag that MUST NEVER be written back.
/// - `0x07C5 BIT(4)` (fan thermal safety disable): MUST ALWAYS be cleared to `0` on write.
#[inline]
pub(crate) const fn ec_write_clear_mask(addr: u16) -> u8 {
    match addr {
        0x07B9 => 0x80,
        0x07C5 => 0x10,
        _ => 0x00,
    }
}

/// Pure RMW bit calculation mirroring `uwcc_acpi_ec_rmw()` in `acpi_shim.c`.
#[cfg(test)]
pub(crate) const fn apply_ec_rmw(cur: u8, write_mask: u8, force_clear_mask: u8, val: u8) -> u8 {
    ((cur & !write_mask) | (val & write_mask)) & !force_clear_mask
}

/// Validates an `UWCC_IOC_EC_READ` request.
pub(crate) const fn validate_ec_read(addr: u16, pad: u8) -> Result<(), ValidationError> {
    if pad != 0 {
        return Err(ValidationError::InvalidArgument);
    }
    if !is_valid_ec_read_addr(addr) {
        return Err(ValidationError::OutOfBounds);
    }
    Ok(())
}

/// Validates an `UWCC_IOC_EC_WRITE` request.
///
/// Enforces both file descriptor write permission (`FMODE_WRITE`) and
/// `CAP_SYS_ADMIN` before checking the explicit EC write allowlist.
pub(crate) const fn validate_ec_write(
    addr: u16,
    pad: u8,
    file_writable: bool,
    has_sys_admin: bool,
) -> Result<(), ValidationError> {
    if !file_writable || !has_sys_admin {
        return Err(ValidationError::PermissionDenied);
    }
    if pad != 0 {
        return Err(ValidationError::InvalidArgument);
    }
    if !is_valid_ec_read_addr(addr) {
        return Err(ValidationError::OutOfBounds);
    }
    if !is_valid_ec_write_addr(addr) {
        return Err(ValidationError::ReadOnlyOrForbidden);
    }
    Ok(())
}

/// Validates hardware value bounds for EC writes after address/permission checks.
///
/// Rejects raw duty values `> 200` on direct IT5571 `DCR2`/`DCR7` (`0x1804`/`0x1809`, `CTR = 200`).
pub(crate) const fn validate_ec_write_value(addr: u16, val: u8) -> Result<(), ValidationError> {
    match addr {
        0x07A6 if (val & 0x30) == 0x30 => Err(ValidationError::InvalidArgument),
        0x07B9 if (val & 0x7F) != 0 && ((val & 0x7F) < 20 || (val & 0x7F) > 100) => {
            Err(ValidationError::InvalidArgument)
        }
        0x1804 | 0x1809 if val > UWCC_FAN_DUTY_MAX_RAW => Err(ValidationError::InvalidArgument),
        _ => Ok(()),
    }
}

/// Validates an `UWCC_IOC_SMRW` table read request.
pub(crate) const fn validate_smrw(offset: u16, len: u16) -> Result<(), ValidationError> {
    if len == 0 || len > UWCC_SMRW_MAX_LEN {
        return Err(ValidationError::InvalidLength);
    }
    match offset.checked_add(len) {
        Some(end) if end <= UWCC_SMRW_TABLE_LIMIT => Ok(()),
        _ => Err(ValidationError::OutOfBounds),
    }
}

/// Validates an `UWCC_IOC_PWUP` liquid-cooler power boost request.
pub(crate) const fn validate_pwup(
    enable: u32,
    level: u32,
    file_writable: bool,
    has_sys_admin: bool,
) -> Result<(), ValidationError> {
    if !file_writable || !has_sys_admin {
        return Err(ValidationError::PermissionDenied);
    }
    if enable > 1 || level > UWCC_PWUP_MAX_LEVEL {
        return Err(ValidationError::InvalidArgument);
    }
    if (enable == 0 && level != 0) || (enable == 1 && level == 0) {
        return Err(ValidationError::InvalidArgument);
    }
    Ok(())
}

/// Validates an `UWCC_IOC_GPU_POWER` (`PWBT` / `PWDB`) request.
pub(crate) const fn validate_gpu_power(
    op: u32,
    value: u32,
    file_writable: bool,
    has_sys_admin: bool,
) -> Result<(), ValidationError> {
    if !file_writable || !has_sys_admin {
        return Err(ValidationError::PermissionDenied);
    }
    match op {
        UWCC_GPU_POWER_OP_BASE_TGP if value <= UWCC_PWBT_MAX_WATTS => Ok(()),
        UWCC_GPU_POWER_OP_DYNAMIC_BOOST if value <= UWCC_PWDB_MAX_WATTS => Ok(()),
        _ => Err(ValidationError::InvalidArgument),
    }
}

/// Validates an `UWCC_IOC_MUX_SET` (`MXDM`) request.
///
/// Requires `active_gpu == 0` so callers only request reboot-safe BIOS mode changes (`1..=4`).
pub(crate) const fn validate_mux_set(
    active_gpu: u32,
    boot_mode: u32,
    file_writable: bool,
    has_sys_admin: bool,
) -> Result<(), ValidationError> {
    if !file_writable || !has_sys_admin {
        return Err(ValidationError::PermissionDenied);
    }
    if active_gpu != 0 || boot_mode < UWCC_MUX_MODE_MIN || boot_mode > UWCC_MUX_MODE_MAX {
        return Err(ValidationError::InvalidArgument);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ec_read_bounds() {
        assert_eq!(validate_ec_read(0x043E, 0), Ok(()));
        assert_eq!(validate_ec_read(0x044F, 0), Ok(()));
        assert_eq!(validate_ec_read(0x0454, 0), Ok(()));
        assert_eq!(validate_ec_read(0x0464, 0), Ok(()));
        assert_eq!(validate_ec_read(0x047D, 0), Ok(()));
        assert_eq!(validate_ec_read(0x1809, 0), Ok(()));
        assert_eq!(
            validate_ec_read(0x03FF, 0),
            Err(ValidationError::OutOfBounds)
        );
        assert_eq!(
            validate_ec_read(0x1900, 0),
            Err(ValidationError::OutOfBounds)
        );
        assert_eq!(
            validate_ec_read(0x043E, 1),
            Err(ValidationError::InvalidArgument)
        );
    }

    #[test]
    fn ec_write_allowlist_and_permissions() {
        // Requires both FMODE_WRITE and CAP_SYS_ADMIN.
        assert_eq!(
            validate_ec_write(0x0783, 0, false, true),
            Err(ValidationError::PermissionDenied)
        );
        assert_eq!(
            validate_ec_write(0x0783, 0, true, false),
            Err(ValidationError::PermissionDenied)
        );

        // Allowed writable registers including newly added safe registers.
        for addr in [
            0x0706, 0x0708, 0x0709, 0x0726, 0x0727, 0x0741, 0x0743, 0x0744, 0x0745, 0x0746, 0x0748,
            0x0749, 0x074A, 0x074B, 0x074E, 0x0751, 0x0752, 0x0767, 0x0769, 0x076A, 0x076B, 0x0783,
            0x0784, 0x0785, 0x0786, 0x0787, 0x078C, 0x07A6, 0x07AB, 0x07B9, 0x07C5, 0x07C6, 0x07C7,
            0x07CC, 0x07D0, 0x07E2, 0x07E3, 0x07E4, 0x07E5, 0x07E8, 0x0F00, 0x0F5C, 0x0F5F, 0x1804,
            0x1809,
        ] {
            assert_eq!(
                validate_ec_write(addr, 0, true, true),
                Ok(()),
                "expected 0x{addr:04X} to be writable"
            );
        }

        // Dangerous removed registers and N133MRO62 forbidden zones (EC flash/reset magic,
        // Keil overlay, I2C TX/RX buffer, direct PWM without watchdog) must be strictly rejected.
        for addr in [
            0x0753, 0x0759, 0x075A, 0x0762, 0x077E, 0x077F, 0x0780, 0x0781, 0x07A4, 0x07A5,
            0x07C3, 0x07F4, 0x07F5, 0x07F6, 0x07F8, 0x07FD, 0x07FE, 0x07FF, 0x0800, 0x09E9,
            0x0AFF, 0x0DFF, 0x0F60, 0x0F80, 0x0FA0,
        ] {
            assert_eq!(
                validate_ec_write(addr, 0, true, true),
                Err(ValidationError::ReadOnlyOrForbidden),
                "expected dangerous register 0x{addr:04X} to be forbidden"
            );
            assert_eq!(ec_write_mask(addr), 0x00);
        }

        // Read-only telemetry, 0x0740 (PROJECT_ID), 0x075B/0x075C (PWM RO), 0x0765/0x0766 (SUPPORT),
        // 0x0768 (SWITCH_STATUS), 0x0770 (ROMID), 0x077D (ROMID tail), and adjacent unmapped addrs.
        for addr in [
            0x043E, 0x044F, 0x0464, 0x0465, 0x046C, 0x046D, 0x0725, 0x0728, 0x0740, 0x0742, 0x0747,
            0x074D, 0x074F, 0x075B, 0x075C, 0x0760, 0x0765, 0x0766, 0x0768, 0x076C, 0x0770, 0x077D,
            0x0788, 0x078B, 0x078D, 0x07AA, 0x07AC, 0x07C4, 0x07C8, 0x07CF, 0x07D1, 0x07E1, 0x07E6,
        ] {
            assert_eq!(
                validate_ec_write(addr, 0, true, true),
                Err(ValidationError::ReadOnlyOrForbidden),
                "expected 0x{addr:04X} to be forbidden"
            );
        }

        // Out-of-bounds low/high registers must be rejected.
        assert_eq!(
            validate_ec_write(0x0001, 0, true, true),
            Err(ValidationError::OutOfBounds)
        );
        assert_eq!(
            validate_ec_write(0xFFFF, 0, true, true),
            Err(ValidationError::OutOfBounds)
        );
    }

    #[test]
    fn ec_write_rmw_masks() {
        // RMW-critical registers have strict bitmasks.
        assert_eq!(ec_write_mask(0x0726), 0x88); // ONLY BIT(7) Custom + BIT(3) AC auto-boot
        assert_eq!(ec_write_mask(0x0727), 0x40); // ONLY BIT(6) CUME; protects BIT(7) PL4D
        assert_eq!(ec_write_mask(0x0741), 0x0D); // BIT(0,2,3); protects BIT(5) FAN_ABNORMAL
        assert_eq!(ec_write_mask(0x0743), 0x07); // ONLY BIT(2..0) cTGP/DB enable
        assert_eq!(ec_write_mask(0x074E), 0x10); // ONLY BIT(4) Fn Lock
        assert_eq!(ec_write_mask(0x0751), 0xF0); // ONLY BIT(7..4) UFME/BOOST/HIGH/TBME; protects BIT(3..0)
        assert_eq!(ec_write_mask(0x0767), 0x11); // ONLY BIT(4) USB sleep charge + BIT(0) WinLock; protects EC triggers
        assert_eq!(ec_write_mask(0x078C), 0x10); // ONLY BIT(4) lid logo commit; protects BIT(7..5) & BIT(3..0)
        assert_eq!(ec_write_mask(0x07A6), 0x30); // ONLY BIT(5..4) battery mode; protects BIT(6) inhibit & BIT(0) SCI 0xB0
        assert_eq!(ec_write_mask(0x07AB), 0xE1); // BIT(7..5) logo brightness + BIT(0) exists; protects BIT(4..1)
        assert_eq!(ec_write_mask(0x07B9), 0x7F); // Bits 6..0 writable; BIT(7) force-cleared
        assert_eq!(ec_write_mask(0x07C5), 0xE0); // ONLY BIT(7..5); BIT(4) force-cleared, BIT(3..0) preserved
        assert_eq!(ec_write_mask(0x07C6), 0x07); // ONLY BIT(2..0); protects BIT(6) power button & BIT(3..4)
        assert_eq!(ec_write_mask(0x07C7), 0x02); // ONLY BIT(1) LC_CONNECTED; protects RO BIT(4..2) OC level
        assert_eq!(ec_write_mask(0x07CC), 0x80); // ONLY BIT(7) USB-C power priority
        assert_eq!(ec_write_mask(0x07E8), 0x20); // ONLY BIT(5) AC-replug CUME shadow
        assert_eq!(ec_write_clear_mask(0x07B9), 0x80); // Force-clear BIT(7) CHARGE_CTRL_REACHED
        assert_eq!(ec_write_clear_mask(0x07C5), 0x10); // Force-clear BIT(4) fan safety disable
        assert_eq!(ec_write_clear_mask(0x0727), 0x00); // Preserve BIT(7) PL4D
                                                       // Verify RMW math never writes back 0x07B9 BIT(7) even when cur has BIT(7) set
        assert_eq!(
            apply_ec_rmw(
                0x80 | 90,
                ec_write_mask(0x07B9),
                ec_write_clear_mask(0x07B9),
                0x80 | 80
            ),
            80
        );
        // Verify RMW math clears 0x07C5 BIT(4), updates BIT(7..5), and preserves BIT(3..0)
        assert_eq!(
            apply_ec_rmw(
                0x15,
                ec_write_mask(0x07C5),
                ec_write_clear_mask(0x07C5),
                0xB3
            ),
            0xA5
        );
        // Verify RMW math preserves 0x0727 BIT(7) PL4D when toggling BIT(6) CUME
        assert_eq!(
            apply_ec_rmw(
                0x80,
                ec_write_mask(0x0727),
                ec_write_clear_mask(0x0727),
                0x40
            ),
            0xC0
        );
        // Verify RMW math preserves 0x0741 BIT(5) FAN_ABNORMAL when writing AP_EXIST | ACK
        assert_eq!(
            apply_ec_rmw(
                0x20,
                ec_write_mask(0x0741),
                ec_write_clear_mask(0x0741),
                0x05
            ),
            0x25
        );
        // Verify RMW math preserves 0x07A6 BIT(3) & BIT(1) when changing battery mode
        assert_eq!(
            apply_ec_rmw(
                0x0A,
                ec_write_mask(0x07A6),
                ec_write_clear_mask(0x07A6),
                0x20
            ),
            0x2A
        );
        // Verify RMW math preserves 0x07C7 BIT(4..2) OC level when toggling BIT(1) LC_CONNECTED
        assert_eq!(
            apply_ec_rmw(
                0x10,
                ec_write_mask(0x07C7),
                ec_write_clear_mask(0x07C7),
                0x0E
            ),
            0x12
        );

        // Verify RMW math preserves 0x0751 BIT(3..0) when updating UFME/BOOST/HIGH/TBME
        assert_eq!(
            apply_ec_rmw(
                0x45,
                ec_write_mask(0x0751),
                ec_write_clear_mask(0x0751),
                0x80
            ),
            0x85
        );
        // Verify RMW math preserves 0x0767 EC trigger flags (e.g. BIT(2)/BIT(5)) when toggling BIT(4) or BIT(0)
        assert_eq!(
            apply_ec_rmw(
                0x24,
                ec_write_mask(0x0767),
                ec_write_clear_mask(0x0767),
                0x11
            ),
            0x35
        );
        // Verify RMW math preserves 0x078C BIT(7..5) level/mode and BIT(3..0) flags on blind 0x10 commit
        assert_eq!(
            apply_ec_rmw(
                0xA3,
                ec_write_mask(0x078C),
                ec_write_clear_mask(0x078C),
                0x10
            ),
            0xB3
        );
        // Verify RMW math preserves unrelated bits on 0x07E8 when setting BIT(5) AC CUME shadow
        assert_eq!(
            apply_ec_rmw(
                0x85,
                ec_write_mask(0x07E8),
                ec_write_clear_mask(0x07E8),
                0x20
            ),
            0xA5
        );
        // Direct IT5571 DCR2/DCR7 duty registers enforce CTR = 200 upper bound
        assert_eq!(validate_ec_write_value(0x1804, 200), Ok(()));
        assert_eq!(validate_ec_write_value(0x1809, 200), Ok(()));
        assert_eq!(
            validate_ec_write_value(0x1804, 201),
            Err(ValidationError::InvalidArgument)
        );
        assert_eq!(
            validate_ec_write_value(0x1809, 255),
            Err(ValidationError::InvalidArgument)
        );
        // 0x07A6: 0x00/0x10/0x20 valid, 0x30 invalid
        assert_eq!(validate_ec_write_value(0x07A6, 0x00), Ok(()));
        assert_eq!(validate_ec_write_value(0x07A6, 0x10), Ok(()));
        assert_eq!(validate_ec_write_value(0x07A6, 0x20), Ok(()));
        assert_eq!(
            validate_ec_write_value(0x07A6, 0x30),
            Err(ValidationError::InvalidArgument)
        );
        // 0x07B9: 0 (off) or 20..=100 valid; 1..19 and 101..127 invalid
        assert_eq!(validate_ec_write_value(0x07B9, 0), Ok(()));
        assert_eq!(validate_ec_write_value(0x07B9, 80), Ok(()));
        assert_eq!(validate_ec_write_value(0x07B9, 100), Ok(()));
        assert_eq!(
            validate_ec_write_value(0x07B9, 10),
            Err(ValidationError::InvalidArgument)
        );
        assert_eq!(
            validate_ec_write_value(0x07B9, 120),
            Err(ValidationError::InvalidArgument)
        );
        assert_eq!(validate_ec_write_value(0x0745, 255), Ok(()));

        // All other allowlisted registers receive full 0xFF write mask (incl. 0x0786/0x0787 whose BIT(7) is enable).
        for addr in [
            0x0706, 0x0746, 0x0748, 0x0752, 0x0783, 0x0786, 0x0787, 0x07D0, 0x07E2, 0x07E3, 0x07E4,
            0x07E5, 0x0F00, 0x0F5F, 0x1804, 0x1809,
        ] {
            assert_eq!(
                ec_write_mask(addr),
                0xFF,
                "expected 0x{addr:04X} to have full 0xFF write mask"
            );
        }

        // Non-allowlisted registers receive 0x00 mask.
        for addr in [0x043E, 0x0740, 0x0753, 0x0762, 0x07A4, 0x07A5, 0x0770] {
            assert_eq!(ec_write_mask(addr), 0x00);
        }
    }

    #[test]
    fn smrw_bounds() {
        assert_eq!(validate_smrw(0, 1), Ok(()));
        assert_eq!(validate_smrw(0, 64), Ok(()));
        assert_eq!(validate_smrw(0x00C0, 64), Ok(()));
        assert_eq!(validate_smrw(0x00FC, 4), Ok(()));
        assert_eq!(validate_smrw(0, 0), Err(ValidationError::InvalidLength));
        assert_eq!(validate_smrw(0, 65), Err(ValidationError::InvalidLength));
        assert_eq!(validate_smrw(0x00C1, 64), Err(ValidationError::OutOfBounds));
        assert_eq!(validate_smrw(0x00FC, 8), Err(ValidationError::OutOfBounds));
        assert_eq!(
            validate_smrw(u16::MAX, 1),
            Err(ValidationError::OutOfBounds)
        );
    }

    #[test]
    fn pwup_bounds_and_permissions() {
        assert_eq!(validate_pwup(0, 0, true, true), Ok(()));
        assert_eq!(
            validate_pwup(1, 0, true, true),
            Err(ValidationError::InvalidArgument)
        );
        for level in 1..=7 {
            assert_eq!(
                validate_pwup(1, level, true, true),
                Ok(()),
                "expected PWUP level {level} to be accepted"
            );
        }
        assert_eq!(
            validate_pwup(1, 8, true, true),
            Err(ValidationError::InvalidArgument)
        );
        assert_eq!(
            validate_pwup(0, 1, true, true),
            Err(ValidationError::InvalidArgument)
        );
        assert_eq!(
            validate_pwup(2, 0, true, true),
            Err(ValidationError::InvalidArgument)
        );
        assert_eq!(
            validate_pwup(1, 1, false, true),
            Err(ValidationError::PermissionDenied)
        );
        assert_eq!(
            validate_pwup(1, 1, true, false),
            Err(ValidationError::PermissionDenied)
        );
    }

    #[test]
    fn gpu_power_and_mux_validation() {
        assert_eq!(validate_gpu_power(1, 1200, true, true), Ok(()));
        assert_eq!(validate_gpu_power(1, 2400, true, true), Ok(()));
        assert_eq!(validate_gpu_power(2, 200, true, true), Ok(()));
        assert_eq!(validate_gpu_power(2, 800, true, true), Ok(()));
        assert_eq!(validate_gpu_power(2, 0, true, true), Ok(()));
        assert_eq!(
            validate_gpu_power(1, 2401, true, true),
            Err(ValidationError::InvalidArgument)
        );
        assert_eq!(
            validate_gpu_power(2, 801, true, true),
            Err(ValidationError::InvalidArgument)
        );
        assert_eq!(
            validate_gpu_power(3, 25, true, true),
            Err(ValidationError::InvalidArgument)
        );
        assert_eq!(
            validate_gpu_power(1, 150, false, true),
            Err(ValidationError::PermissionDenied)
        );
        assert_eq!(
            validate_gpu_power(1, 150, true, false),
            Err(ValidationError::PermissionDenied)
        );

        assert_eq!(validate_mux_set(0, 1, true, true), Ok(()));
        assert_eq!(validate_mux_set(0, 2, true, true), Ok(()));
        assert_eq!(validate_mux_set(0, 4, true, true), Ok(()));
        assert_eq!(
            validate_mux_set(0, 0, true, true),
            Err(ValidationError::InvalidArgument)
        );
        assert_eq!(
            validate_mux_set(0, 5, true, true),
            Err(ValidationError::InvalidArgument)
        );
        assert_eq!(
            validate_mux_set(2, 2, true, true),
            Err(ValidationError::InvalidArgument)
        );
        assert_eq!(
            validate_mux_set(0, 2, false, true),
            Err(ValidationError::PermissionDenied)
        );
        assert_eq!(ValidationError::OutOfBounds.to_errno(), -34);
        assert_eq!(ValidationError::ReadOnlyOrForbidden.to_errno(), -13);
        assert_eq!(ValidationError::InvalidLength.to_errno(), -22);
        assert_eq!(ValidationError::InvalidArgument.to_errno(), -22);
        assert_eq!(ValidationError::PermissionDenied.to_errno(), -1);
    }

    #[test]
    fn ec_write_rejects_nonzero_pad_and_mux_rejects_missing_sys_admin() {
        assert_eq!(
            validate_ec_write(0x0783, 1, true, true),
            Err(ValidationError::InvalidArgument)
        );
        assert_eq!(
            validate_ec_write(0x0783, 0xFF, true, true),
            Err(ValidationError::InvalidArgument)
        );
        assert_eq!(
            validate_ec_write(0x0783, 1, false, true),
            Err(ValidationError::PermissionDenied)
        );
        assert_eq!(
            validate_mux_set(0, 2, true, false),
            Err(ValidationError::PermissionDenied)
        );

        for addr in [
            0x0741, 0x0746, 0x074E, 0x0751, 0x0752, 0x0783, 0x0786, 0x0787,
        ] {
            assert_eq!(validate_ec_write(addr, 0, true, true), Ok(()));
        }
        for addr in [
            0x07B9, 0x07CC, 0x07D0, 0x07E2, 0x07E5, 0x0F00, 0x0F5F, 0x1804, 0x1809,
        ] {
            assert_eq!(validate_ec_write(addr, 0, true, true), Ok(()));
        }

        for addr in [
            0x0740, 0x0750, 0x0753, 0x0754, 0x0762, 0x0782, 0x0788, 0x07B8, 0x07BA,
        ] {
            assert_eq!(
                validate_ec_write(addr, 0, true, true),
                Err(ValidationError::ReadOnlyOrForbidden)
            );
        }
        for addr in [
            0x07A4, 0x07A5, 0x07CB, 0x07CD, 0x0EFF, 0x0F60, 0x1803, 0x1808, 0x180A,
        ] {
            assert_eq!(
                validate_ec_write(addr, 0, true, true),
                Err(ValidationError::ReadOnlyOrForbidden)
            );
        }
    }
}
