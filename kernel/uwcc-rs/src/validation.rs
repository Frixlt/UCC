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

/// Minimum dead-man switch heartbeat timeout in milliseconds (`UWCC_DEADMAN_MIN_MS`).
#[allow(dead_code)]
pub(crate) const UWCC_DEADMAN_MIN_MS: u32 = 5_000;

/// Maximum dead-man switch heartbeat timeout in milliseconds (`UWCC_DEADMAN_MAX_MS`).
#[allow(dead_code)]
pub(crate) const UWCC_DEADMAN_MAX_MS: u32 = 30_000;

/// Default dead-man switch heartbeat timeout in milliseconds (`UWCC_DEADMAN_DEFAULT_MS`).
#[allow(dead_code)]
pub(crate) const UWCC_DEADMAN_DEFAULT_MS: u32 = 15_000;

/// `UWCC_IOC_HEARTBEAT` flag: claim ownership and clear `DEADMAN_TRIPPED` (`UWCC_HB_CLAIM`).
#[allow(dead_code)]
pub(crate) const UWCC_HB_CLAIM: u32 = 1 << 0;

/// Maximum permitted `owner_generation` jump per `CLAIM` (`UWCC_DEADMAN_MAX_GEN_JUMP`).
#[allow(dead_code)]
pub(crate) const UWCC_DEADMAN_MAX_GEN_JUMP: u64 = 1_000_000;

/// Error returned by the pure `no_std` dead-man switch state machine.
#[allow(dead_code)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum DeadmanError {
    /// Caller lacks `FMODE_WRITE` or `CAP_SYS_ADMIN` (`-EPERM`).
    PermissionDenied,
    /// Invalid timeout, unknown flags, invalid generation (`0`/`u64::MAX`), or non-increasing `seq` (`-EINVAL`).
    InvalidArgument,
    /// Dead-man switch is tripped, restore is pending, deadline expired, or `owner_generation` / owner context is stale (`-ESTALE`).
    Stale,
    /// No active dead-man owner lease is currently armed (`-EPIPE`).
    BrokenLease,
    /// Another file descriptor holds the active dead-man lease, or system is suspending/shutting down (`-EBUSY`).
    Busy,
    /// Auto-fan restore is still pending; retry `CLAIM` after restore completes (`-EAGAIN`).
    TryAgain,
}

#[allow(dead_code)]
impl DeadmanError {
    /// Converts a dead-man error into the corresponding negative Linux errno.
    #[inline]
    pub(crate) const fn to_errno(self) -> i32 {
        match self {
            Self::PermissionDenied => -1, // -EPERM
            Self::InvalidArgument => -22, // -EINVAL
            Self::Stale => -116,          // -ESTALE
            Self::BrokenLease => -32,     // -EPIPE
            Self::Busy => -16,            // -EBUSY
            Self::TryAgain => -11,        // -EAGAIN
        }
    }
}

/// Returns `true` if `addr` is a manual fan control EC register gated by the dead-man switch.
#[allow(dead_code)]
#[inline]
pub(crate) const fn is_manual_fan_ec_addr(addr: u16) -> bool {
    matches!(
        addr,
        0x0751 | 0x0786 | 0x0787 | 0x07C6 | 0x0F00..=0x0F5F | 0x1804 | 0x1809
    )
}

/// Returns `true` if writing `val` to `addr` is a safe auto-fan reset write
/// (`0x0751` clearing manual/boost bits `0xC0`, or `0x07C6` clearing custom curve latch `0x04`).
///
/// Mirrors `uwcc_ec_write_is_safe_fan_auto()` in `acpi_shim.c` (Rev 4 P2-2):
/// permitted even when `DEADMAN_TRIPPED` or without an active owner.
#[allow(dead_code)]
#[inline]
pub(crate) const fn is_safe_fan_auto_write(addr: u16, val: u8) -> bool {
    match addr {
        0x0751 => (val & 0xF0) == 0,
        0x07C6 => (val & 0x07) == 0,
        _ => false,
    }
}

