// SPDX-License-Identifier: GPL-3.0-or-later
//! Epistemic source taxonomy and domain identifiers for `ucc-safety-contract` (B6 / C11).

use std::fmt;

use serde::{Deserialize, Serialize};

/// Epistemic provenance of an independent safety invariant (Master Plan §2.6 / B6).
///
/// `FirmwareDisassembly` is intentionally ABSENT from this enum: facts derived from
/// OEM firmware disassembly belong in `HardwareSpec` / `E0..E6`, never in the
/// independent safety contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SafetySource {
    /// Fundamental semiconductor, thermodynamic, or electro-mechanical physical limit.
    PhysicalLimit,
    /// Empirically measured on certified hardware-in-the-loop (HIL) instrumentation.
    HilMeasurement,
    /// Board-level electrical schematic or pinout specification independent of firmware.
    BoardviewPinout,
    /// Publicly published silicon datasheet, industry standard, or OS/architecture contract.
    PublicSpec,
}

impl SafetySource {
    /// All valid epistemic source variants permitted by B6.
    pub const ALL: [SafetySource; 4] = [
        SafetySource::PhysicalLimit,
        SafetySource::HilMeasurement,
        SafetySource::BoardviewPinout,
        SafetySource::PublicSpec,
    ];
}

impl fmt::Display for SafetySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::PhysicalLimit => "PhysicalLimit",
            Self::HilMeasurement => "HilMeasurement",
            Self::BoardviewPinout => "BoardviewPinout",
            Self::PublicSpec => "PublicSpec",
        };
        f.write_str(label)
    }
}

/// The 4 orthogonal evaluation domains of [`crate::FourWayOracle`] (C11 / G-ORACLE).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SafetyDomain {
    /// (1) Hardware / Physical Plant state (temperatures, fan duty, pump voltage, sensor plausibility).
    HardwarePlant,
    /// (2) Controller / `WriteState` & transaction invariants (fencing, no false `RolledBack`, conflict handling).
    ControllerWriteState,
    /// (3) Temporal / Deadline & Dead-Man invariants (thermal margin budget, dead-man fail-closed, `boot_id` fencing).
    TemporalDeadman,
    /// (4) Trace completeness & observability invariants (null-execution negative control, `TraceGap`, clock sync).
    TraceCompleteness,
}

impl SafetyDomain {
    /// All 4 orthogonal oracle domains in deterministic canonical order.
    pub const ALL: [SafetyDomain; 4] = [
        SafetyDomain::HardwarePlant,
        SafetyDomain::ControllerWriteState,
        SafetyDomain::TemporalDeadman,
        SafetyDomain::TraceCompleteness,
    ];
}

impl fmt::Display for SafetyDomain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::HardwarePlant => "HardwarePlant",
            Self::ControllerWriteState => "ControllerWriteState",
            Self::TemporalDeadman => "TemporalDeadman",
            Self::TraceCompleteness => "TraceCompleteness",
        };
        f.write_str(label)
    }
}

/// Canonical, deterministically ordered identifier for a safety invariant.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct InvariantId(pub String);

impl InvariantId {
    /// Creates a new `InvariantId` from any string-like value.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Returns the identifier string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for InvariantId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl From<String> for InvariantId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl AsRef<str> for InvariantId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl std::borrow::Borrow<str> for InvariantId {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for InvariantId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
