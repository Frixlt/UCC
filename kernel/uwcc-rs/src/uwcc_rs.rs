// SPDX-License-Identifier: GPL-2.0-only
//! Rust-for-Linux kernel module for Uniwill `INOU0000` EC/WMI/hwmon (`/dev/uwcc`).
//!
//! Target kernel: Linux 7.3+ with `CONFIG_RUST=y`.
//!
//! Architecture:
//! - Driver state, strict EC/SMRW/PWUP/GPU-power/MUX validation (`validation.rs`),
//!   64-entry monotonic WMI event ring buffer (`ring_buffer.rs`), and
//!   ioctl/WMI dispatch entry points live in Rust.
//! - Minimal C FFI (`acpi_shim.c`) wraps Linux 7.3 ACPI (`INOU0000`),
//!   `struct wmi_driver`, `hwmon_device_register_with_info`, IRQ-safe
//!   `spinlock_t`, and `/dev/uwcc` `miscdevice` (`file_operations`).

mod ring_buffer;
mod validation;
#[rustfmt::skip]
mod validation_gen;

use core::cell::UnsafeCell;
use core::ffi::c_ulong;
use core::marker::PhantomData;
use core::mem::size_of;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use kernel::prelude::*;

pub use ring_buffer::WmiEvent;
use ring_buffer::WmiRingBuffer;
use validation::{
    ec_write_clear_mask, ec_write_mask, validate_ec_read, validate_ec_write,
    validate_ec_write_value, validate_gpu_power, validate_mux_set, validate_pwup, validate_smrw,
};

// ---------------------------------------------------------------------------
// UAPI ABI mirrors (must match include/uapi/uwcc.h byte-for-byte)
// ---------------------------------------------------------------------------

const UWCC_API_VERSION: u32 = 1;
const UWCC_FLAG_HAS_HWMON: u32 = 1 << 4;

const ERRNO_EINVAL: i32 = -22;
const ERRNO_ENODEV: i32 = -19;

/// UAPI payload for `UWCC_IOC_EC_READ` and `UWCC_IOC_EC_WRITE` (`struct uwcc_ec_reg`).
#[repr(C)]
#[derive(Copy, Clone)]
pub struct UwccEcReg {
    addr: u16,
    val: u8,
    _pad: u8,
}

/// UAPI payload for `UWCC_IOC_SMRW` (`struct uwcc_smrw`).
#[repr(C)]
#[derive(Copy, Clone)]
pub struct UwccSmrw {
    offset: u16,
    len: u16,
    data: [u8; 64],
}

/// UAPI payload for `UWCC_IOC_PWUP` (`struct uwcc_pwup`).
#[repr(C)]
#[derive(Copy, Clone)]
pub struct UwccPwup {
    enable: u32,
    level: u32,
}

/// UAPI payload for `UWCC_IOC_GET_INFO` (`struct uwcc_info`).
#[repr(C)]
#[derive(Copy, Clone)]
pub struct UwccInfo {
    /// UAPI ABI version (`UWCC_API_VERSION`).
    pub api_version: u32,
    /// Uniwill chassis project ID read from EC (`0x0740`).
    pub project_id: u32,
    /// Encoded EC firmware version.
    pub ec_version: u32,
    /// Capability bitmask (`UWCC_FLAG_*`).
    pub flags: u32,
}

const _: () = assert!(size_of::<UwccEcReg>() == 4);
const _: () = assert!(size_of::<UwccSmrw>() == 68);
const _: () = assert!(size_of::<UwccPwup>() == 8);
/// UAPI payload for `UWCC_IOC_GPU_POWER` (`struct uwcc_gpu_power`).
#[repr(C)]
#[derive(Copy, Clone)]
pub struct UwccGpuPower {
    op: u32,
    value: u32,
}

/// UAPI payload for `UWCC_IOC_MUX_GET` and `UWCC_IOC_MUX_SET` (`struct uwcc_mux_state`).
#[repr(C)]
#[derive(Copy, Clone)]
pub struct UwccMuxState {
    active_gpu: u32,
    boot_mode: u32,
}

const _: () = assert!(size_of::<UwccInfo>() == 16);
const _: () = assert!(size_of::<WmiEvent>() == 16);
const _: () = assert!(size_of::<UwccGpuPower>() == 8);
const _: () = assert!(size_of::<UwccMuxState>() == 8);

