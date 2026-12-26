// SPDX-License-Identifier: GPL-3.0-or-later
//! Contract schema versioning (`ADR-12`, M16 §2.4).

use serde::{Deserialize, Serialize};
use std::fmt;

/// Protocol contract version for M16 DTOs and `ExecuteActionJSON`.
///
/// Independent of `[workspace.package] version`.
pub const CONTRACT_VERSION: ContractVersion = ContractVersion::new(1, 1, 0);

/// Semantic version of wire contracts (`major.minor.patch`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ContractVersion {
    pub major: u16,
    pub minor: u16,
    pub patch: u16,
}

impl ContractVersion {
    /// Creates a new `ContractVersion`.
    #[must_use]
    pub const fn new(major: u16, minor: u16, patch: u16) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    /// Returns `true` if a mutating request at `self` is supported by `server`.
    ///
    /// Per M16 §2.4: `major != server.major` is rejected; for mutations
    /// `minor > server.minor` (or `minor == server.minor && patch > server.patch`)
    /// fails closed (`UnsupportedSchemaVersion`).
    #[must_use]
    pub const fn is_compatible_for_mutation(self, server: Self) -> bool {
        self.major == server.major
            && (self.minor < server.minor
                || (self.minor == server.minor && self.patch <= server.patch))
    }

    /// Returns `true` if a read-only request at `self` is compatible with `server`.
    #[must_use]
    pub const fn is_compatible_for_read(self, server: Self) -> bool {
        self.major == server.major
    }
}

impl Default for ContractVersion {
    fn default() -> Self {
        CONTRACT_VERSION
    }
}

impl fmt::Display for ContractVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}
