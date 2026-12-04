// SPDX-License-Identifier: GPL-3.0-or-later
//! Unified lease contracts and monotonic `SessionIdentity` (`M16.LEASES`, `ADR-11`, `C02`, `C06`).

use serde::{Deserialize, Serialize};

use crate::privilege::CallerPrincipal;

/// Monotonic session identity tying a client connection to its generation (`ADR-11`).
///
/// Prevents a reconnected client with a reused connection ID from inheriting or
/// resurrecting a previously revoked `SessionBound` lease.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SessionIdentity {
    pub connection_id: String,
    pub generation: u64,
    pub principal: String,
}

impl SessionIdentity {
    /// Creates a new `SessionIdentity`.
    #[must_use]
    pub fn new(
        connection_id: impl Into<String>,
        generation: u64,
        principal: impl Into<String>,
    ) -> Self {
        Self {
            connection_id: connection_id.into(),
            generation,
            principal: principal.into(),
        }
    }
}

/// Lifetime scope of a lease (`M16.LEASES`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseScope {
    /// Automatically revoked when the owning `SessionIdentity` disconnects.
    SessionBound,
    /// Survives CLI exit; revoked explicitly, by TTL expiry, or on profile switch.
    ExplicitOrProfileBound,
}

/// Server-assigned lease priority (never chosen by untrusted clients).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeasePriority {
    Auto = 40,
    User = 60,
    Interactive = 80,
    Safety = 100,
}

impl LeasePriority {
    /// Numeric priority value.
    #[must_use]
    pub const fn weight(self) -> u8 {
        self as u8
    }
}

/// Resource class governed by a lease.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseResource {
    TempProfile,
    TempFanCurves,
    PowerInhibit,
    Custom(String),
}

/// Client-supplied lease parameters inside `ActionRequest` (priority is NEVER client-controlled).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseSpec {
    pub scope: LeaseScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_ms: Option<u64>,
}

/// Internal validated lease acquisition request submitted to `LeaseManager`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseRequest {
    pub resource: LeaseResource,
    pub scope: LeaseScope,
    pub priority: LeasePriority,
    pub principal: CallerPrincipal,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_ms: Option<u64>,
    pub payload: serde_json::Value,
}

/// Active lease handle returned by `LeaseManager` and `GetActiveLeasesJSON`.
///
/// Intentionally omits `deny_unknown_fields` for forward compatibility (`M16 §2.4`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseHandle {
    pub lease_id: u64,
    pub resource: LeaseResource,
    pub scope: LeaseScope,
    pub priority: LeasePriority,
    pub principal: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionIdentity>,
    pub acquired_at_awake_ns: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_awake_ns: Option<u64>,
    pub payload: serde_json::Value,
}