// ---------------------------------------------------------------------------
// FFI declarations for acpi_shim.c
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct UwccAcpiCaps {
    project_id: u32,
    ec_version: u32,
    flags: u32,
}

extern "C" {
    fn uwcc_acpi_init(out_caps: *mut UwccAcpiCaps) -> i32;
    fn uwcc_acpi_exit();
    fn uwcc_misc_register() -> i32;
    fn uwcc_misc_deregister();
    fn uwcc_acpi_ec_read(addr: u16, out_val: *mut u8) -> i32;
    fn uwcc_acpi_ec_rmw(
        owner_ctx: *const core::ffi::c_void,
        expected_gen: u64,
        addr: u16,
        write_mask: u8,
        force_clear_mask: u8,
        val: u8,
    ) -> i32;
    fn uwcc_acpi_smrw(offset: u16, len: u16, out_buf: *mut u8) -> i32;
    fn uwcc_acpi_pwup(enable: u32, level: u32) -> i32;
    fn uwcc_acpi_gpu_power(op: u32, value: u32) -> i32;
    fn uwcc_acpi_mux_get(out_active_gpu: *mut u32, out_boot_mode: *mut u32) -> i32;
    fn uwcc_acpi_mux_set(boot_mode: u32) -> i32;
    fn uwcc_hwmon_register() -> i32;
    fn uwcc_hwmon_unregister();
    fn uwcc_state_lock_irqsave() -> c_ulong;
    fn uwcc_state_unlock_irqrestore(flags: c_ulong);
    fn uwcc_ktime_get_ns() -> u64;
    fn uwcc_wmi_wake_all();
}

// ---------------------------------------------------------------------------
// Shared driver state (guarded by IRQ-safe C spinlock `uwcc_state_lock`)
// ---------------------------------------------------------------------------

struct DriverState {
    ring: WmiRingBuffer,
}

impl DriverState {
    const fn new() -> Self {
        Self {
            ring: WmiRingBuffer::new(),
        }
    }
}

struct StateCell(UnsafeCell<DriverState>);

// SAFETY: Every access to `StateCell` is serialized through `with_state()`,
// which acquires and releases the IRQ-safe C spinlock `uwcc_state_lock`.
unsafe impl Sync for StateCell {}

struct InfoCell(UnsafeCell<UwccInfo>);

// SAFETY: Written once during `UwccModule::init()` before `/dev/uwcc` is
// registered and read-only thereafter (synchronized via `UWCC_READY`).
unsafe impl Sync for InfoCell {}

static WMI_READY: AtomicBool = AtomicBool::new(false);
static UWCC_READY: AtomicBool = AtomicBool::new(false);
static WMI_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);
static DRIVER_STATE: StateCell = StateCell(UnsafeCell::new(DriverState::new()));
static DRIVER_INFO: InfoCell = InfoCell(UnsafeCell::new(UwccInfo {
    api_version: UWCC_API_VERSION,
    project_id: 0,
    ec_version: 0,
    flags: 0,
}));

struct StateGuard {
    flags: c_ulong,
    _not_send: PhantomData<*mut ()>,
}

impl Drop for StateGuard {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: `StateGuard` is `!Send`, so drop runs on the same CPU that acquired
        // `uwcc_state_lock` via `uwcc_state_lock_irqsave`.
        unsafe { uwcc_state_unlock_irqrestore(self.flags) };
    }
}

#[inline]
fn with_state<R>(f: impl FnOnce(&mut DriverState) -> R) -> R {
    // SAFETY: Acquires `uwcc_state_lock` with IRQs saved to serialize access to `DRIVER_STATE`.
    let _guard = StateGuard {
        flags: unsafe { uwcc_state_lock_irqsave() },
        _not_send: PhantomData,
    };
    // SAFETY: `uwcc_state_lock` is held for the lifetime of `_guard`, granting exclusive access.
    let state = unsafe { &mut *DRIVER_STATE.0.get() };
    f(state)
}

fn c_ret_to_result(ret: i32) -> Result {
    if ret == 0 {
        Ok(())
    } else {
        Err(Error::from_errno(ret))
    }
}

// ---------------------------------------------------------------------------
// Exported C FFI entry points called by acpi_shim.c (/dev/uwcc & WMI driver)
// ---------------------------------------------------------------------------

