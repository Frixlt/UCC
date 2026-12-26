// SPDX-License-Identifier: GPL-2.0-only
//! Strict `no_std` EC/SMRW/PWUP address, bounds, and permission validation.
//!
//! Shared between the `uwcc-rs` kernel module and host-side unit tests.

pub(crate) use super::validation_gen::{
    EC_READ_ADDR_MAX, EC_READ_ADDR_MIN, UWCC_DEADMAN_MAX_GEN_JUMP, UWCC_FAN_DUTY_MAX_RAW,
    UWCC_GPU_POWER_OP_BASE_TGP, UWCC_GPU_POWER_OP_DYNAMIC_BOOST, UWCC_MUX_MODE_MAX,
    UWCC_MUX_MODE_MIN, UWCC_PWBT_MAX_WATTS, UWCC_PWDB_MAX_WATTS, UWCC_PWUP_MAX_LEVEL,
    UWCC_SMRW_MAX_LEN, UWCC_SMRW_TABLE_LIMIT,
};
#[cfg(test)]
use super::validation_gen::{
    UWCC_DEADMAN_DEFAULT_MS, UWCC_DEADMAN_MAX_MS, UWCC_DEADMAN_MIN_MS, UWCC_HB_CLAIM,
};

const _: () = assert!(EC_READ_ADDR_MIN <= EC_READ_ADDR_MAX);
const _: () = assert!(UWCC_DEADMAN_MAX_GEN_JUMP > 0);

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
    super::validation_gen::is_valid_ec_read_addr_gen(addr)
}

/// Compile-time O(1) lookup table for page `0x07xx` EC write masks, derived directly from SSOT.
const PAGE_07_WRITE_MASK: [u8; 256] = {
    let mut table = [0u8; 256];
    let mut i = 0usize;
    while i < 256 {
        let addr = 0x0700 | (i as u16);
        let mask = super::validation_gen::ec_write_mask_gen(addr);
        assert!((mask != 0) == super::validation_gen::is_valid_ec_write_addr_gen(addr));
        table[i] = mask;
        i += 1;
    }
    table
};

/// Returns `true` if `addr` is on the explicit allowlist of safe writable EC registers.
#[inline]
pub(crate) const fn is_valid_ec_write_addr(addr: u16) -> bool {
    if (addr & 0xFF00) == 0x0700 {
        PAGE_07_WRITE_MASK[(addr & 0x00FF) as usize] != 0
    } else {
        super::validation_gen::is_valid_ec_write_addr_gen(addr)
    }
}

/// Returns the permitted write bitmask for `addr` (delegated to SSOT `validation_gen`).
#[inline]
pub(crate) const fn ec_write_mask(addr: u16) -> u8 {
    if (addr & 0xFF00) == 0x0700 {
        PAGE_07_WRITE_MASK[(addr & 0x00FF) as usize]
    } else {
        super::validation_gen::ec_write_mask_gen(addr)
    }
}

/// Returns the unconditional force-clear bitmask for `addr` (delegated to SSOT `validation_gen`).
#[inline]
pub(crate) const fn ec_write_clear_mask(addr: u16) -> u8 {
    super::validation_gen::ec_write_clear_mask_gen(addr)
}

/// Pure RMW bit calculation mirroring `uwcc_acpi_ec_rmw()` in `acpi_shim.c`.
#[cfg(test)]
pub(crate) const fn apply_ec_rmw(cur: u8, write_mask: u8, force_clear_mask: u8, val: u8) -> u8 {
    ((cur & !write_mask) | (val & write_mask)) & !force_clear_mask
}

/// Validates an `UWCC_IOC_EC_READ` request.
#[inline]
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
#[inline]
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
/// - `0x0744`: rejects `0xFF` sentinel; allows `0..=0xFE`.
/// - `0x0746` / `0x07F6`: percentage `0..=100`.
/// - `0x0783..=0x0785` (PL1/PL2/PL4): rejects `0` and `0xFF`; allows `1..=0xFE` raw watts.
/// - `0x0786` (TCC/fan default): low 7 bits in `0..=40` or `80..=120`.
/// - `0x07A6`: rejects reserved charging profile bits `0x30`.
/// - `0x07B9`: charge threshold low 7 bits `0` (off) or `20..=100`.
/// - `0x1804`/`0x1809`: raw duty `<= 200` on direct IT5571 `DCR2`/`DCR7` (`CTR = 200`).
#[inline]
pub(crate) const fn validate_ec_write_value(addr: u16, val: u8) -> Result<(), ValidationError> {
    match addr {
        0x0744 if val == 0xFF => Err(ValidationError::InvalidArgument),
        0x0746 if val > 100 => Err(ValidationError::InvalidArgument),
        0x0783..=0x0785 if val == 0 || val == 0xFF => Err(ValidationError::InvalidArgument),
        0x0786 if (val & 0x7F) > 40 && !((val & 0x7F) >= 80 && (val & 0x7F) <= 120) => {
            Err(ValidationError::InvalidArgument)
        }
        0x07A6 if (val & 0x30) == 0x30 => Err(ValidationError::InvalidArgument),
        0x07B9 if (val & 0x7F) != 0 && ((val & 0x7F) < 20 || (val & 0x7F) > 100) => {
            Err(ValidationError::InvalidArgument)
        }
        0x07F6 if val > 100 => Err(ValidationError::InvalidArgument),
        0x1804 | 0x1809 if val > UWCC_FAN_DUTY_MAX_RAW => Err(ValidationError::InvalidArgument),
        _ => Ok(()),
    }
}

