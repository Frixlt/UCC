// SPDX-License-Identifier: GPL-3.0-or-later
//! Configuration manager orchestrating path resolution, loading, and persistence.
//!
//! Supports system-wide (`/etc/ucc/settings`, with `/etc/ucc/settings.json` alternate) and per-user
//! (`~/.config/ucc/settings`, with `~/.config/ucc/settings.json` alternate) configuration paths.

use crate::error::ConfigError;
use crate::persistence::{
    append_suffix, is_read_only_preview, is_reparse_point, write_atomic_restore,
    write_atomic_with_gate_nofollow,
};
use crate::settings::{create_default_settings, UccSettings};
use std::fs;
use std::path::{Path, PathBuf};

/// Standard system-wide settings path.
pub const SYSTEM_CONFIG_PATH: &str = "/etc/ucc/settings";

/// Relative path under user config directory.
pub const USER_CONFIG_REL_PATH: &str = "ucc/settings";

/// Alternate relative path under user config directory.
pub const USER_CONFIG_JSON_REL_PATH: &str = "ucc/settings.json";

/// Returns the standard system configuration path (`/etc/ucc/settings` on Unix for
/// legacy compatibility, `%ProgramData%\ucc-rusted\settings.json` on Windows).
///
/// On Unix, [`crate::platform_paths::default_system_settings_path`] returns the canonical
/// `.json` path (`/etc/ucc/settings.json`); [`ConfigManager`] checks and synchronizes both
/// `/etc/ucc/settings` and `default_system_settings_path()` during read/write resolution.
pub fn system_config_path() -> PathBuf {
    #[cfg(windows)]
    {
        crate::platform_paths::default_system_settings_path()
    }
    #[cfg(not(windows))]
    {
        PathBuf::from(SYSTEM_CONFIG_PATH)
    }
}

/// Returns the canonical JSON system configuration path from [`crate::platform_paths::default_system_settings_path`]
/// (`/etc/ucc/settings.json` on Unix, `%ProgramData%\ucc-rusted\settings.json` on Windows).
fn system_config_json_path() -> PathBuf {
    crate::platform_paths::default_system_settings_path()
}

#[cfg(any(windows, test))]
fn is_windows_system_profile_path(raw: &str) -> bool {
    let normalized = raw.trim().replace('/', "\\").to_ascii_lowercase();
    normalized.contains(r"\system32\config\systemprofile")
        || normalized.contains(r"\syswow64\config\systemprofile")
        || normalized.contains(r"\serviceprofiles\localservice")
        || normalized.contains(r"\serviceprofiles\networkservice")
}

/// Returns `true` when Windows environment variables indicate a system service context
/// (missing/empty `APPDATA`, or `APPDATA` / `USERPROFILE` pointing into a built-in service
/// profile such as `\System32\config\systemprofile`, `LocalService`, or `NetworkService`).
#[cfg(any(windows, test))]
pub(crate) fn is_windows_system_service_env<F>(get_env: F) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    let appdata = get_env("APPDATA")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let userprofile = get_env("USERPROFILE")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());

    if appdata
        .as_deref()
        .is_some_and(is_windows_system_profile_path)
    {
        return true;
    }
    if userprofile
        .as_deref()
        .is_some_and(is_windows_system_profile_path)
    {
        return true;
    }
    appdata.is_none()
}

#[cfg(windows)]
fn is_windows_system_service() -> bool {
    is_windows_system_service_env(|k| std::env::var(k).ok())
}

/// Returns `true` if a filesystem entry exists at `p` without following symlinks,
/// so dangling symlinks are still detected and passed to the no-follow loader/writer.
fn entry_exists(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok()
}

/// Returns `true` if `p` exists without following symlinks, or if probing `p` fails with
/// `PermissionDenied` (e.g., an unreadable parent directory). Used for custom/user paths so
/// `ConfigManager::load()` surfaces `ConfigError::PermissionDenied` instead of silently falling
/// back to defaults.
fn entry_present_or_denied(p: &Path) -> bool {
    match std::fs::symlink_metadata(p) {
        Ok(_) => true,
        Err(e) => {
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                return true;
            }
            #[cfg(unix)]
            if matches!(
                e.raw_os_error(),
                Some(nix::libc::ELOOP) | Some(nix::libc::ENOTDIR)
            ) {
                return true;
            }
            false
        }
    }
}

/// Returns `true` if any existing ancestor directory of `p` is itself a symlink/reparse point
/// or non-directory (including a dangling symlink >=2 levels up, which causes
/// `symlink_metadata(p)` to return `ENOENT`).
fn parent_is_symlink(p: &Path) -> bool {
    p.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .is_some_and(|parent| {
            matches!(
                crate::persistence::verify_ancestors_no_reparse(parent),
                Err(ConfigError::PermissionDenied(_))
            )
        })
}

#[cfg(not(windows))]
fn resolve_user_config_in_dir(ucc_dir: &Path) -> PathBuf {
    let path = ucc_dir.join("settings");
    if entry_exists(&path) {
        return path;
    }
    let json_path = ucc_dir.join("settings.json");
    if entry_exists(&json_path) {
        return json_path;
    }
    if ConfigManager::backup_paths(&path)
        .iter()
        .any(|b| entry_exists(b))
    {
        return path;
    }
    if ConfigManager::backup_paths(&json_path)
        .iter()
        .any(|b| entry_exists(b))
    {
        return json_path;
    }
    path
}

/// Returns the current user's configuration path (`~/.config/ucc/settings` or `$XDG_CONFIG_HOME/ucc/settings`
/// on Unix; `%APPDATA%\ucc-rusted\settings.json` on Windows).
/// Also checks `settings.json` and `.bak`/`.backup` recovery candidates when primary files are missing.
pub fn user_config_path() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if is_windows_system_service() {
            return None;
        }
        let user_dir = crate::platform_paths::default_user_config_dir();
        let json_path = user_dir.join("settings.json");
        if entry_exists(&json_path) {
            return Some(json_path);
        }
        let plain_path = user_dir.join("settings");
        if entry_exists(&plain_path) {
            return Some(plain_path);
        }
        if ConfigManager::backup_paths(&json_path)
            .iter()
            .any(|b| entry_exists(b))
        {
            return Some(json_path);
        }
        if ConfigManager::backup_paths(&plain_path)
            .iter()
            .any(|b| entry_exists(b))
        {
            return Some(plain_path);
        }
        Some(json_path)
    }

    #[cfg(not(windows))]
    {
        let user_dir = crate::platform_paths::unix_user_config_dir_from_env()?;
        Some(resolve_user_config_in_dir(&user_dir))
    }
}