/// Pure `no_std` state machine mirroring the hardened kernel dead-man switch in `acpi_shim.c`.
///
/// Tracks the single active file-descriptor owner (`Option<NonZeroU64>` for niche-optimized
/// layout, Opt 1 P2-5), strictly monotonic `owner_generation`, strictly increasing per-owner
/// heartbeat `seq`, monotonic lease `deadline_ns`, active timeout, lifecycle gates
/// (`suspending`, `shutting_down`, `restore_pending`), and the `DEADMAN_TRIPPED` latch.
#[allow(dead_code)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct DeadmanState {
    owner_id: Option<core::num::NonZeroU64>,
    owner_generation: u64,
    last_seq: u64,
    deadline_ns: u64,
    timeout_ms: u32,
    armed: bool,
    tripped: bool,
    suspending: bool,
    shutting_down: bool,
    restore_pending: bool,
}

#[allow(dead_code)]
impl DeadmanState {
    /// Creates an initial unclaimed, disarmed, untripped dead-man state.
    #[inline]
    pub(crate) const fn new() -> Self {
        Self {
            owner_id: None,
            owner_generation: 0,
            last_seq: 0,
            deadline_ns: 0,
            timeout_ms: UWCC_DEADMAN_DEFAULT_MS,
            armed: false,
            tripped: false,
            suspending: false,
            shutting_down: false,
            restore_pending: false,
        }
    }

    /// Validates `timeout_ms` (`0` -> default `15_000`, otherwise `5_000..=30_000`).
    #[inline]
    pub(crate) const fn validate_timeout_ms(timeout_ms: u32) -> Result<u32, DeadmanError> {
        if timeout_ms == 0 {
            Ok(UWCC_DEADMAN_DEFAULT_MS)
        } else if timeout_ms >= UWCC_DEADMAN_MIN_MS && timeout_ms <= UWCC_DEADMAN_MAX_MS {
            Ok(timeout_ms)
        } else {
            Err(DeadmanError::InvalidArgument)
        }
    }

    /// Validates `UWCC_IOC_HEARTBEAT` flags (only `UWCC_HB_CLAIM` bit is permitted).
    #[inline]
    pub(crate) const fn validate_flags(flags: u32) -> Result<bool, DeadmanError> {
        if (flags & !UWCC_HB_CLAIM) != 0 {
            Err(DeadmanError::InvalidArgument)
        } else {
            Ok((flags & UWCC_HB_CLAIM) != 0)
        }
    }

    /// Handles a `CLAIM` (`flags & UWCC_HB_CLAIM`) request.
    ///
    /// Rejects `suspending`/`shutting_down` (`-EBUSY`), `owner_generation == 0 || u64::MAX`
    /// (`-EINVAL`, Rev 4 P1-2), `restore_pending` (`-EAGAIN`), hijacking an active untripped
    /// owner (`-EBUSY`, Rev 4 P0-5), and non-increasing `owner_generation` (`-ESTALE`).
    /// On success, clears `DEADMAN_TRIPPED`, binds `caller_id`, and arms `deadline_ns`.
    pub(crate) fn claim(
        &mut self,
        caller_id: core::num::NonZeroU64,
        owner_generation: u64,
        seq: u64,
        timeout_ms: u32,
        now_ns: u64,
    ) -> Result<u32, DeadmanError> {
        let eff_timeout = Self::validate_timeout_ms(timeout_ms)?;
        if self.suspending || self.shutting_down {
            return Err(DeadmanError::Busy);
        }
        if owner_generation == 0 || owner_generation == u64::MAX || seq == u64::MAX {
            return Err(DeadmanError::InvalidArgument);
        }
        if self.restore_pending {
            return Err(DeadmanError::TryAgain);
        }
        if self.armed && !self.tripped {
            if now_ns >= self.deadline_ns {
                self.owner_id = None;
                self.armed = false;
                self.tripped = true;
                self.restore_pending = true;
                return Err(DeadmanError::Stale);
            }
            return Err(DeadmanError::Busy);
        }
        if owner_generation <= self.owner_generation {
            return Err(DeadmanError::Stale);
        }
        if (owner_generation - self.owner_generation) > UWCC_DEADMAN_MAX_GEN_JUMP {
            return Err(DeadmanError::InvalidArgument);
        }
        self.owner_id = Some(caller_id);
        self.owner_generation = owner_generation;
        self.last_seq = seq;
        self.timeout_ms = eff_timeout;
        self.deadline_ns = now_ns.saturating_add(u64::from(eff_timeout) * 1_000_000);
        self.armed = true;
        self.tripped = false;
        Ok(eff_timeout)
    }

