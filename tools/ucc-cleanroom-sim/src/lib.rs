//! Phase 0b Clean-Room Prototypes for UCC v1.1:
//! - [`it5571`]: Minimal clean-room 8051/IT5571 interpreter with XRAM (`0x0400..=0x0FFF`),
//!   multi-rate causality (`StepOutcome::QuantumExhausted` + `TimestampedActuatorEvent`),
//!   and fail-closed `UnsupportedInstruction`.
//! - [`acpi_bridge`]: `Inou0000AcpiBridge` (`P3`) over EC XRAM with `ECRR`, `ECRW`, `SMRW`,
//!   `PWUP`, `_Qxx` dispatch, WMI `ABBC0F72` event generation, and `AE_AML_BUFFER_LIMIT`.
//! - [`fw_manifest`]: Fail-closed `UCC_LOCAL_FW_MANIFEST` parser/validator with SHA-256
//!   verification and `P1-11` anti-traversal / out-of-repo path enforcement.

#![forbid(unsafe_code)]

pub mod acpi_bridge;
pub mod fw_manifest;
pub mod it5571;