/// Checks whether raw JSON content represents valid loadable settings under the same
/// global + profile validation/quarantine rules as `ConfigManager::load_from_path`.
pub fn is_valid_settings_content(content: &str) -> bool {
    match UccSettings::from_json(content) {
        Ok(mut settings) => ConfigManager::validate_or_quarantine_settings(&mut settings).is_ok(),
        Err(_) => false,
    }
}

/// Checks whether raw JSON content represents valid loadable settings in either
/// Schema v2 (`ConfigV2`) or legacy v1 (`UccSettings`) format.
pub fn is_valid_settings_content_v1_or_v2(content: &str) -> bool {
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(content) {
        if val
            .as_object()
            .and_then(|o| o.get("schema_version"))
            .and_then(serde_json::Value::as_u64)
            == Some(u64::from(ucc_core::schema_v2::SCHEMA_VERSION_V2))
        {
            return serde_json::from_value::<ucc_core::schema_v2::ConfigV2>(val)
                .map(|cfg| cfg.validate().is_ok())
                .unwrap_or(false);
        }
    }
    is_valid_settings_content(content)
}

/// High-level configuration manager for loading and saving settings.
#[derive(Debug, Clone, Default)]
pub struct ConfigManager {
    custom_path: Option<PathBuf>,
}

fn validate_charging_thresholds(
    start: Option<u8>,
    end: Option<u8>,
    context: &str,
) -> Result<(), ConfigError> {
    if let Some(start) = start {
        if !(ucc_core::CHARGE_START_THRESHOLD_MIN..=ucc_core::CHARGE_START_THRESHOLD_MAX)
            .contains(&start)
        {
            return Err(ConfigError::Validation(format!(
                "Invalid {context} charge start threshold: {start} not in {}..={}",
                ucc_core::CHARGE_START_THRESHOLD_MIN,
                ucc_core::CHARGE_START_THRESHOLD_MAX
            )));
        }
    }
    if let Some(end) = end {
        if !(ucc_core::CHARGE_END_THRESHOLD_MIN..=ucc_core::CHARGE_END_THRESHOLD_MAX).contains(&end)
        {
            return Err(ConfigError::Validation(format!(
                "Invalid {context} charge end threshold: {end} not in {}..={}",
                ucc_core::CHARGE_END_THRESHOLD_MIN,
                ucc_core::CHARGE_END_THRESHOLD_MAX
            )));
        }
    }
    if let (Some(start), Some(end)) = (start, end) {
        if start >= end {
            return Err(ConfigError::Validation(format!(
                "Invalid {context} charge thresholds: start ({start}) >= end ({end})"
            )));
        }
    }
    Ok(())
}

pub(crate) fn validate_custom_fan_profile_value_recursive(
    fan_id: &str,
    raw: &serde_json::Value,
    depth: usize,
) -> Result<(), ConfigError> {
    if depth > crate::legacy::MAX_LEGACY_PUMP_VALIDATION_DEPTH {
        return Err(ConfigError::Validation(format!(
            "customFanProfiles.{fan_id} JSON nesting exceeds {}",
            crate::legacy::MAX_LEGACY_PUMP_VALIDATION_DEPTH
        )));
    }
    match raw {
        serde_json::Value::Object(map) => {
            ConfigManager::validate_custom_fan_profile_obj(fan_id, map, depth)
        }
        serde_json::Value::String(s) => {
            let parsed = serde_json::from_str::<serde_json::Value>(s).map_err(|e| {
                ConfigError::Validation(format!(
                    "Invalid customFanProfiles.{fan_id}.json string: {e}"
                ))
            })?;
            if depth == 0 && !parsed.is_object() {
                return Err(ConfigError::Validation(format!(
                    "Invalid customFanProfiles.{fan_id}.json: expected JSON object"
                )));
            }
            validate_custom_fan_profile_value_recursive(fan_id, &parsed, depth + 1)
        }
        serde_json::Value::Array(arr) => {
            if depth == 0 {
                return Err(ConfigError::Validation(format!(
                    "Invalid customFanProfiles.{fan_id}.json: expected JSON object"
                )));
            }
            for item in arr {
                if item.is_object() || item.is_array() {
                    validate_custom_fan_profile_value_recursive(fan_id, item, depth + 1)?;
                } else if let Some(s) = item.as_str() {
                    let trimmed = s.trim_start();
                    if trimmed.starts_with('{') || trimmed.starts_with('[') {
                        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(s) {
                            validate_custom_fan_profile_value_recursive(
                                fan_id,
                                &parsed,
                                depth + 1,
                            )?;
                        }
                    }
                }
            }
            Ok(())
        }
        _ => {
            if depth == 0 {
                Err(ConfigError::Validation(format!(
                    "Invalid customFanProfiles.{fan_id}.json: expected JSON object"
                )))
            } else {
                Ok(())
            }
        }
    }
}

pub(crate) fn parse_curve_coord(v: &serde_json::Value) -> Option<i64> {
    v.as_i64().or_else(|| {
        v.as_f64()
            .filter(|f| f.is_finite() && (0.0..=120.0).contains(f))
            .map(|f| f.round() as i64)
    })
}

impl ConfigManager {
    /// Creates a new ConfigManager using standard path resolution.
    pub fn new() -> Self {
        Self { custom_path: None }
    }

    /// Creates a ConfigManager with an explicit custom file path (ideal for testing or previews).
    pub fn with_custom_path(path: impl Into<PathBuf>) -> Self {
        Self {
            custom_path: Some(path.into()),
        }
    }

    /// Returns candidate backup paths for a given config path in order of preference
    /// (`<path>.bak`, `<path>.backup`).
    pub fn backup_paths(path: &Path) -> Vec<PathBuf> {
        vec![append_suffix(path, ".bak"), append_suffix(path, ".backup")]
    }

    /// Resolves the active system-wide write path given the canonical extensionless path
    /// (`/etc/ucc/settings`) and the `.json` path (`/etc/ucc/settings.json`), preventing
    /// root read/write path splits when `/etc/ucc/settings.json` is the active file on disk.
    pub(crate) fn resolve_system_write_path(sys_path: &Path, sys_json: &Path) -> PathBuf {
        if entry_exists(sys_path) {
            return sys_path.to_path_buf();
        }
        if entry_exists(sys_json) {
            return sys_json.to_path_buf();
        }
        if Self::backup_paths(sys_path).iter().any(|b| entry_exists(b)) {
            return sys_path.to_path_buf();
        }
        if Self::backup_paths(sys_json).iter().any(|b| entry_exists(b)) {
            return sys_json.to_path_buf();
        }
        sys_json.to_path_buf()
    }