    /// Handles a regular `HEARTBEAT` (`flags == 0`) request.
    ///
    /// Requires not suspending/shutting down, an untripped non-restoring armed state matching
    /// `caller_id` and `owner_generation`, `now_ns < deadline_ns`, and a strictly increasing
    /// `seq > last_seq`. Never clears `DEADMAN_TRIPPED`.
    pub(crate) fn heartbeat(
        &mut self,
        caller_id: core::num::NonZeroU64,
        owner_generation: u64,
        seq: u64,
        timeout_ms: u32,
        now_ns: u64,
    ) -> Result<u32, DeadmanError> {
        let eff_timeout = Self::validate_timeout_ms(timeout_ms)?;
        if self.suspending || self.shutting_down {
            return Err(DeadmanError::Busy);
        }
        if self.tripped || self.restore_pending {
            return Err(DeadmanError::Stale);
        }
        if !self.armed {
            return Err(DeadmanError::BrokenLease);
        }
        if self.owner_id != Some(caller_id) || self.owner_generation != owner_generation {
            return Err(DeadmanError::Stale);
        }
        if now_ns >= self.deadline_ns {
            self.owner_id = None;
            self.armed = false;
            self.tripped = true;
            self.restore_pending = true;
            return Err(DeadmanError::Stale);
        }
        if seq <= self.last_seq {
            return Err(DeadmanError::InvalidArgument);
        }
        self.last_seq = seq;
        self.timeout_ms = eff_timeout;
        self.deadline_ns = now_ns.saturating_add(u64::from(eff_timeout) * 1_000_000);
        Ok(eff_timeout)
    }

    /// Transitions the state machine when the watchdog timer expires.
    #[inline]
    pub(crate) fn on_timeout(&mut self) {
        self.owner_id = None;
        self.armed = false;
        self.tripped = true;
        self.restore_pending = true;
    }

    /// Transitions the state machine on `PM_SUSPEND_PREPARE` / `PM_HIBERNATION_PREPARE`.
    ///
    /// Closes admission (`suspending = true`), disarms the lease, schedules restore, and
    /// latches `DEADMAN_TRIPPED` so resume requires an explicit `CLAIM(new_owner_generation)`.
    #[inline]
    pub(crate) fn on_suspend(&mut self) {
        self.suspending = true;
        self.owner_id = None;
        self.armed = false;
        self.tripped = true;
        self.restore_pending = true;
    }

    /// Transitions the state machine on `PM_POST_SUSPEND` / `PM_POST_HIBERNATION`.
    ///
    /// Re-opens `CLAIM` admission while keeping `tripped = true` until explicit `CLAIM`.
    #[inline]
    pub(crate) fn on_resume(&mut self) {
        self.suspending = false;
    }

    /// Transitions the state machine on `SYS_RESTART` / `SYS_HALT` / `SYS_POWER_OFF`.
    #[inline]
    pub(crate) fn on_shutdown(&mut self) {
        self.shutting_down = true;
        self.owner_id = None;
        self.armed = false;
        self.tripped = true;
        self.restore_pending = true;
    }

    /// Clears `restore_pending` once the EC auto-fan restore finishes.
    #[inline]
    pub(crate) fn on_restore_complete(&mut self) {
        self.restore_pending = false;
    }

    /// Transitions the state machine when `caller_id` closes its `/dev/uwcc` fd.
    ///
    /// Returns `true` if `caller_id` was the active dead-man owner and tripped the switch.
    #[inline]
    pub(crate) fn on_owner_release(&mut self, caller_id: core::num::NonZeroU64) -> bool {
        if self.owner_id == Some(caller_id) {
            self.owner_id = None;
            self.armed = false;
            self.tripped = true;
            self.restore_pending = true;
            true
        } else {
            false
        }
    }

    /// Checks whether `caller_id` is permitted to write `val` to manual fan EC register `addr`.
    ///
    /// Safe auto-fan resets (`is_safe_fan_auto_write`) are always permitted (Rev 4 P2-2).
    /// All other manual fan writes require an active, non-expired, non-restoring owner lease
    /// with no legacy `owner_generation == 0` bypass (Rev 4 P0-1, P0-4).
    #[inline]
    pub(crate) const fn can_write_manual_fan(
        &self,
        caller_id: core::num::NonZeroU64,
        addr: u16,
        val: u8,
        now_ns: u64,
    ) -> Result<(), DeadmanError> {
        if self.suspending || self.shutting_down {
            return Err(DeadmanError::Busy);
        }
        if is_safe_fan_auto_write(addr, val) {
            return Ok(());
        }
        if self.tripped || self.restore_pending {
            return Err(DeadmanError::Stale);
        }
        if !self.armed || self.owner_generation == 0 {
            return Err(DeadmanError::BrokenLease);
        }
        match self.owner_id {
            Some(active) if active.get() == caller_id.get() => {
                if now_ns < self.deadline_ns {
                    Ok(())
                } else {
                    Err(DeadmanError::Stale)
                }
            }
            _ => Err(DeadmanError::Busy),
        }
    }

