//! Clean-room `Inou0000AcpiBridge` (`P3`) layered over EC XRAM (`0x0400..=0x0FFF`).
//!
//! Models the ACPI/AML interface of `INOU0000` without vendor AML dumps:
//! - `ecrr(addr)` / `ecrw(addr, val)`: EC XRAM byte access
//! - `smrw(op, addr, val)` & `smrw_raw(buf)`: Smart APC table access with
//!   `AE_AML_BUFFER_LIMIT` enforcement on under-sized (`< 16`) or over-sized buffers
//! - `pwup(level)`: Liquid-cooler power-up level (`0..=7`) updating `0x07C7 BIT(4:2)`
//! - `trigger_q_event(q_code)`: `_Qxx` query dispatch (`0x10`, `0x11`, `0x40`, `0x66`,
//!   `0xA7`, `0xAB`, `0xAC`, `0xB0`, `0xC8`) emitting deterministic timestamped WMI events
//! - Full WMI event queue supporting both `ABBC0F6F` (method/command GUID) and
//!   `ABBC0F72` (event notification GUID) with deterministic `boot_ns` & monotonic `seq`.

use std::fmt;

use crate::it5571::{
    ActuatorChange, It5571Error, TimestampedActuatorEvent, Xram, XRAM_REG_PWUP_APPLIED,
    XRAM_REG_WMI_EVENT_CODE,
};

/// WMI method/command GUID exposed by the `INOU0000` / `WMID` bridge (`AcpiTest_MULong`).
pub const WMI_EVENT_GUID_ABBC0F6F: &str = "ABBC0F6F-8EA1-11D1-00A0-C90629100000";
/// WMI event GUID emitted by the `INOU0000` / `WMID` bridge (`AcpiTest_EventULong`).
pub const WMI_EVENT_GUID_ABBC0F72: &str = "ABBC0F72-8EA1-11D1-00A0-C90629100000";

/// Minimum buffer size required by `SMRW` due to unconditional `WRBF` field (bits 8..103).
pub const SMRW_MIN_BUFFER_LEN: usize = 16;
/// Default maximum buffer size accepted by `SMRW` before returning `AE_AML_BUFFER_LIMIT`.
pub const SMRW_MAX_BUFFER_LEN: usize = 64;
/// Length of the 12-byte clean-room `SMRW` parameter table.
pub const SMRW_TABLE_LEN: usize = 12;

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
    /// Requested `PWUP` level exceeds `0..=7`.
    InvalidPwupLevel { level: u8, max_level: u8 },
    /// Unsupported `SMRW` operation byte.
    InvalidSmrwOperation { op: u8 },
    /// `SMRW` table index out of bounds (`0..12`).
    InvalidSmrwAddress { addr: u8, table_len: usize },
    /// Unmapped `_Qxx` query code (fail-closed).
    UnknownQEvent { q_code: u8 },
    /// Unrecognized WMI GUID (only `ABBC0F6F` and `ABBC0F72` are supported).
    UnsupportedWmiGuid { guid: String },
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
            Self::UnsupportedWmiGuid { guid } => {
                write!(f, "unsupported WMI GUID '{guid}'")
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

/// Deterministic WMI event emitted over GUID `ABBC0F6F` or `ABBC0F72`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WmiEvent {
    pub guid: &'static str,
    pub seq: u64,
    pub boot_ns: u64,
    pub q_code: u8,
    pub event_code: u32,
}

/// Clean-room `INOU0000` ACPI bridge (`P3`) operating over EC XRAM.
#[derive(Debug, Clone)]
pub struct Inou0000AcpiBridge {
    xram: Xram,
    smrw_table: [u8; SMRW_TABLE_LEN],
    pwup_level: u8,
    buffer_limit: usize,
    boot_ns: u64,
    next_event_seq: u64,
    wmi_events: Vec<WmiEvent>,
}

impl Default for Inou0000AcpiBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl Inou0000AcpiBridge {
    /// Creates a new clean-room `Inou0000AcpiBridge` with default XRAM and `_Qxx` table.
    #[must_use]
    pub fn new() -> Self {
        Self::with_xram(Xram::new())
    }

    /// Creates a bridge wrapping an existing EC [`Xram`] instance.
    #[must_use]
    pub fn with_xram(xram: Xram) -> Self {
        // Clean-room synthetic 12-byte Smart APC test table (not a vendor dump).
        let smrw_table = [
            0x2D, 0x41, 0x5A, 0x1E, 0x19, 0x14, 0x01, 0x37, 0x00, 0xFF, 0xFF, 0xFF,
        ];

        Self {
            xram,
            smrw_table,
            pwup_level: 0,
            buffer_limit: SMRW_MAX_BUFFER_LEN,
            boot_ns: 0,
            next_event_seq: 0,
            wmi_events: Vec::new(),
        }
    }

