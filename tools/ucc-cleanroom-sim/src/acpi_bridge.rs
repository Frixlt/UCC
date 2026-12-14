// SPDX-License-Identifier: GPL-3.0-or-later
//! Clean-room `Inou0000AcpiBridge` (`P3`) layered over an [`EcBridgeBackend`] (`Xram` or `Tier1EcModel`).
//!
//! Models the ACPI/AML interface of `INOU0000` without vendor AML dumps:
//! - `ecrr(addr)` / `ecrw(addr, val)`: EC XRAM byte access routed through `EcBridgeBackend`
//! - `smrw(op, addr, val)` & `smrw_raw(buf)`: Smart APC table access with
//!   `AE_AML_BUFFER_LIMIT` enforcement on under-sized (`< 16`) or over-sized buffers
//! - `pwup(level)`: Liquid-cooler power-up level (`0..=7`) updating `0x07C7 BIT(4:2)`
//! - `trigger_q_event(q_code)`: `_Qxx` query dispatch (`0x10`, `0x11`, `0x40`, `0x66`,
//!   `0xA7`, `0xAB`, `0xAC`, `0xB0`, `0xC8`) emitting deterministic timestamped WMI events
//! - Bounded deterministic WMI event queue (`VecDeque`) supporting both `ABBC0F6F` and
//!   `ABBC0F72` with monotonic `seq` and fail-closed overflow protection.

use std::collections::VecDeque;
use std::fmt;

use crate::it5571::{
    ActuatorChange, It5571Error, TimestampedActuatorEvent, Xram, XRAM_REG_PWUP_APPLIED,
    XRAM_REG_WMI_EVENT_CODE,
};
use crate::tier0_ec::EcModelError;
use crate::tier1_ec::Tier1EcModel;

/// WMI method/command GUID exposed by the `INOU0000` / `WMID` bridge (`AcpiTest_MULong`).
pub const WMI_EVENT_GUID_ABBC0F6F: &str = "ABBC0F6F-8EA1-11D1-00A0-C90629100000";
/// WMI event GUID emitted by the `INOU0000` / `WMID` bridge (`AcpiTest_EventULong`).
pub const WMI_EVENT_GUID_ABBC0F72: &str = "ABBC0F72-8EA1-11D1-00A0-C90629100000";

/// Minimum buffer size required by `SMRW` due to unconditional `WRBF` field (bits 8..127).
pub const SMRW_MIN_BUFFER_LEN: usize = 16;
/// Default maximum buffer size accepted by `SMRW` before returning `AE_AML_BUFFER_LIMIT`.
pub const SMRW_MAX_BUFFER_LEN: usize = 64;
/// Length of the 12-byte clean-room `SMRW` parameter table.
pub const SMRW_TABLE_LEN: usize = 12;
/// Default bounded capacity of the WMI event queue (prevents unbounded growth in soak runs).
pub const DEFAULT_MAX_WMI_EVENTS: usize = 4096;

/// `SMRW` read operation byte.
pub const SMRW_OP_READ: u8 = 0xBB;
/// `SMRW` write operation byte.
pub const SMRW_OP_WRITE: u8 = 0xCC;

/// Maximum valid `PWUP` level (3-bit field `0..=7`).
pub const PWUP_MAX_LEVEL: u8 = 7;

/// EC XRAM register carrying LC boost flag (`BIT(1)`) and PWUP level (`BIT(4:2)`).
pub const EC_ADDR_PWUP_STATUS: u16 = 0x07C7;

/// WMI event code: touchpad / Fn hotkey query (`_QA7`).
pub const WMI_EVENT_TOUCHPAD_TOGGLE: u32 = 0x00A7;
/// WMI event code: DC/AC adapter state changed (`_Q10` / `_QAB`).
pub const WMI_EVENT_DC_ADAPTER_CHANGED: u32 = 0x00AB;
/// WMI event code: fan boost toggle (`_QAC`).
pub const WMI_EVENT_FAN_BOOST_TOGGLE: u32 = 0x00AC;
/// WMI event code: battery alert (`_Q11`).
pub const WMI_EVENT_BATTERY_ALERT: u32 = 0x00AE;
/// WMI event code: hardware mode-switch hotkey (`_QB0`).
pub const WMI_EVENT_MODE_HOTKEY: u32 = 0x00B0;
/// WMI event code: EC safety/thermal event (`_Q66`).
pub const WMI_EVENT_SAFETY: u32 = 0x00BB;
/// WMI event code: hardware OC / PWUP level change (`_Q40` / `EV_HWOC`).
pub const WMI_EVENT_HWOC: u32 = 0x00C2;
/// WMI event code: EC power-budget / thermal telemetry notification (`_QC8`).
pub const WMI_EVENT_POWER_BUDGET_CHANGE: u32 = 0x00C8;