/// Validates an `UWCC_IOC_SMRW` table read request.
#[inline]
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
#[inline]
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
#[inline]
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
#[inline]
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

// Dead-man constants are re-exported from `super::validation_gen` above.

/// Error returned by the pure `no_std` dead-man switch state machine.
#[cfg(test)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum DeadmanError {
    /// Caller lacks `FMODE_WRITE` or `CAP_SYS_ADMIN` (`-EPERM`).
    PermissionDenied,
    /// Invalid timeout, unknown flags, non-zero caller `owner_generation` on `CLAIM`, token exhaustion, or non-increasing `seq` (`-EINVAL`).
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

#[cfg(test)]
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
    super::validation_gen::is_manual_fan_ec_addr_gen(addr)
}

/// Returns `true` if writing `val` to `addr` activates manual fan control
/// and requires an active dead-man lease.
///
/// Per F-14, on `0x0751` only `BIT(6)` (`FAN_MODE_BOOST`, mask `0x40`) is gated by
/// the dead-man switch; non-boost performance-profile writes (`(val & 0x40) == 0`)
/// and `0x0786` (`TCC_OFFSET_C`) are outside the manual-fan dead-man domain, while
/// `is_safe_fan_auto_write(0x0751, val)` (`(val & 0xF0) == 0`) identifies a full reset.
#[allow(dead_code)]
#[inline]
pub(crate) const fn is_manual_fan_write(addr: u16, val: u8) -> bool {
    is_manual_fan_write_for_project(addr, val, 0x1A)
}

/// Returns `true` if writing `val` to `addr` on chassis `project_id` enters manual fan control.
///
/// On `0x1A` chassis, only `0x0751 BIT(6)` (`0x40`) is gated (F-14). On non-`0x1A` legacy
/// Uniwill chassis, `0x0751 BIT(7)` (`0x80`, `FAN_MODE_USER_BIT`) enables manual PWM fan
/// control and must also require an active dead-man lease (`0xC0`).
#[allow(dead_code)]
#[inline]
pub(crate) const fn is_manual_fan_write_for_project(addr: u16, val: u8, project_id: u8) -> bool {
    if addr == 0x0751 {
        let mask = if project_id != 0x1A { 0xC0 } else { 0x40 };
        (val & mask) != 0
    } else {
        is_manual_fan_ec_addr(addr)
    }
}

/// Returns the `0x0751` RMW clear mask used by `uwcc_ec_restore_fan_auto_locked()`.
#[allow(dead_code)]
#[inline]
pub(crate) const fn fan_auto_restore_0x0751_mask(project_id: u8, legacy_pwm_active: bool) -> u8 {
    if project_id != 0x1A || legacy_pwm_active {
        0xC0
    } else {
        0x40
    }
}

/// Returns `true` if writing `val` to `addr` is a safe auto-fan reset write.
#[allow(dead_code)]
#[inline]
pub(crate) const fn is_safe_fan_auto_write(addr: u16, val: u8) -> bool {
    super::validation_gen::is_safe_fan_auto_write_gen(addr, val)
}

/// Pure `no_std` state machine mirroring the hardened kernel dead-man switch in `acpi_shim.c`.
///
/// Tracks the single active file-descriptor owner (`Option<NonZeroU64>` for niche-optimized
/// layout, Opt 1 P2-5), strictly monotonic `owner_generation`, strictly increasing per-owner
/// heartbeat `seq`, monotonic lease `deadline_ns`, active timeout, lifecycle gates
/// (`suspending`, `shutting_down`, `restore_pending`), and the `DEADMAN_TRIPPED` latch.
#[cfg(test)]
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
    rebooting: bool,
    shutting_down: bool,
    restore_pending: bool,
}

