// SPDX-License-Identifier: GPL-3.0-or-later
//! One-shot, fail-closed `v1.2 → v2.0` (`Schema v2`) configuration migration engine.

use crate::migrate_v1_to_v2_helpers::{
    apply_battery_default_fix, check_depth, format_utc_stamp, map_v1_state_key,
    migrate_fan_presets, migrate_power_devices, normalize_v1_builtin_profile_id,
    resolve_fan_binding,
};
use crate::migrate_v1_to_v2_io::{
    append_log, list_backups_nofollow, write_unique_backup_nofollow, MigrationLock,
};
use crate::persistence::{
    atomic_write_bytes_nofollow, read_bounded_nofollow_with_limit, MAX_CONFIG_FILE_BYTES,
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
        Self {
            settings_path: PathBuf::from("/etc/ucc/settings"),
            backup_dir: PathBuf::from("/etc/ucc"),
            log_path: PathBuf::from("/var/lib/ucc/migration-1.3.log"),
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
    let val: Value =
        serde_json::from_str(v1_json).map_err(|e| MigrationError::InvalidJson(e.to_string()))?;
    let obj = val.as_object().ok_or(MigrationError::ExpectedJsonObject)?;
    if let Some(ver) = obj.get("schema_version").and_then(Value::as_u64) {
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
    let v1: UccSettings =
        serde_json::from_value(val).map_err(|e| MigrationError::InvalidJson(e.to_string()))?;
    let mut report = MigrationReport {
        from_version,
        to_version: SCHEMA_VERSION_V2,
        ..Default::default()
    };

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
        let id = ProfileId::new(if p.id.trim().is_empty() { key } else { &p.id });
        if profiles.contains_key(&id) {
            report.warnings.push(format!(
                "duplicate profile id '{id}' from key '{key}' overwrites earlier entry"
            ));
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
                .filter_map(|&c| match u16::try_from(c) {
                    Ok(core) => Some(core),
                    Err(_) => {
                        report.warnings.push(format!(
                            "profile '{id}' dropped out-of-range enabled_cores entry {c}"
                        ));
                        None
                    }
                })
                .collect()
        });
        let tcc = match p.cpu.max_temp_c {
            Some(t) if (80..=120).contains(&t) => Some(TccTargetV2::AmdDirectC(t)),
            Some(t) => {
                report.warnings.push(format!(
                    "profile '{id}' dropped cpu.max_temp_c={t} outside 80..=120"
                ));
                None
            }
            None => None,
        };
        let brightness_pct = p.display.use_brightness.then(|| {
            let clamped = p.display.brightness.clamp(0, 100);
            if clamped != p.display.brightness {
                report.warnings.push(format!(
                    "profile '{id}' clamped display.brightness {} -> {clamped}",
                    p.display.brightness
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
        let refresh_rate_hz = p
            .display
            .use_ref_rate
            .then(|| {
                u16::try_from(p.display.refresh_rate).ok().or_else(|| {
                    report.warnings.push(format!(
                        "profile '{id}' dropped out-of-range display.refresh_rate={}",
                        p.display.refresh_rate
                    ));
                    None
                })
            })
            .flatten();
        profiles.insert(
            id.clone(),
            ProfileV2 {
                id,
                name: if p.name.trim().is_empty() {
                    key.clone()
                } else {
                    p.name.clone()
                },
                description: (!p.description.trim().is_empty()).then(|| p.description.clone()),
                builtin: key.starts_with("__"),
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
                    brightness_pct,
                    refresh_rate_hz,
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
                "charging" => Some(TypeCPowerPriority::Charging),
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
    let _lock = if dry_run {
        None
    } else {
        Some(MigrationLock::acquire(&paths.backup_dir)?)
    };
    let (bytes, _) =
        match read_bounded_nofollow_with_limit(&paths.settings_path, MAX_SETTINGS_BYTES) {
            Ok(res) => res,
            Err(crate::error::ConfigError::Io(ref e))
                if e.kind() == std::io::ErrorKind::NotFound =>
            {
                return Ok(MigrationOutcome::SkippedMissing);
            }
            Err(e) => return Err(MigrationError::Config(e.to_string())),
        };
    let raw =
        std::str::from_utf8(&bytes).map_err(|e| MigrationError::InvalidJson(e.to_string()))?;
    check_depth(raw)?;
    let parsed: Value =
        serde_json::from_str(raw).map_err(|e| MigrationError::InvalidJson(e.to_string()))?;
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
    let mut output = migrate_v1_json_to_v2(raw)?;
    if dry_run {
        return Ok(MigrationOutcome::DryRun(output.report));
    }
    let stamp = format_utc_stamp(SystemTime::now());
    let backup_path = write_unique_backup_nofollow(
        &paths.backup_dir,
        BACKUP_PREFIX,
        &stamp,
        BACKUP_SUFFIX,
        &bytes,
    )?;
    let v2_bytes = serde_json::to_vec_pretty(&output.config)
        .map_err(|e| MigrationError::InvalidJson(e.to_string()))?;
    atomic_write_bytes_nofollow(&paths.settings_path, &v2_bytes, Some(0o600)).map_err(
        |source| MigrationError::Io {
            path: paths.settings_path.clone(),
            source,
        },
    )?;
    let line = format!(
        "[{stamp}] migrated {} -> backup={} report={}",
        paths.settings_path.display(),
        backup_path.display(),
        serde_json::to_string(&output.report).unwrap_or_default()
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
    let _lock = MigrationLock::acquire(&paths.backup_dir)?;
    let mut backups = list_backups_nofollow(&paths.backup_dir, BACKUP_PREFIX, BACKUP_SUFFIX)?;
    let latest = backups
        .pop()
        .ok_or_else(|| MigrationError::NoBackupFound(paths.backup_dir.clone()))?;
    let (bytes, _) = read_bounded_nofollow_with_limit(&latest, MAX_SETTINGS_BYTES)
        .map_err(|e| MigrationError::Config(e.to_string()))?;
    let raw =
        std::str::from_utf8(&bytes).map_err(|e| MigrationError::InvalidJson(e.to_string()))?;
    check_depth(raw)?;
    let j = |e: serde_json::Error| MigrationError::InvalidJson(e.to_string());
    let val: Value = serde_json::from_str(raw).map_err(j)?;
    if !val.is_object() {
        return Err(MigrationError::ExpectedJsonObject);
    }
    let _: UccSettings = serde_json::from_value(val).map_err(j)?;
    let stamp = format_utc_stamp(SystemTime::now());
    match read_bounded_nofollow_with_limit(&paths.settings_path, MAX_SETTINGS_BYTES) {
        Ok((cur_bytes, _)) => {
            write_unique_backup_nofollow(
                &paths.backup_dir,
                PRE_ROLLBACK_PREFIX,
                &stamp,
                BACKUP_SUFFIX,
                &cur_bytes,
            )?;
        }
        Err(crate::ConfigError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(MigrationError::Config(e.to_string())),
    }
    atomic_write_bytes_nofollow(&paths.settings_path, &bytes, Some(0o600)).map_err(|source| {
        MigrationError::Io {
            path: paths.settings_path.clone(),
            source,
        }
    })?;
    let line = format!(
        "[{stamp}] rollback restored={} -> {}",
        latest.display(),
        paths.settings_path.display()
    );
    if let Err(err) = append_log(&paths.log_path, &line) {
        tracing::warn!("rollback committed but failed to write audit log: {err}");
    }
    Ok(latest)
}