/// Clean-room ACPI/AML bridge error type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpiError {
    /// Emulates ACPICA `AE_AML_BUFFER_LIMIT` when buffer length is outside `[min_len, max_len]`.
    AeAmlBufferLimit {
        actual_len: usize,
        min_len: usize,
        max_len: usize,
    },
    /// Underlying EC XRAM access failed (e.g. out-of-bounds address).
    XramAccess(It5571Error),
    /// Underlying [`Tier1EcModel`] validation or safety check rejected the operation.
    EcModel(EcModelError),
    /// Requested `PWUP` level exceeds `0..=7`.
    InvalidPwupLevel { level: u8, max_level: u8 },
    /// Unsupported `SMRW` operation byte.
    InvalidSmrwOperation { op: u8 },
    /// `SMRW` table index out of bounds (`0..12`).
    InvalidSmrwAddress { addr: u8, table_len: usize },
    /// Unmapped `_Qxx` query code (fail-closed).
    UnknownQEvent { q_code: u8 },
    /// Unmapped WMI event code encountered during actuator event ingestion.
    UnknownWmiEventCode { code: u8 },
    /// Unrecognized WMI GUID (only `ABBC0F6F` and `ABBC0F72` are supported).
    UnsupportedWmiGuid { guid: String },
    /// Bounded WMI event queue reached capacity (fail-closed anti-OOM protection).
    WmiQueueFull { capacity: usize },
}

impl fmt::Display for AcpiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AeAmlBufferLimit {
                actual_len,
                min_len,
                max_len,
            } => write!(
                f,
                "AE_AML_BUFFER_LIMIT: buffer length {actual_len} outside allowed range {min_len}..={max_len}"
            ),
            Self::XramAccess(err) => write!(f, "EC XRAM access error: {err}"),
            Self::EcModel(err) => write!(f, "EC behavioral model error: {err}"),
            Self::InvalidPwupLevel { level, max_level } => {
                write!(f, "invalid PWUP level {level} (max {max_level})")
            }
            Self::InvalidSmrwOperation { op } => {
                write!(f, "invalid SMRW operation 0x{op:02X}")
            }
            Self::InvalidSmrwAddress { addr, table_len } => {
                write!(
                    f,
                    "SMRW address {addr} out of bounds for table len {table_len}"
                )
            }
            Self::UnknownQEvent { q_code } => {
                write!(f, "unknown EC query event _Q{q_code:02X}")
            }
            Self::UnknownWmiEventCode { code } => {
                write!(f, "unknown WMI event latch code 0x{code:02X}")
            }
            Self::UnsupportedWmiGuid { guid } => {
                write!(f, "unsupported WMI GUID '{guid}'")
            }
            Self::WmiQueueFull { capacity } => {
                write!(f, "WMI event queue full (capacity {capacity})")
            }
        }
    }
}

impl std::error::Error for AcpiError {}

impl From<It5571Error> for AcpiError {
    fn from(value: It5571Error) -> Self {
        Self::XramAccess(value)
    }
}

impl From<EcModelError> for AcpiError {
    fn from(value: EcModelError) -> Self {
        Self::EcModel(value)
    }
}

/// Deterministic WMI event emitted over GUID `ABBC0F6F` or `ABBC0F72`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WmiEvent {
    pub guid: &'static str,
    pub seq: u64,
    pub boot_ns: u64,
    pub q_code: u8,
    pub event_code: u32,
}

/// Backing EC storage/model trait for [`Inou0000AcpiBridge`].
///
/// Implemented for raw [`Xram`] (standalone bridge tests) and for [`Tier1EcModel`]
/// (live register-accurate behavioral digital twin).
pub trait EcBridgeBackend {
    fn ec_read(&self, addr: u16) -> Result<u8, AcpiError>;
    fn ec_write_host(
        &mut self,
        addr: u16,
        val: u8,
        boot_ns: u64,
    ) -> Result<Vec<TimestampedActuatorEvent>, AcpiError>;
    fn ec_set_pwup(
        &mut self,
        level: u8,
        boot_ns: u64,
    ) -> Result<Vec<TimestampedActuatorEvent>, AcpiError>;
    fn ec_latch_wmi_code(&mut self, code: u8) -> Result<(), AcpiError>;
}

impl EcBridgeBackend for Xram {
    fn ec_read(&self, addr: u16) -> Result<u8, AcpiError> {
        Ok(self.read(addr)?)
    }

    fn ec_write_host(
        &mut self,
        addr: u16,
        val: u8,
        _boot_ns: u64,
    ) -> Result<Vec<TimestampedActuatorEvent>, AcpiError> {
        let _ = self.write(addr, val)?;
        Ok(Vec::new())
    }

    fn ec_set_pwup(
        &mut self,
        level: u8,
        _boot_ns: u64,
    ) -> Result<Vec<TimestampedActuatorEvent>, AcpiError> {
        if level > PWUP_MAX_LEVEL {
            return Err(AcpiError::InvalidPwupLevel {
                level,
                max_level: PWUP_MAX_LEVEL,
            });
        }
        let current = self.read(EC_ADDR_PWUP_STATUS)?;
        let updated = (current & !0x1C) | ((level & 0x07) << 2);
        let _ = self.write(EC_ADDR_PWUP_STATUS, updated)?;
        let _ = self.write(XRAM_REG_PWUP_APPLIED, level)?;
        Ok(Vec::new())
    }

    fn ec_latch_wmi_code(&mut self, code: u8) -> Result<(), AcpiError> {
        let _ = self.write(XRAM_REG_WMI_EVENT_CODE, code)?;
        Ok(())
    }
}

impl EcBridgeBackend for Tier1EcModel {
    fn ec_read(&self, addr: u16) -> Result<u8, AcpiError> {
        Ok(self.read_reg(addr)?)
    }

    fn ec_write_host(
        &mut self,
        addr: u16,
        val: u8,
        boot_ns: u64,
    ) -> Result<Vec<TimestampedActuatorEvent>, AcpiError> {
        Ok(self.write_host_reg(addr, val, boot_ns)?)
    }