    #[inline]
    pub(crate) const fn is_armed(&self) -> bool {
        self.armed
    }

    #[inline]
    pub(crate) const fn is_tripped(&self) -> bool {
        self.tripped
    }

    #[inline]
    pub(crate) const fn is_suspending(&self) -> bool {
        self.suspending
    }

    #[inline]
    pub(crate) const fn is_shutting_down(&self) -> bool {
        self.shutting_down
    }

    #[inline]
    pub(crate) const fn is_restore_pending(&self) -> bool {
        self.restore_pending
    }

    #[inline]
    pub(crate) const fn owner_id(&self) -> Option<core::num::NonZeroU64> {
        self.owner_id
    }

    #[inline]
    pub(crate) const fn owner_generation(&self) -> u64 {
        self.owner_generation
    }

    #[inline]
    pub(crate) const fn last_seq(&self) -> u64 {
        self.last_seq
    }

    #[inline]
    pub(crate) const fn deadline_ns(&self) -> u64 {
        self.deadline_ns
    }

    #[inline]
    pub(crate) const fn timeout_ms(&self) -> u32 {
        self.timeout_ms
    }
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
            0x0753, 0x0759, 0x075A, 0x0762, 0x077E, 0x077F, 0x0780, 0x0781, 0x07A4, 0x07A5, 0x07C3,
            0x07F4, 0x07F5, 0x07F6, 0x07F8, 0x07FD, 0x07FE, 0x07FF, 0x0800, 0x09E9, 0x0AFF, 0x0DFF,
            0x0F60, 0x0F80, 0x0FA0,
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

    fn nz(v: u64) -> core::num::NonZeroU64 {
        core::num::NonZeroU64::new(v).expect("test owner_id must be non-zero")
    }

    #[test]
    fn deadman_timeout_and_flags_bounds() {
        assert_eq!(
            core::mem::size_of::<Option<core::num::NonZeroU64>>(),
            core::mem::size_of::<u64>()
        );
        assert_eq!(
            DeadmanState::validate_timeout_ms(0),
            Ok(UWCC_DEADMAN_DEFAULT_MS)
        );
        assert_eq!(DeadmanState::validate_timeout_ms(5_000), Ok(5_000));
        assert_eq!(DeadmanState::validate_timeout_ms(15_000), Ok(15_000));
        assert_eq!(DeadmanState::validate_timeout_ms(30_000), Ok(30_000));
        for bad in [1, 4_999, 30_001, u32::MAX] {
            assert_eq!(
                DeadmanState::validate_timeout_ms(bad),
                Err(DeadmanError::InvalidArgument)
            );
        }

        assert_eq!(DeadmanState::validate_flags(0), Ok(false));
        assert_eq!(DeadmanState::validate_flags(UWCC_HB_CLAIM), Ok(true));
        for bad_flags in [1 << 1, 1 << 31, UWCC_HB_CLAIM | (1 << 2), u32::MAX] {
            assert_eq!(
                DeadmanState::validate_flags(bad_flags),
                Err(DeadmanError::InvalidArgument)
            );
        }

        assert_eq!(DeadmanError::PermissionDenied.to_errno(), -1);
        assert_eq!(DeadmanError::InvalidArgument.to_errno(), -22);
        assert_eq!(DeadmanError::Stale.to_errno(), -116);
        assert_eq!(DeadmanError::BrokenLease.to_errno(), -32);
        assert_eq!(DeadmanError::Busy.to_errno(), -16);
        assert_eq!(DeadmanError::TryAgain.to_errno(), -11);
    }

