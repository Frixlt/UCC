// SPDX-License-Identifier: GPL-3.0-or-later
//! One-shot, fail-closed `v1.2 → v2.0` (`Schema v2`) configuration migration engine.

use crate::migrate_v1_to_v2_helpers::{
    apply_battery_default_fix, check_depth, map_v1_state_key, migrate_fan_presets,
    migrate_power_devices, normalize_legacy_keyboard_brightness, normalize_v1_builtin_profile_id,
    resolve_fan_binding,
};
use crate::migrate_v1_to_v2_io::{
    append_log, format_utc_stamp, list_backups_nofollow, load_v1_json,
    write_unique_backup_nofollow, MigrationLock,
};
use crate::persistence::{
    atomic_write_bytes_nofollow, atomic_write_bytes_nofollow_unlocked,
    read_bounded_nofollow_with_limit, MAX_CONFIG_FILE_BYTES,
};
use crate::settings::UccSettings;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::SystemTime;
use thiserror::Error;
use ucc_core::schema_v2::{
    ChargingConfigV2, ConfigV2, CpuPolicyV2, DevicePolicyId, DisplayPolicyV2, FanPresetId,
    GpuPolicyV2, HardwareConfigV2, HotkeyConfigV2, LidCloseAction, LidPolicyV2, PowerRoutingV2,
    PowerSlot, ProfileId, ProfileKeyboardV2, ProfileV2, TccTargetV2, TypeCPowerPriority,
    UiPreferencesV2, SCHEMA_VERSION_V2,
};
const MAX_SETTINGS_BYTES: usize = MAX_CONFIG_FILE_BYTES;
const BACKUP_PREFIX: &str = "settings.v1.backup-";
const PRE_ROLLBACK_PREFIX: &str = "settings.v2.pre-rollback-";
const BACKUP_SUFFIX: &str = ".json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownsampledCurveInfo {
    pub profile_id: String,
    pub curve_kind: String,
    pub original_len: usize,
    pub new_len: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationStats {
    pub profiles_migrated: usize,
    pub fan_presets_migrated: usize,
    pub device_rules_migrated: usize,
    pub state_map_normalized: usize,
    pub battery_default_fixed: bool,
    pub conflicts_resolved: usize,
    pub curves_downsampled: usize,
    pub wc_curves_preserved: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationReport {
    pub from_version: String,
    pub to_version: u32,
    pub warnings: Vec<String>,
    pub resolved_conflicts: Vec<String>,
    pub downsampled_curves: Vec<DownsampledCurveInfo>,
    pub stats: MigrationStats,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationOutput {
    pub config: ConfigV2,
    pub report: MigrationReport,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationPaths {
    pub settings_path: PathBuf,
    pub backup_dir: PathBuf,
    pub log_path: PathBuf,
}

impl MigrationPaths {
    #[must_use]
    pub fn default_system() -> Self {
        let settings_path = Self::discover_system_settings_path();
        let backup_dir = settings_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/etc/ucc"));
        #[cfg(unix)]
        let log_path = PathBuf::from("/var/lib/ucc/migration-1.3.log");
        #[cfg(not(unix))]
        let log_path = backup_dir.join("migration-1.3.log");
        Self {
            settings_path,
            backup_dir,
            log_path,
        }
    }

    /// Discovers the active system settings path, supporting both `/etc/ucc/settings`
    /// and `/etc/ucc/settings.json` on Unix (preferring whichever exists, defaulting
    /// to `/etc/ucc/settings` on Unix).
    #[must_use]
    pub fn discover_system_settings_path() -> PathBuf {
        #[cfg(unix)]
        {
            Self::resolve_dual_settings_path(
                std::path::Path::new("/etc/ucc/settings"),
                std::path::Path::new("/etc/ucc/settings.json"),
            )
        }
        #[cfg(not(unix))]
        {
            crate::platform_paths::default_system_settings_path()
        }
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn resolve_dual_settings_path(
        primary: &std::path::Path,
        json_alt: &std::path::Path,
    ) -> PathBuf {
        // Use symlink_metadata (never follows symlinks) so a dangling symlink at
        // `primary` (e.g. /etc/ucc/settings) does not silently fall through to `json_alt`.
        match std::fs::symlink_metadata(primary) {
            Ok(_) => primary.to_path_buf(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                match std::fs::symlink_metadata(json_alt) {
                    Ok(_) => json_alt.to_path_buf(),
                    Err(_) => primary.to_path_buf(),
                }
            }
            Err(_) => primary.to_path_buf(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrationOutcome {
    SkippedMissing,
    AlreadyV2,
    DryRun(MigrationReport),
    Migrated {
        backup_path: PathBuf,
        report: MigrationReport,
    },
}

#[derive(Debug, Error)]
pub enum MigrationError {
    #[error("invalid JSON in v1 settings: {0}")]
    InvalidJson(String),
    #[error("expected top-level JSON object in settings")]
    ExpectedJsonObject,
    #[error("unsupported schema version: {0}")]
    UnsupportedSchemaVersion(String),
    #[error(
        "ambiguous fan_profile name '{name}' in profile '{profile_id}' matches {candidates:?}"
    )]
    AmbiguousFanPresetName {
        profile_id: String,
        name: String,
        candidates: Vec<String>,
    },
    #[error("invalid fan curve in '{context}': {reason}")]
    InvalidFanCurve { context: String, reason: String },
    #[error("migrated ConfigV2 failed validation: {0}")]
    ValidationFailed(String),
    #[error("no settings.v1.backup-*.json found in '{0}'")]
    NoBackupFound(PathBuf),
    #[error("downgrade blocked: {0}")]
    DowngradeBlocked(String),
    #[error("I/O error at '{path}': {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("config error: {0}")]
    Config(String),
}

pub fn migrate_v1_json_to_v2(v1_json: &str) -> Result<MigrationOutput, MigrationError> {
    check_depth(v1_json)?;
    let mut val: Value =
        serde_json::from_str(v1_json).map_err(|e| MigrationError::InvalidJson(e.to_string()))?;
    let obj = val.as_object().ok_or(MigrationError::ExpectedJsonObject)?;
    if let Some(ver_val) = obj.get("schema_version") {
        let Some(ver) = ver_val.as_u64() else {
            return Err(MigrationError::UnsupportedSchemaVersion(
                ver_val.to_string(),
            ));
        };
        if ver == u64::from(SCHEMA_VERSION_V2) {
            let config: ConfigV2 = serde_json::from_value(val)
                .map_err(|e| MigrationError::InvalidJson(e.to_string()))?;
            config
                .validate()
                .map_err(MigrationError::ValidationFailed)?;
            return Ok(MigrationOutput {
                config,
                report: MigrationReport {
                    from_version: "2".to_string(),
                    to_version: SCHEMA_VERSION_V2,
                    ..Default::default()
                },
            });
        }
        return Err(MigrationError::UnsupportedSchemaVersion(ver.to_string()));
    }
    let from_version = obj
        .get("schemaVersion")
        .and_then(Value::as_str)
        .unwrap_or("1.2")
        .to_string();
    let has_nonempty_experimental = obj
        .get("experimental")
        .and_then(Value::as_object)
        .is_some_and(|m| !m.is_empty());
    let mut report = MigrationReport {
        from_version,
        to_version: SCHEMA_VERSION_V2,
        ..Default::default()
    };
    normalize_legacy_keyboard_brightness(&mut val, &mut report.warnings);
    let v1: UccSettings =
        serde_json::from_value(val).map_err(|e| MigrationError::InvalidJson(e.to_string()))?;
    let fan_presets = migrate_fan_presets(&v1, &mut report)?;
    let mut name_index: BTreeMap<String, Vec<FanPresetId>> = BTreeMap::new();
    for preset in fan_presets.values() {
        name_index
            .entry(preset.name.trim().to_ascii_lowercase())
            .or_default()
            .push(preset.id.clone());
    }
    let mut profiles = BTreeMap::new();
    for (key, p) in &v1.profiles {
        let base_id = if p.id.trim().is_empty() { key } else { &p.id };
        let mut id = ProfileId::new(base_id);
        if profiles.contains_key(&id) {
            let n = (2usize..)
                .find(|i| !profiles.contains_key(&ProfileId::new(format!("{base_id}-{i}"))))
                .unwrap_or(2);
            let dedup = ProfileId::new(format!("{base_id}-{n}"));
            report.warnings.push(format!(
                "duplicate profile id '{id}' from key '{key}' remapped to '{dedup}'"
            ));
            id = dedup;
        }
        let fan = resolve_fan_binding(p, &fan_presets, &name_index, &mut report)?;
        let action = p
            .display
            .lid_close_action
            .as_deref()
            .map(|a| match a.trim() {
                "suspend" => LidCloseAction::Sleep,
                "hibernate" => LidCloseAction::Hibernate,
                "poweroff" => LidCloseAction::PowerOff,
                "ignore" => LidCloseAction::DoNothing,
                _ => LidCloseAction::Default,
            });
        let enabled_cores = p.cpu.enabled_cores.as_ref().map(|v| {
            v.iter()
                .filter_map(|&c| {
                    u16::try_from(c).ok().or_else(|| {
                        let m =
                            format!("profile '{id}' dropped out-of-range enabled_cores entry {c}");
                        report.warnings.push(m);
                        None
                    })
                })
                .collect()
        });
        let tcc = p.cpu.max_temp_c.and_then(|t| {
            if (80..=120).contains(&t) {
                Some(TccTargetV2::AmdDirectC(t))
            } else {
                report.warnings.push(format!(
                    "profile '{id}' dropped cpu.max_temp_c={t} outside 80..=120"
                ));
                None
            }
        });
        let brightness_pct = p.display.use_brightness.then(|| {
            let clamped = p.display.brightness.clamp(0, 100);
            if clamped != p.display.brightness {
                let b = p.display.brightness;
                report.warnings.push(format!(
                    "profile '{id}' clamped display.brightness {b} -> {clamped}"
                ));
            }
            clamped as u8
        });
        let ctgp_offset_w = p.nvidia_ctgp_offset.and_then(|v| {
            i16::try_from(v).ok().or_else(|| {
                report.warnings.push(format!(
                    "profile '{id}' dropped out-of-range nvidia_ctgp_offset={v}"
                ));
                None
            })
        });
        let refresh_rate_hz = crate::import_display::migrate_refresh_rate_hz(
            &id,
            p.display.use_ref_rate,
            p.display.refresh_rate,
            &mut report.warnings,
        );
        if !p.odm_power_limits.is_empty() {
            report.warnings.push(format!(
                "profile '{id}' dropped odm_power_limits during v1->v2 migration"
            ));
        }
        if p.selected_keyboard_profile
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        {
            report.warnings.push(format!(
                "profile '{id}' dropped selectedKeyboardProfile during v1->v2 migration"
            ));
        }
        let (bp, rr, rm) = (brightness_pct, refresh_rate_hz, p.display.refresh_rate_mode);
        profiles.insert(
            id.clone(),
            ProfileV2 {
                builtin: id.0.starts_with("__"),
                id,
                name: if p.name.trim().is_empty() {
                    key.clone()
                } else {
                    p.name.clone()
                },
                description: (!p.description.trim().is_empty()).then(|| p.description.clone()),
                cpu: CpuPolicyV2 {
                    factory_turbo_0x1a: false,
                    power_limits_w: None,
                    governor: (!p.cpu.governor.is_empty()).then(|| p.cpu.governor.clone()),
                    epp: (!p.cpu.energy_performance_preference.is_empty())
                        .then(|| p.cpu.energy_performance_preference.clone()),
                    turbo_enabled: Some(!p.cpu.no_turbo),
                    hwp_dynamic_boost: Some(p.cpu.hwp_dynamic_boost),
                    min_freq_khz: p.cpu.min_freq_khz,
                    max_freq_khz: p.cpu.max_freq_khz,
                    enabled_cores,
                    tcc,
                },
                gpu: GpuPolicyV2 {
                    ctgp_offset_w,
                    dynamic_boost_w: p.nvidia_dynamic_boost_w.map(u16::from),
                },
                fan,
                display: DisplayPolicyV2 {
                    brightness_pct: bp,
                    refresh_rate_hz: rr,
                    refresh_rate_mode: rm,
                },
                lid: LidPolicyV2 {
                    action,
                    turn_off_rgb_on_close: p
                        .lid
                        .as_ref()
                        .and_then(|l| l.turn_off_keyboard_backlight_on_lid_close)
                        .unwrap_or(false),
                    turn_off_wc_on_close: p
                        .lid
                        .as_ref()
                        .and_then(|l| l.turn_off_water_cooler_led_on_lid_close)
                        .unwrap_or(false),
                },
                keyboard: ProfileKeyboardV2 {
                    preset_id: None,
                    brightness_pct: p
                        .keyboard
                        .use_brightness
                        .then_some(p.keyboard.brightness)
                        .flatten(),
                },
                webcam_enabled: p.webcam.use_status.then_some(p.webcam.status),
                device_policy_override: None,
            },
        );
        report.stats.profiles_migrated += 1;
    }
    if profiles.is_empty() {
        profiles = ConfigV2::default_v2().profiles;
    }
    // Warn on any non-default v1 global fields not represented in ConfigV2.
    let warn_dropped = |report: &mut MigrationReport, field: &str| {
        report
            .warnings
            .push(format!("v1 global field '{field}' not mapped in ConfigV2"));
    };
    if v1.charge_type.is_some() {
        warn_dropped(&mut report, "chargeType");
    }
    if v1.charging_profile.is_some() {
        warn_dropped(&mut report, "chargingProfile");
    }
    if v1.keyboard_layout.is_some() {
        warn_dropped(&mut report, "keyboardLayout");
    }
    if v1.keyboard_backlight_states.is_some() {
        warn_dropped(&mut report, "keyboardBacklightStates");
    }
    if v1.custom_keyboard_profiles.is_some() {
        warn_dropped(&mut report, "customKeyboardProfiles");
    }
    if v1.lightbar.is_some() {
        warn_dropped(&mut report, "lightbar");
    }
    if v1.water_cooler_enabled.is_some() {
        warn_dropped(&mut report, "waterCoolerEnabled");
    }
    if v1.water_cooler_led.is_some() {
        warn_dropped(&mut report, "waterCoolerLed");
    }
    if v1.fahrenheit.is_some() {
        warn_dropped(&mut report, "fahrenheit");
    }
    if v1.shutdown_time.is_some() {
        warn_dropped(&mut report, "shutdownTime");
    }
    if v1.ycbcr420_workaround.is_some() {
        warn_dropped(&mut report, "ycbcr420Workaround");
    }
    if v1.platform_backend.is_some() {
        warn_dropped(&mut report, "platformBackend");
    }
    if v1.sensor_data_collection.is_some() {
        warn_dropped(&mut report, "sensorDataCollection");
    }
    if v1.dgpu_d0_metrics.is_some() {
        warn_dropped(&mut report, "dgpuD0Metrics");
    }
    if v1.monitor_history_horizon_seconds.is_some() {
        warn_dropped(&mut report, "monitorHistoryHorizonSeconds");
    }
    if v1.cpu_settings_enabled.is_some() {
        warn_dropped(&mut report, "cpuSettingsEnabled");
    }
    if v1.fan_control_enabled.is_some() {
        warn_dropped(&mut report, "fanControlEnabled");
    }
    if v1.keyboard_backlight_control_supported.is_some() {
        warn_dropped(&mut report, "keyboardBacklightControlSupported");
    }
    if v1.experimental != ucc_core::ExperimentalSettings::default() || has_nonempty_experimental {
        warn_dropped(&mut report, "experimental");
    }
    if let Some(floor) = crate::migration::extract_settings_revocation_floor(&v1) {
        report.warnings.push(format!(
            "v1 revocationFloor={floor} preserved for durable sidecar persistence"
        ));
    }
    for extra_key in v1.extra.keys() {
        if extra_key != "schemaVersion"
            && extra_key != crate::migration::REVOCATION_FLOOR_KEY
            && extra_key != crate::migration::CONFIG_V1_2_META_KEY
        {
            report.warnings.push(format!(
                "v1 extra field '{extra_key}' not mapped in ConfigV2"
            ));
        }
    }
    let mut state_map = BTreeMap::new();
    for (raw_key, raw_prof) in &v1.state_map {
        match map_v1_state_key(raw_key) {
            Some(slot) => {
                let pid = normalize_v1_builtin_profile_id(raw_prof, &profiles);
                if raw_key != slot.as_str() || pid.0 != *raw_prof {
                    report.stats.state_map_normalized += 1;
                }
                if profiles.contains_key(&pid) {
                    state_map.insert(slot, pid);
                } else {
                    report.warnings.push(format!(
                        "stateMap['{raw_key}'] references missing profile '{raw_prof}'"
                    ));
                }
            }
            None => report
                .warnings
                .push(format!("unknown stateMap key '{raw_key}' ignored")),
        }
    }
    apply_battery_default_fix(&mut state_map, &profiles, &mut report);
    let device_policies = migrate_power_devices(&v1, &profiles, &mut report);
    let def_pol = DevicePolicyId::new("default");
    let config = ConfigV2 {
        schema_version: SCHEMA_VERSION_V2,
        profiles,
        fan_presets,
        power_routing: PowerRoutingV2 {
            state_map,
            device_policy_map: PowerSlot::ALL
                .into_iter()
                .map(|s| (s, def_pol.clone()))
                .collect(),
            manual_slot_override: None,
        },
        device_policies,
        charging: ChargingConfigV2 {
            start_threshold_pct: v1.charge_start_threshold,
            end_threshold_pct: v1.charge_end_threshold,
            charge_type: None,
            type_c_power_priority: v1.charging_priority.as_deref().and_then(|s| match s {
                "charging" | "charge_battery" => {
                    if s == "charge_battery" {
                        report.resolved_conflicts.push(
                            "mapped legacy chargingPriority 'charge_battery' -> 'charging'"
                                .to_string(),
                        );
                        report.stats.conflicts_resolved += 1;
                    }
                    Some(TypeCPowerPriority::Charging)
                }
                "performance" => Some(TypeCPowerPriority::Performance),
                other => {
                    report
                        .warnings
                        .push(format!("unknown charging_priority '{other}' ignored"));
                    None
                }
            }),
            storage_drain_default_target_pct: None,
        },
        hardware: HardwareConfigV2 {
            fn_lock: v1.fn_lock_enabled,
            ..Default::default()
        },
        hotkeys: HotkeyConfigV2::default(),
        ui: UiPreferencesV2::default(),
    };
    config
        .validate()
        .map_err(MigrationError::ValidationFailed)?;
    Ok(MigrationOutput { config, report })
}

pub fn run_auto_migration(
    paths: &MigrationPaths,
    dry_run: bool,
) -> Result<MigrationOutcome, MigrationError> {
    if !dry_run && crate::persistence::is_read_only_preview() {
        return Err(MigrationError::Config(
            crate::ConfigError::ReadOnlyPreview.to_string(),
        ));
    }
    let _lock = (!dry_run)
        .then(|| MigrationLock::acquire_for(&paths.settings_path, &paths.backup_dir))
        .transpose()?;
    let Some((bytes, raw, parsed)) = load_v1_json(&paths.settings_path)? else {
        return Ok(MigrationOutcome::SkippedMissing);
    };
    if parsed
        .as_object()
        .and_then(|o| o.get("schema_version"))
        .and_then(Value::as_u64)
        == Some(u64::from(SCHEMA_VERSION_V2))
    {
        let cfg: ConfigV2 = serde_json::from_value(parsed)
            .map_err(|e| MigrationError::InvalidJson(e.to_string()))?;
        cfg.validate().map_err(MigrationError::ValidationFailed)?;
        return Ok(MigrationOutcome::AlreadyV2);
    }
    let mut output = migrate_v1_json_to_v2(&raw)?;
    if dry_run {
        return Ok(MigrationOutcome::DryRun(output.report));
    }
    #[allow(clippy::disallowed_methods)] // UTC timestamp for backup filename
    let stamp = format_utc_stamp(SystemTime::now());
    let backup_path = write_unique_backup_nofollow(
        &paths.backup_dir,
        BACKUP_PREFIX,
        &stamp,
        BACKUP_SUFFIX,
        &bytes,
    )?;
    let v1_floor = serde_json::from_str::<UccSettings>(&raw)
        .ok()
        .and_then(|s| crate::migration::extract_settings_revocation_floor(&s))
        .or_else(|| {
            serde_json::from_str::<serde_json::Value>(&raw)
                .ok()
                .and_then(|v| v.get("revocationFloor").and_then(|f| f.as_u64()))
        });
    if let Some(v1_floor) = v1_floor {
        persist_revocation_floor_sidecar(paths, v1_floor)?;
    }
    let v2_bytes = serde_json::to_vec_pretty(&output.config)
        .map_err(|e| MigrationError::InvalidJson(e.to_string()))?;
    let io_err = |source| MigrationError::Io {
        path: paths.settings_path.clone(),
        source,
    };
    atomic_write_bytes_nofollow_unlocked(&paths.settings_path, &v2_bytes, Some(0o600))
        .map_err(io_err)?;
    let rep = serde_json::to_string(&output.report).unwrap_or_default();
    let line = format!(
        "[{stamp}] migrated {} -> backup={} report={rep}",
        paths.settings_path.display(),
        backup_path.display()
    );
    if let Err(err) = append_log(&paths.log_path, &line) {
        tracing::warn!("migration committed but failed to write audit log: {err}");
        output
            .report
            .warnings
            .push(format!("post-commit audit log write failed: {err}"));
    }
    Ok(MigrationOutcome::Migrated {
        backup_path,
        report: output.report,
    })
}

pub fn rollback_migration(paths: &MigrationPaths) -> Result<PathBuf, MigrationError> {
    let (latest, warnings) = rollback_migration_with_warnings(paths)?;
    for w in warnings {
        tracing::warn!("{w}");
    }
    Ok(latest)
}

/// Returns `true` when two directory paths resolve to the same underlying directory
/// (using `(dev, ino)` on Unix via `std::fs::metadata` to catch symlink aliases,
/// falling back to `std::fs::canonicalize`).
pub(crate) fn dirs_refer_to_same_dir(a: &std::path::Path, b: &std::path::Path) -> bool {
    if a == b {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) {
            if ma.dev() == mb.dev() && ma.ino() == mb.ino() {
                return true;
            }
        }
    }
    if let (Ok(ca), Ok(cb)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        return ca == cb;
    }
    false
}

/// Checks C05 / #54 durable revocation floor sidecars in `settings_path.parent()` and `backup_dir`.
fn read_max_durable_revocation_floor(
    paths: &MigrationPaths,
) -> Result<Option<u64>, MigrationError> {
    let settings_dir = paths
        .settings_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let mut candidates = vec![settings_dir.join(crate::migration::REVOCATION_FLOOR_FILENAME)];
    if !dirs_refer_to_same_dir(&paths.backup_dir, settings_dir) {
        candidates.push(
            paths
                .backup_dir
                .join(crate::migration::REVOCATION_FLOOR_FILENAME),
        );
    }
    let mut max_floor: Option<u64> = None;
    for sidecar in candidates {
        if let Some(f) = crate::migration::read_durable_revocation_floor(&sidecar)
            .map_err(|e| MigrationError::DowngradeBlocked(e.to_string()))?
        {
            max_floor = Some(max_floor.map_or(f, |cur| cur.max(f)));
        }
    }
    Ok(max_floor)
}

/// Monotonically persists a durable revocation floor sidecar (`revocation_floor.json`)
/// in `settings_path.parent()` and `backup_dir` (when distinct by canonical path / inode).
fn persist_revocation_floor_sidecar(
    paths: &MigrationPaths,
    floor: u64,
) -> Result<(), MigrationError> {
    let settings_dir = paths
        .settings_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let existing = read_max_durable_revocation_floor(paths)?.unwrap_or(0);
    let effective_floor = existing.max(floor);
    let payload = serde_json::json!({
        crate::migration::REVOCATION_FLOOR_KEY: effective_floor,
    });
    let bytes = serde_json::to_vec_pretty(&payload)
        .map_err(|e| MigrationError::InvalidJson(e.to_string()))?;
    let mut targets = vec![(
        settings_dir.join(crate::migration::REVOCATION_FLOOR_FILENAME),
        true,
    )];
    if !dirs_refer_to_same_dir(&paths.backup_dir, settings_dir) {
        targets.push((
            paths
                .backup_dir
                .join(crate::migration::REVOCATION_FLOOR_FILENAME),
            false,
        ));
    }
    for (target, already_locked) in targets {
        let res = if already_locked {
            atomic_write_bytes_nofollow_unlocked(&target, &bytes, Some(0o600))
        } else {
            atomic_write_bytes_nofollow(&target, &bytes, Some(0o600))
        };
        res.map_err(|source| MigrationError::Io {
            path: target,
            source,
        })?;
    }
    Ok(())
}
const MAX_JOURNAL_BYTES: usize = 4 * 1024 * 1024;

/// Returns `true` only for `WriteState` variants that leave the transaction journal clean for
/// downgrade/rollback.
///
/// Does **not** use `WriteState::is_terminal()`: `ConfirmedApplied` is non-terminal in the state
/// graph, while `CompensationUnknown`, `CompensationFailed`, and `CompensationConflict` are
/// terminal yet represent unresolved or failed compensations that must block rollback.
fn is_clean_for_rollback(state: ucc_core::execution::WriteState) -> bool {
    use ucc_core::execution::WriteState;
    matches!(
        state,
        WriteState::ConfirmedApplied
            | WriteState::ConfirmedNotApplied
            | WriteState::Compensated
            | WriteState::Superseded
            | WriteState::NotStarted
    )
}

/// Inspects transaction journal files for unrecovered/torn entries (`C05` / `#54`).
/// Fails closed (`Err(DowngradeBlocked)`) if a journal file exists but cannot be read safely.
///
/// Parses real `TxJournal` JSONL (`JournalRecordLine` with nested `entry.{op_id, state}`),
/// tracks the latest state per `(tx_id, op_id)` so a later clean op cannot mask an earlier torn
/// op in the same transaction, and fails closed on malformed records or missing
/// `entry.op_id`/`entry.state`.
fn detect_torn_journal(paths: &MigrationPaths) -> Result<bool, MigrationError> {
    let settings_dir = paths
        .settings_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let mut candidates = vec![settings_dir.join("tx_journal.json")];
    if !dirs_refer_to_same_dir(&paths.backup_dir, settings_dir) {
        candidates.push(paths.backup_dir.join("tx_journal.json"));
    }
    #[cfg(unix)]
    if paths.settings_path == std::path::Path::new("/etc/ucc/settings")
        || paths.settings_path == std::path::Path::new("/etc/ucc/settings.json")
    {
        candidates.push(PathBuf::from("/var/lib/ucc/tx_journal.json"));
        candidates.push(PathBuf::from("/run/ucc/tx_journal.json"));
    }
    let key_part = |v: &Value| -> String {
        match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        }
    };
    let record_has_torn = |entries: &[&serde_json::Map<String, Value>]| -> bool {
        let mut last_state: BTreeMap<(String, String), bool> = BTreeMap::new();
        for obj in entries {
            let Some(tx_val) = obj.get("tx_id") else {
                return true;
            };
            let Some(entry_obj) = obj.get("entry").and_then(Value::as_object) else {
                return true;
            };
            let Some(op_val) = entry_obj.get("op_id") else {
                return true;
            };
            let Some(raw_state) = entry_obj.get("state") else {
                return true;
            };
            let is_clean =
                serde_json::from_value::<ucc_core::execution::WriteState>(raw_state.clone())
                    .map(is_clean_for_rollback)
                    .unwrap_or(false);
            last_state.insert((key_part(tx_val), key_part(op_val)), is_clean);
        }
        last_state.values().any(|clean| !*clean)
    };
    for journal_path in candidates {
        let bytes = match read_bounded_nofollow_with_limit(&journal_path, MAX_JOURNAL_BYTES) {
            Ok((b, _)) => b,
            Err(crate::ConfigError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(MigrationError::DowngradeBlocked(format!(
                    "cannot verify transaction journal '{}': {e}",
                    journal_path.display()
                )));
            }
        };
        let Ok(text) = std::str::from_utf8(&bytes) else {
            return Ok(true);
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            let is_torn = match &val {
                Value::Array(arr) => {
                    let mut objs = Vec::with_capacity(arr.len());
                    let mut bad = false;
                    for item in arr {
                        match item.as_object() {
                            Some(o) => objs.push(o),
                            None => {
                                bad = true;
                                break;
                            }
                        }
                    }
                    bad || record_has_torn(&objs)
                }
                Value::Object(obj) => record_has_torn(&[obj]),
                _ => true,
            };
            if is_torn {
                return Ok(true);
            }
            continue;
        }
        let mut parsed_lines = Vec::new();
        for line in trimmed.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(entry) = serde_json::from_str::<Value>(line) else {
                return Ok(true);
            };
            if !entry.is_object() {
                return Ok(true);
            }
            parsed_lines.push(entry);
        }
        let objs: Vec<_> = parsed_lines.iter().filter_map(Value::as_object).collect();
        if record_has_torn(&objs) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn rollback_migration_with_warnings(
    paths: &MigrationPaths,
) -> Result<(PathBuf, Vec<String>), MigrationError> {
    let durable_floor = read_max_durable_revocation_floor(paths)?.unwrap_or(0);
    let has_torn_journal = detect_torn_journal(paths)?;
    let guard = crate::migration::MigrationGuardState {
        has_torn_journal,
        durable_revocation_floor: durable_floor,
        target_revocation_floor: durable_floor,
    };
    rollback_migration_guarded(paths, &guard)
}

/// Executes a `v2 -> v1` migration rollback guarded by explicit C05/#54 [`MigrationGuardState`]
/// checks (torn transaction journal and durable revocation floor).
pub fn rollback_migration_guarded(
    paths: &MigrationPaths,
    guard: &crate::migration::MigrationGuardState,
) -> Result<(PathBuf, Vec<String>), MigrationError> {
    if crate::persistence::is_read_only_preview() {
        return Err(MigrationError::Config(
            crate::ConfigError::ReadOnlyPreview.to_string(),
        ));
    }
    guard
        .validate_downgrade()
        .map_err(|e| MigrationError::DowngradeBlocked(e.to_string()))?;
    let _lock = MigrationLock::acquire_for(&paths.settings_path, &paths.backup_dir)?;
    let mut backups = list_backups_nofollow(&paths.backup_dir, BACKUP_PREFIX, BACKUP_SUFFIX)?;
    let latest = backups
        .pop()
        .ok_or_else(|| MigrationError::NoBackupFound(paths.backup_dir.clone()))?;
    let (bytes, _, mut val) =
        load_v1_json(&latest)?.ok_or_else(|| MigrationError::NoBackupFound(latest.clone()))?;
    if !val.is_object() {
        return Err(MigrationError::ExpectedJsonObject);
    }
    normalize_legacy_keyboard_brightness(&mut val, &mut Vec::new());
    let backup_settings: UccSettings =
        serde_json::from_value(val).map_err(|e| MigrationError::InvalidJson(e.to_string()))?;
    let sidecar_floor = read_max_durable_revocation_floor(paths)?.unwrap_or(0);
    let required_floor = guard.durable_revocation_floor.max(sidecar_floor);
    let target_floor = crate::migration::extract_settings_revocation_floor(&backup_settings)
        .unwrap_or(0)
        .min(guard.target_revocation_floor);
    if required_floor > 0 && target_floor < required_floor {
        return Err(MigrationError::DowngradeBlocked(format!(
            "backup revocation floor {target_floor} is below durable floor {required_floor}"
        )));
    }
    let effective_guard = crate::migration::MigrationGuardState {
        has_torn_journal: guard.has_torn_journal,
        durable_revocation_floor: required_floor,
        target_revocation_floor: target_floor,
    };
    effective_guard
        .validate_downgrade()
        .map_err(|e| MigrationError::DowngradeBlocked(e.to_string()))?;
    #[allow(clippy::disallowed_methods)] // UTC timestamp for rollback backup filename
    let stamp = format_utc_stamp(SystemTime::now());
    match read_bounded_nofollow_with_limit(&paths.settings_path, MAX_SETTINGS_BYTES) {
        Ok((cur, _)) => {
            let is_v2 = serde_json::from_slice::<Value>(&cur)
                .ok()
                .and_then(|v| v.get("schema_version").and_then(Value::as_u64))
                == Some(u64::from(SCHEMA_VERSION_V2));
            if is_v2 {
                write_unique_backup_nofollow(
                    &paths.backup_dir,
                    PRE_ROLLBACK_PREFIX,
                    &stamp,
                    BACKUP_SUFFIX,
                    &cur,
                )?;
            }
        }
        Err(crate::ConfigError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(MigrationError::Config(e.to_string())),
    }
    atomic_write_bytes_nofollow_unlocked(&paths.settings_path, &bytes, Some(0o600)).map_err(
        |source| MigrationError::Io {
            path: paths.settings_path.clone(),
            source,
        },
    )?;
    let line = format!(
        "[{stamp}] rollback restored={} -> {}",
        latest.display(),
        paths.settings_path.display()
    );
    let mut warnings = Vec::new();
    if let Err(err) = append_log(&paths.log_path, &line) {
        warnings.push(format!(
            "rollback committed but failed to write audit log: {err}"
        ));
    }
    Ok((latest, warnings))
}