/// Reports whether the driver is initialized and ready to serve `/dev/uwcc`.
#[no_mangle]
pub extern "C" fn uwcc_rs_is_ready() -> bool {
    UWCC_READY.load(Ordering::Acquire)
}

/// Callback invoked from `acpi_shim.c` upon receiving a Uniwill WMI event.
#[no_mangle]
pub extern "C" fn uwcc_rs_on_wmi_event(code: u32, payload: u32) {
    // SAFETY: `uwcc_ktime_get_ns` is a pure read of the kernel monotonic clock.
    let ts = unsafe { uwcc_ktime_get_ns() };
    let event = WmiEvent {
        timestamp_ns: ts,
        code,
        payload,
    };

    let pushed = with_state(|s| {
        if !WMI_READY.load(Ordering::Acquire) {
            return false;
        }
        let _ = s.ring.push(event);
        WMI_WRITE_SEQ.store(s.ring.write_seq(), Ordering::Release);
        true
    });

    if pushed {
        // SAFETY: Wakes sleepers on the static waitqueue in acpi_shim.c.
        unsafe { uwcc_wmi_wake_all() };
    }
}

/// Returns the initial monotonic sequence cursor for a newly opened `/dev/uwcc` fd.
///
/// Starts at the live tail (`write_seq()`) so reopened `/dev/uwcc` handles do not
/// replay stale historical events already in the ring buffer.
#[no_mangle]
pub extern "C" fn uwcc_rs_wmi_open_cursor() -> u64 {
    WMI_WRITE_SEQ.load(Ordering::Acquire)
}

/// Peeks the next unread WMI event for a reader at `read_seq` without mutating the ring.
///
/// Returns `1` if an event was copied into `out_event`, `0` if the ring is empty and
/// the driver is ready, `-1` if the ring is empty and shutting down, or `-EINVAL` (`-22`) on null pointers.
///
/// # Safety
///
/// `out_event` and `out_next_seq` must be either null or valid, writable, properly aligned
/// pointers. `out_skipped` may be null or a valid writable pointer.
#[no_mangle]
pub unsafe extern "C" fn uwcc_rs_wmi_peek(
    read_seq: u64,
    out_event: *mut WmiEvent,
    out_next_seq: *mut u64,
    out_skipped: *mut u64,
) -> i32 {
    if out_event.is_null() || out_next_seq.is_null() {
        return ERRNO_EINVAL;
    }

    let cur_write_seq = WMI_WRITE_SEQ.load(Ordering::Acquire);
    let behind = cur_write_seq.wrapping_sub(read_seq);
    if (behind == 0 || behind > (1u64 << 63)) && UWCC_READY.load(Ordering::Acquire) {
        return 0;
    }

    let res = with_state(|s| match s.ring.peek_at(read_seq) {
        Some(item) => Ok(item),
        None => Err(UWCC_READY.load(Ordering::Acquire)),
    });

    match res {
        Ok((ev, next_seq, skipped)) => {
            // SAFETY: Pointers were checked non-null and point to valid caller stack locals.
            unsafe {
                *out_event = ev;
                *out_next_seq = next_seq;
                if !out_skipped.is_null() {
                    *out_skipped = skipped;
                }
            }
            1
        }
        Err(true) => 0,
        Err(false) => -1,
    }
}

/// Returns `true` if unread WMI events exist after `read_seq` (lock-free via `WMI_WRITE_SEQ`).
#[inline]
fn wmi_has_unread_at(read_seq: u64) -> bool {
    let behind = WMI_WRITE_SEQ.load(Ordering::Acquire).wrapping_sub(read_seq);
    behind > 0 && behind <= (1u64 << 63)
}

/// Evaluates `/dev/uwcc` poll readiness at `read_seq` lock-free via `WMI_WRITE_SEQ`.
///
/// Returns `1` if unread data is available, `-1` if empty and shutting down, or `0` otherwise.
#[no_mangle]
pub extern "C" fn uwcc_rs_wmi_poll_state(read_seq: u64) -> i32 {
    if wmi_has_unread_at(read_seq) {
        1
    } else if !UWCC_READY.load(Ordering::Acquire) {
        if wmi_has_unread_at(read_seq) {
            1
        } else {
            -1
        }
    } else {
        0
    }
}