    #[test]
    fn deadman_no_legacy_bypass_and_safe_auto_reset() {
        let dm = DeadmanState::new();
        assert!(!dm.is_armed());
        assert!(!dm.is_tripped());
        assert_eq!(dm.owner_generation(), 0);

        // Rev 4 P0-1 / P0-4: legacy bypass at owner_generation == 0 is removed.
        for (addr, val) in [
            (0x0751, 0x80),
            (0x0751, 0x40),
            (0x0751, 0xC0),
            (0x07C6, 0x04),
            (0x07C6, 0x07),
            (0x1804, 100),
            (0x1809, 100),
            (0x0F00, 0x55),
        ] {
            assert!(!is_safe_fan_auto_write(addr, val));
            assert_eq!(
                dm.can_write_manual_fan(nz(100), addr, val, 1_000),
                Err(DeadmanError::BrokenLease),
                "expected legacy bypass to be rejected for 0x{addr:04X}=0x{val:02X}"
            );
        }

        // Safe auto-fan resets (all writable control bits cleared) remain allowed even without an owner.
        for (addr, val) in [
            (0x0751, 0x00),
            (0x0751, 0x0F),
            (0x07C6, 0x00),
            (0x07C6, 0xF8),
        ] {
            assert!(is_safe_fan_auto_write(addr, val));
            assert_eq!(
                dm.can_write_manual_fan(nz(100), addr, val, 1_000),
                Ok(()),
                "expected safe auto write to be allowed for 0x{addr:04X}=0x{val:02X}"
            );
        }
        // Control bits (0x0751 BIT(5..4), 0x07C6 BIT(1..0)) MUST NOT bypass dead-man switch.
        for (addr, val) in [(0x0751, 0x10), (0x0751, 0x3F), (0x07C6, 0x03)] {
            assert!(!is_safe_fan_auto_write(addr, val));
            assert_eq!(
                dm.can_write_manual_fan(nz(100), addr, val, 1_000),
                Err(DeadmanError::BrokenLease)
            );
        }
    }

    #[test]
    fn deadman_claim_u64_max_dos_and_active_owner_hijack_protection() {
        let mut dm = DeadmanState::new();
        // Regular heartbeat without CLAIM fails with BrokenLease (-EPIPE).
        assert_eq!(
            dm.heartbeat(nz(100), 1, 1, 0, 1_000),
            Err(DeadmanError::BrokenLease)
        );

        // Generation 0 and u64::MAX are invalid on CLAIM (Rev 4 P1-2 DoS protection).
        assert_eq!(
            dm.claim(nz(100), 0, 0, 0, 1_000),
            Err(DeadmanError::InvalidArgument)
        );
        assert_eq!(
            dm.claim(nz(100), u64::MAX, 0, 0, 1_000),
            Err(DeadmanError::InvalidArgument)
        );
        assert_eq!(
            dm.claim(nz(100), 1, u64::MAX, 0, 1_000),
            Err(DeadmanError::InvalidArgument)
        );

        // First CLAIM with generation 1 and default timeout (0 -> 15000 ms).
        let t0 = 1_000_000_000u64;
        assert_eq!(dm.claim(nz(100), 1, 0, 0, t0), Ok(15_000));
        assert!(dm.is_armed());
        assert!(!dm.is_tripped());
        assert_eq!(dm.owner_id(), Some(nz(100)));
        assert_eq!(dm.owner_generation(), 1);
        assert_eq!(dm.last_seq(), 0);
        assert_eq!(dm.timeout_ms(), 15_000);
        assert_eq!(dm.deadline_ns(), t0 + 15_000 * 1_000_000);
        assert_eq!(
            dm.can_write_manual_fan(nz(100), 0x1804, 120, t0 + 1_000),
            Ok(())
        );
        assert_eq!(
            dm.can_write_manual_fan(nz(200), 0x1804, 120, t0 + 1_000),
            Err(DeadmanError::Busy)
        );
        // Safe auto reset is permitted even for another caller while armed.
        assert_eq!(
            dm.can_write_manual_fan(nz(200), 0x0751, 0x00, t0 + 1_000),
            Ok(())
        );

        // Rev 4 P0-5: another caller cannot hijack an active untripped lease even with higher gen.
        assert_eq!(
            dm.claim(nz(200), 2, 10, 10_000, t0 + 2_000),
            Err(DeadmanError::Busy)
        );
        assert_eq!(dm.owner_id(), Some(nz(100)));
        assert_eq!(dm.owner_generation(), 1);

        // Active owner cannot re-CLAIM while armed (must renew via HEARTBEAT).
        assert_eq!(
            dm.claim(nz(100), 1, 0, 10_000, t0 + 3_000),
            Err(DeadmanError::Busy)
        );
        assert_eq!(
            dm.claim(nz(100), 2, 5, 10_000, t0 + 4_000),
            Err(DeadmanError::Busy)
        );
        assert_eq!(dm.owner_generation(), 1);

        // Once active owner releases and restore completes, another daemon can claim gen 3.
        assert!(dm.on_owner_release(nz(100)));
        assert!(dm.is_restore_pending());
        assert_eq!(
            dm.claim(nz(200), 3, 10, 10_000, t0 + 5_000),
            Err(DeadmanError::TryAgain)
        );
        dm.on_restore_complete();
        assert_eq!(dm.claim(nz(200), 3, 10, 10_000, t0 + 6_000), Ok(10_000));
        assert_eq!(dm.owner_id(), Some(nz(200)));
        assert_eq!(dm.owner_generation(), 3);
        assert_eq!(
            dm.can_write_manual_fan(nz(200), 0x1804, 120, t0 + 7_000),
            Ok(())
        );
        assert_eq!(
            dm.can_write_manual_fan(nz(100), 0x1804, 120, t0 + 7_000),
            Err(DeadmanError::Busy)
        );
        // Old owner heartbeat is rejected as Stale.
        assert_eq!(
            dm.heartbeat(nz(100), 2, 11, 10_000, t0 + 7_000),
            Err(DeadmanError::Stale)
        );
        // Even if old owner guesses generation 3, wrong fd ctx is rejected.
        assert_eq!(
            dm.heartbeat(nz(100), 3, 11, 10_000, t0 + 7_000),
            Err(DeadmanError::Stale)
        );
    }