    /// Determines the active file path to read from:
    /// 1. Custom override path if set.
    /// 2. User config path (`~/.config/ucc/settings` or `settings.json`, including `.bak`/`.backup` recovery)
    ///    when not running as root.
    /// 3. System config path (`/etc/ucc/settings`, falling back to `/etc/ucc/settings.json`).
    /// 4. None (indicating default settings should be generated).
    pub fn resolve_read_path(&self) -> Option<PathBuf> {
        #[cfg(unix)]
        let euid = nix::unistd::geteuid().as_raw();
        #[cfg(windows)]
        let euid = if is_windows_system_service() { 0 } else { 1000 };
        #[cfg(not(any(unix, windows)))]
        let euid = 1000;

        self.resolve_read_path_for_euid(euid)
    }

    /// Determines the active file path to read from for an explicit effective UID (`euid`).
    ///
    /// When `euid == 0`, per-user config paths are skipped so a root process never reads an
    /// unprivileged user's configuration.
    pub fn resolve_read_path_for_euid(&self, euid: u32) -> Option<PathBuf> {
        if let Some(ref p) = self.custom_path {
            if entry_present_or_denied(p)
                || parent_is_symlink(p)
                || Self::backup_paths(p)
                    .iter()
                    .any(|b| entry_present_or_denied(b))
            {
                return Some(p.clone());
            }
            return None;
        }

        if euid != 0 {
            if let Some(user_path) = user_config_path() {
                if entry_present_or_denied(&user_path)
                    || parent_is_symlink(&user_path)
                    || Self::backup_paths(&user_path)
                        .iter()
                        .any(|b| entry_present_or_denied(b))
                {
                    return Some(user_path);
                }
            }
        }

        let sys_path = system_config_path();
        let sys_json = system_config_json_path();
        let sys_probe: fn(&Path) -> bool = if euid == 0 {
            entry_present_or_denied
        } else {
            entry_exists
        };
        if sys_probe(&sys_path) || (euid == 0 && parent_is_symlink(&sys_path)) {
            return Some(sys_path);
        }
        if sys_probe(&sys_json) {
            return Some(sys_json);
        }
        if Self::backup_paths(&sys_path).iter().any(|b| sys_probe(b)) {
            return Some(sys_path);
        }
        if Self::backup_paths(&sys_json).iter().any(|b| sys_probe(b)) {
            return Some(sys_json);
        }

        None
    }

    /// Determines the active target path to write to:
    /// 1. Custom override path if set.
    /// 2. Active system config path if executing as root (UID 0), matching whichever of
    ///    `/etc/ucc/settings` or `/etc/ucc/settings.json` is present on disk.
    /// 3. User config path if available.
    /// 4. Fallback to active system config path.
    pub fn resolve_write_path(&self) -> PathBuf {
        if let Some(ref p) = self.custom_path {
            return p.clone();
        }

        let sys_path = system_config_path();
        let sys_json = system_config_json_path();

        #[cfg(unix)]
        if nix::unistd::geteuid().is_root() {
            return Self::resolve_system_write_path(&sys_path, &sys_json);
        }

        #[cfg(windows)]
        if is_windows_system_service() {
            return Self::resolve_system_write_path(&sys_path, &sys_json);
        }

        user_config_path().unwrap_or_else(|| Self::resolve_system_write_path(&sys_path, &sys_json))
    }

    /// Loads settings from disk or returns defaults if no configuration file exists.
    /// If the configuration file is corrupted, attempts to recover from the `.bak` or `.backup` backup file.
    pub fn load(&self) -> Result<UccSettings, ConfigError> {
        match self.resolve_read_path() {
            Some(path) => {
                let (settings, _recovered) = Self::load_with_recovery(&path)?;
                Ok(settings)
            }
            None => Ok(create_default_settings()),
        }
    }

    fn validate_profile_map_key(section: &str, key: &str) -> Result<(), ConfigError> {
        if key.trim().is_empty()
            || key.trim() != key
            || key.len() > 256
            || key.chars().any(char::is_control)
        {
            return Err(ConfigError::Validation(format!(
                "Invalid {section} key: {key:?}"
            )));
        }
        Ok(())
    }

    /// Validates unified configuration invariants including global charging thresholds and profile structures.
    pub fn validate_settings(settings: &UccSettings) -> Result<(), ConfigError> {
        Self::validate_global_settings(settings)?;
        for (key, profile) in &settings.profiles {
            Self::validate_profile_map_key("profiles", key)?;
            if profile.id != *key {
                return Err(ConfigError::Validation(format!(
                    "profiles entry id '{}' does not match key '{}'",
                    profile.id, key
                )));
            }
            profile.validate()?;
            validate_charging_thresholds(
                profile.charging.start_threshold,
                profile.charging.end_threshold,
                &format!("profile '{key}'"),
            )?;
        }
        Ok(())
    }

    /// Validates global settings and quarantines unreferenced invalid legacy profiles
    /// as long as at least one healthy profile remains in the catalog (`ISSUE-26`).
    pub(crate) fn validate_or_quarantine_settings(
        settings: &mut UccSettings,
    ) -> Result<(), ConfigError> {
        Self::validate_global_settings(settings)?;

        let total_profiles = settings.profiles.len();
        let mut invalid_unreferenced = Vec::new();
        for (key, profile) in &settings.profiles {
            let validation_res = Self::validate_profile_map_key("profiles", key)
                .and_then(|()| {
                    if profile.id != *key {
                        Err(ConfigError::Validation(format!(
                            "profiles entry id '{}' does not match key '{}'",
                            profile.id, key
                        )))
                    } else {
                        Ok(())
                    }
                })
                .and_then(|()| profile.validate().map_err(ConfigError::from))
                .and_then(|()| {
                    validate_charging_thresholds(
                        profile.charging.start_threshold,
                        profile.charging.end_threshold,
                        &format!("profile '{key}'"),
                    )
                });
            if let Err(err) = validation_res {
                let is_referenced = settings.state_map.values().any(|v| {
                    v == key
                        || (!profile.id.is_empty() && v == &profile.id)
                        || settings
                            .get_profile(v)
                            .is_some_and(|resolved| std::ptr::eq(resolved, profile))
                });
                if is_referenced {
                    return Err(err);
                }
                invalid_unreferenced.push((key.clone(), err));
            }
        }
        // Only quarantine unreferenced quirky profiles when at least one healthy profile
        // remains in the catalog; otherwise fail so backup recovery / schema checks trigger.
        if !invalid_unreferenced.is_empty() && invalid_unreferenced.len() == total_profiles {
            if let Some((_, first_err)) = invalid_unreferenced.into_iter().next() {
                return Err(first_err);
            }
        } else {
            for (key, err) in invalid_unreferenced {
                tracing::warn!(
                    profile_key = %key,
                    error = %err,
                    "Quarantining unreferenced invalid profile during settings load"
                );
                settings.profiles.remove(&key);
            }
        }
        Ok(())
    }