    /// Returns a shared reference to the underlying EC XRAM.
    #[must_use]
    pub fn xram(&self) -> &Xram {
        &self.xram
    }

    /// Returns a mutable reference to the underlying EC XRAM.
    pub fn xram_mut(&mut self) -> &mut Xram {
        &mut self.xram
    }

    /// Updates the deterministic `BootClock` timestamp used to stamp WMI events.
    pub fn set_boot_ns(&mut self, boot_ns: u64) {
        self.boot_ns = boot_ns;
    }

    /// Configures the maximum AML buffer size accepted by [`Self::smrw_raw`].
    pub fn set_buffer_limit(&mut self, max_bytes: usize) {
        self.buffer_limit = max_bytes;
    }

    /// Returns the currently applied `PWUP` level (`0..=7`).
    #[must_use]
    pub fn pwup_level(&self) -> u8 {
        self.pwup_level
    }

    /// Returns all accumulated WMI (`ABBC0F6F` + `ABBC0F72`) events without draining them.
    #[must_use]
    pub fn wmi_events(&self) -> &[WmiEvent] {
        &self.wmi_events
    }

    /// Returns all accumulated WMI events matching the requested `guid` without draining.
    #[must_use]
    pub fn wmi_events_for_guid(&self, guid: &str) -> Vec<WmiEvent> {
        self.wmi_events
            .iter()
            .copied()
            .filter(|ev| ev.guid == guid)
            .collect()
    }

    /// Drains and returns all queued WMI events in deterministic `(boot_ns, seq)` order.
    pub fn drain_wmi_events(&mut self) -> Vec<WmiEvent> {
        std::mem::take(&mut self.wmi_events)
    }

    /// `INOU0000.ECRR(addr)`: reads one byte from EC XRAM (`0x0400..=0x0FFF`).
    pub fn ecrr(&self, addr: u16) -> Result<u8, AcpiError> {
        Ok(self.xram.read(addr)?)
    }

    /// `INOU0000.ECRW(addr, val)`: writes one byte to EC XRAM (`0x0400..=0x0FFF`).
    pub fn ecrw(&mut self, addr: u16, val: u8) -> Result<(), AcpiError> {
        let _ = self.xram.write(addr, val)?;
        Ok(())
    }