/// Waitqueue predicate for blocking `read()` on `/dev/uwcc` at per-fd cursor `read_seq`.
#[no_mangle]
pub extern "C" fn uwcc_rs_wmi_has_data_or_shutdown_at(read_seq: u64) -> bool {
    !UWCC_READY.load(Ordering::Acquire) || wmi_has_unread_at(read_seq)
}

/// Handles `UWCC_IOC_GET_INFO` lock-free (read-only after init).
///
/// # Safety
///
/// `out_info` must be either null or a valid, writable, properly aligned pointer to `UwccInfo`.
#[no_mangle]
pub unsafe extern "C" fn uwcc_rs_ioctl_get_info(out_info: *mut UwccInfo) -> i32 {
    if out_info.is_null() {
        return ERRNO_EINVAL;
    }
    if !UWCC_READY.load(Ordering::Acquire) {
        return ERRNO_ENODEV;
    }

    // SAFETY: `DRIVER_INFO` is written once during `UwccModule::init()` before
    // `uwcc_misc_register()` exposes `/dev/uwcc` and is immutable thereafter.
    // `out_info` is non-null and points to a valid `struct uwcc_info`.
    unsafe {
        *out_info = *DRIVER_INFO.0.get();
    }
    0
}

/// Validates and dispatches `UWCC_IOC_EC_READ`.
///
/// # Safety
///
/// `reg` must be either null or a valid, readable and writable pointer to `UwccEcReg`.
#[no_mangle]
pub unsafe extern "C" fn uwcc_rs_ioctl_ec_read(reg: *mut UwccEcReg) -> i32 {
    if reg.is_null() {
        return ERRNO_EINVAL;
    }
    if !uwcc_rs_is_ready() {
        return ERRNO_ENODEV;
    }

    // SAFETY: `reg` is a valid kernel stack pointer copied from userspace by acpi_shim.c.
    let req = unsafe { &mut *reg };
    if let Err(err) = validate_ec_read(req.addr, req._pad) {
        return err.to_errno();
    }

    let mut val: u8 = 0;
    // SAFETY: `val` is a valid stack pointer; acpi_shim serializes EC access.
    let ret = unsafe { uwcc_acpi_ec_read(req.addr, &mut val) };
    if ret != 0 {
        return ret;
    }

    req.val = val;
    0
}

/// Validates permissions and EC allowlist, then dispatches `UWCC_IOC_EC_WRITE`
/// via atomic kernel-side RMW with the register's bitmask policy.
///
/// # Safety
///
/// `reg` must be either null or a valid, readable pointer to `UwccEcReg`.
#[no_mangle]
pub unsafe extern "C" fn uwcc_rs_ioctl_ec_write(
    owner_ctx: *const core::ffi::c_void,
    expected_gen: u64,
    reg: *const UwccEcReg,
    writable: bool,
    sys_admin: bool,
) -> i32 {
    if reg.is_null() {
        return ERRNO_EINVAL;
    }
    if !uwcc_rs_is_ready() {
        return ERRNO_ENODEV;
    }

    // SAFETY: `reg` is a valid kernel stack pointer copied from userspace by acpi_shim.c.
    let req = unsafe { &*reg };
    if let Err(err) = validate_ec_write(req.addr, req._pad, writable, sys_admin) {
        return err.to_errno();
    }
    if let Err(err) = validate_ec_write_value(req.addr, req.val) {
        return err.to_errno();
    }

    let write_mask = ec_write_mask(req.addr);
    let force_clear_mask = ec_write_clear_mask(req.addr);
    // SAFETY: Address, permissions, and RMW bitmask policy were validated above.
    unsafe {
        uwcc_acpi_ec_rmw(
            owner_ctx,
            expected_gen,
            req.addr,
            write_mask,
            force_clear_mask,
            req.val,
        )
    }
}

