// SPDX-License-Identifier: GPL-3.0-or-later
//! Reversible configuration schema migration (`v1.0 ↔ v1.2`) with explicit downgrade guards
//! (`M16.MIGRATE`, `M16.MIGRATE-AC01`, `C05`).
//!
//! Guarantees:
//! - Forward upgrade `v1.0 -> v1.2` stamps explicit schema metadata (`schemaVersion: "1.2"`)
//!   and preserves every existing `v1.0` field and unknown `extra` key without data loss.
//! - Explicit downgrade `v1.2 -> v1.0` strips v1.2-only schema metadata while preserving all
//!   `v1.0` fields and unrelated `extra` keys so `v1.0 -> v1.2 -> v1.0` is lossless.
//! - Downgrade is **strictly blocked** when:
//!   1. An unrecovered/torn transaction journal exists (`has_torn_journal == true`), or
//!   2. The target downgrade would roll back a durable revocation floor
//!      (`target_revocation_floor < durable_revocation_floor`).

use crate::settings::UccSettings;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

/// JSON key used in `settings.json` to record the configuration schema version.
pub const CONFIG_SCHEMA_VERSION_KEY: &str = "schemaVersion";

/// JSON key used in `v1.2` settings to preserve optional v1.2 migration metadata.
pub const CONFIG_V1_2_META_KEY: &str = "v12MigrationMeta";

/// JSON key used to record a revocation floor in settings/bundle metadata (`C05`, `#54`).
pub const REVOCATION_FLOOR_KEY: &str = "revocationFloor";

/// Persisted trust-floor sidecar file checked before live in-place downgrades (`C05`, `#54`).
pub const REVOCATION_FLOOR_FILENAME: &str = "revocation_floor.json";

/// Maximum size in bytes for a persisted `revocation_floor.json` file.
const MAX_REVOCATION_FLOOR_BYTES: usize = 64 * 1024;

/// Supported configuration schema versions for reversible `v1.0 ↔ v1.2` migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ConfigSchemaVersion {
    /// Legacy v1.0 schema (implicit when `schemaVersion` is omitted or `"1.0"`).
    #[serde(rename = "1.0")]
    V1_0,
    /// Phase 3 v1.2 schema (`schemaVersion: "1.2"`).
    #[serde(rename = "1.2")]
    V1_2,
}

impl ConfigSchemaVersion {
    /// Canonical string identifier written to `settings.json`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::V1_0 => "1.0",
            Self::V1_2 => "1.2",
        }
    }

    /// Parses a schema version string (`"1.0"` or `"1.2"`).
    pub fn parse(raw: &str) -> Result<Self, ConfigMigrationError> {
        match raw.trim() {
            "1.0" | "1.0.0" => Ok(Self::V1_0),
            "1.2" | "1.2.0" => Ok(Self::V1_2),
            other => Err(ConfigMigrationError::UnsupportedSchemaVersion(
                other.to_string(),
            )),
        }
    }
}

/// Durable safety state checked before allowing an explicit `v1.2 -> v1.0` downgrade (`C05`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationGuardState {
    /// True when an incomplete or torn transaction journal has not been recovered yet.
    pub has_torn_journal: bool,
    /// Current durable revocation floor recorded on disk (monotonically non-decreasing).
    pub durable_revocation_floor: u64,
    /// Revocation floor that would remain after downgrading.
    pub target_revocation_floor: u64,
}

impl Default for MigrationGuardState {
    /// Fail-closed default: assumes an unverified/torn journal until explicitly proven clean via
    /// [`MigrationGuardState::clean`].
    fn default() -> Self {
        Self {
            has_torn_journal: true,
            durable_revocation_floor: 0,
            target_revocation_floor: 0,
        }
    }
}

impl MigrationGuardState {
    /// Clean guard state with no torn journal and no revocation floor regression.
    #[must_use]
    pub const fn clean(durable_revocation_floor: u64) -> Self {
        Self {
            has_torn_journal: false,
            durable_revocation_floor,
            target_revocation_floor: durable_revocation_floor,
        }
    }

