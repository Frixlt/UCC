// SPDX-License-Identifier: GPL-3.0-or-later
//! Clean-Room EC Digital Twin & ACPI Bridge for UCC v1.1 (`Phase 0b` + `Phase 2`):
//! - [`tier0_ec`]: High-level functional behavioral EC model (`Tier0EcModel`).
//! - [`tier1_ec`]: Register-accurate EC behavioral model (`Tier1EcModel`) over XRAM
//!   `0x0400..=0x0FFF` with differential parity tests against `Tier0EcModel`.
//! - [`it5571`]: Minimal clean-room 8051/IT5571 interpreter with XRAM (`0x0400..=0x0FFF`),
//!   multi-rate causality (`StepOutcome::QuantumExhausted` + `TimestampedActuatorEvent`),
//!   and fail-closed `UnsupportedInstruction`.
//! - [`tier2_it5571`]: 255-opcode IT5571 8051 ISA (fail-closed `Tier2Error::IllegalOpcode` on
//!   reserved `0xA5`) + Keil banking + SMFI + dual-priority IRQ VM (`Tier2It5571Vm`).
//! - [`acpi_bridge`]: Full `Inou0000AcpiBridge` (`P3`) over EC XRAM with `ECRR`, `ECRW`,
//!   `SMRW` (`AE_AML_BUFFER_LIMIT`), `PWUP`, `_Qxx` dispatch (`0x10`, `0x11`, `0x40`, `0x66`,
//!   `0xA7`, `0xAB`, `0xAC`, `0xB0`, `0xC8`), and deterministic WMI `ABBC0F6F` / `ABBC0F72`
//!   event queue.
//! - [`fw_manifest`]: Fail-closed `UCC_LOCAL_FW_MANIFEST` parser/validator with SHA-256
//!   verification and `P1-11` anti-traversal / out-of-repo path enforcement.

#![forbid(unsafe_code)]
#![deny(clippy::disallowed_types)]

pub mod acpi_bridge;
pub mod fw_manifest;
pub mod it5571;
pub mod tier0_ec;
pub mod tier1_ec;
pub mod tier2_it5571;

pub use acpi_bridge::{AcpiError, EcBridgeBackend, Inou0000AcpiBridge, WmiEvent};
pub use fw_manifest::{LocalFwManifest, ManifestError};
pub use it5571::{
    ActuatorChange as EcActuatorChange, It5571Error, It5571Vm, StepOutcome, StepReport,
    TimestampedActuatorEvent as EcTimestampedActuatorEvent, Xram,
};
pub use tier0_ec::{
    fan_duty_pct_to_raw, fan_duty_raw_to_pct, validate_charge_end_pct, validate_charge_start_pct,
    EcChargeMode, EcChargingState, EcFanControlMode, EcModelError, EcObservableState, EcPerfMode,
    RamFanChannelTable, RamFanTable, Tier0EcModel, EC_CHARGE_END_MAX_PCT, EC_CHARGE_END_MIN_PCT,
    EC_CHARGE_MIN_HYSTERESIS_PCT, EC_CHARGE_START_MAX_PCT, EC_CHARGE_START_MIN_PCT,
    EC_FAN_DUTY_MAX_RAW,
};
pub use tier1_ec::{apply_rmw, ec_bits, ec_reg, host_register_masks, Tier1EcModel};
pub use tier2_it5571::{It5571BoardConfig, Tier2Error, Tier2It5571Vm, Tier2StepOutcome};