    fn ec_set_pwup(
        &mut self,
        level: u8,
        boot_ns: u64,
    ) -> Result<Vec<TimestampedActuatorEvent>, AcpiError> {
        Ok(self.set_ec_pwup_level(level, boot_ns)?)
    }

    fn ec_latch_wmi_code(&mut self, code: u8) -> Result<(), AcpiError> {
        Ok(self.latch_wmi_event_code(code)?)
    }
}

/// Clean-room `INOU0000` ACPI bridge (`P3`) operating over an [`EcBridgeBackend`] (defaults to [`Xram`]).
#[derive(Debug, Clone)]
pub struct Inou0000AcpiBridge<B = Xram> {
    backend: B,
    smrw_table: [u8; SMRW_TABLE_LEN],
    buffer_limit: usize,
    max_wmi_events: usize,
    boot_ns: u64,
    next_event_seq: u64,
    wmi_events: VecDeque<WmiEvent>,
    wmi_events_sorted: bool,
    abbc0f6f_count: usize,
    actuator_events: VecDeque<TimestampedActuatorEvent>,
}

impl Default for Inou0000AcpiBridge<Xram> {
    fn default() -> Self {
        Self::new()
    }
}

impl Inou0000AcpiBridge<Xram> {
    /// Creates a new clean-room `Inou0000AcpiBridge` with default raw [`Xram`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_xram(Xram::new())
    }

    /// Creates a bridge wrapping an existing EC [`Xram`] instance.
    #[must_use]
    pub fn with_xram(xram: Xram) -> Self {
        Self::with_backend(xram)
    }

    /// Returns a shared reference to the underlying EC [`Xram`].
    #[must_use]
    pub fn xram(&self) -> &Xram {
        &self.backend
    }

    /// Returns a mutable reference to the underlying EC [`Xram`].
    pub fn xram_mut(&mut self) -> &mut Xram {
        &mut self.backend
    }
}

impl Inou0000AcpiBridge<Tier1EcModel> {
    /// Creates a live bridge wired directly over a [`Tier1EcModel`].
    #[must_use]
    pub fn with_tier1_ec(ec: Tier1EcModel) -> Self {
        let initial_boot_ns = ec.last_boot_ns().unwrap_or(0);
        let mut bridge = Self::with_backend(ec);
        bridge.boot_ns = initial_boot_ns;
        bridge
    }

    /// Synchronizes bridge `boot_ns`, steps the live [`Tier1EcModel`] thermal loop, and
    /// automatically ingests any `WmiEventLatch` events into the WMI queue.
    pub fn step_thermal(
        &mut self,
        boot_ns: u64,
        cpu_temp_c: u8,
        gpu_temp_c: u8,
    ) -> Result<Vec<TimestampedActuatorEvent>, AcpiError> {
        if self.wmi_events.len() >= self.max_wmi_events {
            let (override_c, _) = self.backend.thermal_thresholds();
            let watchdog_enabled = self
                .backend
                .read_reg(crate::tier1_ec::ec_reg::OEM_BYTE5)
                .map(|v| (v & crate::tier1_ec::ec_bits::OEM_BYTE5_FORCE_CLEAR) == 0)
                .unwrap_or(true);
            if watchdog_enabled
                && cpu_temp_c.max(gpu_temp_c) >= override_c
                && !self.backend.observe().thermal_override_active
            {
                return Err(AcpiError::WmiQueueFull {
                    capacity: self.max_wmi_events,
                });
            }
        }
        let events = self.backend.step_thermal(boot_ns, cpu_temp_c, gpu_temp_c)?;
        if boot_ns > self.boot_ns {
            self.boot_ns = boot_ns;
        }
        self.ingest_actuator_events_inner(&events, None)?;
        Ok(events)
    }

    /// Physical-priority thermal step (`HA3-05`): always executes autonomous EC thermal override
    /// even if the host WMI notification queue is full (returning `wmi_dropped = true` instead of
    /// blocking EC safety response).
    pub fn step_thermal_autonomous_priority(
        &mut self,
        boot_ns: u64,
        cpu_temp_c: u8,
        gpu_temp_c: u8,
    ) -> Result<(Vec<TimestampedActuatorEvent>, bool), AcpiError> {
        let events = self.backend.step_thermal(boot_ns, cpu_temp_c, gpu_temp_c)?;
        if boot_ns > self.boot_ns {
            self.boot_ns = boot_ns;
        }
        let wmi_dropped = match self.ingest_actuator_events_inner(&events, None) {
            Ok(()) => false,
            Err(AcpiError::WmiQueueFull { .. }) => true,
            Err(other) => return Err(other),
        };
        Ok((events, wmi_dropped))
    }
}

impl<B: EcBridgeBackend> Inou0000AcpiBridge<B> {
    /// Creates a bridge wrapping any [`EcBridgeBackend`].
    #[must_use]
    pub fn with_backend(backend: B) -> Self {
        // Clean-room synthetic 12-byte Smart APC test table (not a vendor dump).
        let smrw_table = [
            0x2D, 0x41, 0x5A, 0x1E, 0x19, 0x14, 0x01, 0x37, 0x00, 0xFF, 0xFF, 0xFF,
        ];

        Self {
            backend,
            smrw_table,
            buffer_limit: SMRW_MAX_BUFFER_LEN,
            max_wmi_events: DEFAULT_MAX_WMI_EVENTS,
            boot_ns: 0,
            next_event_seq: 0,
            wmi_events: VecDeque::new(),
            wmi_events_sorted: true,
            abbc0f6f_count: 0,
            actuator_events: VecDeque::new(),
        }
    }

