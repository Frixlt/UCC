// SPDX-License-Identifier: GPL-3.0-or-later
//! Dynamic capability descriptors and versioned `CapabilitySnapshot` (`M16 §2.3`, `ADR-12`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::version::{ContractVersion, CONTRACT_VERSION};

/// Stable capability identifier (e.g. `"cpu.tcc_offset"`, `"gpu.dynamic_boost"`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CapabilityId(pub String);

impl CapabilityId {
    /// Creates a new `CapabilityId`.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Returns the underlying string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Logical hardware domain owning a capability (`#[serde(other)] Unknown` for forward-compat).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityDomain {
    Ec,
    Cpu,
    Gpu,
    Display,
    Cooling,
    Lighting,
    Power,
    System,
    #[serde(other)]
    Unknown,
}

/// Runtime availability of a capability (`M16 §2.3`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CapabilityAvailability {
    Available,
    Unavailable,
    Degraded { reason: String },
}

impl CapabilityAvailability {
    /// Returns `true` only when the capability is fully available.
    #[must_use]
    pub const fn is_available(&self) -> bool {
        matches!(self, Self::Available)
    }
}

/// Value constraints advertised for a capability.
///
/// `Custom { value }` uses a named field so arbitrary JSON values (arrays, numbers, nulls,
/// or objects containing a `"type"` key) serialize cleanly under internal tagging.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CapabilityConstraints {
    Range {
        min: i64,
        max: i64,
        step: u64,
        unit: String,
    },
    Enum {
        values: Vec<String>,
    },
    Bool,
    Custom {
        value: Value,
    },
}

/// Declarative descriptor of a single hardware/system capability.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CapabilityDescriptor {
    pub id: CapabilityId,
    pub version: ContractVersion,
    pub domain: CapabilityDomain,
    pub supported: bool,
    pub availability: CapabilityAvailability,
    pub constraints: CapabilityConstraints,
    pub read_only: bool,
}

/// Versioned, immutable snapshot of all known capabilities (`ArcSwap<CapabilitySnapshot>`).
///
/// Intentionally omits `deny_unknown_fields` for forward compatibility (`M16 §2.4`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CapabilitySnapshot {
    pub contract_version: ContractVersion,
    pub generation: u64,
    pub entries: BTreeMap<String, CapabilityDescriptor>,
}

impl Default for CapabilitySnapshot {
    fn default() -> Self {
        Self {
            contract_version: CONTRACT_VERSION,
            generation: 0,
            entries: BTreeMap::new(),
        }
    }
}

impl CapabilitySnapshot {
    /// Returns `true` iff the capability exists, is supported, and is currently `Available`.
    #[must_use]
    pub fn is_available(&self, id: &str) -> bool {
        self.entries
            .get(id)
            .is_some_and(|d| d.supported && d.availability.is_available())
    }
}
