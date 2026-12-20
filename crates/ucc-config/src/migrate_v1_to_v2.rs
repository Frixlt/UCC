// SPDX-License-Identifier: GPL-3.0-or-later
//! One-shot, fail-closed `v1.2 → v2.0` (`Schema v2`) configuration migration engine.

use crate::migrate_v1_to_v2_helpers::{
    format_utc_stamp, is_hp_ref, is_office_ref, map_v1_state_key, migrate_fan_presets,
    migrate_power_devices, normalize_v1_builtin_profile_id, resolve_fan_binding,
};
use crate::persistence::{atomic_write_bytes_nofollow, read_bounded_nofollow_with_limit};
use crate::settings::UccSettings;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use thiserror::Error;
use ucc_core::schema_v2::{
    ChargingConfigV2, ConfigV2, CpuPolicyV2, DevicePolicyId, DisplayPolicyV2, FanPresetId,
    GpuPolicyV2, HardwareConfigV2, HotkeyConfigV2, LidCloseAction, LidPolicyV2, PowerRoutingV2,
    PowerSlot, ProfileId, ProfileKeyboardV2, ProfileV2, TccTargetV2, TypeCPowerPriority,
    UiPreferencesV2, SCHEMA_VERSION_V2,
};

const MAX_SETTINGS_BYTES: usize = 16 * 1024 * 1024;
const BACKUP_PREFIX: &str = "settings.v1.backup-";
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
                    enabled_cores: p
                        .cpu
                        .enabled_cores
                        .as_ref()
                        .map(|v| v.iter().filter_map(|&c| u16::try_from(c).ok()).collect()),
                    tcc: p
                        .cpu
                        .max_temp_c
                        .filter(|t| (80..=120).contains(t))
                        .map(TccTargetV2::AmdDirectC),
                },
                gpu: GpuPolicyV2 {
                    ctgp_offset_w: p.nvidia_ctgp_offset.and_then(|v| i16::try_from(v).ok()),
                    dynamic_boost_w: p.nvidia_dynamic_boost_w.map(u16::from),
                },
                fan,
                display: DisplayPolicyV2 {
                    brightness_pct: p
                        .display
                        .use_brightness
                        .then(|| p.display.brightness.clamp(0, 100) as u8),
                    refresh_rate_hz: p
                        .display
                        .use_ref_rate
                        .then(|| u16::try_from(p.display.refresh_rate).ok())
                        .flatten(),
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
    if let (Some(bat_pid), Some(quiet)) = (
        state_map.get(&PowerSlot::Battery),
        profiles
            .keys()
            .find(|id| matches!(id.0.as_str(), "__quiet__" | "quiet"))
            .cloned(),
    ) {
        let is_untouched = is_hp_ref(&bat_pid.0)
            && profiles.get(bat_pid).is_some_and(|p| p.builtin)
            && state_map
                .get(&PowerSlot::Ac)
                .is_none_or(|p| is_hp_ref(&p.0))
            && state_map
                .get(&PowerSlot::TypeC)
                .is_none_or(|p| is_office_ref(&p.0))
            && state_map
                .get(&PowerSlot::WaterCooler)
                .is_none_or(|p| is_hp_ref(&p.0));
        if is_untouched {
            let old = bat_pid.0.clone();
            state_map.insert(PowerSlot::Battery, quiet.clone());
            report.stats.battery_default_fixed = true;
            report.resolved_conflicts.push(format!(
                "auto-fixed v1.2 default bug: power_bat '{old}' -> '{quiet}'"
            ));
            report.stats.conflicts_resolved += 1;
        }
    }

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
                _ => None,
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

fn append_log(log_path: &Path, line: &str) -> Result<(), MigrationError> {
    if let Some(parent) = log_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|source| MigrationError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .map_err(|source| MigrationError::Io {
            path: log_path.to_path_buf(),
            source,
        })?;
    writeln!(f, "{line}").map_err(|source| MigrationError::Io {
        path: log_path.to_path_buf(),
        source,
    })
}

pub fn run_auto_migration(
    paths: &MigrationPaths,
    dry_run: bool,
) -> Result<MigrationOutcome, MigrationError> {
    let (bytes, _) = read_bounded_nofollow_with_limit(&paths.settings_path, MAX_SETTINGS_BYTES)
        .map_err(|e| MigrationError::Config(e.to_string()))?;
    let raw =
        std::str::from_utf8(&bytes).map_err(|e| MigrationError::InvalidJson(e.to_string()))?;
    let parsed: Value =
        serde_json::from_str(raw).map_err(|e| MigrationError::InvalidJson(e.to_string()))?;
    if parsed
        .as_object()
        .and_then(|o| o.get("schema_version"))
        .and_then(Value::as_u64)
        == Some(u64::from(SCHEMA_VERSION_V2))
    {
        return Ok(MigrationOutcome::AlreadyV2);
    }
    let output = migrate_v1_json_to_v2(raw)?;
    if dry_run {
        return Ok(MigrationOutcome::DryRun(output.report));
    }
    let stamp = format_utc_stamp(SystemTime::now());
    let backup_path = paths
        .backup_dir
        .join(format!("{BACKUP_PREFIX}{stamp}{BACKUP_SUFFIX}"));
    atomic_write_bytes_nofollow(&backup_path, &bytes, Some(0o600)).map_err(|source| {
        MigrationError::Io {
            path: backup_path.clone(),
            source,
        }
    })?;
    let v2_bytes = serde_json::to_vec_pretty(&output.config)
        .map_err(|e| MigrationError::InvalidJson(e.to_string()))?;
    atomic_write_bytes_nofollow(&paths.settings_path, &v2_bytes, Some(0o600)).map_err(
        |source| MigrationError::Io {
            path: paths.settings_path.clone(),
            source,
        },
    )?;
    append_log(
        &paths.log_path,
        &format!(
            "[{stamp}] migrated {} -> backup={} report={}",
            paths.settings_path.display(),
            backup_path.display(),
            serde_json::to_string(&output.report).unwrap_or_default()
        ),
    )?;
    Ok(MigrationOutcome::Migrated {
        backup_path,
        report: output.report,
    })
}

pub fn rollback_migration(paths: &MigrationPaths) -> Result<PathBuf, MigrationError> {
    let mut backups: Vec<PathBuf> = fs::read_dir(&paths.backup_dir)
        .map_err(|source| MigrationError::Io {
            path: paths.backup_dir.clone(),
            source,
        })?
        .filter_map(|e| e.ok().map(|d| d.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(BACKUP_PREFIX) && n.ends_with(BACKUP_SUFFIX))
        })
        .collect();
    backups.sort();
    let latest = backups
        .pop()
        .ok_or_else(|| MigrationError::NoBackupFound(paths.backup_dir.clone()))?;
    let (bytes, _) = read_bounded_nofollow_with_limit(&latest, MAX_SETTINGS_BYTES)
        .map_err(|e| MigrationError::Config(e.to_string()))?;
    if !serde_json::from_slice::<Value>(&bytes)
        .map_err(|e| MigrationError::InvalidJson(e.to_string()))?
        .is_object()
    {
        return Err(MigrationError::ExpectedJsonObject);
    }
    atomic_write_bytes_nofollow(&paths.settings_path, &bytes, Some(0o600)).map_err(|source| {
        MigrationError::Io {
            path: paths.settings_path.clone(),
            source,
        }
    })?;
    append_log(
        &paths.log_path,
        &format!(
            "[{}] rollback restored={} -> {}",
            format_utc_stamp(SystemTime::now()),
            latest.display(),
            paths.settings_path.display()
        ),
    )?;
    Ok(latest)
}
