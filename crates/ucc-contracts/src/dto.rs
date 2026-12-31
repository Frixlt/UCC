// SPDX-License-Identifier: GPL-3.0-or-later
//! Wire DTOs for the 4 additive M16 D-Bus methods (`GetCapabilitiesJSON`, `ExecuteActionJSON`,
//! `GetActiveLeasesJSON`, `GetDiagnosticsJSON`) and 4-class `SystemEvent` taxonomy (`M16 §2.2`).
//!
//! Response DTOs intentionally omit `#[serde(deny_unknown_fields)]` for forward compatibility.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use ucc_core::execution::{LifecycleState, OwnershipState};

use crate::action::ActionOutcome;
use crate::capability::CapabilitySnapshot;
use crate::lease::LeaseHandle;
use crate::version::ContractVersion;

/// Wire response DTO for `GetCapabilitiesJSON() -> s`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GetCapabilitiesResponseDto {
    pub contract_version: ContractVersion,
    pub snapshot: CapabilitySnapshot,
    #[serde(
        rename = "displayRefreshRateSupported",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub display_refresh_rate_supported: Option<bool>,
}

impl GetCapabilitiesResponseDto {
    /// Wraps a `CapabilitySnapshot` into the wire response DTO.
    #[must_use]
    pub fn from_snapshot(snapshot: CapabilitySnapshot) -> Self {
        Self {
            contract_version: snapshot.contract_version,
            snapshot,
            display_refresh_rate_supported: None,
        }
    }
}

/// Wire response DTO for `ExecuteActionJSON(s) -> s`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecuteActionResponseDto {
    pub contract_version: ContractVersion,
    pub correlation_id: u64,
    pub outcome: ActionOutcome,
}

/// Wire response DTO for `GetActiveLeasesJSON() -> s`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetActiveLeasesResponseDto {
    pub contract_version: ContractVersion,
    pub generation: u64,
    pub leases: Vec<LeaseHandle>,
}

/// Freshness timestamps (on the monotonic awake clock axis) exported in `GetDiagnosticsJSON() -> s`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticsFreshnessDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_tick_attempt_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_valid_temperature_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_successful_write_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_verified_readback_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_device_contact_ns: Option<u64>,
}

/// Wire response DTO for `GetDiagnosticsJSON() -> s` (lock-free, 0 dGPU D3cold wakeups).
///
/// `thermal_safety`, `transition_status`, and `domain_health` retain `String` /
/// `BTreeMap<String, String>` representations on the wire for backward compatibility with
/// existing D-Bus/CLI consumers; use [`Self::parsed_thermal_safety`],
/// [`Self::parsed_domain_health`], and [`Self::validate_typed_states`] for strongly typed access.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetDiagnosticsResponseDto {
    pub contract_version: ContractVersion,
    pub lifecycle: LifecycleState,
    pub ownership: OwnershipState,
    pub thermal_safety: String,
    pub transition_status: String,
    pub arbiter_epoch: u64,
    pub published_revision: u64,
    #[serde(default)]
    pub domain_health: BTreeMap<String, String>,
    #[serde(default)]
    pub active_lease_count: u64,
    #[serde(default)]
    pub freshness: DiagnosticsFreshnessDto,
    #[serde(default)]
    pub mode_reapply_pending: bool,
    #[serde(default)]
    pub durability_unknown: bool,
}

impl GetDiagnosticsResponseDto {
    /// Validates that `thermal_safety` and all `domain_health` values map to canonical
    /// `ucc_core::execution::{ThermalState, HealthState}` variants.
    pub fn validate_typed_states(&self) -> Result<(), String> {
        if self.parsed_thermal_safety().is_none() {
            return Err(format!(
                "unknown thermal_safety state '{}'",
                self.thermal_safety
            ));
        }
        for (domain, state) in &self.domain_health {
            if self
                .parsed_domain_health()
                .get(domain)
                .copied()
                .flatten()
                .is_none()
            {
                return Err(format!(
                    "unknown domain_health state '{state}' for domain '{domain}'"
                ));
            }
        }
        Ok(())
    }

