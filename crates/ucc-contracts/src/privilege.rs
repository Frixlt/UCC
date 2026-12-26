// SPDX-License-Identifier: GPL-3.0-or-later
//! Privilege levels, trust zones, and authenticated caller context (`C06`, `ADR-12`).

use serde::{Deserialize, Serialize};

/// Hierarchical privilege level required by actions (`M16 §2.1`).
///
/// `ManagePlugins` is reserved in v1.1/v1.2 and always fails closed with
/// `ActionErrorCode::UnsupportedInVersion`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrivilegeLevel {
    Read = 0,
    Control = 1,
    ManageHardware = 2,
    ManagePlugins = 3,
}

/// Architectural trust zone of the caller (`M16 §2.1`, §4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustZone {
    Zone1Core,
    Zone2Extension,
    Zone3UserSession,
}

/// Transport-derived principal identity (never trusted from client payload).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CallerPrincipal {
    /// Stable quota key (e.g. `uid:1000` on Linux, Win32 SID on Windows, `internal`).
    pub quota_key: String,
    /// Optional numeric POSIX UID when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
    /// Optional OS process ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// Optional human-readable transport identifier (D-Bus unique name / pipe session).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport_id: Option<String>,
}

impl CallerPrincipal {
    /// Creates an internal core principal.
    #[must_use]
    pub fn internal(name: impl AsRef<str>) -> Self {
        Self {
            quota_key: format!("internal:{}", name.as_ref()),
            uid: Some(0),
            pid: None,
            transport_id: None,
        }
    }

    /// Returns `true` when this principal represents POSIX root or Windows SYSTEM/Administrators.
    ///
    /// Named-pipe principals constructed without a resolved SID (e.g., `"{role}:pid:..."` or
    /// `"{role}:conn:..."` when `query_token_user_sid` returns `None`) intentionally fail closed.
    #[must_use]
    pub fn is_privileged_admin(&self) -> bool {
        self.uid == Some(0)
            || matches!(
                self.quota_key.as_str(),
                "SY" | "BA" | "S-1-5-18" | "S-1-5-32-544"
            )
            || self
                .quota_key
                .split_once(":sid:")
                .is_some_and(|(role, rest)| {
                    let sid = rest.split(':').next().unwrap_or("");
                    matches!(role, "SY" | "BA") && is_valid_windows_sid(sid)
                })
    }

    /// Creates a POSIX UID principal.
    #[must_use]
    pub fn unix_uid(uid: u32, transport_id: Option<String>) -> Self {
        Self {
            quota_key: format!("uid:{uid}"),
            uid: Some(uid),
            pid: None,
            transport_id,
        }
    }
}

/// Verified authentication & authorization context constructed exclusively by the transport/core.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthContext {
    pub principal: CallerPrincipal,
    pub granted: PrivilegeLevel,
    pub trust_zone: TrustZone,
}

impl AuthContext {
    /// Creates an internal core `AuthContext` with `ManageHardware` privilege.
    #[must_use]
    pub fn core_internal(name: impl AsRef<str>) -> Self {
        Self {
            principal: CallerPrincipal::internal(name),
            granted: PrivilegeLevel::ManageHardware,
            trust_zone: TrustZone::Zone1Core,
        }
    }
}

/// Validates canonical Windows SID syntax (`S-1-<authority>-<subauth>...` with numeric segments).
fn is_valid_windows_sid(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("S-1-") else {
        return false;
    };
    let mut parts = rest.split('-');
    let Some(auth) = parts.next() else {
        return false;
    };
    if auth.is_empty() || !auth.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let mut subauth_count = 0usize;
    for part in parts {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        subauth_count += 1;
    }
    subauth_count >= 1
}