    /// Validates whether an explicit downgrade is safe to execute.
    pub fn validate_downgrade(&self) -> Result<(), ConfigMigrationError> {
        if self.has_torn_journal {
            return Err(ConfigMigrationError::DowngradeBlockedTornJournal);
        }
        if self.target_revocation_floor < self.durable_revocation_floor {
            return Err(
                ConfigMigrationError::DowngradeBlockedRevocationFloorRollback {
                    durable_floor: self.durable_revocation_floor,
                    target_floor: self.target_revocation_floor,
                },
            );
        }
        Ok(())
    }
}

/// Metadata recorded on `v1.2` settings for lossless round-trip auditing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationReport {
    pub from: ConfigSchemaVersion,
    pub to: ConfigSchemaVersion,
    pub preserved_extra_keys: usize,
    pub changed: bool,
}

/// Errors returned by `v1.0 ↔ v1.2` configuration migration and downgrade guards.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConfigMigrationError {
    #[error("unsupported configuration schema version '{0}'")]
    UnsupportedSchemaVersion(String),

    #[error("expected top-level JSON object for settings document")]
    ExpectedJsonObject,

    #[error("invalid JSON in settings document: {0}")]
    InvalidJson(String),

    #[error("downgrade v1.2 -> v1.0 blocked: unrecovered torn transaction journal detected")]
    DowngradeBlockedTornJournal,

    #[error(
        "downgrade v1.2 -> v1.0 blocked: target revocation floor {target_floor} is below durable floor {durable_floor}"
    )]
    DowngradeBlockedRevocationFloorRollback {
        durable_floor: u64,
        target_floor: u64,
    },

    #[error("downgrade v1.2 -> v1.0 blocked: transaction journal state cannot be verified ({0})")]
    DowngradeBlockedUnreadableJournal(String),

    #[error("downgrade v1.2 -> v1.0 blocked: durable revocation floor cannot be verified ({0})")]
    DowngradeBlockedUnavailableTrustFloor(String),
}

/// Extracts an optional `revocationFloor` from `settings.extra` or `v12MigrationMeta`.
#[must_use]
pub fn extract_settings_revocation_floor(settings: &UccSettings) -> Option<u64> {
    let top = settings
        .extra
        .get(REVOCATION_FLOOR_KEY)
        .and_then(Value::as_u64);
    let meta = settings
        .extra
        .get(CONFIG_V1_2_META_KEY)
        .and_then(Value::as_object)
        .and_then(|m| m.get(REVOCATION_FLOOR_KEY))
        .and_then(Value::as_u64);
    match (top, meta) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    }
}

/// Validates that any optional non-null `revocationFloor` in `settings.extra` is a non-negative integer.
pub fn validate_settings_revocation_floor(
    settings: &UccSettings,
) -> Result<(), ConfigMigrationError> {
    if let Some(val) = settings.extra.get(REVOCATION_FLOOR_KEY) {
        if !val.is_null() && val.as_u64().is_none() {
            return Err(ConfigMigrationError::InvalidJson(format!(
                "{REVOCATION_FLOOR_KEY} must be a non-negative integer, got {val}"
            )));
        }
    }
    Ok(())
}

