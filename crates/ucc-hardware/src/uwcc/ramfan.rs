// SPDX-License-Identifier: GPL-3.0-or-later
//! Native Uniwill `RamFan 1.5` EC curve controller (`0x0F00..=0x0F5F`).
//!
//! Manages the 96-byte 16-level CPU and GPU fan tables in EC RAM
//! (`CPU_UpT`, `CPU_DownT`, `CPU_Duty`, `GPU_UpT`, `GPU_DownT`, `GPU_Duty`),
//! independent CPU/GPU split mode (`0x07C5 BIT(7)`), universal fan table latch
//! (`0x07C6 BIT(2)`), `Fan Boost` (`0x0751 BIT(6)`), monotonic validation, and
//! drop-safe restoration to firmware automatic control.

use crate::platform::PlatformError;
use crate::uwcc::uapi::UwccTransport;
use std::sync::{Arc, Mutex, MutexGuard};

/// Number of temperature/duty levels per fan in `RamFan 1.5`.
pub const RAMFAN_POINTS: usize = 16;

/// Lowest EC RAM address used by `RamFan 1.5` (`CPU_UpT[0]`).
pub const RAMFAN_BASE: u16 = 0x0F00;

/// Highest EC RAM address used by `RamFan 1.5` (`GPU_Duty[15]`).
pub const RAMFAN_END: u16 = 0x0F5F;

/// Maximum allowed temperature breakpoint in degrees Celsius.
pub const RAMFAN_MAX_TEMP_C: u8 = 115;

/// Deterministic step-down hysteresis (°C) applied to `DownT[1..=active]`.
pub const RAMFAN_HYSTERESIS_C: u8 = 4;

/// Sentinel byte used to pad unused `UpT` and `DownT` slots.
pub const RAMFAN_PADDING_TEMP: u8 = 0xFF;

/// Verification-confirmed `RamFan 1.5` ROM-reload 3-byte handshake registers and magic values
/// (`EC IT5571` `N133MRO62`, `0x18E43..0x18E87`).
pub const RAMFAN_HANDSHAKE_ADDR_MAGIC0: u16 = 0x0F5D;
pub const RAMFAN_HANDSHAKE_ADDR_MAGIC1: u16 = 0x0F5E;
pub const RAMFAN_HANDSHAKE_ADDR_PROFILE: u16 = 0x0F5F;
pub const RAMFAN_HANDSHAKE_MAGIC0: u8 = 0xFD;
pub const RAMFAN_HANDSHAKE_MAGIC1: u8 = 0xC9;

/// Returns `true` if `table.duty[13..=15]` matches the EC ROM-reload trigger `[0xFD, 0xC9, 1..=7]`.
pub const fn contains_rom_reset_handshake(table: &EncodedRamFanTable) -> bool {
    table.duty[13] == RAMFAN_HANDSHAKE_MAGIC0
        && table.duty[14] == RAMFAN_HANDSHAKE_MAGIC1
        && table.duty[15] >= 1
        && table.duty[15] <= 7
}

/// `RamFan 1.5` EC RAM 96-byte table layout (`0x0F00..=0x0F5F`) and control registers.
pub mod reg {
    /// 16-byte CPU step-up temperature table (`0x0F00..=0x0F0F`, °C; unused = `0xFF`).
    pub const CPU_UP_BASE: u16 = 0x0F00;
    /// 16-byte CPU step-down hysteresis table (`0x0F10..=0x0F1F`, °C; slot `[0]` never written).
    pub const CPU_DOWN_BASE: u16 = 0x0F10;
    /// 16-byte CPU fan duty table (`0x0F20..=0x0F2F`, `0..=200` raw; `[0]` encodes `points[0].duty_percent`).
    pub const CPU_DUTY_BASE: u16 = 0x0F20;
    /// 16-byte GPU step-up temperature table (`0x0F30..=0x0F3F`, °C; unused = `0xFF`).
    pub const GPU_UP_BASE: u16 = 0x0F30;
    /// 16-byte GPU step-down hysteresis table (`0x0F40..=0x0F4F`, °C; slot `[0]` never written).
    pub const GPU_DOWN_BASE: u16 = 0x0F40;
    /// 16-byte GPU fan duty table (`0x0F50..=0x0F5F`, `0..=200` raw; `[0]` encodes `points[0].duty_percent`).
    pub const GPU_DUTY_BASE: u16 = 0x0F50;

    /// Manual fan control / mode register (`0x0751`, `BIT(6)` = `FAN_MODE_BOOST`).
    pub const FAN_MANUAL_MODE: u16 = crate::uwcc::uwcc_ec_reg::FAN_MANUAL_MODE;
    /// Universal fan control register (`0x07C5`, `BIT(7)` = `SPLIT_TABLES` CPU/GPU independent).
    pub const UNIVERSAL_FAN_CTRL: u16 = crate::uwcc::uwcc_ec_reg::OEM_BYTE5;
    /// AP OEM 6 register (`0x07C6`, `BIT(2)` = `ENABLE_UNIVERSAL_FAN_CTRL` table latch).
    /// CRITICAL: Always modify via masked RMW (BIT(6) is power-button request on Intel EC 77.0).
    pub const AP_OEM_6: u16 = crate::uwcc::uwcc_ec_reg::AP_OEM_6;
}

/// Control bitflags for `RamFan 1.5` EC registers (`0x0751`, `0x07C5`, `0x07C6`).
pub mod flags {
    /// Maximum-speed Fan Boost override (`BIT(6)` of `0x0751`).
    pub const FAN_MODE_BOOST: u8 = crate::uwcc::uwcc_ec_reg::FAN_MODE_BOOST_BIT;
    /// Independent CPU & GPU curves (`BIT(7)` of `0x07C5`).
    pub const SPLIT_TABLES: u8 = 1 << 7;
    /// Latch custom `0x0F00..=0x0F5F` RAM fan tables (`BIT(2)` of `0x07C6`).
    pub const ENABLE_UNIVERSAL_FAN_CTRL: u8 = crate::uwcc::uwcc_ec_reg::AP_OEM_6_UNIVERSAL_FAN_BIT;
}

/// Single `(temperature °C, duty %)` breakpoint in a 16-point `RamFan 1.5` table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RamFanPoint {
    pub temp_c: u8,
    pub duty_percent: u8,
}

impl RamFanPoint {
    /// Creates a new `RamFan 1.5` curve point.
    pub const fn new(temp_c: u8, duty_percent: u8) -> Self {
        Self {
            temp_c,
            duty_percent,
        }
    }
}

/// Explicit table-splitting mode for `RamFan 1.5` (`0x07C5 BIT(7)`, [`flags::SPLIT_TABLES`]).
///
/// Controls whether EC firmware evaluates the CPU (`0x0F00..=0x0F2F`) and GPU
/// (`0x0F30..=0x0F5F`) fan tables independently (`Split`) or binds both fans to the
/// unified CPU table (`Unified`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RamFanTableMode {
    /// Unified CPU/GPU table (`0x07C5 BIT(7) = 0`).
    Unified,
    /// Independent CPU and GPU tables (`0x07C5 BIT(7) = 1`, [`flags::SPLIT_TABLES`]).
    #[default]
    Split,
}