    /// Returns a shared reference to the underlying EC backend.
    #[must_use]
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// Returns a mutable reference to the underlying EC backend.
    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    /// Returns the current deterministic `BootClock` timestamp of the bridge.
    #[must_use]
    pub const fn boot_ns(&self) -> u64 {
        self.boot_ns
    }

    /// Updates the deterministic `BootClock` timestamp used to stamp WMI events.
    pub fn set_boot_ns(&mut self, boot_ns: u64) {
        self.boot_ns = boot_ns;
    }

    /// Configures the maximum AML buffer size accepted by [`Self::smrw_raw`] (clamped to `<= 64`).
    pub fn set_buffer_limit(&mut self, max_bytes: usize) {
        self.buffer_limit = max_bytes.min(SMRW_MAX_BUFFER_LEN);
    }

    /// Configures the bounded WMI and actuator event queue capacity (fail-closed when full).
    pub fn set_max_wmi_events(&mut self, max_events: usize) {
        self.max_wmi_events = max_events;
        while self.actuator_events.len() > max_events {
            let _ = self.actuator_events.pop_front();
        }
    }

    /// Returns the currently applied `PWUP` level (`0..=7`).
    #[must_use]
    pub fn pwup_level(&self) -> u8 {
        self.backend
            .ec_read(EC_ADDR_PWUP_STATUS)
            .map(|val| (val >> 2) & PWUP_MAX_LEVEL)
            .unwrap_or(0)
    }

    /// Returns the number of queued WMI events.
    #[must_use]
    pub fn wmi_event_count(&self) -> usize {
        self.wmi_events.len()
    }

    /// Returns all accumulated WMI events matching the requested `guid` without draining.
    #[must_use]
    pub fn wmi_events_for_guid(&self, guid: &str) -> Vec<WmiEvent> {
        let expected = if guid == WMI_EVENT_GUID_ABBC0F6F {
            self.abbc0f6f_count
        } else if guid == WMI_EVENT_GUID_ABBC0F72 {
            self.wmi_events.len().saturating_sub(self.abbc0f6f_count)
        } else {
            return Vec::new();
        };
        if expected == 0 {
            return Vec::new();
        }
        let mut events = Vec::with_capacity(expected);
        events.extend(self.wmi_events.iter().copied().filter(|ev| ev.guid == guid));
        if !self.wmi_events_sorted {
            events.sort_by_key(|ev| (ev.boot_ns, ev.seq));
        }
        events
    }

    /// Drains and returns all queued WMI events in deterministic `(boot_ns, seq)` order.
    pub fn drain_wmi_events(&mut self) -> Vec<WmiEvent> {
        let mut events: Vec<WmiEvent> = self.wmi_events.drain(..).collect();
        if !self.wmi_events_sorted {
            events.sort_by_key(|ev| (ev.boot_ns, ev.seq));
        }
        self.wmi_events_sorted = true;
        self.abbc0f6f_count = 0;
        events
    }

    /// Returns the number of buffered backend [`TimestampedActuatorEvent`]s awaiting drain.
    #[must_use]
    pub fn pending_actuator_event_count(&self) -> usize {
        self.actuator_events.len()
    }

    /// Drains all buffered backend [`TimestampedActuatorEvent`]s emitted by `ecrw`/`pwup` in FIFO order.
    pub fn drain_actuator_events(&mut self) -> Vec<TimestampedActuatorEvent> {
        self.actuator_events.drain(..).collect()
    }

    fn buffer_actuator_events(&mut self, events: Vec<TimestampedActuatorEvent>) {
        if self.max_wmi_events == 0 {
            self.actuator_events.clear();
            return;
        }
        if events.is_empty() {
            return;
        }
        if events.len() >= self.max_wmi_events {
            self.actuator_events.clear();
            let skip = events.len() - self.max_wmi_events;
            self.actuator_events.reserve(self.max_wmi_events);
            self.actuator_events.extend(events.into_iter().skip(skip));
            return;
        }
        let total = self.actuator_events.len().saturating_add(events.len());
        if total > self.max_wmi_events {
            let excess = total - self.max_wmi_events;
            self.actuator_events.drain(..excess);
        }
        self.actuator_events.reserve(events.len());
        self.actuator_events.extend(events);
    }

    /// `INOU0000.ECRR(addr)`: reads one byte from EC XRAM (`0x0400..=0x0FFF`).
    pub fn ecrr(&self, addr: u16) -> Result<u8, AcpiError> {
        self.backend.ec_read(addr)
    }

    /// `INOU0000.ECRW(addr, val)`: writes one byte to EC XRAM (`0x0400..=0x0FFF`).
    ///
    /// Any backend [`TimestampedActuatorEvent`]s emitted by the write are buffered and can be
    /// retrieved via [`Self::drain_actuator_events`].
    pub fn ecrw(&mut self, addr: u16, val: u8) -> Result<(), AcpiError> {
        let emitted = self.backend.ec_write_host(addr, val, self.boot_ns)?;
        self.buffer_actuator_events(emitted);
        Ok(())
    }