/// Reads a durable revocation floor from a JSON sidecar file (`#54`, `C05`).
///
/// Uses directory-anchored `O_NOFOLLOW` regular-file reads on Unix (`read_bounded_nofollow_with_limit`).
/// Returns `Ok(None)` only when the file does not exist (`NotFound` / `ENOENT`).
/// Returns `Err(DowngradeBlockedUnavailableTrustFloor)` on permission errors, symlinks,
/// non-regular files, oversized files, malformed JSON, or missing/non-integer floor fields so
/// callers fail closed.
pub fn read_durable_revocation_floor(
    path: &std::path::Path,
) -> Result<Option<u64>, ConfigMigrationError> {
    let (buf, _) = match crate::persistence::read_bounded_nofollow_with_limit(
        path,
        MAX_REVOCATION_FLOOR_BYTES,
    ) {
        Ok(res) => res,
        Err(crate::error::ConfigError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(err) => {
            return Err(ConfigMigrationError::DowngradeBlockedUnavailableTrustFloor(
                format!("cannot read '{}': {err}", path.display()),
            ));
        }
    };
    let val: Value = serde_json::from_slice(&buf).map_err(|err| {
        ConfigMigrationError::DowngradeBlockedUnavailableTrustFloor(format!(
            "invalid JSON in '{}': {err}",
            path.display()
        ))
    })?;
    let parse_opt_floor = |key: &str| -> Result<Option<u64>, ConfigMigrationError> {
        match val.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => v.as_u64().map(Some).ok_or_else(|| {
                ConfigMigrationError::DowngradeBlockedUnavailableTrustFloor(format!(
                    "'{}' has non-integer '{}' field",
                    path.display(),
                    key
                ))
            }),
        }
    };
    let f1 = parse_opt_floor(REVOCATION_FLOOR_KEY)?;
    let f2 = parse_opt_floor("durable_revocation_floor")?;
    let floor = match (f1, f2) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    }
    .ok_or_else(|| {
        ConfigMigrationError::DowngradeBlockedUnavailableTrustFloor(format!(
            "'{}' missing integer '{}' field",
            path.display(),
            REVOCATION_FLOOR_KEY
        ))
    })?;
    Ok(Some(floor))
}

/// Detects the schema version of a raw JSON settings object (`V1_0` when omitted).
pub fn detect_schema_version_value(
    val: &Value,
) -> Result<ConfigSchemaVersion, ConfigMigrationError> {
    let obj = val
        .as_object()
        .ok_or(ConfigMigrationError::ExpectedJsonObject)?;
    match obj.get(CONFIG_SCHEMA_VERSION_KEY) {
        None | Some(Value::Null) => Ok(ConfigSchemaVersion::V1_0),
        Some(Value::String(s)) => ConfigSchemaVersion::parse(s),
        Some(other) => Err(ConfigMigrationError::UnsupportedSchemaVersion(
            other.to_string(),
        )),
    }
}

/// Detects the schema version stored inside [`UccSettings::extra`].
pub fn detect_settings_schema_version(
    settings: &UccSettings,
) -> Result<ConfigSchemaVersion, ConfigMigrationError> {
    match settings.extra.get(CONFIG_SCHEMA_VERSION_KEY) {
        None | Some(Value::Null) => Ok(ConfigSchemaVersion::V1_0),
        Some(Value::String(s)) => ConfigSchemaVersion::parse(s),
        Some(other) => Err(ConfigMigrationError::UnsupportedSchemaVersion(
            other.to_string(),
        )),
    }
}

/// Upgrades a [`UccSettings`] document from `v1.0` to `v1.2` (idempotent if already `v1.2`).
pub fn upgrade_settings_v1_0_to_v1_2(
    settings: &UccSettings,
) -> Result<(UccSettings, MigrationReport), ConfigMigrationError> {
    let current = detect_settings_schema_version(settings)?;
    validate_settings_revocation_floor(settings)?;
    if let Some(meta) = settings.extra.get(CONFIG_V1_2_META_KEY) {
        validate_v1_2_migration_meta(meta)?;
    }
    let mut upgraded = settings.clone();
    let raw_schema = settings.extra.get(CONFIG_SCHEMA_VERSION_KEY).cloned();
    let existing_meta_floor = settings
        .extra
        .get(CONFIG_V1_2_META_KEY)
        .and_then(Value::as_object)
        .and_then(|m| m.get(REVOCATION_FLOOR_KEY))
        .filter(|v| !v.is_null())
        .cloned();
    let needs_v1_2_normalization = current == ConfigSchemaVersion::V1_2
        && raw_schema.as_ref().and_then(Value::as_str) != Some(ConfigSchemaVersion::V1_2.as_str());
    let changed = current != ConfigSchemaVersion::V1_2 || needs_v1_2_normalization;

    if current != ConfigSchemaVersion::V1_2 {
        let mut meta = settings
            .extra
            .get(CONFIG_V1_2_META_KEY)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        meta.insert(
            "migratedFrom".to_string(),
            Value::String(current.as_str().to_string()),
        );
        if let Some(orig) = raw_schema.filter(|v| !v.is_null()) {
            meta.insert("originalSchemaVersion".to_string(), orig);
        }
        if let Some(floor) = existing_meta_floor {
            meta.insert(REVOCATION_FLOOR_KEY.to_string(), floor);
        }
        upgraded.extra.insert(
            CONFIG_SCHEMA_VERSION_KEY.to_string(),
            Value::String(ConfigSchemaVersion::V1_2.as_str().to_string()),
        );
        upgraded
            .extra
            .insert(CONFIG_V1_2_META_KEY.to_string(), Value::Object(meta));
    } else if needs_v1_2_normalization {
        upgraded.extra.insert(
            CONFIG_SCHEMA_VERSION_KEY.to_string(),
            Value::String(ConfigSchemaVersion::V1_2.as_str().to_string()),
        );
    }

    let preserved_extra_keys = upgraded
        .extra
        .keys()
        .filter(|k| k.as_str() != CONFIG_SCHEMA_VERSION_KEY && k.as_str() != CONFIG_V1_2_META_KEY)
        .count();

    Ok((
        upgraded,
        MigrationReport {
            from: current,
            to: ConfigSchemaVersion::V1_2,
            preserved_extra_keys,
            changed,
        },
    ))
}

