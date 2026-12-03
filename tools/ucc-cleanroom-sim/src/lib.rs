//! Clean-Room EC Digital Twin & ACPI Bridge for UCC v1.1 (`Phase 0b` + `Phase 2`):
//! - [`tier0_ec`]: High-level functional behavioral EC model (`Tier0EcModel`).
//! - [`tier1_ec`]: Register-accurate EC behavioral model (`Tier1EcModel`) over XRAM
//!   `0x0400..=0x0FFF` with differential parity tests against `Tier0EcModel`.
//! - [`it5571`]: Minimal clean-room 8051/IT5571 interpreter with XRAM (`0x0400..=0x0FFF`),
//!   multi-rate causality (`StepOutcome::QuantumExhausted` + `TimestampedActuatorEvent`),
//!   and fail-closed `UnsupportedInstruction`.
//! - [`acpi_bridge`]: Full `Inou0000AcpiBridge` (`P3`) over EC XRAM with `ECRR`, `ECRW`,
//!   `SMRW` (`AE_AML_BUFFER_LIMIT`), `PWUP`, `_Qxx` dispatch (`0x10`, `0x11`, `0x40`, `0x66`,
//!   `0xA7`, `0xAB`, `0xAC`, `0xB0`, `0xC8`), and deterministic WMI `ABBC0F6F` / `ABBC0F72`
//!   event queue.
//! - [`fw_manifest`]: Fail-closed `UCC_LOCAL_FW_MANIFEST` parser/validator with SHA-256
//!   verification and `P1-11` anti-traversal / out-of-repo path enforcement.

#![forbid(unsafe_code)]

pub mod acpi_bridge;
pub mod fw_manifest;
pub mod it5571;
pub mod tier0_ec;
pub mod tier1_ec;