    #[test]
    fn deadman_heartbeat_strict_seq_deadline_and_inherited_fd() {
        let mut dm = DeadmanState::new();
        let t0 = 5_000_000_000u64;
        assert_eq!(dm.claim(nz(42), 1, 5, 10_000, t0), Ok(10_000));
        let deadline = dm.deadline_ns();

        // Strict progression: seq == last_seq or seq < last_seq is rejected.
        assert_eq!(
            dm.heartbeat(nz(42), 1, 5, 10_000, t0 + 1_000),
            Err(DeadmanError::InvalidArgument)
        );
        assert_eq!(
            dm.heartbeat(nz(42), 1, 4, 10_000, t0 + 1_000),
            Err(DeadmanError::InvalidArgument)
        );
        assert_eq!(dm.heartbeat(nz(42), 1, 6, 8_000, t0 + 2_000), Ok(8_000));
        assert_eq!(dm.last_seq(), 6);
        assert_eq!(dm.timeout_ms(), 8_000);
        assert_ne!(dm.deadline_ns(), deadline);

        // Inherited fd (e.g. forked child sharing owner_id=42 and generation=1)
        // replaying stale seq=6 without progressing seq cannot extend the lease.
        assert_eq!(
            dm.heartbeat(nz(42), 1, 6, 30_000, t0 + 3_000),
            Err(DeadmanError::InvalidArgument)
        );
        assert_eq!(dm.timeout_ms(), 8_000);
        assert_eq!(dm.last_seq(), 6);

        // Next strictly increasing seq succeeds before deadline.
        assert_eq!(dm.heartbeat(nz(42), 1, 7, 12_000, t0 + 4_000), Ok(12_000));
        assert_eq!(dm.last_seq(), 7);
        let new_deadline = dm.deadline_ns();

        // Manual fan write at or past deadline is rejected with Stale (Rev 4 P0-1).
        assert_eq!(
            dm.can_write_manual_fan(nz(42), 0x1804, 150, new_deadline - 1),
            Ok(())
        );
        assert_eq!(
            dm.can_write_manual_fan(nz(42), 0x1804, 150, new_deadline),
            Err(DeadmanError::Stale)
        );
        assert_eq!(
            dm.can_write_manual_fan(nz(42), 0x1804, 150, new_deadline + 1),
            Err(DeadmanError::Stale)
        );
        // Heartbeat at or past deadline trips the switch and marks restore_pending.
        assert_eq!(
            dm.heartbeat(nz(42), 1, 8, 12_000, new_deadline),
            Err(DeadmanError::Stale)
        );
        assert!(dm.is_tripped());
        assert!(!dm.is_armed());
        assert!(dm.is_restore_pending());
    }