/// Validates the optional `v12MigrationMeta` object, including `originalSchemaVersion` and `revocationFloor`.
pub fn validate_v1_2_migration_meta(meta: &Value) -> Result<(), ConfigMigrationError> {
    let obj = meta.as_object().ok_or_else(|| {
        ConfigMigrationError::InvalidJson("v12MigrationMeta must be a JSON object".to_string())
    })?;
    if let Some(orig) = obj.get("originalSchemaVersion") {
        match orig {
            Value::Null => {}
            Value::String(s) => {
                if ConfigSchemaVersion::parse(s)? != ConfigSchemaVersion::V1_0 {
                    return Err(ConfigMigrationError::UnsupportedSchemaVersion(format!(
                        "v12MigrationMeta.originalSchemaVersion={s:?} (expected 1.0)"
                    )));
                }
            }
            other => {
                return Err(ConfigMigrationError::UnsupportedSchemaVersion(format!(
                    "v12MigrationMeta.originalSchemaVersion={other}"
                )));
            }
        }
    }
    if let Some(floor) = obj.get(REVOCATION_FLOOR_KEY) {
        if !floor.is_null() && floor.as_u64().is_none() {
            return Err(ConfigMigrationError::InvalidJson(format!(
                "{CONFIG_V1_2_META_KEY}.{REVOCATION_FLOOR_KEY} must be a non-negative integer, got {floor}"
            )));
        }
    }
    Ok(())
}