/// Validates bounds and dispatches `UWCC_IOC_SMRW`.
///
/// # Safety
///
/// `smrw` must be either null or a valid, readable and writable pointer to `UwccSmrw`.
#[no_mangle]
pub unsafe extern "C" fn uwcc_rs_ioctl_smrw(smrw: *mut UwccSmrw) -> i32 {
    if smrw.is_null() {
        return ERRNO_EINVAL;
    }
    if !uwcc_rs_is_ready() {
        return ERRNO_ENODEV;
    }

    // SAFETY: `smrw` is a valid kernel stack pointer copied from userspace by acpi_shim.c.
    let req = unsafe { &mut *smrw };
    if let Err(err) = validate_smrw(req.offset, req.len) {
        return err.to_errno();
    }

    // SAFETY: `req.len <= 64` fits within `req.data[64]`.
    unsafe { uwcc_acpi_smrw(req.offset, req.len, req.data.as_mut_ptr()) }
}

/// Validates permissions and parameters, then dispatches `UWCC_IOC_PWUP`.
///
/// # Safety
///
/// `pwup` must be either null or a valid, readable pointer to `UwccPwup`.
#[no_mangle]
pub unsafe extern "C" fn uwcc_rs_ioctl_pwup(
    pwup: *const UwccPwup,
    writable: bool,
    sys_admin: bool,
) -> i32 {
    if pwup.is_null() {
        return ERRNO_EINVAL;
    }
    if !uwcc_rs_is_ready() {
        return ERRNO_ENODEV;
    }

    // SAFETY: `pwup` is a valid kernel stack pointer copied from userspace by acpi_shim.c.
    let req = unsafe { &*pwup };
    if let Err(err) = validate_pwup(req.enable, req.level, writable, sys_admin) {
        return err.to_errno();
    }

    // SAFETY: Bounds and permissions were validated above.
    unsafe { uwcc_acpi_pwup(req.enable, req.level) }
}

/// Validates permissions and parameters, then dispatches `UWCC_IOC_GPU_POWER` (`PWBT`/`PWDB`).
///
/// # Safety
///
/// `req` must be either null or a valid, readable pointer to `UwccGpuPower`.
#[no_mangle]
pub unsafe extern "C" fn uwcc_rs_ioctl_gpu_power(
    req: *const UwccGpuPower,
    writable: bool,
    sys_admin: bool,
) -> i32 {
    if req.is_null() {
        return ERRNO_EINVAL;
    }
    if !uwcc_rs_is_ready() {
        return ERRNO_ENODEV;
    }

    // SAFETY: `req` is a valid kernel stack pointer copied from userspace by acpi_shim.c.
    let payload = unsafe { &*req };
    if let Err(err) = validate_gpu_power(payload.op, payload.value, writable, sys_admin) {
        return err.to_errno();
    }

    // SAFETY: Operation and bounds were validated above.
    unsafe { uwcc_acpi_gpu_power(payload.op, payload.value) }
}

/// Dispatches read-only `UWCC_IOC_MUX_GET` (`MXDS(0)` and `MXDM(0)`).
///
/// # Safety
///
/// `out_state` must be either null or a valid, writable pointer to `UwccMuxState`.
#[no_mangle]
pub unsafe extern "C" fn uwcc_rs_ioctl_mux_get(out_state: *mut UwccMuxState) -> i32 {
    if out_state.is_null() {
        return ERRNO_EINVAL;
    }
    if !uwcc_rs_is_ready() {
        return ERRNO_ENODEV;
    }

    let mut active_gpu: u32 = 0;
    let mut boot_mode: u32 = 0;
    // SAFETY: Output pointers are valid stack locals; acpi_shim serializes ACPI access.
    let ret = unsafe { uwcc_acpi_mux_get(&mut active_gpu, &mut boot_mode) };
    if ret != 0 {
        return ret;
    }

    // SAFETY: `out_state` is non-null and points to a valid `struct uwcc_mux_state`.
    unsafe {
        (*out_state).active_gpu = active_gpu;
        (*out_state).boot_mode = boot_mode;
    }
    0
}

/// Validates permissions and parameters, then dispatches `UWCC_IOC_MUX_SET` (`MXDM(1..=4)`).
///
/// # Safety
///
/// `req` must be either null or a valid, readable pointer to `UwccMuxState`.
#[no_mangle]
pub unsafe extern "C" fn uwcc_rs_ioctl_mux_set(
    req: *const UwccMuxState,
    writable: bool,
    sys_admin: bool,
) -> i32 {
    if req.is_null() {
        return ERRNO_EINVAL;
    }
    if !uwcc_rs_is_ready() {
        return ERRNO_ENODEV;
    }

    // SAFETY: `req` is a valid kernel stack pointer copied from userspace by acpi_shim.c.
    let payload = unsafe { &*req };
    if let Err(err) = validate_mux_set(payload.active_gpu, payload.boot_mode, writable, sys_admin) {
        return err.to_errno();
    }

    // SAFETY: Mode bounds and permissions were validated above.
    unsafe { uwcc_acpi_mux_set(payload.boot_mode) }
}