    #[test]
    fn deadman_timeout_trip_and_restore_pending_gate() {
        let mut dm = DeadmanState::new();
        let t0 = 10_000_000_000u64;
        assert_eq!(dm.claim(nz(7), 3, 1, 5_000, t0), Ok(5_000));
        assert_eq!(dm.heartbeat(nz(7), 3, 2, 5_000, t0 + 1_000), Ok(5_000));

        // Watchdog expires -> DEADMAN_TRIPPED + restore_pending.
        dm.on_timeout();
        assert!(dm.is_tripped());
        assert!(!dm.is_armed());
        assert!(dm.is_restore_pending());
        assert_eq!(dm.owner_id(), None);
        assert_eq!(
            dm.can_write_manual_fan(nz(7), 0x1804, 100, t0 + 2_000),
            Err(DeadmanError::Stale)
        );
        // Safe auto reset remains allowed while tripped and restore_pending.
        assert_eq!(
            dm.can_write_manual_fan(nz(7), 0x0751, 0x00, t0 + 2_000),
            Ok(())
        );
        assert_eq!(
            dm.can_write_manual_fan(nz(7), 0x07C6, 0x00, t0 + 2_000),
            Ok(())
        );

        // CLAIM while restore_pending returns TryAgain (-EAGAIN).
        assert_eq!(
            dm.claim(nz(7), 4, 0, 15_000, t0 + 2_000),
            Err(DeadmanError::TryAgain)
        );
        dm.on_restore_complete();
        assert!(!dm.is_restore_pending());

        // Regular heartbeat cannot clear DEADMAN_TRIPPED.
        assert_eq!(
            dm.heartbeat(nz(7), 3, 3, 5_000, t0 + 3_000),
            Err(DeadmanError::Stale)
        );
        assert!(dm.is_tripped());

        // CLAIM with old or equal generation cannot clear DEADMAN_TRIPPED.
        assert_eq!(
            dm.claim(nz(7), 2, 0, 5_000, t0 + 3_000),
            Err(DeadmanError::Stale)
        );
        assert_eq!(
            dm.claim(nz(7), 3, 0, 5_000, t0 + 3_000),
            Err(DeadmanError::Stale)
        );
        assert!(dm.is_tripped());

        // Explicit CLAIM with strictly newer generation clears trip and re-arms.
        assert_eq!(dm.claim(nz(7), 4, 0, 15_000, t0 + 4_000), Ok(15_000));
        assert!(!dm.is_tripped());
        assert!(dm.is_armed());
        assert_eq!(
            dm.can_write_manual_fan(nz(7), 0x1804, 100, t0 + 5_000),
            Ok(())
        );
    }