    /// Parses `thermal_safety` into the canonical [`ucc_core::execution::ThermalState`] enum
    /// when it matches a known variant name (case-insensitive, ignoring underscores).
    #[must_use]
    pub fn parsed_thermal_safety(&self) -> Option<ucc_core::execution::ThermalState> {
        use ucc_core::execution::ThermalState;
        match self
            .thermal_safety
            .trim()
            .to_ascii_lowercase()
            .replace('_', "")
            .as_str()
        {
            "autoverified" | "normal" => Some(ThermalState::AutoVerified),
            "manualarmed" => Some(ThermalState::ManualArmed),
            "safetypending" | "warning" => Some(ThermalState::SafetyPending),
            "failsafeverified" | "emergency" => Some(ThermalState::FailsafeVerified),
            "unknown" | "sensorinvalid" => Some(ThermalState::Unknown),
            "notapplicable" => Some(ThermalState::NotApplicable),
            _ => None,
        }
    }

    /// Parses each `domain_health` entry into [`ucc_core::execution::HealthState`]
    /// when it matches a known variant name (case-insensitive, ignoring underscores).
    #[must_use]
    pub fn parsed_domain_health(
        &self,
    ) -> BTreeMap<String, Option<ucc_core::execution::HealthState>> {
        use ucc_core::execution::HealthState;
        self.domain_health
            .iter()
            .map(|(k, v)| {
                let parsed = match v.trim().to_ascii_lowercase().replace('_', "").as_str() {
                    "ready" | "healthy" => Some(HealthState::Ready),
                    "suspect" | "degraded" | "unknown" => Some(HealthState::Suspect),
                    "poisoned" => Some(HealthState::Poisoned),
                    "recovering" => Some(HealthState::Recovering),
                    "unsupported" | "unavailable" => Some(HealthState::Unsupported),
                    _ => None,
                };
                (k.clone(), parsed)
            })
            .collect()
    }
}

/// Edge transition for hardware input events (`M16 §2.2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputEdge {
    Tap,
    Press,
    Release,
}

/// 4-class typed system event taxonomy (`State`, `Edge`, `Stream`, `Safety`; `M16 §2.2`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum SystemEvent {
    /// 1:1 with legacy `ProfileChanged`.
    ProfileApplied {
        profile_id: String,
        keyboard_profile_id: String,
        fan_profile_id: String,
        generation: u64,
    },
    /// 1:1 with legacy `ModeReapplyPendingChanged`.
    ModeReapplyPendingChanged { pending: bool },
    /// 1:1 with legacy `PowerStateChanged`.
    PowerSourceChanged { state: String },
    /// 1:1 with legacy `PowerPolicyChanged`.
    PowerPolicyChanged { json: String },
    /// 1:1 with legacy `PowerDeviceStatusChanged`.
    PowerDeviceStatusChanged { json: String },
    /// 1:1 with legacy `LightbarSettingsChanged`.
    LightbarSettingsChanged { json: String },
    /// 1:1 with legacy `WaterCoolerStatusChanged`.
    WaterCoolerStatusChanged { status: String },
    /// Internal `State` event breaking `Display <-> Lighting <-> Cooling` cycle.
    LidStateChanged { closed: bool },
    /// Internal `State` event when `CapabilityRegistry` publishes a new snapshot.
    CapabilitySnapshotUpdated { generation: u64 },
    /// Explicit resync marker emitted when a `State` subscriber lags (`C06`).
    ResyncRequired { dropped: u64, snapshot_seq: u64 },
    /// `Stream` class telemetry tick revision notification (`M16 §2.2`).
    TelemetryStreamTick {
        published_revision: u64,
        measured_at_awake_ns: u64,
    },
    /// `Edge` event delivered on isolated bounded `mpsc(64)` channel (`C12`).
    HardwareKey {
        seq: u64,
        #[serde(default)]
        device_incarnation: u64,
        edge: InputEdge,
        code: u16,
        source: String,
        received_at_awake_ns: u64,
    },
    /// `Safety` latch transition (delivered via `watch`, never subject to `broadcast` lag).
    SafetyLatchChanged {
        thermal_safety: String,
        lifecycle: LifecycleState,
        ownership: OwnershipState,
        arbiter_epoch: u64,
    },
}