    fn smrw_exec(&mut self, op: u8, addr: u8, val: u8) -> Result<u8, AcpiError> {
        if op != SMRW_OP_READ && op != SMRW_OP_WRITE {
            return Err(AcpiError::InvalidSmrwOperation { op });
        }
        let idx = usize::from(addr);
        if idx >= SMRW_TABLE_LEN {
            return Err(AcpiError::InvalidSmrwAddress {
                addr,
                table_len: SMRW_TABLE_LEN,
            });
        }
        match op {
            SMRW_OP_READ => Ok(self.smrw_table[idx]),
            SMRW_OP_WRITE => {
                self.smrw_table[idx] = val;
                Ok(val)
            }
            _ => Err(AcpiError::InvalidSmrwOperation { op }),
        }
    }

    /// `INOU0000.SMRW(op, addr, val)`: typed Smart APC table read (`0xBB`) or write (`0xCC`).
    pub fn smrw(&mut self, op: u8, addr: u8, val: u8) -> Result<u8, AcpiError> {
        if SMRW_MIN_BUFFER_LEN > self.buffer_limit {
            return Err(AcpiError::AeAmlBufferLimit {
                actual_len: SMRW_MIN_BUFFER_LEN,
                min_len: SMRW_MIN_BUFFER_LEN,
                max_len: self.buffer_limit,
            });
        }
        self.smrw_exec(op, addr, val)
    }

    /// Raw AML buffer entrypoint for `INOU0000.SMRW(Buffer)`.
    pub fn smrw_raw(&mut self, buf: &[u8]) -> Result<Vec<u8>, AcpiError> {
        if buf.len() < SMRW_MIN_BUFFER_LEN || buf.len() > self.buffer_limit {
            return Err(AcpiError::AeAmlBufferLimit {
                actual_len: buf.len(),
                min_len: SMRW_MIN_BUFFER_LEN,
                max_len: self.buffer_limit,
            });
        }

        let op = buf[0];
        let addr = buf[1];
        let val = buf[2];
        let result_val = self.smrw_exec(op, addr, val)?;

        let mut reply = vec![0u8; SMRW_MIN_BUFFER_LEN];
        reply[0] = op;
        reply[1] = addr;
        reply[2] = result_val;
        Ok(reply)
    }

    /// `INOU0000.PWUP(level)`: validates `level <= 7`, updates `0x07C7 BIT(4:2)` via RMW,
    /// mirrors the applied level into `0x0431`, and emits WMI `ABBC0F72` (`0x00C2`).
    pub fn pwup(&mut self, level: u8) -> Result<u8, AcpiError> {
        if level > PWUP_MAX_LEVEL {
            return Err(AcpiError::InvalidPwupLevel {
                level,
                max_level: PWUP_MAX_LEVEL,
            });
        }
        if self.wmi_events.len() >= self.max_wmi_events {
            return Err(AcpiError::WmiQueueFull {
                capacity: self.max_wmi_events,
            });
        }

        let emitted = self.backend.ec_set_pwup(level, self.boot_ns)?;
        self.buffer_actuator_events(emitted);
        let _ = self.trigger_q_event(0x40)?;
        Ok(level)
    }

    /// Maps an EC `_Qxx` query code to its canonical Uniwill WMI event code.
    #[must_use]
    pub const fn map_q_code(q_code: u8) -> Option<u32> {
        match q_code {
            0x10 | 0xAB => Some(WMI_EVENT_DC_ADAPTER_CHANGED),
            0x11 => Some(WMI_EVENT_BATTERY_ALERT),
            0x40 => Some(WMI_EVENT_HWOC),
            0x66 => Some(WMI_EVENT_SAFETY),
            0xA7 => Some(WMI_EVENT_TOUCHPAD_TOGGLE),
            0xAC => Some(WMI_EVENT_FAN_BOOST_TOGGLE),
            0xB0 => Some(WMI_EVENT_MODE_HOTKEY),
            0xC8 => Some(WMI_EVENT_POWER_BUDGET_CHANGE),
            _ => None,
        }
    }

    /// Reverse-maps an 8-bit WMI event latch code back to its canonical EC `_Qxx` query code.
    #[must_use]
    pub const fn map_event_code_to_q_code(code: u8) -> Option<u8> {
        match code {
            0xAB => Some(0xAB),
            0xAE => Some(0x11),
            0xC2 => Some(0x40),
            0xBB => Some(0x66),
            0xA7 => Some(0xA7),
            0xAC => Some(0xAC),
            0xB0 => Some(0xB0),
            0xC8 => Some(0xC8),
            _ => None,
        }
    }

    /// Dispatches an EC `_Qxx` query event, latches its code in XRAM, and emits a WMI
    /// `ABBC0F72` event. Fails closed on unmapped query codes or full queue.
    pub fn trigger_q_event(&mut self, q_code: u8) -> Result<WmiEvent, AcpiError> {
        let event_code = Self::map_q_code(q_code).ok_or(AcpiError::UnknownQEvent { q_code })?;
        if self.wmi_events.len() >= self.max_wmi_events {
            return Err(AcpiError::WmiQueueFull {
                capacity: self.max_wmi_events,
            });
        }
        let latch_byte =
            u8::try_from(event_code).map_err(|_| AcpiError::UnknownQEvent { q_code })?;
        self.backend.ec_latch_wmi_code(latch_byte)?;
        self.push_wmi_event(WMI_EVENT_GUID_ABBC0F72, self.boot_ns, q_code, event_code)
    }