/// Dual 16-point CPU and GPU curve payload for `RamFan 1.5`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RamFanCurve {
    pub cpu: [RamFanPoint; RAMFAN_POINTS],
    pub gpu: [RamFanPoint; RAMFAN_POINTS],
    /// Explicit `0x07C5 BIT(7)` ([`flags::SPLIT_TABLES`]) table mode.
    pub table_mode: RamFanTableMode,
}

impl RamFanCurve {
    /// Builds a conservative balanced 16-point default curve for both CPU and GPU
    /// with explicit [`RamFanTableMode::Split`] (`0x07C5 BIT(7) = 1`).
    pub fn balanced_default() -> Self {
        let mut cpu = [RamFanPoint::default(); RAMFAN_POINTS];
        let mut gpu = [RamFanPoint::default(); RAMFAN_POINTS];
        for i in 0..RAMFAN_POINTS {
            let temp = 35u8.saturating_add((i as u8).saturating_mul(4));
            let duty = (20u8.saturating_add((i as u8).saturating_mul(5))).min(100);
            cpu[i] = RamFanPoint::new(temp, duty);
            gpu[i] = RamFanPoint::new(temp, duty);
        }
        Self {
            cpu,
            gpu,
            table_mode: RamFanTableMode::Split,
        }
    }

    /// Constructs a 16-slot [`RamFanCurve`] from `1..=16` active CPU and GPU breakpoints,
    /// repeating each fan's final breakpoint to fill any trailing slots.
    ///
    /// Defaults to [`RamFanTableMode::Split`] (`0x07C5 BIT(7) = 1`); call
    /// [`Self::with_table_mode`] to select [`RamFanTableMode::Unified`] explicitly.
    pub fn from_points(
        cpu_points: &[RamFanPoint],
        gpu_points: &[RamFanPoint],
    ) -> Result<Self, PlatformError> {
        if cpu_points.is_empty()
            || cpu_points.len() > RAMFAN_POINTS
            || gpu_points.is_empty()
            || gpu_points.len() > RAMFAN_POINTS
        {
            return Err(PlatformError::InvalidArgument(
                "RamFan 1.5 curve must contain between 1 and 16 points per fan",
            ));
        }
        let mut cpu = [cpu_points[cpu_points.len() - 1]; RAMFAN_POINTS];
        cpu[..cpu_points.len()].copy_from_slice(cpu_points);
        let mut gpu = [gpu_points[gpu_points.len() - 1]; RAMFAN_POINTS];
        gpu[..gpu_points.len()].copy_from_slice(gpu_points);
        let curve = Self {
            cpu,
            gpu,
            table_mode: RamFanTableMode::Split,
        };
        curve.validate()?;
        Ok(curve)
    }

    /// Explicitly selects whether `0x07C5 BIT(7)` ([`flags::SPLIT_TABLES`]) is set or cleared
    /// when uploading this curve.
    pub const fn with_table_mode(mut self, table_mode: RamFanTableMode) -> Self {
        self.table_mode = table_mode;
        self
    }

    /// Validates that both 16-point curves are monotonic and within safe hardware bounds.
    pub fn validate(&self) -> Result<(), PlatformError> {
        validate_curve_points(&self.cpu)?;
        validate_curve_points(&self.gpu)?;
        Ok(())
    }
}

/// Encoded 48-byte hardware table (`UpT`, `DownT`, `Duty`) for a single fan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodedRamFanTable {
    pub up: [u8; RAMFAN_POINTS],
    pub down: [u8; RAMFAN_POINTS],
    pub duty: [u8; RAMFAN_POINTS],
    pub active_points: usize,
}

/// Converts a fan duty percentage (`0..=100`) to Uniwill EC raw duty (`0..=200`).
pub fn percent_to_ec_duty(percent: u8) -> u8 {
    ((u16::from(percent.min(100)) * 200) / 100) as u8
}

/// Converts Uniwill EC raw duty (`0..=200`) back to a percentage (`0..=100`).
pub fn ec_duty_to_percent(raw: u8) -> u8 {
    ((u16::from(raw) * 100) / 200).min(100) as u8
}

fn encode_active_duty(percent: u8) -> u8 {
    if percent == 0 {
        return 0x00;
    }
    let raw = percent_to_ec_duty(percent);
    raw.max(2) & !1
}

/// Encodes a validated 16-point fan curve into the hardware `RamFan 1.5` layout:
/// - `up[0..active]` populated (`up[15]` always `0xFF`), unused `up` padded with `0xFF`;
/// - deterministic 4 °C hysteresis in `down[1..=active]` (`down[0]` is never written to EC),
///   unused `down` padded with `0xFF`;
/// - active `duty[0..active]` preserves every slot including slot `0` (`points[0].duty_percent`),
///   encoding `0%` as `0x00` and non-zero percentages as rounded even raw duty (`2..=200`);
/// - unused `duty[active..16]` padded with the last active duty (`points[active - 1].duty_percent`).
pub fn encode_fan_table(points: &[RamFanPoint; RAMFAN_POINTS]) -> EncodedRamFanTable {
    let mut active = RAMFAN_POINTS;
    while active > 1 && points[active - 1] == points[active - 2] {
        active -= 1;
    }

    let mut up = [RAMFAN_PADDING_TEMP; RAMFAN_POINTS];
    for (slot, point) in up
        .iter_mut()
        .zip(points.iter())
        .take(active.min(RAMFAN_POINTS - 1))
    {
        *slot = point.temp_c;
    }

    let mut down = [RAMFAN_PADDING_TEMP; RAMFAN_POINTS];
    for i in 1..=active.min(RAMFAN_POINTS - 1) {
        down[i] = up[i - 1].saturating_sub(RAMFAN_HYSTERESIS_C);
    }

    let mut duty = [0u8; RAMFAN_POINTS];
    for (slot, point) in duty.iter_mut().zip(points.iter()).take(active) {
        *slot = encode_active_duty(point.duty_percent);
    }
    let last_duty = encode_active_duty(points[active - 1].duty_percent);
    for slot in duty.iter_mut().skip(active) {
        *slot = last_duty;
    }

    EncodedRamFanTable {
        up,
        down,
        duty,
        active_points: active,
    }
}