    fn validate_global_settings(settings: &UccSettings) -> Result<(), ConfigError> {
        validate_charging_thresholds(
            settings.charge_start_threshold,
            settings.charge_end_threshold,
            "global",
        )?;
        if let Some(ref ct) = settings.charge_type {
            if !ct.trim().is_empty() && ucc_core::ChargeType::parse(ct).is_none() {
                return Err(ConfigError::Validation(format!(
                    "Invalid global chargeType: {ct:?}"
                )));
            }
        }
        crate::migration::detect_settings_schema_version(settings)
            .map_err(|err| ConfigError::Validation(format!("Invalid schemaVersion: {err}")))?;
        crate::migration::validate_settings_revocation_floor(settings)
            .map_err(|err| ConfigError::Validation(format!("Invalid revocationFloor: {err}")))?;
        if let Some(meta) = settings.extra.get(crate::migration::CONFIG_V1_2_META_KEY) {
            crate::migration::validate_v1_2_migration_meta(meta).map_err(|err| {
                ConfigError::Validation(format!("Invalid v12MigrationMeta: {err}"))
            })?;
        }
        if let Some(ref backend) = settings.platform_backend {
            let trimmed = backend.trim();
            if !(trimmed.eq_ignore_ascii_case("auto")
                || trimmed.eq_ignore_ascii_case("uwcc")
                || trimmed.eq_ignore_ascii_case("tuxedo_io")
                || trimmed.eq_ignore_ascii_case("tuxedo-io")
                || trimmed.eq_ignore_ascii_case("tuxedoio"))
            {
                return Err(ConfigError::Validation(format!(
                    "Invalid platformBackend: {backend:?} (expected one of: auto, uwcc, tuxedo_io)"
                )));
            }
        }
        if let Some(horizon) = settings.monitor_history_horizon_seconds {
            if !(1..=86_400).contains(&horizon) {
                return Err(ConfigError::Validation(format!(
                    "Invalid monitorHistoryHorizonSeconds: {horizon} not in 1..=86400"
                )));
            }
        }
        if let Some(ref led) = settings.water_cooler_led {
            let Some(obj) = led.as_object() else {
                return Err(ConfigError::Validation(
                    "Invalid waterCoolerLed: expected JSON object".to_string(),
                ));
            };
            let is_off = obj.get("off").and_then(serde_json::Value::as_bool) == Some(true);
            if !is_off {
                for channel in ["red", "green", "blue"] {
                    let Some(val) = obj.get(channel).and_then(serde_json::Value::as_i64) else {
                        return Err(ConfigError::Validation(format!(
                            "Invalid waterCoolerLed: missing or non-integer {channel:?}"
                        )));
                    };
                    if !(0..=255).contains(&val) {
                        return Err(ConfigError::Validation(format!(
                            "Invalid waterCoolerLed: {channel:?} ({val}) not in 0..=255"
                        )));
                    }
                }
                let Some(mode) = obj.get("ledMode").and_then(serde_json::Value::as_i64) else {
                    return Err(ConfigError::Validation(
                        "Invalid waterCoolerLed: missing or non-integer \"ledMode\"".to_string(),
                    ));
                };
                if !(0..=3).contains(&mode) {
                    return Err(ConfigError::Validation(format!(
                        "Invalid waterCoolerLed: \"ledMode\" ({mode}) not in 0..=3"
                    )));
                }
            }
        }
        if let Err(err) = settings.experimental.validate() {
            return Err(ConfigError::Validation(format!(
                "Invalid experimental settings: {err}"
            )));
        }
        const RESERVED_SETTINGS_KEYS: &[&str] = &[
            "keyboardLayout",
            "keyboardBacklightStates",
            "customKeyboardProfiles",
            "customFanProfiles",
            "powerDevices",
            "lightbar",
            "stateMap",
            "profiles",
            "chargingProfile",
            "chargingPriority",
            "chargeType",
            "chargeStartThreshold",
            "chargeEndThreshold",
            "shutdownTime",
            "fahrenheit",
            "cpuSettingsEnabled",
            "fanControlEnabled",
            "keyboardBacklightControlSupported",
            "ycbcr420Workaround",
            "platformBackend",
            "waterCoolerEnabled",
            "waterCoolerLed",
            "fnLockEnabled",
            "sensorDataCollection",
            "dgpuD0Metrics",
            "monitorHistoryHorizonSeconds",
            "experimental",
        ];
        for reserved in RESERVED_SETTINGS_KEYS {
            if settings.extra.contains_key(*reserved) {
                return Err(ConfigError::Validation(format!(
                    "settings.extra must not shadow known key '{reserved}'"
                )));
            }
        }
        for (state_key, profile_id) in &settings.state_map {
            if !matches!(
                state_key.as_str(),
                "power_ac" | "power_type_c" | "power_bat" | "power_wc"
            ) {
                return Err(ConfigError::Validation(format!(
                    "Invalid stateMap key: {state_key:?}"
                )));
            }
            if profile_id.trim().is_empty()
                || profile_id.trim() != profile_id
                || profile_id.len() > 256
                || profile_id.chars().any(char::is_control)
            {
                return Err(ConfigError::Validation(format!(
                    "Invalid stateMap profile ID for {state_key:?}"
                )));
            }
        }
        if let Some(custom_kb) = &settings.custom_keyboard_profiles {
            for (kb_id, kb_profile) in custom_kb {
                Self::validate_profile_map_key("customKeyboardProfiles", kb_id)?;
                if !kb_profile.id.is_empty() && kb_profile.id != *kb_id {
                    return Err(ConfigError::Validation(format!(
                        "customKeyboardProfiles entry id '{}' does not match key '{}'",
                        kb_profile.id, kb_id
                    )));
                }
            }
        }
        if let Some(custom_fans) = &settings.custom_fan_profiles {
            for (fan_id, fan_profile) in custom_fans {
                Self::validate_profile_map_key("customFanProfiles", fan_id)?;
                if !fan_profile.id.is_empty() && fan_profile.id != *fan_id {
                    return Err(ConfigError::Validation(format!(
                        "customFanProfiles entry id '{}' does not match key '{}'",
                        fan_profile.id, fan_id
                    )));
                }
                Self::validate_custom_fan_profile_value(fan_id, &fan_profile.json)?;
            }
        }
        Ok(())
    }