    #[test]
    fn deadman_pm_suspend_shutdown_and_owner_release() {
        let mut dm = DeadmanState::new();
        let t0 = 20_000_000_000u64;
        assert_eq!(dm.claim(nz(11), 1, 0, 15_000, t0), Ok(15_000));
        assert_eq!(dm.heartbeat(nz(11), 1, 1, 15_000, t0 + 1_000), Ok(15_000));

        // PM_SUSPEND_PREPARE closes admission (suspending=true), disarms, sets tripped + restore_pending.
        dm.on_suspend();
        assert!(dm.is_suspending());
        assert!(dm.is_tripped());
        assert!(!dm.is_armed());
        assert!(dm.is_restore_pending());
        assert_eq!(
            dm.can_write_manual_fan(nz(11), 0x1804, 80, t0 + 2_000),
            Err(DeadmanError::Busy)
        );
        assert_eq!(
            dm.claim(nz(11), 2, 0, 15_000, t0 + 2_000),
            Err(DeadmanError::Busy)
        );
        assert_eq!(
            dm.heartbeat(nz(11), 1, 2, 15_000, t0 + 2_000),
            Err(DeadmanError::Busy)
        );
        // During suspend/shutdown, all EC writes (including safe auto reset) return Busy.
        assert_eq!(
            dm.can_write_manual_fan(nz(11), 0x0751, 0x00, t0 + 2_000),
            Err(DeadmanError::Busy)
        );

        // PM_POST_SUSPEND clears suspending, but restore_pending still blocks CLAIM with TryAgain.
        dm.on_resume();
        assert!(!dm.is_suspending());
        assert_eq!(
            dm.claim(nz(11), 2, 0, 15_000, t0 + 3_000),
            Err(DeadmanError::TryAgain)
        );
        dm.on_restore_complete();

        // Post-resume regular heartbeat or old-gen claim must fail with Stale.
        assert_eq!(
            dm.heartbeat(nz(11), 1, 2, 15_000, t0 + 4_000),
            Err(DeadmanError::Stale)
        );
        assert_eq!(
            dm.claim(nz(11), 1, 0, 15_000, t0 + 4_000),
            Err(DeadmanError::Stale)
        );

        // Explicit CLAIM with new generation restores control after resume.
        assert_eq!(dm.claim(nz(11), 2, 0, 15_000, t0 + 5_000), Ok(15_000));
        assert!(!dm.is_tripped());
        assert!(dm.is_armed());

        // Closing an unrelated fd does not trip the active owner.
        assert!(!dm.on_owner_release(nz(99)));
        assert!(dm.is_armed());
        assert!(!dm.is_tripped());

        // Closing the active owner fd trips the switch and marks restore_pending.
        assert!(dm.on_owner_release(nz(11)));
        assert!(!dm.is_armed());
        assert!(dm.is_tripped());
        assert!(dm.is_restore_pending());
        assert_eq!(
            dm.can_write_manual_fan(nz(11), 0x1804, 80, t0 + 6_000),
            Err(DeadmanError::Stale)
        );

        // Shutdown permanently closes admission with Busy (-EBUSY).
        dm.on_restore_complete();
        dm.on_shutdown();
        assert!(dm.is_shutting_down());
        assert_eq!(
            dm.claim(nz(11), 3, 0, 15_000, t0 + 7_000),
            Err(DeadmanError::Busy)
        );
        assert_eq!(
            dm.can_write_manual_fan(nz(11), 0x1804, 80, t0 + 7_000),
            Err(DeadmanError::Busy)
        );
        assert_eq!(
            dm.can_write_manual_fan(nz(11), 0x07C6, 0x00, t0 + 7_000),
            Err(DeadmanError::Busy)
        );

        // Verify manual fan register classification.
        for addr in [
            0x0751, 0x0786, 0x0787, 0x07C6, 0x0F00, 0x0F5F, 0x1804, 0x1809,
        ] {
            assert!(is_manual_fan_ec_addr(addr));
        }
        for addr in [0x0726, 0x0727, 0x0748, 0x0752, 0x0783, 0x07B9, 0x07C5] {
            assert!(!is_manual_fan_ec_addr(addr));
        }
    }

    #[test]
    fn test_deadman_claim_rejects_generation_jump_dos() {
        let mut dm = DeadmanState::new();
        let owner = core::num::NonZeroU64::new(1).unwrap();
        assert_eq!(dm.claim(owner, 1, 0, 15_000, 1_000), Ok(15_000));
        // Release & restore before testing generation jump cap on re-CLAIM
        assert!(dm.on_owner_release(owner));
        dm.on_restore_complete();
        // Jump of exactly 1_000_000 is allowed
        assert_eq!(dm.claim(owner, 1_000_001, 1, 15_000, 2_000), Ok(15_000));
        assert!(dm.on_owner_release(owner));
        dm.on_restore_complete();
        // Jump of 1_000_001 (> 1_000_000) is rejected as InvalidArgument
        assert_eq!(
            dm.claim(owner, 2_000_002, 2, 15_000, 3_000),
            Err(DeadmanError::InvalidArgument)
        );
    }

    #[test]
    fn deadman_rejects_same_owner_reclaim_before_and_after_deadline() {
        let owner = core::num::NonZeroU64::new(1).unwrap();
        let mut st = DeadmanState::new();
        assert_eq!(st.claim(owner, 1, 0, 5_000, 1_000_000_000), Ok(5_000));

        // Same owner re-CLAIM before deadline must fail with Busy (must use heartbeat).
        assert_eq!(
            st.claim(owner, 2, 0, 5_000, 2_000_000_000),
            Err(DeadmanError::Busy)
        );
        assert!(st.is_armed());
        assert!(!st.is_tripped());

        // Same owner re-CLAIM after deadline (before timer fires) must trip and return Stale.
        assert_eq!(
            st.claim(owner, 2, 0, 5_000, 7_000_000_000),
            Err(DeadmanError::Stale)
        );
        assert!(st.is_tripped());
        assert!(st.is_restore_pending());
        assert!(!st.is_armed());

        // Once restore finishes, explicit CLAIM with higher generation succeeds.
        st.on_restore_complete();
        assert_eq!(st.claim(owner, 2, 0, 5_000, 8_000_000_000), Ok(5_000));
    }
}