fn validate_curve_points(points: &[RamFanPoint; RAMFAN_POINTS]) -> Result<(), PlatformError> {
    for (idx, point) in points.iter().enumerate() {
        if point.duty_percent > 100 {
            return Err(PlatformError::InvalidArgument(
                "RamFan 1.5 duty percentage must be 0..=100",
            ));
        }
        if point.temp_c > RAMFAN_MAX_TEMP_C {
            return Err(PlatformError::InvalidArgument(
                "RamFan 1.5 temperature breakpoint exceeds 115 C",
            ));
        }
        if idx > 0 {
            let prev = points[idx - 1];
            if point.temp_c < prev.temp_c {
                return Err(PlatformError::InvalidArgument(
                    "RamFan 1.5 temperature points must be monotonically non-decreasing",
                ));
            }
            if point.duty_percent < prev.duty_percent {
                return Err(PlatformError::InvalidArgument(
                    "RamFan 1.5 duty points must be monotonically non-decreasing",
                ));
            }
        }
    }
    if points[0].temp_c == 0 && points[1].temp_c == 0 {
        return Err(PlatformError::InvalidArgument(
            "RamFan 1.5 curve cannot have both points[0].temp_c and points[1].temp_c equal to 0",
        ));
    }
    if points.iter().all(|p| p.duty_percent == 0) {
        return Err(PlatformError::InvalidArgument(
            "RamFan 1.5 curve must include at least one non-zero duty point",
        ));
    }
    Ok(())
}

#[derive(Debug, Default)]
pub(crate) struct RamFanState {
    custom_active: bool,
    fan_boost: bool,
    applied_tables: Option<(EncodedRamFanTable, EncodedRamFanTable)>,
    applied_table_mode: Option<RamFanTableMode>,
}

impl RamFanState {
    pub(crate) fn is_fan_boost_enabled(&self) -> bool {
        self.fan_boost
    }

    pub(crate) fn clear_cached_state(&mut self, clear_custom: bool, clear_boost: bool) {
        if clear_custom {
            self.applied_tables = None;
            self.applied_table_mode = None;
            self.custom_active = false;
        }
        if clear_boost {
            self.fan_boost = false;
        }
    }

    pub(crate) fn set_fan_boost_cached(&mut self, enabled: bool) {
        self.fan_boost = enabled;
    }
}

/// Stateful `RamFan 1.5` controller with drop-safe restoration to firmware auto mode.
pub struct RamFanController {
    transport: Arc<dyn UwccTransport>,
    state: Mutex<RamFanState>,
    ec_rmw_lock: Arc<Mutex<()>>,
}

impl RamFanController {
    /// Creates a new `RamFan 1.5` controller backed by `transport`.
    pub fn new(transport: Arc<dyn UwccTransport>) -> Self {
        Self::with_ec_rmw_lock(transport, Arc::new(Mutex::new(())))
    }