    /// Emits a deterministic WMI `ABBC0F6F` (`AcpiTest_MULong`) command event without
    /// clobbering the `ABBC0F72` event latch (`0x0432`) or colliding with `_Qxx` codes.
    pub fn invoke_wmi_abbc0f6f(&mut self, command_code: u32) -> Result<WmiEvent, AcpiError> {
        self.push_wmi_event(WMI_EVENT_GUID_ABBC0F6F, self.boot_ns, 0, command_code)
    }

    /// Enqueues an explicit WMI event on either `ABBC0F6F` or `ABBC0F72` (fail-closed on other GUIDs).
    pub fn enqueue_wmi_event(
        &mut self,
        guid: &str,
        boot_ns: u64,
        q_code: u8,
        event_code: u32,
    ) -> Result<WmiEvent, AcpiError> {
        let canonical = match guid {
            WMI_EVENT_GUID_ABBC0F6F => WMI_EVENT_GUID_ABBC0F6F,
            WMI_EVENT_GUID_ABBC0F72 => WMI_EVENT_GUID_ABBC0F72,
            _ => {
                return Err(AcpiError::UnsupportedWmiGuid {
                    guid: guid.to_string(),
                });
            }
        };
        self.push_wmi_event(canonical, boot_ns, q_code, event_code)
    }

    /// Translates `WmiEventLatch` items from EC [`TimestampedActuatorEvent`] streams into
    /// timestamped `ABBC0F72` WMI queue entries. Ignores `0x00` latch clears and fails closed
    /// on unmapped event codes.
    pub fn ingest_actuator_events(
        &mut self,
        events: &[TimestampedActuatorEvent],
    ) -> Result<Vec<WmiEvent>, AcpiError> {
        let mut emitted = Vec::new();
        self.ingest_actuator_events_inner(events, Some(&mut emitted))?;
        Ok(emitted)
    }

    fn ingest_actuator_events_inner(
        &mut self,
        events: &[TimestampedActuatorEvent],
        mut out: Option<&mut Vec<WmiEvent>>,
    ) -> Result<(), AcpiError> {
        // Pre-validate the entire batch and queue capacity before mutating XRAM or wmi_events.
        let mut valid_count = 0usize;
        for ev in events {
            if let ActuatorChange::WmiEventLatch { code } = ev.change {
                if code == 0x00 {
                    continue;
                }
                let _ = Self::map_event_code_to_q_code(code)
                    .ok_or(AcpiError::UnknownWmiEventCode { code })?;
                valid_count = valid_count.saturating_add(1);
            }
        }
        if valid_count == 0 {
            return Ok(());
        }
        if self.wmi_events.len().saturating_add(valid_count) > self.max_wmi_events {
            return Err(AcpiError::WmiQueueFull {
                capacity: self.max_wmi_events,
            });
        }
        if let Some(ref mut emitted) = out {
            emitted.reserve(valid_count);
        }
        for ev in events {
            if let ActuatorChange::WmiEventLatch { code } = ev.change {
                if code == 0x00 {
                    continue;
                }
                let Some(q_code) = Self::map_event_code_to_q_code(code) else {
                    return Err(AcpiError::UnknownWmiEventCode { code });
                };
                if ev.boot_ns > self.boot_ns {
                    self.boot_ns = ev.boot_ns;
                }
                self.backend.ec_latch_wmi_code(code)?;
                let wmi = self.push_wmi_event(
                    WMI_EVENT_GUID_ABBC0F72,
                    ev.boot_ns,
                    q_code,
                    u32::from(code),
                )?;
                if let Some(ref mut emitted) = out {
                    emitted.push(wmi);
                }
            }
        }
        Ok(())
    }

