// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]

//! Configuration crate for Frixit Control Center.
//!
//! Handles:
//! - Loading and atomic saving of settings (`/etc/ucc/settings`, `~/.config/ucc/settings`, with `.json` alternates).
//! - Standard built-in profiles (`Max Energy Save`, `Quiet`, `Office`, `High Performance`) with canonical IDs.
//! - Device-specific default profile catalogs.
//! - Safe atomic file writes with `.bak` backup creation and permissions checking.
//! - Read-only preview mode enforcement (`UCC_READ_ONLY_PREVIEW`).
//! - Legacy TccSettings and SettingsManager round-trip compatibility.

pub mod defaults;
pub mod error;
pub mod import;
mod import_display;
pub mod legacy;
mod legacy_kb;
pub mod manager;
pub mod migrate_v1_to_v2;
mod migrate_v1_to_v2_helpers;
mod migrate_v1_to_v2_io;
#[cfg(test)]
mod migrate_v1_to_v2_tests;
pub mod migration;
pub mod persistence;
pub mod platform_paths;
pub mod settings;

pub use defaults::*;
pub use error::*;
pub use import::*;
pub use legacy::*;
pub use manager::*;
pub use migration::*;
pub use persistence::*;
pub use platform_paths::*;
pub use settings::*;
pub use ucc_core::*;