#[cfg(test)]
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
            rebooting: false,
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

    /// Handles a `CLAIM` (`flags & UWCC_HB_CLAIM`) request under C03.
    ///
    /// Rejects `suspending`/`shutting_down` (`-EBUSY`), non-zero caller-supplied
    /// `owner_generation` or `seq == u64::MAX` (`-EINVAL`), `restore_pending` (`-EAGAIN`),
    /// hijacking an active untripped owner (`-EBUSY`), and token exhaustion (`>= u64::MAX - 1`).
    /// On success, issues a strictly monotonic kernel token (`owner_generation + 1`),
    /// clears `DEADMAN_TRIPPED`, binds `caller_id`, arms `deadline_ns`, and returns
    /// `(issued_generation, eff_timeout_ms)`.
    pub(crate) fn claim(
        &mut self,
        caller_id: core::num::NonZeroU64,
        caller_owner_generation: u64,
        seq: u64,
        timeout_ms: u32,
        now_ns: u64,
    ) -> Result<(u64, u32), DeadmanError> {
        let eff_timeout = Self::validate_timeout_ms(timeout_ms)?;
        if self.suspending || self.rebooting || self.shutting_down {
            return Err(DeadmanError::Busy);
        }
        if caller_owner_generation != 0 || seq == u64::MAX {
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
        if self.owner_generation >= u64::MAX - 1 {
            return Err(DeadmanError::InvalidArgument);
        }
        // Kernel-side claims advance owner_generation strictly by +1 (guarded against
        // exhaustion above), so the jump is always 1 <= UWCC_DEADMAN_MAX_GEN_JUMP
        // (asserted > 0 at compile time). Cross-step jump bounds are enforced by oracle.rs.
        let issued_gen = self.owner_generation + 1;
        self.owner_id = Some(caller_id);
        self.owner_generation = issued_gen;
        self.last_seq = seq;
        self.timeout_ms = eff_timeout;
        self.deadline_ns = now_ns.saturating_add(u64::from(eff_timeout) * 1_000_000);
        self.armed = true;
        self.tripped = false;
        Ok((issued_gen, eff_timeout))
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
        if self.suspending || self.rebooting || self.shutting_down {
            return Err(DeadmanError::Busy);
        }
        if self.tripped || self.restore_pending {
            return Err(DeadmanError::Stale);
        }
        if !self.armed {
            return Err(DeadmanError::BrokenLease);
        }
        if self.owner_id != Some(caller_id)
            || owner_generation == 0
            || self.owner_generation != owner_generation
        {
            return Err(DeadmanError::Stale);
        }
        if now_ns >= self.deadline_ns {
            self.owner_id = None;
            self.armed = false;
            self.tripped = true;
            self.restore_pending = true;
            return Err(DeadmanError::Stale);
        }
        if seq == u64::MAX || seq <= self.last_seq {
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
        if self.shutting_down || !self.armed || self.tripped {
            return;
        }
        self.owner_id = None;
        self.armed = false;
        self.tripped = true;
        self.restore_pending = true;
    }

    /// Transitions the state machine on `PM_SUSPEND_PREPARE` / `PM_HIBERNATION_PREPARE` / `PM_RESTORE_PREPARE`.
    ///
    /// Closes admission (`suspending = true`), disarms the lease, schedules restore, and
    /// latches `DEADMAN_TRIPPED` so resume requires an explicit `CLAIM(owner_generation=0)`.
    #[inline]
    pub(crate) fn on_suspend(&mut self) {
        self.suspending = true;
        self.owner_id = None;
        self.armed = false;
        self.tripped = true;
        self.restore_pending = true;
    }

    /// Transitions the state machine on `PM_POST_SUSPEND` / `PM_POST_HIBERNATION` / `PM_POST_RESTORE`.
    ///
    /// Re-opens `CLAIM` admission while keeping `tripped = true` until explicit `CLAIM`.
    #[inline]
    pub(crate) fn on_resume(&mut self) {
        self.suspending = false;
    }

    /// Transitions the state machine on `SYS_RESTART` / `SYS_HALT` / `SYS_POWER_OFF`
    /// (`uwcc_reboot_notify`: permanently closes admission via sticky `rebooting = true`
    /// immune to `on_resume()`, while keeping `shutting_down = false` so deferred restore
    /// retries are not suppressed).
    #[inline]
    pub(crate) fn on_reboot(&mut self) {
        self.rebooting = true;
        self.owner_id = None;
        self.armed = false;
        self.tripped = true;
        self.restore_pending = true;
    }

    /// Transitions the state machine on module teardown (`uwcc_acpi_exit`).
    #[inline]
    pub(crate) fn on_shutdown(&mut self) {
        self.shutting_down = true;
        self.owner_id = None;
        self.armed = false;
        self.tripped = true;
        self.restore_pending = false;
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
    pub(crate) fn can_write_manual_fan(
        &mut self,
        caller_id: core::num::NonZeroU64,
        addr: u16,
        val: u8,
        now_ns: u64,
    ) -> Result<(), DeadmanError> {
        self.can_write_manual_fan_for_project(caller_id, addr, val, 0x1A, now_ns)
    }

    /// Checks whether `caller_id` is permitted to write `val` to manual fan EC register `addr`
    /// on chassis `project_id`.
    ///
    /// Matches `acpi_shim.c` (`uwcc_ec_write_is_manual_fan`): on `0x1A` chassis only `0x0751 BIT(6)`
    /// is gated, while non-`0x1A` legacy chassis also gate `0x0751 BIT(7)` (`0xC0`).
    #[inline]
    pub(crate) fn can_write_manual_fan_for_project(
        &mut self,
        caller_id: core::num::NonZeroU64,
        addr: u16,
        val: u8,
        project_id: u8,
        now_ns: u64,
    ) -> Result<(), DeadmanError> {
        if self.suspending || self.rebooting || self.shutting_down {
            return Err(DeadmanError::Busy);
        }
        if !is_manual_fan_write_for_project(addr, val, project_id)
            || is_safe_fan_auto_write(addr, val)
        {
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
                    self.owner_id = None;
                    self.armed = false;
                    self.tripped = true;
                    self.restore_pending = true;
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
    pub(crate) const fn is_rebooting(&self) -> bool {
        self.rebooting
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
            0x0706, 0x0708, 0x0709, 0x0726, 0x0727, 0x0741, 0x0743, 0x0744, 0x0745, 0x0746, 0x074E,
            0x0751, 0x0752, 0x0767, 0x0769, 0x076A, 0x076B, 0x0783, 0x0784, 0x0785, 0x0786, 0x0787,
            0x078C, 0x07A6, 0x07AB, 0x07B9, 0x07C5, 0x07C6, 0x07C7, 0x07CC, 0x07E8, 0x07F4, 0x07F5,
            0x07F6, 0x0F00, 0x0F5C, 0x0F5F, 0x1804, 0x1809,
        ] {
            assert_eq!(
                validate_ec_write(addr, 0, true, true),
                Ok(()),
                "expected 0x{addr:04X} to be writable"
            );
        }

        // Dangerous removed registers, inactive N133MRO62 registers (0x0748..=0x074B, 0x07D0,
        // 0x07E2..=0x07E5), and N133MRO62 forbidden zones (EC flash/reset magic, Keil overlay,
        // I2C TX/RX buffer, direct PWM without watchdog) must be strictly rejected.
        for addr in [
            0x0748, 0x0749, 0x074A, 0x074B, 0x0753, 0x0759, 0x075A, 0x0762, 0x077E, 0x077F, 0x0780,
            0x0781, 0x07A4, 0x07A5, 0x07C3, 0x07D0, 0x07E2, 0x07E3, 0x07E4, 0x07E5, 0x07F8, 0x07FD,
            0x07FE, 0x07FF, 0x0800, 0x09E9, 0x0AFF, 0x0DFF, 0x0F60, 0x0F80, 0x0FA0,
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
        assert_eq!(ec_write_mask(0x0767), 0x13); // ONLY BIT(4) USB sleep charge + BIT(1) Touchpad + BIT(0) WinLock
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
            0x0706, 0x0746, 0x0752, 0x0783, 0x0786, 0x0787, 0x0F00, 0x0F5F, 0x1804, 0x1809,
        ] {
            assert_eq!(
                ec_write_mask(addr),
                0xFF,
                "expected 0x{addr:04X} to have full 0xFF write mask"
            );
        }

        // Non-allowlisted registers (incl. inactive N133MRO62 registers) receive 0x00 mask.
        for addr in [
            0x043E, 0x0740, 0x0748, 0x0749, 0x074A, 0x074B, 0x0753, 0x0762, 0x07A4, 0x07A5, 0x0770,
            0x07D0, 0x07E2, 0x07E3, 0x07E4, 0x07E5,
        ] {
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
        for addr in [0x07B9, 0x07CC, 0x0F00, 0x0F5F, 0x1804, 0x1809] {
            assert_eq!(validate_ec_write(addr, 0, true, true), Ok(()));
        }
        for addr in [0x0748, 0x074B, 0x07D0, 0x07E2, 0x07E5] {
            assert_eq!(
                validate_ec_write(addr, 0, true, true),
                Err(ValidationError::ReadOnlyOrForbidden)
            );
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
        let mut dm = DeadmanState::new();
        assert!(!dm.is_armed());
        assert!(!dm.is_tripped());
        assert_eq!(dm.owner_generation(), 0);

        // Rev 4 P0-1 / P0-4: legacy bypass at owner_generation == 0 is removed.
        for (addr, val) in [
            (0x0751, 0x40),
            (0x0751, 0xC0),
            (0x0751, 0x50),
            (0x0787, 0x01),
            (0x07C6, 0x04),
            (0x07C6, 0x07),
            (0x1804, 100),
            (0x1809, 100),
            (0x0F00, 0x55),
        ] {
            assert!(is_manual_fan_write(addr, val));
            assert!(!is_safe_fan_auto_write(addr, val));
            assert_eq!(
                dm.can_write_manual_fan(nz(100), addr, val, 1_000),
                Err(DeadmanError::BrokenLease),
                "expected legacy bypass to be rejected for 0x{addr:04X}=0x{val:02X}"
            );
        }

        // F-14: Non-boost 0x0751 writes ((val & 0x40) == 0) and 0x0786 (TCC_OFFSET_C)
        // are outside the manual-fan dead-man domain and do not require an active lease.
        for (addr, val) in [
            (0x0751, 0x00),
            (0x0751, 0x10),
            (0x0751, 0x3F),
            (0x0751, 0x80),
            (0x0751, 0xB0),
            (0x0786, 0x00),
            (0x0786, 0x0A),
        ] {
            assert!(!is_manual_fan_write(addr, val));
            assert_eq!(
                dm.can_write_manual_fan(nz(100), addr, val, 1_000),
                Ok(()),
                "expected non-manual write 0x{addr:04X}=0x{val:02X} to succeed without deadman"
            );
        }

        // Safe auto-fan resets (all writable control bits cleared, plus TCC reset 0x0786=0x00)
        // remain allowed even without an owner.
        for (addr, val) in [
            (0x0751, 0x00),
            (0x0751, 0x0F),
            (0x0786, 0x00),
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
        assert!(!is_safe_fan_auto_write(0x0786, 0x01));

        // Manual-fan control bits (0x0751 BIT(6) boost, 0x07C6 BIT(1..0)) MUST NOT bypass dead-man switch.
        for (addr, val) in [(0x0751, 0x7F), (0x07C6, 0x03)] {
            assert!(is_manual_fan_write(addr, val));
            assert!(!is_safe_fan_auto_write(addr, val));
            assert_eq!(
                dm.can_write_manual_fan(nz(100), addr, val, 1_000),
                Err(DeadmanError::BrokenLease)
            );
        }

        // Non-0x1A legacy chassis gate 0x0751 BIT(7) (0x80) as manual fan control as well.
        for val in [0x80u8, 0x90u8, 0xB0u8, 0xC0u8] {
            assert!(is_manual_fan_write_for_project(0x0751, val, 0x18));
            assert_eq!(
                dm.can_write_manual_fan_for_project(nz(100), 0x0751, val, 0x18, 1_000),
                Err(DeadmanError::BrokenLease)
            );
        }
        assert_eq!(
            dm.can_write_manual_fan_for_project(nz(100), 0x0751, 0x80, 0x1A, 1_000),
            Ok(())
        );
    }

    #[test]
    fn deadman_claim_kernel_issued_token_and_active_owner_hijack_protection() {
        let mut dm = DeadmanState::new();
        // Regular heartbeat without CLAIM fails with BrokenLease (-EPIPE).
        assert_eq!(
            dm.heartbeat(nz(100), 1, 1, 0, 1_000),
            Err(DeadmanError::BrokenLease)
        );

        // C03: Caller-supplied non-zero owner_generation or seq == u64::MAX is rejected on CLAIM.
        assert_eq!(
            dm.claim(nz(100), 1, 0, 0, 1_000),
            Err(DeadmanError::InvalidArgument)
        );
        assert_eq!(
            dm.claim(nz(100), u64::MAX, 0, 0, 1_000),
            Err(DeadmanError::InvalidArgument)
        );
        assert_eq!(
            dm.claim(nz(100), 0, u64::MAX, 0, 1_000),
            Err(DeadmanError::InvalidArgument)
        );

        // First CLAIM with owner_generation == 0 and default timeout (0 -> 15000 ms) issues token 1.
        let t0 = 1_000_000_000u64;
        assert_eq!(dm.claim(nz(100), 0, 0, 0, t0), Ok((1, 15_000)));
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

        // Another caller cannot hijack an active untripped lease.
        assert_eq!(
            dm.claim(nz(200), 0, 10, 10_000, t0 + 2_000),
            Err(DeadmanError::Busy)
        );
        assert_eq!(dm.owner_id(), Some(nz(100)));
        assert_eq!(dm.owner_generation(), 1);

        // Active owner cannot re-CLAIM while armed (must renew via HEARTBEAT).
        assert_eq!(
            dm.claim(nz(100), 0, 0, 10_000, t0 + 3_000),
            Err(DeadmanError::Busy)
        );
        assert_eq!(dm.owner_generation(), 1);

        // Once active owner releases and restore completes, another daemon receives monotonic token 2.
        assert!(dm.on_owner_release(nz(100)));
        assert!(dm.is_restore_pending());
        assert_eq!(
            dm.claim(nz(200), 0, 10, 10_000, t0 + 5_000),
            Err(DeadmanError::TryAgain)
        );
        dm.on_restore_complete();
        assert_eq!(
            dm.claim(nz(200), 0, 10, 10_000, t0 + 6_000),
            Ok((2, 10_000))
        );
        assert_eq!(dm.owner_id(), Some(nz(200)));
        assert_eq!(dm.owner_generation(), 2);
        assert_eq!(
            dm.can_write_manual_fan(nz(200), 0x1804, 120, t0 + 7_000),
            Ok(())
        );
        assert_eq!(
            dm.can_write_manual_fan(nz(100), 0x1804, 120, t0 + 7_000),
            Err(DeadmanError::Busy)
        );
        // Old owner heartbeat with old token is rejected as Stale.
        assert_eq!(
            dm.heartbeat(nz(100), 1, 11, 10_000, t0 + 7_000),
            Err(DeadmanError::Stale)
        );
        // Even if old owner guesses token 2, wrong fd ctx is rejected.
        assert_eq!(
            dm.heartbeat(nz(100), 2, 11, 10_000, t0 + 7_000),
            Err(DeadmanError::Stale)
        );
        // Current owner with token 0 or stale token 1 is rejected as Stale.
        assert_eq!(
            dm.heartbeat(nz(200), 0, 11, 10_000, t0 + 7_000),
            Err(DeadmanError::Stale)
        );
        assert_eq!(
            dm.heartbeat(nz(200), 1, 11, 10_000, t0 + 7_000),
            Err(DeadmanError::Stale)
        );
    }

    #[test]
    fn deadman_heartbeat_strict_seq_deadline_and_inherited_fd() {
        let mut dm = DeadmanState::new();
        let t0 = 5_000_000_000u64;
        let (tok, eff) = dm.claim(nz(42), 0, 5, 10_000, t0).expect("claim");
        assert_eq!((tok, eff), (1, 10_000));
        let deadline = dm.deadline_ns();

        // Strict progression: seq == last_seq, seq < last_seq, and seq == u64::MAX are rejected.
        assert_eq!(
            dm.heartbeat(nz(42), tok, u64::MAX, 10_000, t0 + 1_000),
            Err(DeadmanError::InvalidArgument)
        );
        assert_eq!(
            dm.heartbeat(nz(42), tok, 5, 10_000, t0 + 1_000),
            Err(DeadmanError::InvalidArgument)
        );
        assert_eq!(
            dm.heartbeat(nz(42), tok, 4, 10_000, t0 + 1_000),
            Err(DeadmanError::InvalidArgument)
        );
        assert_eq!(dm.heartbeat(nz(42), tok, 6, 8_000, t0 + 2_000), Ok(8_000));
        assert_eq!(dm.last_seq(), 6);
        assert_eq!(dm.timeout_ms(), 8_000);
        assert_ne!(dm.deadline_ns(), deadline);

        // Inherited fd replaying stale seq=6 cannot extend the lease.
        assert_eq!(
            dm.heartbeat(nz(42), tok, 6, 30_000, t0 + 3_000),
            Err(DeadmanError::InvalidArgument)
        );
        assert_eq!(dm.timeout_ms(), 8_000);
        assert_eq!(dm.last_seq(), 6);

        // Next strictly increasing seq succeeds before deadline.
        assert_eq!(dm.heartbeat(nz(42), tok, 7, 12_000, t0 + 4_000), Ok(12_000));
        assert_eq!(dm.last_seq(), 7);
        let new_deadline = dm.deadline_ns();

        // Manual fan write at or past deadline trips the switch and is rejected with Stale.
        assert_eq!(
            dm.can_write_manual_fan(nz(42), 0x1804, 150, new_deadline - 1),
            Ok(())
        );
        assert_eq!(
            dm.can_write_manual_fan(nz(42), 0x1804, 150, new_deadline),
            Err(DeadmanError::Stale)
        );
        assert!(dm.is_tripped());
        assert!(!dm.is_armed());
        assert!(dm.is_restore_pending());
        assert_eq!(dm.owner_id(), None);
        assert_eq!(
            dm.can_write_manual_fan(nz(42), 0x1804, 150, new_deadline + 1),
            Err(DeadmanError::Stale)
        );

        // Heartbeat at or past deadline on an active armed lease trips the switch directly.
        dm.on_restore_complete();
        let (tok2, _) = dm
            .claim(nz(42), 0, 10, 12_000, new_deadline + 10)
            .expect("re-claim after restore");
        assert_eq!(tok2, 2);
        let deadline2 = dm.deadline_ns();
        assert!(!dm.is_tripped());
        assert!(dm.is_armed());
        assert!(!dm.is_restore_pending());
        assert_eq!(
            dm.heartbeat(nz(42), tok2, 11, 12_000, deadline2),
            Err(DeadmanError::Stale)
        );
        assert!(dm.is_tripped());
        assert!(!dm.is_armed());
        assert!(dm.is_restore_pending());
        assert_eq!(dm.owner_id(), None);
    }

    #[test]
    fn deadman_timeout_trip_and_restore_pending_gate() {
        let mut dm = DeadmanState::new();
        let t0 = 10_000_000_000u64;
        let (tok1, eff1) = dm.claim(nz(7), 0, 1, 5_000, t0).expect("claim 1");
        assert_eq!((tok1, eff1), (1, 5_000));
        assert_eq!(dm.heartbeat(nz(7), tok1, 2, 5_000, t0 + 1_000), Ok(5_000));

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
            dm.claim(nz(7), 0, 0, 15_000, t0 + 2_000),
            Err(DeadmanError::TryAgain)
        );
        dm.on_restore_complete();
        assert!(!dm.is_restore_pending());

        // Regular heartbeat cannot clear DEADMAN_TRIPPED.
        assert_eq!(
            dm.heartbeat(nz(7), tok1, 3, 5_000, t0 + 3_000),
            Err(DeadmanError::Stale)
        );
        assert!(dm.is_tripped());

        // Explicit CLAIM issues strictly newer token (2), clears trip, and re-arms.
        let (tok2, eff2) = dm.claim(nz(7), 0, 0, 15_000, t0 + 4_000).expect("claim 2");
        assert_eq!((tok2, eff2), (2, 15_000));
        assert!(tok2 > tok1);
        assert!(!dm.is_tripped());
        assert!(dm.is_armed());
        assert_eq!(
            dm.can_write_manual_fan(nz(7), 0x1804, 100, t0 + 5_000),
            Ok(())
        );
        // Old token is rejected after re-CLAIM.
        assert_eq!(
            dm.heartbeat(nz(7), tok1, 1, 15_000, t0 + 5_000),
            Err(DeadmanError::Stale)
        );
    }

    #[test]
    fn deadman_pm_suspend_shutdown_and_owner_release() {
        let mut dm = DeadmanState::new();
        let t0 = 20_000_000_000u64;
        let (tok1, _) = dm.claim(nz(11), 0, 0, 15_000, t0).expect("claim 1");
        assert_eq!(tok1, 1);
        assert_eq!(
            dm.heartbeat(nz(11), tok1, 1, 15_000, t0 + 1_000),
            Ok(15_000)
        );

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
            dm.claim(nz(11), 0, 0, 15_000, t0 + 2_000),
            Err(DeadmanError::Busy)
        );
        assert_eq!(
            dm.heartbeat(nz(11), tok1, 2, 15_000, t0 + 2_000),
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
            dm.claim(nz(11), 0, 0, 15_000, t0 + 3_000),
            Err(DeadmanError::TryAgain)
        );
        dm.on_restore_complete();

        // Post-resume regular heartbeat must fail with Stale.
        assert_eq!(
            dm.heartbeat(nz(11), tok1, 2, 15_000, t0 + 4_000),
            Err(DeadmanError::Stale)
        );

        // Explicit CLAIM issues fresh kernel token (2) and restores control after resume.
        assert_eq!(dm.claim(nz(11), 0, 0, 15_000, t0 + 5_000), Ok((2, 15_000)));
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

        // Reboot permanently closes admission via sticky rebooting=true (immune to on_resume())
        // while scheduling restore_pending=true.
        dm.on_restore_complete();
        dm.on_reboot();
        assert!(dm.is_rebooting());
        assert!(dm.is_restore_pending());
        assert!(!dm.is_shutting_down());
        dm.on_resume();
        assert!(dm.is_rebooting());
        assert_eq!(
            dm.claim(nz(11), 0, 0, 15_000, t0 + 6_500),
            Err(DeadmanError::Busy)
        );

        // Module exit / shutdown permanently closes admission and clears restore_pending.
        dm.on_shutdown();
        assert!(dm.is_shutting_down());
        assert!(!dm.is_restore_pending());
        assert_eq!(
            dm.claim(nz(11), 0, 0, 15_000, t0 + 7_000),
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

        // Verify manual fan register classification (0x0786 TCC_OFFSET_C is non-manual per F-14).
        for addr in [0x0751, 0x0787, 0x07C6, 0x0F00, 0x0F5F, 0x1804, 0x1809] {
            assert!(is_manual_fan_ec_addr(addr));
        }
        for addr in [0x0726, 0x0727, 0x0752, 0x0783, 0x0786, 0x07B9, 0x07C5] {
            assert!(!is_manual_fan_ec_addr(addr));
        }
    }

    #[test]
    fn test_deadman_claim_rejects_caller_supplied_gen_and_exhaustion() {
        let mut dm = DeadmanState::new();
        let owner = core::num::NonZeroU64::new(1).unwrap();
        assert_eq!(
            dm.claim(owner, 42, 0, 15_000, 1_000),
            Err(DeadmanError::InvalidArgument)
        );
        assert_eq!(dm.claim(owner, 0, 0, 15_000, 1_000), Ok((1, 15_000)));
        assert!(dm.on_owner_release(owner));
        dm.on_restore_complete();
        // Last valid token boundary: u64::MAX - 2 increments to u64::MAX - 1.
        dm.owner_generation = u64::MAX - 2;
        assert_eq!(
            dm.claim(owner, 0, 1, 15_000, 2_000),
            Ok((u64::MAX - 1, 15_000))
        );
        assert!(dm.on_owner_release(owner));
        dm.on_restore_complete();
        // Exhaustion boundary: u64::MAX - 1 cannot increment further.
        assert_eq!(
            dm.claim(owner, 0, 2, 15_000, 3_000),
            Err(DeadmanError::InvalidArgument)
        );
    }

    #[test]
    fn deadman_rejects_same_owner_reclaim_before_and_after_deadline() {
        let owner = core::num::NonZeroU64::new(1).unwrap();
        let mut st = DeadmanState::new();
        assert_eq!(st.claim(owner, 0, 0, 5_000, 1_000_000_000), Ok((1, 5_000)));

        // Same owner re-CLAIM before deadline must fail with Busy (must use heartbeat).
        assert_eq!(
            st.claim(owner, 0, 0, 5_000, 2_000_000_000),
            Err(DeadmanError::Busy)
        );
        assert!(st.is_armed());
        assert!(!st.is_tripped());

        // Same owner re-CLAIM after deadline (before timer fires) must trip and return Stale.
        assert_eq!(
            st.claim(owner, 0, 0, 5_000, 7_000_000_000),
            Err(DeadmanError::Stale)
        );
        assert!(st.is_tripped());
        assert!(st.is_restore_pending());
        assert!(!st.is_armed());

        // Once restore finishes, explicit CLAIM issues monotonic token 2.
        st.on_restore_complete();
        assert_eq!(st.claim(owner, 0, 0, 5_000, 8_000_000_000), Ok((2, 5_000)));
    }

    #[test]
    fn legacy_chassis_0x0751_bit7_requires_deadman_and_restore_clears_0xc0() {
        // On non-0x1A legacy chassis, 0x0751 BIT(7) (0x80) is manual fan control.
        assert!(is_manual_fan_write_for_project(0x0751, 0x80, 0x15));
        assert!(is_manual_fan_write_for_project(0x0751, 0x40, 0x15));
        assert!(!is_manual_fan_write_for_project(0x0751, 0x00, 0x15));
        // On 0x1A chassis, BIT(7) stays outside manual-fan gate per F-14, while BIT(6) is gated.
        assert!(!is_manual_fan_write_for_project(0x0751, 0x80, 0x1A));
        assert!(is_manual_fan_write_for_project(0x0751, 0x40, 0x1A));

        // Dead-man auto-fan restore mask clears BIT(7)|BIT(6) (0xC0) on legacy chassis
        // or whenever legacy PWM (0x1804/0x1809) was written, and keeps 0x40 on pure 0x1A RamFan 1.5.
        assert_eq!(fan_auto_restore_0x0751_mask(0x15, false), 0xC0);
        assert_eq!(fan_auto_restore_0x0751_mask(0x15, true), 0xC0);
        assert_eq!(fan_auto_restore_0x0751_mask(0x1A, true), 0xC0);
        assert_eq!(fan_auto_restore_0x0751_mask(0x1A, false), 0x40);
    }

    #[test]
    fn tcc_offset_0x0786_enforces_40c_cap() {
        assert_eq!(validate_ec_write_value(0x0786, 0), Ok(()));
        assert_eq!(validate_ec_write_value(0x0786, 40), Ok(()));
        assert_eq!(validate_ec_write_value(0x0786, 0x80 | 40), Ok(()));
        assert_eq!(
            validate_ec_write_value(0x0786, 41),
            Err(ValidationError::InvalidArgument)
        );
        assert_eq!(
            validate_ec_write_value(0x0786, 0x80 | 41),
            Err(ValidationError::InvalidArgument)
        );
        // AMD direct TCC range (80..=120 C) is permitted; values above 120 are rejected.
        assert_eq!(validate_ec_write_value(0x0786, 0x80 | 80), Ok(()));
        assert_eq!(validate_ec_write_value(0x0786, 0x80 | 120), Ok(()));
        assert_eq!(
            validate_ec_write_value(0x0786, 0x80 | 121),
            Err(ValidationError::InvalidArgument)
        );
        // Storage drain target percent (0x07F6) must be within 0..=100.
        assert_eq!(validate_ec_write_value(0x07F6, 30), Ok(()));
        assert_eq!(validate_ec_write_value(0x07F6, 100), Ok(()));
        assert_eq!(
            validate_ec_write_value(0x07F6, 101),
            Err(ValidationError::InvalidArgument)
        );
    }
}