    fn push_wmi_event(
        &mut self,
        guid: &'static str,
        boot_ns: u64,
        q_code: u8,
        event_code: u32,
    ) -> Result<WmiEvent, AcpiError> {
        if self.wmi_events.len() >= self.max_wmi_events {
            return Err(AcpiError::WmiQueueFull {
                capacity: self.max_wmi_events,
            });
        }
        let seq = self.next_event_seq;
        self.next_event_seq = self.next_event_seq.saturating_add(1);
        if self
            .wmi_events
            .back()
            .is_some_and(|prev| (boot_ns, seq) < (prev.boot_ns, prev.seq))
        {
            self.wmi_events_sorted = false;
        }
        if guid == WMI_EVENT_GUID_ABBC0F6F {
            self.abbc0f6f_count = self.abbc0f6f_count.saturating_add(1);
        }
        let event = WmiEvent {
            guid,
            seq,
            boot_ns,
            q_code,
            event_code,
        };
        self.wmi_events.push_back(event);
        Ok(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INOU_ASL_STUB: &str = include_str!("../../cleanroom-stubs/inou0000_stub.asl");

    #[test]
    fn cleanroom_asl_stub_has_required_methods_and_no_vendor_headers() {
        for required in [
            "INOU0000",
            "ECRR",
            "ECRW",
            "SMRW",
            "PWUP",
            "_Q10",
            "_Q11",
            "_Q40",
            "_Q66",
            "_QA7",
            "_QAB",
            "_QAC",
            "_QB0",
            "_QC8",
            "ABBC0F6F",
            "ABBC0F72",
            "\\_SB.INOU.WMIE",
        ] {
            assert!(
                INOU_ASL_STUB.contains(required),
                "ASL stub missing '{required}'"
            );
        }
        for forbidden in ["DefinitionBlock", "DSDT", "SSDT"] {
            assert!(
                !INOU_ASL_STUB.contains(forbidden),
                "ASL stub must not contain leak-guard keyword '{forbidden}'"
            );
        }
    }

    #[test]
    fn ecrr_and_ecrw_roundtrip_over_xram() {
        let mut bridge = Inou0000AcpiBridge::new();
        bridge.ecrw(0x0751, 0xA5).expect("ecrw");
        assert_eq!(bridge.ecrr(0x0751).expect("ecrr"), 0xA5);

        assert!(matches!(
            bridge.ecrr(0x0200),
            Err(AcpiError::XramAccess(It5571Error::XramOutOfBounds {
                addr: 0x0200
            }))
        ));
    }

    #[test]
    fn smrw_reads_writes_and_enforces_ae_aml_buffer_limit() {
        let mut bridge = Inou0000AcpiBridge::new();

        assert_eq!(bridge.smrw(SMRW_OP_READ, 0, 0).expect("read key 0"), 0x2D);
        assert_eq!(
            bridge.smrw(SMRW_OP_WRITE, 4, 0x22).expect("write key 4"),
            0x22
        );
        assert_eq!(bridge.smrw(SMRW_OP_READ, 4, 0).expect("read key 4"), 0x22);

        let short_err = bridge
            .smrw_raw(&[SMRW_OP_READ, 0, 0, 0])
            .expect_err("4-byte buffer must trigger AE_AML_BUFFER_LIMIT");
        assert_eq!(
            short_err,
            AcpiError::AeAmlBufferLimit {
                actual_len: 4,
                min_len: SMRW_MIN_BUFFER_LEN,
                max_len: SMRW_MAX_BUFFER_LEN,
            }
        );

        let oversized = vec![0u8; SMRW_MAX_BUFFER_LEN + 1];
        let over_err = bridge
            .smrw_raw(&oversized)
            .expect_err("oversized buffer must trigger AE_AML_BUFFER_LIMIT");
        assert_eq!(
            over_err,
            AcpiError::AeAmlBufferLimit {
                actual_len: SMRW_MAX_BUFFER_LEN + 1,
                min_len: SMRW_MIN_BUFFER_LEN,
                max_len: SMRW_MAX_BUFFER_LEN,
            }
        );

        bridge.set_buffer_limit(8);
        assert!(matches!(
            bridge.smrw(SMRW_OP_READ, 0, 0),
            Err(AcpiError::AeAmlBufferLimit { .. })
        ));
    }

    #[test]
    fn pwup_updates_xram_bits_and_emits_abbc0f72_wmi_event() {
        let mut bridge = Inou0000AcpiBridge::new();
        bridge.set_boot_ns(12_500);
        bridge.ecrw(EC_ADDR_PWUP_STATUS, 0x02).expect("seed 0x07C7");

        assert_eq!(bridge.pwup(0).expect("pwup 0"), 0);
        assert_eq!(bridge.pwup(7).expect("pwup 7"), 7);
        assert_eq!(bridge.pwup_level(), 7);
        assert_eq!(
            bridge.ecrr(EC_ADDR_PWUP_STATUS).expect("read 0x07C7"),
            0x02 | (7 << 2)
        );

        let events = bridge.drain_wmi_events();
        assert_eq!(events.len(), 2);
        assert_eq!(events[1].guid, WMI_EVENT_GUID_ABBC0F72);
        assert_eq!(events[1].seq, 1);
        assert_eq!(events[1].boot_ns, 12_500);
        assert_eq!(events[1].q_code, 0x40);
        assert_eq!(events[1].event_code, WMI_EVENT_HWOC);

        assert_eq!(
            bridge.pwup(8),
            Err(AcpiError::InvalidPwupLevel {
                level: 8,
                max_level: PWUP_MAX_LEVEL
            })
        );
    }

    #[test]
    fn trigger_q_event_wmi_queue_bounds_and_actuator_reverse_mapping() {
        let mut bridge = Inou0000AcpiBridge::new();

        let cases = [
            (1_000u64, 0x10u8, WMI_EVENT_DC_ADAPTER_CHANGED),
            (1_500, 0x11, WMI_EVENT_BATTERY_ALERT),
            (2_000, 0xAB, WMI_EVENT_DC_ADAPTER_CHANGED),
            (2_500, 0xA7, WMI_EVENT_TOUCHPAD_TOGGLE),
            (3_000, 0xAC, WMI_EVENT_FAN_BOOST_TOGGLE),
            (4_000, 0xB0, WMI_EVENT_MODE_HOTKEY),
            (5_000, 0xC8, WMI_EVENT_POWER_BUDGET_CHANGE),
            (6_000, 0x66, WMI_EVENT_SAFETY),
        ];

        for (idx, (ts, q, expected_code)) in cases.into_iter().enumerate() {
            bridge.set_boot_ns(ts);
            let ev = bridge.trigger_q_event(q).expect("mapped _Qxx");
            assert_eq!(ev.guid, WMI_EVENT_GUID_ABBC0F72);
            assert_eq!(ev.seq, idx as u64);
            assert_eq!(ev.boot_ns, ts);
            assert_eq!(ev.q_code, q);
            assert_eq!(ev.event_code, expected_code);
        }

        // ABBC0F6F does not clobber 0x0432 latch (still 0xBB from _Q66) and uses q_code = 0.
        bridge.set_boot_ns(7_000);
        let cmd_ev = bridge.invoke_wmi_abbc0f6f(0x0005_0066).expect("ABBC0F6F");
        assert_eq!(cmd_ev.guid, WMI_EVENT_GUID_ABBC0F6F);
        assert_eq!(cmd_ev.q_code, 0);
        assert_eq!(bridge.ecrr(XRAM_REG_WMI_EVENT_CODE).unwrap(), 0xBB);

        assert_eq!(bridge.wmi_events_for_guid(WMI_EVENT_GUID_ABBC0F6F).len(), 1);
        assert_eq!(bridge.wmi_events_for_guid(WMI_EVENT_GUID_ABBC0F72).len(), 8);

        // Reverse mapping for 0xAE -> 0x11 and 0xC2 -> 0x40; ignores 0x00; rejects unknown.
        let ingested = bridge
            .ingest_actuator_events(&[
                TimestampedActuatorEvent {
                    boot_ns: 8_000,
                    change: ActuatorChange::WmiEventLatch { code: 0x00 },
                },
                TimestampedActuatorEvent {
                    boot_ns: 8_100,
                    change: ActuatorChange::WmiEventLatch { code: 0xAE },
                },
                TimestampedActuatorEvent {
                    boot_ns: 8_200,
                    change: ActuatorChange::WmiEventLatch { code: 0xC2 },
                },
            ])
            .expect("ingest");
        assert_eq!(ingested.len(), 2);
        assert_eq!(ingested[0].q_code, 0x11);
        assert_eq!(ingested[1].q_code, 0x40);
        assert_eq!(
            bridge.ingest_actuator_events(&[TimestampedActuatorEvent {
                boot_ns: 8_300,
                change: ActuatorChange::WmiEventLatch { code: 0xEE },
            }]),
            Err(AcpiError::UnknownWmiEventCode { code: 0xEE })
        );

        // Bounded WMI queue fails closed when full.
        let mut small = Inou0000AcpiBridge::new();
        small.set_max_wmi_events(1);
        small.trigger_q_event(0xB0).unwrap();
        assert_eq!(
            small.trigger_q_event(0xB0),
            Err(AcpiError::WmiQueueFull { capacity: 1 })
        );
    }
    #[test]
    fn bridge_wave2_buffers_actuator_events_syncs_step_thermal_and_enforces_smrw_bounds() {
        let mut bridge = Inou0000AcpiBridge::with_tier1_ec(Tier1EcModel::new());
        bridge.set_boot_ns(1_000);
        bridge.pwup(5).unwrap();
        assert_eq!(bridge.pwup_level(), 5);
        assert_eq!(bridge.ecrr(XRAM_REG_PWUP_APPLIED).unwrap(), 5);
        assert!(bridge.pending_actuator_event_count() > 0);
        let acts = bridge.drain_actuator_events();
        assert!(acts
            .iter()
            .any(|e| matches!(e.change, ActuatorChange::PowerLevel { level: 5 })));

        // step_thermal synchronizes bridge.boot_ns and auto-ingests WMI 0xBB.
        let _ = bridge.step_thermal(5_000, 96, 70).unwrap();
        assert_eq!(bridge.boot_ns(), 5_000);
        assert!(bridge
            .wmi_events_for_guid(WMI_EVENT_GUID_ABBC0F72)
            .iter()
            .any(|e| e.event_code == WMI_EVENT_SAFETY));

        // SMRW exact 16..=64 boundaries.
        assert!(matches!(
            bridge.smrw_raw(&[0u8; 15]),
            Err(AcpiError::AeAmlBufferLimit { .. })
        ));
        let mut ok16 = [0u8; 16];
        ok16[0] = SMRW_OP_READ;
        ok16[1] = 0;
        assert_eq!(bridge.smrw_raw(&ok16).unwrap().len(), 16);
        let mut ok64 = [0u8; 64];
        ok64[0] = SMRW_OP_READ;
        ok64[1] = 0;
        assert_eq!(bridge.smrw_raw(&ok64).unwrap().len(), 16);
        assert!(matches!(
            bridge.smrw_raw(&[0u8; 65]),
            Err(AcpiError::AeAmlBufferLimit { .. })
        ));

        // Xram::ec_set_pwup rejects level > 7.
        let mut raw_xram = Xram::new();
        assert!(matches!(
            raw_xram.ec_set_pwup(8, 0),
            Err(AcpiError::InvalidPwupLevel { level: 8, .. })
        ));
    }
    #[test]
    fn bridge_wave3_step_thermal_atomic_on_wmi_full_and_zero_cap_actuator_buffer() {
        let mut bridge = Inou0000AcpiBridge::with_tier1_ec(Tier1EcModel::new());
        bridge.set_max_wmi_events(0);
        // Zero-capacity actuator buffer must stay strictly empty.
        bridge.ecrw(crate::tier1_ec::ec_reg::PERF_MODE, 3).unwrap();
        assert_eq!(bridge.pending_actuator_event_count(), 0);
        // step_thermal crossing 95C with full WMI queue fails atomically without mutating backend.
        assert!(matches!(
            bridge.step_thermal(5_000, 96, 70),
            Err(AcpiError::WmiQueueFull { capacity: 0 })
        ));
        assert!(!bridge.backend().observe().thermal_override_active);
        assert_eq!(bridge.boot_ns(), 0);
    }
}