/// Explicitly downgrades a [`UccSettings`] document from `v1.2` back to `v1.0`.
///
/// Enforces [`MigrationGuardState::validate_downgrade`] so downgrade is refused whenever a torn
/// transaction journal exists or the durable revocation floor would roll back.
pub fn downgrade_settings_v1_2_to_v1_0(
    settings: &UccSettings,
    guard: &MigrationGuardState,
) -> Result<(UccSettings, MigrationReport), ConfigMigrationError> {
    let current = detect_settings_schema_version(settings)?;
    guard.validate_downgrade()?;
    validate_settings_revocation_floor(settings)?;
    if let Some(meta) = settings.extra.get(CONFIG_V1_2_META_KEY) {
        validate_v1_2_migration_meta(meta)?;
    }
    if let Some(embedded) = extract_settings_revocation_floor(settings) {
        if embedded < guard.durable_revocation_floor {
            return Err(
                ConfigMigrationError::DowngradeBlockedRevocationFloorRollback {
                    durable_floor: guard.durable_revocation_floor,
                    target_floor: embedded,
                },
            );
        }
    }

    let mut downgraded = settings.clone();
    let has_meta = downgraded.extra.contains_key(CONFIG_V1_2_META_KEY);
    let changed = if current == ConfigSchemaVersion::V1_0 && !has_meta {
        false
    } else if current == ConfigSchemaVersion::V1_0 {
        let preserved_meta_floor = downgraded
            .extra
            .get(CONFIG_V1_2_META_KEY)
            .and_then(Value::as_object)
            .and_then(|m| m.get(REVOCATION_FLOOR_KEY))
            .and_then(Value::as_u64);
        let removed_meta = downgraded.extra.remove(CONFIG_V1_2_META_KEY).is_some();
        if let Some(meta_floor) = preserved_meta_floor {
            let cur_floor = downgraded
                .extra
                .get(REVOCATION_FLOOR_KEY)
                .and_then(Value::as_u64);
            if cur_floor.is_none_or(|c| meta_floor > c) {
                downgraded
                    .extra
                    .insert(REVOCATION_FLOOR_KEY.to_string(), Value::from(meta_floor));
            }
        }
        removed_meta
    } else {
        let original_schema = downgraded
            .extra
            .get(CONFIG_V1_2_META_KEY)
            .and_then(Value::as_object)
            .and_then(|m| m.get("originalSchemaVersion"))
            .filter(|v| !v.is_null())
            .cloned();
        let preserved_meta_floor = downgraded
            .extra
            .get(CONFIG_V1_2_META_KEY)
            .and_then(Value::as_object)
            .and_then(|m| m.get(REVOCATION_FLOOR_KEY))
            .and_then(Value::as_u64);
        let _ = downgraded.extra.remove(CONFIG_SCHEMA_VERSION_KEY);
        let _ = downgraded.extra.remove(CONFIG_V1_2_META_KEY);
        if let Some(meta_floor) = preserved_meta_floor {
            let cur_floor = downgraded
                .extra
                .get(REVOCATION_FLOOR_KEY)
                .and_then(Value::as_u64);
            if cur_floor.is_none_or(|c| meta_floor > c) {
                downgraded
                    .extra
                    .insert(REVOCATION_FLOOR_KEY.to_string(), Value::from(meta_floor));
            }
        }
        if let Some(orig) = original_schema {
            downgraded
                .extra
                .insert(CONFIG_SCHEMA_VERSION_KEY.to_string(), orig);
        }
        true
    };

    let preserved_extra_keys = downgraded
        .extra
        .keys()
        .filter(|k| k.as_str() != CONFIG_SCHEMA_VERSION_KEY && k.as_str() != CONFIG_V1_2_META_KEY)
        .count();
    Ok((
        downgraded,
        MigrationReport {
            from: current,
            to: ConfigSchemaVersion::V1_0,
            preserved_extra_keys,
            changed,
        },
    ))
}

/// Upgrades a raw JSON `settings.json` string from `v1.0` to `v1.2`.
pub fn upgrade_settings_json_v1_0_to_v1_2(
    raw_json: &str,
) -> Result<(String, MigrationReport), ConfigMigrationError> {
    let val: Value = serde_json::from_str(raw_json)
        .map_err(|e| ConfigMigrationError::InvalidJson(e.to_string()))?;
    let _ = detect_schema_version_value(&val)?;
    let parsed: UccSettings = serde_json::from_value(val)
        .map_err(|e| ConfigMigrationError::InvalidJson(e.to_string()))?;
    let (upgraded, report) = upgrade_settings_v1_0_to_v1_2(&parsed)?;
    let out = serde_json::to_string_pretty(&upgraded)
        .map_err(|e| ConfigMigrationError::InvalidJson(e.to_string()))?;
    Ok((out, report))
}

/// Explicitly downgrades a raw JSON `settings.json` string from `v1.2` back to `v1.0`.
pub fn downgrade_settings_json_v1_2_to_v1_0(
    raw_json: &str,
    guard: &MigrationGuardState,
) -> Result<(String, MigrationReport), ConfigMigrationError> {
    let val: Value = serde_json::from_str(raw_json)
        .map_err(|e| ConfigMigrationError::InvalidJson(e.to_string()))?;
    let _ = detect_schema_version_value(&val)?;
    let parsed: UccSettings = serde_json::from_value(val)
        .map_err(|e| ConfigMigrationError::InvalidJson(e.to_string()))?;
    let (downgraded, report) = downgrade_settings_v1_2_to_v1_0(&parsed, guard)?;
    let out = serde_json::to_string_pretty(&downgraded)
        .map_err(|e| ConfigMigrationError::InvalidJson(e.to_string()))?;
    Ok((out, report))
}
