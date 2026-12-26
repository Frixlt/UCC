// SPDX-License-Identifier: GPL-3.0-or-later
//! Unified lease contracts and monotonic `SessionIdentity` (`M16.LEASES`, `ADR-11`, `C02`, `C06`).

use serde::{Deserialize, Serialize};

use crate::privilege::CallerPrincipal;

/// Maximum lease TTL accepted by `LeaseManager` and pre-auth validation (24 hours, `M16 §4.4`).
pub const MAX_LEASE_TTL_MS: u64 = 24 * 60 * 60 * 1_000;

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

/// Server-assigned lease priority (`M16 §4.4`: `Safety=255 > HardwareKey=80 > User=60 > Auto=40 > Plugin=20`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeasePriority {
    Plugin = 20,
    Auto = 40,
    User = 60,
    HardwareKey = 80,
    Safety = 255,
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

impl LeaseSpec {
    /// Validates client-supplied TTL bounds (`1..=MAX_LEASE_TTL_MS`).
    pub fn validate(&self) -> Result<(), String> {
        if let Some(ttl_ms) = self.ttl_ms {
            if ttl_ms == 0 || ttl_ms > MAX_LEASE_TTL_MS {
                return Err(format!(
                    "lease ttl_ms={ttl_ms} out of allowed range 1..={MAX_LEASE_TTL_MS}"
                ));
            }
        }
        Ok(())
    }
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
    #[serde(default)]
    pub revoke_on_power_state_change: bool,
    #[serde(default)]
    pub is_active_console: bool,
    pub payload: serde_json::Value,
}

/// Active lease handle returned by `LeaseManager` and `GetActiveLeasesJSON`.
///
/// Intentionally omits `deny_unknown_fields` for forward compatibility (`M16 §2.4`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseHandle {
    pub lease_id: u64,
    #[serde(default)]
    pub acquired_seq: u64,
    pub resource: LeaseResource,
    pub scope: LeaseScope,
    pub priority: LeasePriority,
    pub principal: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionIdentity>,
    pub acquired_at_awake_ns: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_awake_ns: Option<u64>,
    #[serde(default)]
    pub revoke_on_power_state_change: bool,
    #[serde(default)]
    pub is_active_console: bool,
    pub payload: serde_json::Value,
}

impl LeaseHandle {
    /// Redacts sensitive fields in place for `viewer` (`M16 §4.3`):
    /// non-root viewers cannot inspect other principals' `connection_id` or payload details.
    pub fn redact_in_place(&mut self, viewer: &CallerPrincipal) {
        if viewer.is_privileged_admin() || viewer.quota_key == self.principal {
            return;
        }
        self.principal.clear();
        self.principal.push_str("<redacted>");
        if let Some(s) = &mut self.session {
            s.connection_id.clear();
            s.connection_id.push_str("<redacted>");
            s.principal.clear();
            s.principal.push_str("<redacted>");
            s.generation = 0;
        }
        self.payload = serde_json::Value::Null;
    }

    /// Returns a redacted copy suitable for returning to `viewer` (`M16 §4.3`):
    /// non-root viewers cannot inspect other principals' `connection_id`, session generation, or payload details.
    #[must_use]
    pub fn redacted_for(&self, viewer: &CallerPrincipal) -> Self {
        let is_privileged = viewer.is_privileged_admin() || viewer.quota_key == self.principal;
        if is_privileged {
            return self.clone();
        }
        Self {
            lease_id: self.lease_id,
            acquired_seq: self.acquired_seq,
            resource: self.resource.clone(),
            scope: self.scope,
            priority: self.priority,
            principal: "<redacted>".to_string(),
            session: self.session.as_ref().map(|_| SessionIdentity {
                connection_id: "<redacted>".to_string(),
                principal: "<redacted>".to_string(),
                generation: 0,
            }),
            acquired_at_awake_ns: self.acquired_at_awake_ns,
            expires_at_awake_ns: self.expires_at_awake_ns,
            revoke_on_power_state_change: self.revoke_on_power_state_change,
            is_active_console: self.is_active_console,
            payload: serde_json::Value::Null,
        }
    }
}