    fn smrw_exec(&mut self, op: u8, addr: u8, val: u8) -> Result<u8, AcpiError> {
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
    ///
    /// Emulates `AE_AML_BUFFER_LIMIT` when `buf.len() < SMRW_MIN_BUFFER_LEN` (16 bytes,
    /// mirroring the `WRBF` field hazard) or `buf.len() > self.buffer_limit`.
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

        self.pwup_level = level;
        let current = self.xram.read(EC_ADDR_PWUP_STATUS)?;
        let updated = (current & !0x1C) | ((level & 0x07) << 2);
        let _ = self.xram.write(EC_ADDR_PWUP_STATUS, updated)?;
        let _ = self.xram.write(XRAM_REG_PWUP_APPLIED, level)?;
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

    /// Dispatches an EC `_Qxx` query event, latches its code in XRAM, and emits a WMI
    /// `ABBC0F72` event. Fails closed on unmapped query codes.
    pub fn trigger_q_event(&mut self, q_code: u8) -> Result<WmiEvent, AcpiError> {
        let event_code = Self::map_q_code(q_code).ok_or(AcpiError::UnknownQEvent { q_code })?;

        let _ = self
            .xram
            .write(XRAM_REG_WMI_EVENT_CODE, (event_code & 0xFF) as u8)?;
        self.push_wmi_event(WMI_EVENT_GUID_ABBC0F72, self.boot_ns, q_code, event_code)
    }

    /// Emits a deterministic WMI `ABBC0F6F` (`AcpiTest_MULong`) command/response event.
    pub fn invoke_wmi_abbc0f6f(&mut self, command_code: u32) -> Result<WmiEvent, AcpiError> {
        let _ = self
            .xram
            .write(XRAM_REG_WMI_EVENT_CODE, (command_code & 0xFF) as u8)?;
        self.push_wmi_event(
            WMI_EVENT_GUID_ABBC0F6F,
            self.boot_ns,
            (command_code & 0xFF) as u8,
            command_code,
        )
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
    /// timestamped `ABBC0F72` WMI queue entries (preserving exact `boot_ns` causality).
    pub fn ingest_actuator_events(
        &mut self,
        events: &[TimestampedActuatorEvent],
    ) -> Result<Vec<WmiEvent>, AcpiError> {
        let mut emitted = Vec::new();
        for ev in events {
            if let ActuatorChange::WmiEventLatch { code } = ev.change {
                let q_code = if code == 0xBB { 0x66 } else { code };
                let _ = self.xram.write(XRAM_REG_WMI_EVENT_CODE, code)?;
                let wmi = self.push_wmi_event(
                    WMI_EVENT_GUID_ABBC0F72,
                    ev.boot_ns,
                    q_code,
                    u32::from(code),
                )?;
                emitted.push(wmi);
            }
        }
        Ok(emitted)
    }

    fn push_wmi_event(
        &mut self,
        guid: &'static str,
        boot_ns: u64,
        q_code: u8,
        event_code: u32,
    ) -> Result<WmiEvent, AcpiError> {
        let seq = self.next_event_seq;
        self.next_event_seq = self.next_event_seq.saturating_add(1);
        let event = WmiEvent {
            guid,
            seq,
            boot_ns,
            q_code,
            event_code,
        };
        self.wmi_events.push(event);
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
            "INOU0000", "ECRR", "ECRW", "SMRW", "PWUP", "_Q10", "_Q40", "_Q66", "_QA7", "_QAB",
            "_QAC", "_QB0", "_QC8", "ABBC0F6F", "ABBC0F72",
        ] {
            assert!(
                INOU_ASL_STUB.contains(required),
                "ASL stub missing '{required}'"
            );
        }
        // Leak-guard check: no vendor ACPI table signatures.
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

        // Out-of-bounds XRAM access fails closed.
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

        // Read default key 0 and write/read key 4.
        assert_eq!(bridge.smrw(SMRW_OP_READ, 0, 0).expect("read key 0"), 0x2D);
        assert_eq!(
            bridge.smrw(SMRW_OP_WRITE, 4, 0x22).expect("write key 4"),
            0x22
        );
        assert_eq!(bridge.smrw(SMRW_OP_READ, 4, 0).expect("read key 4"), 0x22);

        // Short 4-byte buffer triggers AE_AML_BUFFER_LIMIT (WRBF hazard).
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

        // Oversized 65-byte buffer also triggers AE_AML_BUFFER_LIMIT.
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
    }

    #[test]
    fn pwup_updates_xram_bits_and_emits_abbc0f72_wmi_event() {
        let mut bridge = Inou0000AcpiBridge::new();
        bridge.set_boot_ns(12_500);
        // Set unrelated bit 1 (LC boost enable) to ensure RMW preserves it.
        bridge.ecrw(EC_ADDR_PWUP_STATUS, 0x02).expect("seed 0x07C7");

        assert_eq!(bridge.pwup(5).expect("pwup 5"), 5);
        assert_eq!(bridge.pwup_level(), 5);
        assert_eq!(
            bridge.ecrr(EC_ADDR_PWUP_STATUS).expect("read 0x07C7"),
            0x02 | (5 << 2)
        );

        let events = bridge.drain_wmi_events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].guid, WMI_EVENT_GUID_ABBC0F72);
        assert_eq!(events[0].seq, 0);
        assert_eq!(events[0].boot_ns, 12_500);
        assert_eq!(events[0].q_code, 0x40);
        assert_eq!(events[0].event_code, WMI_EVENT_HWOC);

        // Level > 7 fails closed.
        assert_eq!(
            bridge.pwup(8),
            Err(AcpiError::InvalidPwupLevel {
                level: 8,
                max_level: PWUP_MAX_LEVEL
            })
        );
    }

    #[test]
    fn trigger_q_event_dispatches_all_phase2_codes_and_rejects_unknown() {
        let mut bridge = Inou0000AcpiBridge::new();

        let cases = [
            (1_000u64, 0xABu8, WMI_EVENT_DC_ADAPTER_CHANGED),
            (2_000, 0xA7, WMI_EVENT_TOUCHPAD_TOGGLE),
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

        // ABBC0F6F command event coexists cleanly in the same deterministic queue.
        bridge.set_boot_ns(7_000);
        let cmd_ev = bridge.invoke_wmi_abbc0f6f(0x0005_0002).expect("ABBC0F6F");
        assert_eq!(cmd_ev.guid, WMI_EVENT_GUID_ABBC0F6F);
        assert_eq!(cmd_ev.seq, 6);
        assert_eq!(cmd_ev.boot_ns, 7_000);

        assert_eq!(bridge.wmi_events_for_guid(WMI_EVENT_GUID_ABBC0F6F).len(), 1);
        assert_eq!(bridge.wmi_events_for_guid(WMI_EVENT_GUID_ABBC0F72).len(), 6);

        // Unknown GUID and unknown _Qxx fail closed.
        assert!(matches!(
            bridge.enqueue_wmi_event("00000000-0000-0000-0000-000000000000", 8_000, 0, 0),
            Err(AcpiError::UnsupportedWmiGuid { .. })
        ));
        assert_eq!(
            bridge.trigger_q_event(0xFE),
            Err(AcpiError::UnknownQEvent { q_code: 0xFE })
        );
    }
}
