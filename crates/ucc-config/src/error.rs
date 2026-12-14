// SPDX-License-Identifier: GPL-3.0-or-later
//! Configuration errors for Frixit Control Center.

use thiserror::Error;

/// Error conditions encountered during configuration loading, saving, or validation.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Durability uncertain after atomic replace in {}: {source}", path.display())]
    DurabilityUncertain {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("Permission denied: {0}")]
    PermissionDenied(String),

    #[error("Save blocked: UCC_READ_ONLY_PREVIEW mode is active")]
    ReadOnlyPreview,

    #[error("Configuration validation error: {0}")]
    Validation(String),

    #[error("Core validation error: {0}")]
    CoreValidation(#[from] ucc_core::ValidationError),

    #[error("Failed to parse settings JSON")]
    ParseError,

    #[error("Profile not found: {0}")]
    ProfileNotFound(String),
}

impl ConfigError {
    /// Returns `true` when atomic rename succeeded but post-rename parent-directory durability
    /// (`fsync`) could not be established (`#72`).
    #[must_use]
    pub fn is_durability_uncertain(&self) -> bool {
        matches!(self, Self::DurabilityUncertain { .. })
    }
}