    /// Creates a new `RamFan 1.5` controller sharing `ec_rmw_lock` with [`crate::uwcc::UwccBackend`]
    /// to serialize EC read-modify-write sequences on shared registers (`0x0751`, `0x07C5`, `0x07C6`).
    pub(crate) fn with_ec_rmw_lock(
        transport: Arc<dyn UwccTransport>,
        ec_rmw_lock: Arc<Mutex<()>>,
    ) -> Self {
        Self {
            transport,
            state: Mutex::new(RamFanState::default()),
            ec_rmw_lock,
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, RamFanState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_ec_rmw(&self) -> MutexGuard<'_, ()> {
        self.ec_rmw_lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Acquires `ramfan.state` then `ec_rmw_lock` in strict lock order
    /// (`manual_fan_targets -> ramfan.state -> ec_rmw_lock`) and executes `f`.
    pub(crate) fn with_state_and_ec_lock<R>(
        &self,
        f: impl FnOnce(&mut RamFanState, &MutexGuard<'_, ()>) -> R,
    ) -> R {
        let mut state = self.lock_state();
        let ec_guard = self.lock_ec_rmw();
        f(&mut state, &ec_guard)
    }

    fn rmw_ec_bits_locked(
        &self,
        _ec_guard: &MutexGuard<'_, ()>,
        addr: u16,
        set_mask: u8,
        clear_mask: u8,
    ) -> Result<(), PlatformError> {
        crate::uniwill_ec::rmw_ec_byte(
            |a| self.transport.ec_read(a),
            |a, v| self.transport.ec_write(a, v),
            addr,
            set_mask,
            clear_mask,
        )?;
        Ok(())
    }

    fn rmw_ec_bits(&self, addr: u16, set_mask: u8, clear_mask: u8) -> Result<(), PlatformError> {
        let ec_guard = self.lock_ec_rmw();
        self.rmw_ec_bits_locked(&ec_guard, addr, set_mask, clear_mask)
    }

    /// Returns `true` if a custom `RamFan 1.5` curve is currently active.
    pub fn is_custom_active(&self) -> bool {
        self.lock_state().custom_active
    }

    /// Returns `true` if `Fan Boost` is currently enabled.
    pub fn is_fan_boost_enabled(&self) -> bool {
        self.lock_state().fan_boost
    }

    fn restore_firmware_auto_with_ec_lock(
        &self,
        state: &mut RamFanState,
        ec_guard: &MutexGuard<'_, ()>,
        extra_fan_mode_clear: u8,
    ) -> Result<(), PlatformError> {
        state.applied_tables = None;
        state.applied_table_mode = None;
        if !self.transport.is_available() {
            state.custom_active = false;
            state.fan_boost = false;
            return Err(PlatformError::Unavailable);
        }
        // Strictly RMW 0x07C6 BIT(2) = 0 and 0x0751 (BIT(6) | extra_fan_mode_clear) = 0;
        // NEVER touch 0x0F00 or 0x0F5C.
        // Clear BIT(2) (RamFan latch) and BIT(1..0) (whisper bits) so kernel dead-man gate
        // always permits firmware-auto restoration (`(val & 0x07) == 0`) even when unclaimed/tripped.
        let latch_res = self.rmw_ec_bits_locked(
            ec_guard,
            reg::AP_OEM_6,
            0,
            flags::ENABLE_UNIVERSAL_FAN_CTRL | 0x03,
        );
        let boost_res = self.rmw_ec_bits_locked(
            ec_guard,
            reg::FAN_MANUAL_MODE,
            0,
            flags::FAN_MODE_BOOST | extra_fan_mode_clear,
        );
        if latch_res.is_ok() {
            state.custom_active = false;
        }
        if boost_res.is_ok() {
            state.fan_boost = false;
        }
        latch_res.and(boost_res)
    }

    fn restore_firmware_auto_locked(
        &self,
        state: &mut RamFanState,
        extra_fan_mode_clear: u8,
    ) -> Result<(), PlatformError> {
        let ec_guard = self.lock_ec_rmw();
        self.restore_firmware_auto_with_ec_lock(state, &ec_guard, extra_fan_mode_clear)
    }

    /// Invalidates the cached EC curve tables (e.g. after suspend/resume or EC reset)
    /// so the next `apply_curve` performs a full 94-byte upload while preserving
    /// `custom_active` for drop-safe `0x07C6 BIT(2)` disarming if the EC retained it.
    pub fn invalidate_cache(&self) {
        let mut state = self.lock_state();
        state.applied_tables = None;
        state.applied_table_mode = None;
    }

    /// Clears cached custom-curve and/or fan-boost flags after an external restore-to-auto
    /// (such as [`crate::uwcc::UwccBackend::drop`]) so `Drop` avoids duplicate EC RMWs.
    pub(crate) fn clear_cached_state(&self, clear_custom: bool, clear_boost: bool) {
        let mut state = self.lock_state();
        state.clear_cached_state(clear_custom, clear_boost);
    }

    fn write_fan_table(
        &self,
        up_base: u16,
        down_base: u16,
        duty_base: u16,
        table: &EncodedRamFanTable,
        prev: Option<&EncodedRamFanTable>,
    ) -> Result<(), PlatformError> {
        for i in 0..RAMFAN_POINTS {
            let offset = i as u16;
            if prev.is_none_or(|p| p.up[i] != table.up[i]) {
                self.transport.ec_write(up_base + offset, table.up[i])?;
            }
            // Slot [0] of DownT (0x0F10 / 0x0F40) is reserved and must never be overwritten.
            if i > 0 && prev.is_none_or(|p| p.down[i] != table.down[i]) {
                self.transport.ec_write(down_base + offset, table.down[i])?;
            }
            if prev.is_none_or(|p| p.duty[i] != table.duty[i]) {
                self.transport.ec_write(duty_base + offset, table.duty[i])?;
            }
        }
        Ok(())
    }

    /// Validates and uploads a 16-level CPU & GPU curve into the 96-byte `RamFan 1.5` EC RAM
    /// region (`0x0F00..=0x0F5F`):
    /// 1. RMW `0x07C6 BIT(2) = 0` (disarm table latch while updating);
    /// 2. RMW `0x07C5 BIT(7)` according to `curve.table_mode` (`Split` = 1, `Unified` = 0);
    /// 3. Write CPU and GPU `UpT`, `DownT[1..16]`, and `Duty` bytes (diff-cached);
    /// 4. Verify `EC[0x0F00] != 0 || EC[0x0F01] != 0` and `EC[0x0F30] != 0 || EC[0x0F31] != 0`;
    /// 5. RMW `0x07C6 BIT(2) = 1` (latch custom RAM table).
    ///
    /// On failure, invalidates the cache and attempts fail-safe firmware auto restore.
    pub fn apply_curve(&self, curve: &RamFanCurve) -> Result<(), PlatformError> {
        self.with_state_and_ec_lock(|state, ec_guard| {
            self.apply_curve_with_ec_lock(state, ec_guard, curve)
        })
    }

    /// Variant of [`Self::apply_curve`] when the caller already holds `ramfan.state` and
    /// `ec_rmw_lock` in strict lock order (`manual_fan_targets -> ramfan.state -> ec_rmw_lock`).
    pub(crate) fn apply_curve_with_ec_lock(
        &self,
        state: &mut RamFanState,
        ec_guard: &MutexGuard<'_, ()>,
        curve: &RamFanCurve,
    ) -> Result<(), PlatformError> {
        curve.validate()?;
        let cpu_table = encode_fan_table(&curve.cpu);
        let gpu_table = encode_fan_table(&curve.gpu);
        let next_tables = (cpu_table, gpu_table);

        if !self.transport.is_available() {
            return Err(PlatformError::Unavailable);
        }

        let oem6 = match self.transport.ec_read(reg::AP_OEM_6) {
            Ok(val) if val != u8::MAX => val,
            Ok(_) => {
                state.applied_tables = None;
                return Err(PlatformError::Unavailable);
            }
            Err(err) => {
                state.applied_tables = None;
                return Err(err);
            }
        };
        let live_custom_active = (oem6 & flags::ENABLE_UNIVERSAL_FAN_CTRL) != 0;
        if (state.custom_active || state.applied_tables.is_some()) && !live_custom_active {
            state.applied_tables = None;
            state.applied_table_mode = None;
            state.custom_active = false;
        }

        if state.custom_active
            && state.applied_tables == Some(next_tables)
            && state.applied_table_mode == Some(curve.table_mode)
        {
            return Ok(());
        }

        // 1. Clear table latch before updating EC RAM under ec_rmw_lock.
        let disarmed_oem6 = oem6 & !flags::ENABLE_UNIVERSAL_FAN_CTRL;
        let disarm_result = if disarmed_oem6 != oem6 {
            self.transport.ec_write(reg::AP_OEM_6, disarmed_oem6)
        } else {
            Ok(())
        };

        let prev_tables = state.applied_tables;

        let write_result = (|| -> Result<(), PlatformError> {
            disarm_result?;
            // 2. Explicitly configure 0x07C5 BIT(7) (`flags::SPLIT_TABLES`) according to `curve.table_mode`.
            match curve.table_mode {
                RamFanTableMode::Split => {
                    self.rmw_ec_bits_locked(
                        ec_guard,
                        reg::UNIVERSAL_FAN_CTRL,
                        flags::SPLIT_TABLES,
                        0,
                    )?;
                }
                RamFanTableMode::Unified => {
                    self.rmw_ec_bits_locked(
                        ec_guard,
                        reg::UNIVERSAL_FAN_CTRL,
                        0,
                        flags::SPLIT_TABLES,
                    )?;
                }
            }
            // 3. Write CPU & GPU RamFan 1.5 tables (0x0F00..=0x0F5F, skipping DownT[0]).
            self.write_fan_table(
                reg::CPU_UP_BASE,
                reg::CPU_DOWN_BASE,
                reg::CPU_DUTY_BASE,
                &cpu_table,
                prev_tables.as_ref().map(|(c, _)| c),
            )?;
            self.write_fan_table(
                reg::GPU_UP_BASE,
                reg::GPU_DOWN_BASE,
                reg::GPU_DUTY_BASE,
                &gpu_table,
                prev_tables.as_ref().map(|(_, g)| g),
            )?;
            // 4. Verify both CPU and GPU tables are populated before latching.
            // encode_fan_table guarantees UpT[0] <= RAMFAN_MAX_TEMP_C (115), so 0xFF on
            // CPU_UP_BASE / GPU_UP_BASE is strictly an unmapped-EC / bus-fault sentinel.
            let cpu0 = self.transport.ec_read(reg::CPU_UP_BASE)?;
            if cpu0 == u8::MAX {
                return Err(PlatformError::Unavailable);
            }
            if cpu0 == 0 {
                let cpu1 = self.transport.ec_read(reg::CPU_UP_BASE + 1)?;
                if cpu1 == u8::MAX {
                    return Err(PlatformError::Unavailable);
                }
                if cpu1 == 0 {
                    return Err(PlatformError::InvalidArgument(
                        "RamFan 1.5 verification failed: EC[0x0F00..=0x0F01] are zero",
                    ));
                }
            }
            let gpu0 = self.transport.ec_read(reg::GPU_UP_BASE)?;
            if gpu0 == u8::MAX {
                return Err(PlatformError::Unavailable);
            }
            if gpu0 == 0 {
                let gpu1 = self.transport.ec_read(reg::GPU_UP_BASE + 1)?;
                if gpu1 == u8::MAX {
                    return Err(PlatformError::Unavailable);
                }
                if gpu1 == 0 {
                    return Err(PlatformError::InvalidArgument(
                        "RamFan 1.5 verification failed: EC[0x0F30..=0x0F31] are zero",
                    ));
                }
            }
            // 5. Latch custom table via fresh RMW so concurrent EC updates to 0x07C6 (e.g. BIT(6)) are preserved.
            self.rmw_ec_bits_locked(ec_guard, reg::AP_OEM_6, flags::ENABLE_UNIVERSAL_FAN_CTRL, 0)?;
            Ok(())
        })();

        if let Err(err) = write_result {
            state.applied_tables = None;
            state.applied_table_mode = None;
            let _ = self.restore_firmware_auto_with_ec_lock(state, ec_guard, 0);
            return Err(err);
        }

        state.custom_active = true;
        state.applied_tables = Some(next_tables);
        state.applied_table_mode = Some(curve.table_mode);
        Ok(())
    }

    /// Enables or disables `Fan Boost` via RMW on `0x0751 BIT(6)` (`FAN_MODE_BOOST`).
    pub fn set_fan_boost(&self, enabled: bool) -> Result<(), PlatformError> {
        let mut state = self.lock_state();
        if !self.transport.is_available() {
            return Err(PlatformError::Unavailable);
        }
        if enabled {
            self.rmw_ec_bits(reg::FAN_MANUAL_MODE, flags::FAN_MODE_BOOST, 0)?;
        } else {
            self.rmw_ec_bits(reg::FAN_MANUAL_MODE, 0, flags::FAN_MODE_BOOST)?;
        }
        state.fan_boost = enabled;
        Ok(())
    }

    /// Triggers the 3-byte EC ROM-table reload handshake (`[0x0F5D..=0x0F5F] = [0xFD, 0xC9, profile_id]`)
    /// and waits up to ~500 ms until EC firmware overwrites BOTH handshake magic bytes with valid
    /// non-`0xFF` values (`EC[0x0F5D] != 0xFD && EC[0x0F5E] != 0xC9 && != 0xFF`) after copying
    /// the factory 96-byte table.
    ///
    /// Restores the prior `0x0F5D..=0x0F5F` bytes (best-effort) on partial write error, poll
    /// read error, or timeout so out-of-range magic values (`0xFD`, `0xC9`) are never stranded in
    /// EC RAM.
    pub fn reset_to_rom_table(
        transport: &dyn UwccTransport,
        profile_id: u8,
    ) -> Result<(), PlatformError> {
        if !transport.is_available() {
            return Err(PlatformError::Unavailable);
        }
        if !(1..=7).contains(&profile_id) {
            return Err(PlatformError::InvalidArgument(
                "RamFan 1.5 ROM profile ID must be 1..=7",
            ));
        }
        let read_pre_handshake = |addr: u16| -> Result<u8, PlatformError> {
            let val = transport.ec_read(addr)?;
            if val == u8::MAX {
                return Err(PlatformError::Unavailable);
            }
            Ok(val)
        };
        let prev_m0 = read_pre_handshake(RAMFAN_HANDSHAKE_ADDR_MAGIC0)?;
        let prev_m1 = read_pre_handshake(RAMFAN_HANDSHAKE_ADDR_MAGIC1)?;
        let prev_prof = read_pre_handshake(RAMFAN_HANDSHAKE_ADDR_PROFILE)?;

        let restore_prev = |wrote_m0: bool, wrote_m1: bool, wrote_prof: bool| {
            if wrote_prof {
                let _ = transport.ec_write(RAMFAN_HANDSHAKE_ADDR_PROFILE, prev_prof);
            }
            if wrote_m1 {
                let _ = transport.ec_write(RAMFAN_HANDSHAKE_ADDR_MAGIC1, prev_m1);
            }
            if wrote_m0 {
                let _ = transport.ec_write(RAMFAN_HANDSHAKE_ADDR_MAGIC0, prev_m0);
            }
        };

        transport.ec_write(RAMFAN_HANDSHAKE_ADDR_MAGIC0, RAMFAN_HANDSHAKE_MAGIC0)?;
        if let Err(err) = transport.ec_write(RAMFAN_HANDSHAKE_ADDR_MAGIC1, RAMFAN_HANDSHAKE_MAGIC1)
        {
            restore_prev(true, false, false);
            return Err(err);
        }
        if let Err(err) = transport.ec_write(RAMFAN_HANDSHAKE_ADDR_PROFILE, profile_id) {
            restore_prev(true, true, false);
            return Err(err);
        }
        // Fast-poll 5 x 1ms for instant/mock EC ack, then 50 x 10ms (~505ms total) for IT5571
        // firmware thermal ticks (100-500ms).
        for attempt in 0..55u8 {
            let m0 = match transport.ec_read(RAMFAN_HANDSHAKE_ADDR_MAGIC0) {
                Ok(v) => v,
                Err(err) => {
                    restore_prev(true, true, true);
                    return Err(err);
                }
            };
            if m0 != RAMFAN_HANDSHAKE_MAGIC0 && m0 != u8::MAX {
                let m1 = match transport.ec_read(RAMFAN_HANDSHAKE_ADDR_MAGIC1) {
                    Ok(v) => v,
                    Err(err) => {
                        restore_prev(true, true, true);
                        return Err(err);
                    }
                };
                if m1 != RAMFAN_HANDSHAKE_MAGIC1 && m1 != u8::MAX {
                    return Ok(());
                }
            }
            if attempt < 5 {
                std::thread::sleep(std::time::Duration::from_millis(1));
            } else if attempt < 54 {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        restore_prev(true, true, true);
        Err(PlatformError::Unavailable)
    }

    /// Controller-synchronized ROM-table reload: acquires `state`, disarms `0x07C6 BIT(2)` so
    /// live GPU duty slots are never read while `[0xFD, 0xC9, profile_id]` is staged, invalidates
    /// cached `applied_tables`, and executes [`Self::reset_to_rom_table`].
    pub fn reset_to_rom_table_controller(&self, profile_id: u8) -> Result<(), PlatformError> {
        let mut state = self.lock_state();
        if !self.transport.is_available() {
            return Err(PlatformError::Unavailable);
        }
        if !(1..=7).contains(&profile_id) {
            return Err(PlatformError::InvalidArgument(
                "RamFan 1.5 ROM profile ID must be 1..=7",
            ));
        }
        self.rmw_ec_bits(reg::AP_OEM_6, 0, flags::ENABLE_UNIVERSAL_FAN_CTRL)?;
        state.custom_active = false;
        state.applied_tables = None;
        state.applied_table_mode = None;
        Self::reset_to_rom_table(self.transport.as_ref(), profile_id)
    }

    /// Clears `0x07C6 BIT(2)` and `0x0751 BIT(6)` via RMW, restoring EC firmware automatic
    /// fan control without corrupting `0x0F00..=0x0F5F`.
    pub fn restore_firmware_auto(&self) -> Result<(), PlatformError> {
        self.restore_firmware_auto_clearing(0)
    }

    /// Clears `0x07C6 BIT(2)` and `0x0751` (`BIT(6) | extra_fan_mode_clear`) in a single
    /// `0x0751` RMW under `state`, restoring EC firmware automatic fan control without
    /// corrupting `0x0F00..=0x0F5F`.
    pub(crate) fn restore_firmware_auto_clearing(
        &self,
        extra_fan_mode_clear: u8,
    ) -> Result<(), PlatformError> {
        let mut state = self.lock_state();
        self.restore_firmware_auto_locked(&mut state, extra_fan_mode_clear)
    }
}

impl Drop for RamFanController {
    fn drop(&mut self) {
        let mut state = self.lock_state();
        if !self.transport.is_available() {
            return;
        }
        if state.custom_active {
            let _ = self.rmw_ec_bits(reg::AP_OEM_6, 0, flags::ENABLE_UNIVERSAL_FAN_CTRL | 0x03);
            state.custom_active = false;
        }
        if state.fan_boost {
            let _ = self.rmw_ec_bits(reg::FAN_MANUAL_MODE, 0, flags::FAN_MODE_BOOST);
            state.fan_boost = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uwcc::uapi::MockUwccTransport;

    #[test]
    fn encoded_curves_never_match_rom_reset_handshake() {
        let low = [RamFanPoint::new(30, 0); RAMFAN_POINTS];
        let max = [RamFanPoint::new(90, 100); RAMFAN_POINTS];
        assert!(!contains_rom_reset_handshake(&encode_fan_table(&low)));
        assert!(!contains_rom_reset_handshake(&encode_fan_table(&max)));
        let custom = [
            RamFanPoint::new(20, 10),
            RamFanPoint::new(50, 30),
            RamFanPoint::new(70, 60),
            RamFanPoint::new(85, 100),
            RamFanPoint::new(90, 100),
            RamFanPoint::new(90, 100),
            RamFanPoint::new(90, 100),
            RamFanPoint::new(90, 100),
            RamFanPoint::new(90, 100),
            RamFanPoint::new(90, 100),
            RamFanPoint::new(90, 100),
            RamFanPoint::new(90, 100),
            RamFanPoint::new(90, 100),
            RamFanPoint::new(90, 100),
            RamFanPoint::new(90, 100),
            RamFanPoint::new(90, 100),
        ];
        assert!(!contains_rom_reset_handshake(&encode_fan_table(&custom)));

        let mut synthetic = encode_fan_table(&max);
        synthetic.duty[13] = RAMFAN_HANDSHAKE_MAGIC0;
        synthetic.duty[14] = RAMFAN_HANDSHAKE_MAGIC1;
        synthetic.duty[15] = 3;
        assert!(contains_rom_reset_handshake(&synthetic));
    }

    #[test]
    fn reset_to_rom_table_validates_profile_and_polls_completion() {
        struct ClearingHandshakeTransport {
            inner: MockUwccTransport,
        }

        impl UwccTransport for ClearingHandshakeTransport {
            fn is_available(&self) -> bool {
                self.inner.is_available()
            }
            fn get_info(&self) -> Result<crate::uwcc::uapi::UwccInfo, PlatformError> {
                self.inner.get_info()
            }
            fn ec_read(&self, addr: u16) -> Result<u8, PlatformError> {
                self.inner.ec_read(addr)
            }
            fn ec_write(&self, addr: u16, val: u8) -> Result<(), PlatformError> {
                self.inner.ec_write(addr, val)?;
                if addr == RAMFAN_HANDSHAKE_ADDR_PROFILE
                    && self.inner.get_reg(RAMFAN_HANDSHAKE_ADDR_MAGIC0)
                        == Some(RAMFAN_HANDSHAKE_MAGIC0)
                    && self.inner.get_reg(RAMFAN_HANDSHAKE_ADDR_MAGIC1)
                        == Some(RAMFAN_HANDSHAKE_MAGIC1)
                {
                    self.inner.set_reg(RAMFAN_HANDSHAKE_ADDR_MAGIC0, 80);
                    self.inner.set_reg(RAMFAN_HANDSHAKE_ADDR_MAGIC1, 90);
                    self.inner.set_reg(RAMFAN_HANDSHAKE_ADDR_PROFILE, 100);
                }
                Ok(())
            }
            fn smrw(
                &self,
                req: crate::uwcc::uapi::UwccSmrw,
            ) -> Result<crate::uwcc::uapi::UwccSmrw, PlatformError> {
                self.inner.smrw(req)
            }
            fn pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
                self.inner.pwup(enable, level)
            }
            fn poll_event(&self) -> Result<Option<crate::uwcc::uapi::UwccWmiEvent>, PlatformError> {
                self.inner.poll_event()
            }
        }

        let transport = ClearingHandshakeTransport {
            inner: MockUwccTransport::new(),
        };
        assert!(matches!(
            RamFanController::reset_to_rom_table(&transport, 0),
            Err(PlatformError::InvalidArgument(_))
        ));
        assert!(matches!(
            RamFanController::reset_to_rom_table(&transport, 8),
            Err(PlatformError::InvalidArgument(_))
        ));
        RamFanController::reset_to_rom_table(&transport, 2).expect("handshake completes");
        assert_eq!(
            transport.inner.get_reg(RAMFAN_HANDSHAKE_ADDR_MAGIC0),
            Some(80)
        );
        assert_eq!(
            transport.inner.get_reg(RAMFAN_HANDSHAKE_ADDR_MAGIC1),
            Some(90)
        );
        assert_eq!(
            transport.inner.get_reg(RAMFAN_HANDSHAKE_ADDR_PROFILE),
            Some(100)
        );
    }

    #[test]
    fn rc032_reset_to_rom_table_requires_both_magic_bytes_and_invalidates_controller_cache() {
        use std::sync::atomic::{AtomicU8, Ordering};

        struct StagedClearTransport {
            inner: MockUwccTransport,
            m0_reads: AtomicU8,
        }

        impl UwccTransport for StagedClearTransport {
            fn is_available(&self) -> bool {
                self.inner.is_available()
            }
            fn get_info(&self) -> Result<crate::uwcc::uapi::UwccInfo, PlatformError> {
                self.inner.get_info()
            }
            fn ec_read(&self, addr: u16) -> Result<u8, PlatformError> {
                if addr == RAMFAN_HANDSHAKE_ADDR_MAGIC0 {
                    let n = self.m0_reads.fetch_add(1, Ordering::AcqRel);
                    // On poll 1: only MAGIC0 cleared, MAGIC1 still 0xC9 -> must NOT return yet.
                    // On poll 2: MAGIC1 also clears -> handshake completes.
                    if n == 1 {
                        self.inner.set_reg(RAMFAN_HANDSHAKE_ADDR_MAGIC0, 75);
                    } else if n >= 2 {
                        self.inner.set_reg(RAMFAN_HANDSHAKE_ADDR_MAGIC1, 85);
                        self.inner.set_reg(RAMFAN_HANDSHAKE_ADDR_PROFILE, 95);
                    }
                }
                self.inner.ec_read(addr)
            }
            fn ec_write(&self, addr: u16, val: u8) -> Result<(), PlatformError> {
                self.inner.ec_write(addr, val)
            }
            fn smrw(
                &self,
                req: crate::uwcc::uapi::UwccSmrw,
            ) -> Result<crate::uwcc::uapi::UwccSmrw, PlatformError> {
                self.inner.smrw(req)
            }
            fn pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
                self.inner.pwup(enable, level)
            }
            fn poll_event(&self) -> Result<Option<crate::uwcc::uapi::UwccWmiEvent>, PlatformError> {
                self.inner.poll_event()
            }
        }

        let transport = Arc::new(StagedClearTransport {
            inner: MockUwccTransport::new(),
            m0_reads: AtomicU8::new(0),
        });
        let ctrl = RamFanController::new(Arc::clone(&transport) as _);
        let curve = RamFanCurve::balanced_default();
        ctrl.apply_curve(&curve).expect("initial apply_curve");
        assert_ne!(
            transport.inner.get_reg(reg::AP_OEM_6).unwrap_or(0) & flags::ENABLE_UNIVERSAL_FAN_CTRL,
            0
        );

        ctrl.reset_to_rom_table_controller(2)
            .expect("controller ROM reload");
        // Must have disarmed 0x07C6 BIT(2) and waited until BOTH MAGIC0 and MAGIC1 cleared.
        assert_eq!(
            transport.inner.get_reg(reg::AP_OEM_6).unwrap_or(0) & flags::ENABLE_UNIVERSAL_FAN_CTRL,
            0
        );
        assert_eq!(
            transport.inner.get_reg(RAMFAN_HANDSHAKE_ADDR_MAGIC1),
            Some(85)
        );
        // Subsequent apply_curve with same curve must not short-circuit on stale cache.
        ctrl.apply_curve(&curve).expect("re-apply after ROM reload");
        assert_ne!(
            transport.inner.get_reg(reg::AP_OEM_6).unwrap_or(0) & flags::ENABLE_UNIVERSAL_FAN_CTRL,
            0
        );
    }

    #[test]
    fn rc036_reset_to_rom_table_rolls_back_on_poll_read_error_and_rejects_0xff() {
        use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

        struct FaultyPollTransport {
            inner: MockUwccTransport,
            fail_poll_read: AtomicBool,
            m0_reads: AtomicU8,
        }

        impl UwccTransport for FaultyPollTransport {
            fn is_available(&self) -> bool {
                self.inner.is_available()
            }
            fn get_info(&self) -> Result<crate::uwcc::uapi::UwccInfo, PlatformError> {
                self.inner.get_info()
            }
            fn ec_read(&self, addr: u16) -> Result<u8, PlatformError> {
                if addr == RAMFAN_HANDSHAKE_ADDR_MAGIC0 {
                    let n = self.m0_reads.fetch_add(1, Ordering::AcqRel);
                    if n >= 1 && self.fail_poll_read.load(Ordering::Acquire) {
                        return Err(PlatformError::Io {
                            context: "transient EC poll read failure",
                            source: std::io::Error::other("simulated poll read error"),
                        });
                    }
                    // Poll attempt 0 (n == 1): (0xFF, 80) -> tests m0 != u8::MAX guard.
                    // Poll attempt 1 (n == 2): (70, 0xFF) -> tests m1 != u8::MAX guard.
                    // Poll attempt 2 (n >= 3): (70, 80)   -> valid completion.
                    if n == 1 {
                        self.inner.set_reg(RAMFAN_HANDSHAKE_ADDR_MAGIC1, 80);
                        return Ok(u8::MAX);
                    }
                    if n == 2 {
                        self.inner.set_reg(RAMFAN_HANDSHAKE_ADDR_MAGIC1, u8::MAX);
                        return Ok(70);
                    }
                    if n >= 3 {
                        self.inner.set_reg(RAMFAN_HANDSHAKE_ADDR_MAGIC0, 70);
                        self.inner.set_reg(RAMFAN_HANDSHAKE_ADDR_MAGIC1, 80);
                    }
                }
                self.inner.ec_read(addr)
            }
            fn ec_write(&self, addr: u16, val: u8) -> Result<(), PlatformError> {
                self.inner.ec_write(addr, val)
            }
            fn smrw(
                &self,
                req: crate::uwcc::uapi::UwccSmrw,
            ) -> Result<crate::uwcc::uapi::UwccSmrw, PlatformError> {
                self.inner.smrw(req)
            }
            fn pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
                self.inner.pwup(enable, level)
            }
            fn poll_event(&self) -> Result<Option<crate::uwcc::uapi::UwccWmiEvent>, PlatformError> {
                self.inner.poll_event()
            }
        }

        // 1. Poll read error must restore prior 0x0F5D..=0x0F5F bytes instead of stranding magic.
        let t_err = FaultyPollTransport {
            inner: MockUwccTransport::new(),
            fail_poll_read: AtomicBool::new(true),
            m0_reads: AtomicU8::new(0),
        };
        t_err.inner.set_reg(RAMFAN_HANDSHAKE_ADDR_MAGIC0, 41);
        t_err.inner.set_reg(RAMFAN_HANDSHAKE_ADDR_MAGIC1, 42);
        t_err.inner.set_reg(RAMFAN_HANDSHAKE_ADDR_PROFILE, 43);
        let err = RamFanController::reset_to_rom_table(&t_err, 2)
            .expect_err("poll ec_read error must fail");
        assert!(matches!(err, PlatformError::Io { .. }));
        assert_eq!(t_err.inner.get_reg(RAMFAN_HANDSHAKE_ADDR_MAGIC0), Some(41));
        assert_eq!(t_err.inner.get_reg(RAMFAN_HANDSHAKE_ADDR_MAGIC1), Some(42));
        assert_eq!(t_err.inner.get_reg(RAMFAN_HANDSHAKE_ADDR_PROFILE), Some(43));

        // 2. 0xFF bus-fault sentinel on attempt 0 must NOT be accepted as ROM reload completion.
        let t_ff = FaultyPollTransport {
            inner: MockUwccTransport::new(),
            fail_poll_read: AtomicBool::new(false),
            m0_reads: AtomicU8::new(0),
        };
        t_ff.inner.set_reg(RAMFAN_HANDSHAKE_ADDR_MAGIC0, 10);
        t_ff.inner.set_reg(RAMFAN_HANDSHAKE_ADDR_MAGIC1, 20);
        t_ff.inner.set_reg(RAMFAN_HANDSHAKE_ADDR_PROFILE, 30);
        RamFanController::reset_to_rom_table(&t_ff, 3)
            .expect("must wait past 0xFF sentinel until valid duty values appear");
        assert!(
            t_ff.m0_reads.load(Ordering::Acquire) >= 4,
            "must reject both (0xFF, 80) and (70, 0xFF) bus-fault sentinels before accepting (70, 80) (reads={})",
            t_ff.m0_reads.load(Ordering::Acquire)
        );
        assert_eq!(t_ff.inner.get_reg(RAMFAN_HANDSHAKE_ADDR_MAGIC0), Some(70));
        assert_eq!(t_ff.inner.get_reg(RAMFAN_HANDSHAKE_ADDR_MAGIC1), Some(80));
    }

    #[test]
    fn rc043_apply_curve_rejects_0xff_on_oem6_and_readback_without_clobber() {
        let t = Arc::new(MockUwccTransport::new());
        t.set_reg(reg::AP_OEM_6, u8::MAX);
        let ctrl = RamFanController::new(Arc::clone(&t) as _);
        let curve = RamFanCurve::balanced_default();
        let res = ctrl.apply_curve(&curve);
        assert!(matches!(res, Err(PlatformError::Unavailable)));
        assert!(
            t.journal().is_empty(),
            "0xFF on AP_OEM_6 must abort before writing 0xFB to 0x07C6"
        );

        // RC-046/RC-047: step-4 readback returning 0xFF on CPU_UP_BASE, CPU_UP_BASE+1,
        // GPU_UP_BASE, or GPU_UP_BASE+1 must fail closed without latching AP_OEM_6 BIT(2).
        struct ReadbackFaultTransport {
            inner: MockUwccTransport,
            fault_addr: u16,
        }
        impl UwccTransport for ReadbackFaultTransport {
            fn is_available(&self) -> bool {
                self.inner.is_available()
            }
            fn get_info(&self) -> Result<crate::uwcc::uapi::UwccInfo, PlatformError> {
                self.inner.get_info()
            }
            fn ec_read(&self, addr: u16) -> Result<u8, PlatformError> {
                if addr == self.fault_addr {
                    return Ok(u8::MAX);
                }
                self.inner.ec_read(addr)
            }
            fn ec_write(&self, addr: u16, val: u8) -> Result<(), PlatformError> {
                self.inner.ec_write(addr, val)
            }
            fn smrw(
                &self,
                req: crate::uwcc::uapi::UwccSmrw,
            ) -> Result<crate::uwcc::uapi::UwccSmrw, PlatformError> {
                self.inner.smrw(req)
            }
            fn pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
                self.inner.pwup(enable, level)
            }
            fn poll_event(&self) -> Result<Option<crate::uwcc::uapi::UwccWmiEvent>, PlatformError> {
                self.inner.poll_event()
            }
        }
        let zero_start_curve = RamFanCurve::from_points(
            &[RamFanPoint::new(0, 0), RamFanPoint::new(60, 50)],
            &[RamFanPoint::new(0, 0), RamFanPoint::new(60, 50)],
        )
        .expect("valid zero-start curve");
        for fault_addr in [
            reg::CPU_UP_BASE,
            reg::CPU_UP_BASE + 1,
            reg::GPU_UP_BASE,
            reg::GPU_UP_BASE + 1,
        ] {
            let ft = Arc::new(ReadbackFaultTransport {
                inner: MockUwccTransport::new(),
                fault_addr,
            });
            ft.inner.set_reg(reg::AP_OEM_6, 0x00);
            let fctrl = RamFanController::new(Arc::clone(&ft) as _);
            let err = fctrl.apply_curve(&zero_start_curve);
            assert!(
                matches!(err, Err(PlatformError::Unavailable)),
                "readback 0xFF at 0x{fault_addr:04X} must return Unavailable, got {err:?}"
            );
            assert_eq!(
                ft.inner.get_reg(reg::AP_OEM_6).unwrap_or(0) & flags::ENABLE_UNIVERSAL_FAN_CTRL,
                0,
                "AP_OEM_6 BIT(2) must not be latched when readback at 0x{fault_addr:04X} returns 0xFF"
            );
        }
    }

    #[test]
    fn reset_to_rom_table_fails_closed_on_pre_read_error_or_0xff() {
        struct PreReadFaultTransport {
            inner: MockUwccTransport,
            fault_addr: u16,
            return_err: bool,
        }
        impl UwccTransport for PreReadFaultTransport {
            fn is_available(&self) -> bool {
                self.inner.is_available()
            }
            fn get_info(&self) -> Result<crate::uwcc::uapi::UwccInfo, PlatformError> {
                self.inner.get_info()
            }
            fn ec_read(&self, addr: u16) -> Result<u8, PlatformError> {
                if addr == self.fault_addr {
                    return if self.return_err {
                        Err(PlatformError::Io {
                            context: "simulated pre-write EC read error",
                            source: std::io::Error::other("read failed"),
                        })
                    } else {
                        Ok(u8::MAX)
                    };
                }
                self.inner.ec_read(addr)
            }
            fn ec_write(&self, addr: u16, val: u8) -> Result<(), PlatformError> {
                self.inner.ec_write(addr, val)
            }
            fn smrw(
                &self,
                req: crate::uwcc::uapi::UwccSmrw,
            ) -> Result<crate::uwcc::uapi::UwccSmrw, PlatformError> {
                self.inner.smrw(req)
            }
            fn pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
                self.inner.pwup(enable, level)
            }
            fn poll_event(&self) -> Result<Option<crate::uwcc::uapi::UwccWmiEvent>, PlatformError> {
                self.inner.poll_event()
            }
        }

        for addr in [
            RAMFAN_HANDSHAKE_ADDR_MAGIC0,
            RAMFAN_HANDSHAKE_ADDR_MAGIC1,
            RAMFAN_HANDSHAKE_ADDR_PROFILE,
        ] {
            for return_err in [true, false] {
                let transport = PreReadFaultTransport {
                    inner: MockUwccTransport::new(),
                    fault_addr: addr,
                    return_err,
                };
                let res = RamFanController::reset_to_rom_table(&transport, 2);
                if return_err {
                    assert!(
                        matches!(res, Err(PlatformError::Io { .. })),
                        "pre-write read Err at 0x{addr:04X} must return Io error, got {res:?}"
                    );
                } else {
                    assert!(
                        matches!(res, Err(PlatformError::Unavailable)),
                        "pre-write read 0xFF at 0x{addr:04X} must return Unavailable, got {res:?}"
                    );
                }
                assert!(
                    transport.inner.journal().is_empty(),
                    "pre-write failure at 0x{addr:04X} (err={return_err}) must not write handshake bytes"
                );
            }
        }
    }
}