// ---------------------------------------------------------------------------
// Kernel module entry & teardown
// ---------------------------------------------------------------------------

struct UwccModule;

impl kernel::Module for UwccModule {
    fn init(_module: &'static ThisModule) -> Result<Self> {
        // Mark state ready and clear ring buffer BEFORE registering WMI/event handlers
        // inside `uwcc_acpi_init()` so early WMI events are never dropped on init.
        // Neither hwmon nor /dev/uwcc is exposed yet.
        with_state(|s| {
            s.ring.clear();
            WMI_WRITE_SEQ.store(s.ring.write_seq(), Ordering::Release);
            WMI_READY.store(true, Ordering::Release);
        });

        let mut caps = UwccAcpiCaps::default();
        // SAFETY: `caps` is a valid stack struct; initializes ACPI INOU0000 and WMI driver.
        let ret = unsafe { uwcc_acpi_init(&mut caps) };
        if let Err(err) = c_ret_to_result(ret) {
            with_state(|_s| {
                WMI_READY.store(false, Ordering::Release);
            });
            return Err(err);
        }

        // Register native /sys/class/hwmon/hwmonX BEFORE exposing /dev/uwcc so
        // `UWCC_FLAG_HAS_HWMON` is finalized prior to any userspace `UWCC_IOC_GET_INFO`.
        let mut flags = caps.flags;
        // SAFETY: ACPI EC handle is initialized above; hwmon binds to the ACPI device (or NULL).
        if unsafe { uwcc_hwmon_register() } == 0 {
            flags |= UWCC_FLAG_HAS_HWMON;
        } else {
            pr_warn!("uwcc_rs: hwmon registration failed; continuing with /dev/uwcc only\n");
        }

        // SAFETY: `/dev/uwcc` is not yet registered; no concurrent `DRIVER_INFO` readers exist.
        unsafe {
            *DRIVER_INFO.0.get() = UwccInfo {
                api_version: UWCC_API_VERSION,
                project_id: caps.project_id,
                ec_version: caps.ec_version,
                flags,
            };
        }
        UWCC_READY.store(true, Ordering::Release);

        // SAFETY: State, WMI, and hwmon are fully initialized before exposing /dev/uwcc.
        let misc_ret = unsafe { uwcc_misc_register() };
        if let Err(err) = c_ret_to_result(misc_ret) {
            with_state(|_s| {
                WMI_READY.store(false, Ordering::Release);
                UWCC_READY.store(false, Ordering::Release);
            });
            // SAFETY: Wake blocked readers, then unregister hwmon and tear down WMI/ACPI handles.
            unsafe {
                uwcc_wmi_wake_all();
                uwcc_hwmon_unregister();
                uwcc_acpi_exit();
            }
            return Err(err);
        }

        pr_info!(
            "uwcc_rs: initialized /dev/uwcc (project_id=0x{:02x}, ec_ver=0x{:04x}, flags=0x{:x})\n",
            caps.project_id,
            caps.ec_version,
            flags
        );

        Ok(Self)
    }
}

impl Drop for UwccModule {
    fn drop(&mut self) {
        with_state(|_s| {
            WMI_READY.store(false, Ordering::Release);
            UWCC_READY.store(false, Ordering::Release);
        });
        // SAFETY: Wake blocked /dev/uwcc readers, then deregister /dev/uwcc,
        // restore automatic EC fan control, unregister hwmon, and tear down
        // WMI driver & ACPI handles.
        unsafe {
            uwcc_wmi_wake_all();
            uwcc_misc_deregister();
            uwcc_hwmon_unregister();
            uwcc_acpi_exit();
        }
        pr_info!("uwcc_rs: unloaded\n");
    }
}

module! {
    type: UwccModule,
    name: "uwcc_rs",
    authors: ["ucc-rusted contributors"],
    description: "Uniwill INOU0000 EC/WMI/hwmon driver (Rust-for-Linux)",
    license: "GPL v2",
}