    pub(crate) fn validate_custom_fan_profile_value(
        fan_id: &str,
        raw: &serde_json::Value,
    ) -> Result<(), ConfigError> {
        validate_custom_fan_profile_value_recursive(fan_id, raw, 0)
    }

    fn validate_custom_fan_profile_obj(
        fan_id: &str,
        obj: &serde_json::Map<String, serde_json::Value>,
        depth: usize,
    ) -> Result<(), ConfigError> {
        if let Some(v) = obj.get("manualPumpVoltage").filter(|v| !v.is_null()) {
            let code = v.as_i64().ok_or_else(|| {
                ConfigError::Validation(format!(
                    "Invalid customFanProfiles.{fan_id}.manualPumpVoltage"
                ))
            })?;
            if !matches!(code, -1 | 0 | 2 | 3 | 4) {
                return Err(ConfigError::Validation(format!(
                    "Invalid or forbidden customFanProfiles.{fan_id}.manualPumpVoltage={code} (V12=1 is forbidden)"
                )));
            }
        }
        if let Some(v) = obj.get("manualFanSpeed").filter(|v| !v.is_null()) {
            let speed = v.as_i64().ok_or_else(|| {
                ConfigError::Validation(format!(
                    "Invalid customFanProfiles.{fan_id}.manualFanSpeed"
                ))
            })?;
            if speed != -1 && !(0..=100).contains(&speed) {
                return Err(ConfigError::Validation(format!(
                    "Invalid customFanProfiles.{fan_id}.manualFanSpeed={speed} (expected -1 or 0..=100)"
                )));
            }
        }

        for pump_key in ["tablePump", "pump"] {
            if let Some(v) = obj.get(pump_key).filter(|v| !v.is_null()) {
                let arr = v.as_array().ok_or_else(|| {
                    ConfigError::Validation(format!(
                        "Invalid customFanProfiles.{fan_id}.{pump_key}: expected array"
                    ))
                })?;
                if arr.len() > 512 {
                    return Err(ConfigError::Validation(format!(
                        "customFanProfiles.{fan_id}.{pump_key} length {} out of range 2..=512",
                        arr.len()
                    )));
                }
                let mut prev_temp: Option<i64> = None;
                let mut prev_speed: Option<i64> = None;
                for point in arr {
                    let pt = point.as_object().ok_or_else(|| {
                        ConfigError::Validation(format!(
                            "Invalid customFanProfiles.{fan_id}.{pump_key} point"
                        ))
                    })?;
                    let temp = pt.get("temp").and_then(parse_curve_coord).ok_or_else(|| {
                        ConfigError::Validation(format!(
                            "Invalid customFanProfiles.{fan_id}.{pump_key} temp"
                        ))
                    })?;
                    let max_temp = i64::from(ucc_core::schema_v2::FAN_TEMP_MAX_C);
                    if !(0..=max_temp).contains(&temp) {
                        return Err(ConfigError::Validation(format!(
                            "customFanProfiles.{fan_id}.{pump_key} temp {temp} out of range 0..={max_temp}"
                        )));
                    }
                    if let Some(ptemp) = prev_temp {
                        if temp <= ptemp {
                            return Err(ConfigError::Validation(format!(
                                "customFanProfiles.{fan_id}.{pump_key} temps must be strictly increasing"
                            )));
                        }
                    }
                    prev_temp = Some(temp);
                    let speed = pt
                        .get("speed")
                        .and_then(serde_json::Value::as_i64)
                        .ok_or_else(|| {
                            ConfigError::Validation(format!(
                                "Invalid customFanProfiles.{fan_id}.{pump_key} speed"
                            ))
                        })?;
                    if !(0..=3).contains(&speed) {
                        return Err(ConfigError::Validation(format!(
                            "Invalid or forbidden customFanProfiles.{fan_id}.{pump_key} speed={speed} (expected 0..=3; V12 is forbidden)"
                        )));
                    }
                    if let Some(pspd) = prev_speed {
                        if speed < pspd {
                            return Err(ConfigError::Validation(format!(
                                "customFanProfiles.{fan_id}.{pump_key} speeds must be non-decreasing"
                            )));
                        }
                    }
                    prev_speed = Some(speed);
                }
                if arr.len() == 1 {
                    return Err(ConfigError::Validation(format!(
                        "customFanProfiles.{fan_id}.{pump_key} length 1 out of range 2..=512"
                    )));
                }
            }
        }
        for fan_key in [
            "tableCPU",
            "cpu",
            "tableGPU",
            "gpu",
            "tableWaterCoolerFan",
            "waterCoolerFan",
        ] {
            if let Some(v) = obj.get(fan_key).filter(|v| !v.is_null()) {
                let arr = v.as_array().ok_or_else(|| {
                    ConfigError::Validation(format!(
                        "Invalid customFanProfiles.{fan_id}.{fan_key}: expected array"
                    ))
                })?;
                if arr.len() > 512 {
                    return Err(ConfigError::Validation(format!(
                        "customFanProfiles.{fan_id}.{fan_key} length {} out of range 2..=512",
                        arr.len()
                    )));
                }
                let mut prev_temp: Option<i64> = None;
                let mut prev_speed: Option<i64> = None;
                for point in arr {
                    let pt = point.as_object().ok_or_else(|| {
                        ConfigError::Validation(format!(
                            "Invalid customFanProfiles.{fan_id}.{fan_key} point"
                        ))
                    })?;
                    let temp = pt.get("temp").and_then(parse_curve_coord).ok_or_else(|| {
                        ConfigError::Validation(format!(
                            "Invalid customFanProfiles.{fan_id}.{fan_key} temp"
                        ))
                    })?;
                    let max_temp = i64::from(ucc_core::schema_v2::FAN_TEMP_MAX_C);
                    if !(0..=max_temp).contains(&temp) {
                        return Err(ConfigError::Validation(format!(
                            "customFanProfiles.{fan_id}.{fan_key} temp {temp} out of range 0..={max_temp}"
                        )));
                    }
                    if let Some(ptemp) = prev_temp {
                        if temp <= ptemp {
                            return Err(ConfigError::Validation(format!(
                                "customFanProfiles.{fan_id}.{fan_key} temps must be strictly increasing"
                            )));
                        }
                    }
                    prev_temp = Some(temp);
                    let speed = pt
                        .get("speed")
                        .and_then(serde_json::Value::as_i64)
                        .ok_or_else(|| {
                            ConfigError::Validation(format!(
                                "Invalid customFanProfiles.{fan_id}.{fan_key} speed"
                            ))
                        })?;
                    if !(0..=100).contains(&speed) {
                        return Err(ConfigError::Validation(format!(
                            "customFanProfiles.{fan_id}.{fan_key} speed {speed} out of range 0..=100"
                        )));
                    }
                    if let Some(pspd) = prev_speed {
                        if speed < pspd {
                            return Err(ConfigError::Validation(format!(
                                "customFanProfiles.{fan_id}.{fan_key} speeds must be non-decreasing"
                            )));
                        }
                    }
                    prev_speed = Some(speed);
                }
                if arr.len() == 1 {
                    return Err(ConfigError::Validation(format!(
                        "customFanProfiles.{fan_id}.{fan_key} length 1 out of range 2..=512"
                    )));
                }
            }
        }
        if let Some(serde_json::Value::String(nested_json)) = obj.get("json") {
            let parsed_nested: serde_json::Value =
                serde_json::from_str(nested_json).map_err(|e| {
                    ConfigError::Validation(format!(
                        "Invalid customFanProfiles.{fan_id}.json string: {e}"
                    ))
                })?;
            validate_custom_fan_profile_value_recursive(fan_id, &parsed_nested, depth + 1)?;
        }
        for (k, v) in obj {
            if (k == "json" && v.is_string())
                || matches!(
                    k.as_str(),
                    "manualPumpVoltage"
                        | "manualFanSpeed"
                        | "tablePump"
                        | "pump"
                        | "tableCPU"
                        | "cpu"
                        | "tableGPU"
                        | "gpu"
                        | "tableWaterCoolerFan"
                        | "waterCoolerFan"
                )
            {
                continue;
            }
            if v.is_object() || v.is_array() {
                validate_custom_fan_profile_value_recursive(fan_id, v, depth + 1)?;
            } else if let Some(s) = v.as_str() {
                let trimmed = s.trim_start();
                if trimmed.starts_with('{') || trimmed.starts_with('[') {
                    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(s) {
                        validate_custom_fan_profile_value_recursive(fan_id, &parsed, depth + 1)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn load_from_path_with_mode(path: &Path) -> Result<(UccSettings, Option<u32>), ConfigError> {
        let (buf, mode) = crate::persistence::read_bounded_nofollow(path)?;
        let content = String::from_utf8(buf).map_err(|e| {
            ConfigError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e))
        })?;
        let mut settings = UccSettings::from_json(&content)?;
        Self::validate_or_quarantine_settings(&mut settings)?;
        Ok((settings, mode))
    }

    /// Loads settings directly from an explicit file path.
    ///
    /// Quarantine invalid non-referenced legacy profiles rather than discarding an entire valid
    /// settings file when a single unreferenced user profile has legacy field quirks (`ISSUE-26`).
    pub fn load_from_path(path: &Path) -> Result<UccSettings, ConfigError> {
        Self::load_from_path_with_mode(path).map(|(settings, _)| settings)
    }

    /// Loads settings from `path`. If `path` is corrupted (syntax error, truncated write,
    /// invalid types) or fails with a non-permission I/O error, attempts recovery by reading
    /// from `<path>.bak` or `<path>.backup`. A primary `ConfigError::PermissionDenied` error
    /// (including symlink/reparse-point rejections) is propagated immediately without backup
    /// fallback. When the primary fails with `Io(NotFound)` and no backup succeeds, the first
    /// backup `PermissionDenied` error (if any) is surfaced instead of `NotFound`; when the
    /// primary fails with a non-`NotFound` error (corruption, validation, or I/O), the primary
    /// error takes precedence if all backups fail.
    /// Returns `Ok((settings, was_recovered))` where `was_recovered == true` indicates that
    /// the configuration was successfully restored from a backup file.
    pub fn load_with_recovery(path: &Path) -> Result<(UccSettings, bool), ConfigError> {
        match Self::load_from_path(path) {
            Ok(settings) => Ok((settings, false)),
            Err(primary_err @ ConfigError::PermissionDenied(_)) => Err(primary_err),
            Err(primary_err) => {
                let mut backup_perm_err: Option<ConfigError> = None;
                for bak_path in Self::backup_paths(path) {
                    match Self::load_from_path(&bak_path) {
                        Ok(settings) => return Ok((settings, true)),
                        Err(err @ ConfigError::PermissionDenied(_))
                            if backup_perm_err.is_none() =>
                        {
                            backup_perm_err = Some(err);
                        }
                        Err(_) => {}
                    }
                }
                match (&primary_err, backup_perm_err) {
                    (ConfigError::Io(io_err), Some(perm_err))
                        if io_err.kind() == std::io::ErrorKind::NotFound =>
                    {
                        Err(perm_err)
                    }
                    _ => Err(primary_err),
                }
            }
        }
    }

    /// Recovers settings from `<path>.bak` or `<path>.backup` and writes them back to `path` atomically
    /// via directory-anchored `openat`/`renameat`, strictly preserving the valid backup file.
    pub fn restore_from_backup(path: &Path) -> Result<UccSettings, ConfigError> {
        if is_read_only_preview() {
            return Err(ConfigError::ReadOnlyPreview);
        }

        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            crate::persistence::verify_ancestors_no_reparse(parent)?;
        }
        if let Ok(meta) = fs::symlink_metadata(path) {
            if meta.file_type().is_symlink() || is_reparse_point(&meta) {
                return Err(ConfigError::PermissionDenied(format!(
                    "Refusing to restore backup over symlink/reparse-point target {}",
                    path.display()
                )));
            }
        }

        let mut permission_err: Option<ConfigError> = None;
        for bak_path in Self::backup_paths(path) {
            let load_res = (|| -> Result<(Vec<u8>, UccSettings, Option<u32>), ConfigError> {
                let (raw_bytes, mode) = crate::persistence::read_bounded_nofollow(&bak_path)?;
                let content = String::from_utf8(raw_bytes.clone()).map_err(|e| {
                    ConfigError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e))
                })?;
                let mut settings = UccSettings::from_json(&content)?;
                let pre_count = settings.profiles.len();
                Self::validate_or_quarantine_settings(&mut settings)?;
                let bytes_to_write = if settings.profiles.len() != pre_count {
                    settings.to_json()?.into_bytes()
                } else {
                    raw_bytes
                };
                Ok((bytes_to_write, settings, mode))
            })();
            match load_res {
                Ok((raw_bytes, settings, fallback_mode)) => {
                    write_atomic_restore(path, &raw_bytes, fallback_mode)?;
                    return Ok(settings);
                }
                Err(err @ ConfigError::PermissionDenied(_)) => {
                    if permission_err.is_none() {
                        permission_err = Some(err);
                    }
                }
                Err(_) => {}
            }
        }
        if let Some(err) = permission_err {
            return Err(err);
        }
        Err(ConfigError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!(
                "No valid backup file found (.bak or .backup) for {}",
                path.display()
            ),
        )))
    }

    /// Saves settings to the resolved write path using atomic persistence.
    /// Returns the path where settings were written.
    pub fn save(&self, settings: &UccSettings) -> Result<PathBuf, ConfigError> {
        if is_read_only_preview() {
            return Err(ConfigError::ReadOnlyPreview);
        }

        let target_path = self.resolve_write_path();
        self.save_to(&target_path, settings)?;
        Ok(target_path)
    }

    /// Saves settings using `write_atomic_with_gate_nofollow` (rejecting all symlink/reparse-point
    /// targets, including in-directory symlinks), aborting cleanly without replacing the target
    /// file if `commit_gate()` returns `false`.
    pub fn save_with_gate(
        &self,
        settings: &UccSettings,
        commit_gate: impl FnOnce() -> bool,
    ) -> Result<Option<PathBuf>, ConfigError> {
        if is_read_only_preview() {
            return Err(ConfigError::ReadOnlyPreview);
        }

        let target_path = self.resolve_write_path();
        if self.save_to_with_gate(&target_path, settings, commit_gate)? {
            Ok(Some(target_path))
        } else {
            Ok(None)
        }
    }

    /// Saves settings directly to an explicit target path using atomic persistence.
    pub fn save_to(&self, path: &Path, settings: &UccSettings) -> Result<(), ConfigError> {
        let _ = self.save_to_with_gate(path, settings, || true)?;
        Ok(())
    }

    /// Saves settings directly to an explicit target path using `write_atomic_with_gate_nofollow`
    /// (rejecting all symlink/reparse-point targets, including in-directory symlinks).
    pub fn save_to_with_gate(
        &self,
        path: &Path,
        settings: &UccSettings,
        commit_gate: impl FnOnce() -> bool,
    ) -> Result<bool, ConfigError> {
        if is_read_only_preview() {
            return Err(ConfigError::ReadOnlyPreview);
        }

        Self::validate_settings(settings)?;

        let json = settings.to_json_pretty()?;
        write_atomic_with_gate_nofollow(path, json.as_bytes(), commit_gate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_system_write_path_avoids_settings_json_split() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sys_path = dir.path().join("settings");
        let sys_json = dir.path().join("settings.json");

        // Neither exists -> defaults to /etc/ucc/settings.json.
        assert_eq!(
            ConfigManager::resolve_system_write_path(&sys_path, &sys_json),
            sys_json
        );

        // Only settings.json exists -> writes back to settings.json (no split).
        fs::write(&sys_json, "{}").unwrap();
        assert_eq!(
            ConfigManager::resolve_system_write_path(&sys_path, &sys_json),
            sys_json
        );

        // Legacy settings exists -> prefers legacy settings (matching resolve_read_path).
        fs::write(&sys_path, "{}").unwrap();
        assert_eq!(
            ConfigManager::resolve_system_write_path(&sys_path, &sys_json),
            sys_path
        );

        // Only settings.json.bak exists -> resolves to settings.json for recovery/write consistency.
        fs::remove_file(&sys_path).unwrap();
        fs::remove_file(&sys_json).unwrap();
        fs::write(dir.path().join("settings.json.bak"), "{}").unwrap();
        assert_eq!(
            ConfigManager::resolve_system_write_path(&sys_path, &sys_json),
            sys_json
        );
    }

    #[test]
    fn validate_global_settings_horizon_and_water_cooler_led() {
        let mut settings = create_default_settings();

        settings.monitor_history_horizon_seconds = Some(1);
        assert!(ConfigManager::validate_settings(&settings).is_ok());
        settings.monitor_history_horizon_seconds = Some(86_400);
        assert!(ConfigManager::validate_settings(&settings).is_ok());
        settings.monitor_history_horizon_seconds = Some(0);
        assert!(ConfigManager::validate_settings(&settings).is_err());
        settings.monitor_history_horizon_seconds = Some(86_401);
        assert!(ConfigManager::validate_settings(&settings).is_err());
        settings.monitor_history_horizon_seconds = Some(-10);
        assert!(ConfigManager::validate_settings(&settings).is_err());
        settings.monitor_history_horizon_seconds = None;

        settings.water_cooler_led = Some(serde_json::json!({ "off": true }));
        assert!(ConfigManager::validate_settings(&settings).is_ok());

        settings.water_cooler_led = Some(serde_json::json!({
            "red": 0,
            "green": 128,
            "blue": 255,
            "ledMode": 3
        }));
        assert!(ConfigManager::validate_settings(&settings).is_ok());

        // Non-object rejected
        settings.water_cooler_led = Some(serde_json::json!("off"));
        assert!(ConfigManager::validate_settings(&settings).is_err());

        // off: false without RGB/ledMode rejected
        settings.water_cooler_led = Some(serde_json::json!({ "off": false }));
        assert!(ConfigManager::validate_settings(&settings).is_err());

        // Out-of-range channel rejected
        settings.water_cooler_led = Some(serde_json::json!({
            "red": 256,
            "green": 0,
            "blue": 0,
            "ledMode": 0
        }));
        assert!(ConfigManager::validate_settings(&settings).is_err());

        // Out-of-range ledMode rejected
        settings.water_cooler_led = Some(serde_json::json!({
            "red": 10,
            "green": 20,
            "blue": 30,
            "ledMode": 4
        }));
        assert!(ConfigManager::validate_settings(&settings).is_err());
    }

    #[test]
    fn validate_or_quarantine_resolves_state_map_aliases() {
        let mut settings = create_default_settings();
        // Corrupt the quiet profile and reference it via canonical alias "quiet"
        settings
            .state_map
            .insert("power_bat".to_string(), "quiet".to_string());
        settings
            .profiles
            .get_mut(crate::defaults::PROFILE_ID_QUIET)
            .expect("quiet profile present")
            .name = String::new();
        assert!(
            ConfigManager::validate_or_quarantine_settings(&mut settings).is_err(),
            "Invalid profile referenced via alias must fail validation instead of being quarantined"
        );
    }

    #[test]
    fn windows_system_service_env_detection() {
        assert!(is_windows_system_service_env(|_| None));
        assert!(is_windows_system_service_env(|k| match k {
            "APPDATA" => Some("   ".to_string()),
            "USERPROFILE" => Some(r"C:\Users\Alice".to_string()),
            _ => None,
        }));
        assert!(is_windows_system_service_env(|k| match k {
            "APPDATA" =>
                Some(r"C:\Windows\System32\config\systemprofile\AppData\Roaming".to_string()),
            "USERPROFILE" => Some(r"C:\Windows\System32\config\systemprofile".to_string()),
            _ => None,
        }));
        assert!(is_windows_system_service_env(|k| match k {
            "APPDATA" => Some(r"C:\Users\Alice\AppData\Roaming".to_string()),
            "USERPROFILE" => Some(r"C:\Windows\system32\config\systemprofile".to_string()),
            _ => None,
        }));
        assert!(is_windows_system_service_env(|k| match k {
            "APPDATA" =>
                Some(r"C:\Windows\ServiceProfiles\LocalService\AppData\Roaming".to_string()),
            _ => None,
        }));
        assert!(!is_windows_system_service_env(|k| match k {
            "APPDATA" => Some(r"C:\Users\Alice\AppData\Roaming".to_string()),
            "USERPROFILE" => Some(r"C:\Users\Alice".to_string()),
            _ => None,
        }));
    }

    #[cfg(unix)]
    #[test]
    fn save_and_load_symmetrically_reject_in_dir_symlink() {
        use std::os::unix::fs::symlink;

        let _env_guard = crate::persistence::tests::TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let dir = tempfile::tempdir().expect("tempdir");
        let real_file = dir.path().join("real-settings.json");
        let link_file = dir.path().join("settings.json");
        let settings = create_default_settings();
        fs::write(&real_file, settings.to_json_pretty().unwrap()).unwrap();
        symlink(&real_file, &link_file).unwrap();

        let mgr = ConfigManager::with_custom_path(&link_file);
        assert!(
            matches!(mgr.load(), Err(ConfigError::PermissionDenied(_))),
            "ConfigManager::load must reject in-directory symlink"
        );
        assert!(
            matches!(mgr.save(&settings), Err(ConfigError::PermissionDenied(_))),
            "ConfigManager::save must reject in-directory symlink symmetrically with load"
        );
    }

    #[cfg(unix)]
    #[test]
    fn parent_is_symlink_walks_ancestors_without_false_positive_for_missing_dir() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().expect("tempdir");
        let missing_normal = dir.path().join("missing/nested/settings.json");
        assert!(
            !parent_is_symlink(&missing_normal),
            "non-existent normal directory under valid ancestor must not trigger"
        );

        let dangling_link = dir.path().join("dangling");
        symlink(dir.path().join("does-not-exist"), &dangling_link).unwrap();
        let nested_under_dangling = dangling_link.join("sub/settings.json");
        assert!(
            parent_is_symlink(&nested_under_dangling),
            "dangling symlink >=2 levels up must be detected"
        );
        let mgr = ConfigManager::with_custom_path(&nested_under_dangling);
        assert!(
            matches!(mgr.load(), Err(ConfigError::PermissionDenied(_))),
            "load must surface PermissionDenied for dangling ancestor symlink"
        );
    }

    #[test]
    fn validate_settings_checks_profile_and_keyboard_map_keys_and_id_match() {
        use crate::settings::CustomKeyboardProfile;

        // Mismatched profile key vs profile.id must fail
        let mut settings = create_default_settings();
        let mut p = settings
            .profiles
            .values()
            .next()
            .expect("default profile")
            .clone();
        p.id = "other-id".to_string();
        settings.profiles.insert("key-id".to_string(), p);
        assert!(ConfigManager::validate_settings(&settings).is_err());

        // Control char or overly long profile key must fail
        let mut settings = create_default_settings();
        let mut p = settings
            .profiles
            .values()
            .next()
            .expect("default profile")
            .clone();
        let bad_key = "bad\nkey".to_string();
        p.id = bad_key.clone();
        settings.profiles.insert(bad_key, p);
        assert!(ConfigManager::validate_settings(&settings).is_err());

        let mut settings = create_default_settings();
        let mut p = settings
            .profiles
            .values()
            .next()
            .expect("default profile")
            .clone();
        let long_key = "a".repeat(257);
        p.id = long_key.clone();
        settings.profiles.insert(long_key, p);
        assert!(ConfigManager::validate_settings(&settings).is_err());

        // customKeyboardProfiles: empty key, control char, oversized key, and mismatched id must fail
        for (k, id) in [
            ("   ".to_string(), "   ".to_string()),
            ("kb\0id".to_string(), "kb\0id".to_string()),
            ("k".repeat(257), "k".repeat(257)),
            ("kb-1".to_string(), "kb-2".to_string()),
        ] {
            let mut s = create_default_settings();
            let mut kb_map = std::collections::HashMap::new();
            kb_map.insert(
                k,
                CustomKeyboardProfile {
                    id,
                    name: "Test".to_string(),
                    json: serde_json::json!({}),
                },
            );
            s.custom_keyboard_profiles = Some(kb_map);
            assert!(ConfigManager::validate_settings(&s).is_err());
        }

        // Valid customKeyboardProfiles entry passes
        let mut s = create_default_settings();
        let mut kb_map = std::collections::HashMap::new();
        kb_map.insert(
            "kb-valid".to_string(),
            CustomKeyboardProfile {
                id: "kb-valid".to_string(),
                name: "Valid".to_string(),
                json: serde_json::json!({}),
            },
        );
        s.custom_keyboard_profiles = Some(kb_map);
        assert!(ConfigManager::validate_settings(&s).is_ok());
    }
}
