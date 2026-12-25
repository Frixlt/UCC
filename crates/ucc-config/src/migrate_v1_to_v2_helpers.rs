// SPDX-License-Identifier: GPL-3.0-or-later
//! Helper conversion routines for `migrate_v1_to_v2`.

use crate::migrate_v1_to_v2::{DownsampledCurveInfo, MigrationError, MigrationReport};
use crate::settings::UccSettings;
use serde_json::Value;
use std::collections::BTreeMap;
use ucc_core::fan::{FanPoint, PumpPoint};
use ucc_core::profile::UccProfile;
use ucc_core::schema_v2::{
    downsample_to_ec_16, DeviceMatchKey, DevicePolicyId, DevicePolicyV2, DeviceRuleKind,
    DeviceRuleV2, EcFanCurve16, FanBinding, FanCurvesV2, FanPointV2, FanPresetId, FanPresetV2,
    PowerSlot, ProfileId, ProfileV2, PumpPointV2, SafePumpVolt, SoftwareFanCurve,
    SoftwarePumpCurve, EC_FAN_CURVE_MAX_POINTS,
};

pub(crate) fn map_v1_state_key(raw: &str) -> Option<PowerSlot> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "power_ac" | "ac" => Some(PowerSlot::Ac),
        "power_type_c" | "power_typec" | "type_c" | "typec" => Some(PowerSlot::TypeC),
        "power_bat" | "bat" | "battery" => Some(PowerSlot::Battery),
        "power_wc" | "wc" | "water_cooler" => Some(PowerSlot::WaterCooler),
        _ => None,
    }
}

pub(crate) fn is_hp_ref(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "__ucc_default_performance__"
            | "__high_performance__"
            | "high_performance"
            | "high performance"
            | "performance"
    )
}

pub(crate) fn is_office_ref(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "__ucc_default_balanced__" | "__office__" | "office" | "balanced"
    )
}

pub(crate) fn normalize_v1_builtin_profile_id(
    raw: &str,
    profiles: &BTreeMap<ProfileId, ProfileV2>,
) -> ProfileId {
    let direct = ProfileId::new(raw);
    if profiles.contains_key(&direct) {
        return direct;
    }
    let mapped = match raw.trim().to_ascii_lowercase().as_str() {
        "__ucc_default_performance__" | "__high_performance__" => "performance",
        "__ucc_default_balanced__" | "__office__" => "balanced",
        "__ucc_default_quiet__" | "__quiet__" => "quiet",
        _ => return direct,
    };
    let candidate = ProfileId::new(mapped);
    if profiles.contains_key(&candidate) {
        candidate
    } else {
        direct
    }
}

fn to_v2_fan_pts(points: &[FanPoint], ctx: &str) -> Result<Vec<FanPointV2>, MigrationError> {
    points
        .iter()
        .map(|p| {
            let temp_c = u8::try_from(p.temp).map_err(|_| MigrationError::InvalidFanCurve {
                context: ctx.to_string(),
                reason: format!("temp {} out of 0..=115 range", p.temp),
            })?;
            let pt = FanPointV2::new(temp_c, p.speed);
            pt.validate()
                .map_err(|reason| MigrationError::InvalidFanCurve {
                    context: ctx.to_string(),
                    reason,
                })?;
            Ok(pt)
        })
        .collect()
}

fn convert_ec_curve(
    points: &[FanPoint],
    profile_id: &str,
    curve_kind: &str,
    report: &mut MigrationReport,
) -> Result<Option<EcFanCurve16>, MigrationError> {
    if points.is_empty() {
        return Ok(None);
    }
    let ctx = format!("{profile_id}.{curve_kind}");
    let v2_pts = to_v2_fan_pts(points, &ctx)?;
    if v2_pts.len() > EC_FAN_CURVE_MAX_POINTS {
        let orig = v2_pts.len();
        let ds =
            downsample_to_ec_16(&v2_pts).map_err(|reason| MigrationError::InvalidFanCurve {
                context: ctx.clone(),
                reason,
            })?;
        report.downsampled_curves.push(DownsampledCurveInfo {
            profile_id: profile_id.to_string(),
            curve_kind: curve_kind.to_string(),
            original_len: orig,
            new_len: ds.len(),
        });
        report.stats.curves_downsampled += 1;
        report.warnings.push(format!(
            "downsampled {ctx} from {orig} to {} points for EC RamFan 1.5",
            ds.len()
        ));
        Ok(Some(ds))
    } else {
        EcFanCurve16::try_new(v2_pts)
            .map(Some)
            .map_err(|reason| MigrationError::InvalidFanCurve {
                context: ctx,
                reason,
            })
    }
}

fn convert_wc_curves(
    fan_pts: &[FanPoint],
    pump_pts: &[PumpPoint],
    profile_id: &str,
    report: &mut MigrationReport,
) -> Result<(Option<SoftwareFanCurve>, Option<SoftwarePumpCurve>), MigrationError> {
    let wc_fan = if fan_pts.is_empty() {
        None
    } else {
        let ctx = format!("{profile_id}.tableWaterCoolerFan");
        let c = SoftwareFanCurve::try_new(to_v2_fan_pts(fan_pts, &ctx)?).map_err(|reason| {
            MigrationError::InvalidFanCurve {
                context: ctx,
                reason,
            }
        })?;
        if c.len() > EC_FAN_CURVE_MAX_POINTS {
            report.stats.wc_curves_preserved += 1;
        }
        Some(c)
    };
    let wc_pump = if pump_pts.is_empty() {
        None
    } else {
        let ctx = format!("{profile_id}.tablePump");
        let mut pts = Vec::with_capacity(pump_pts.len());
        for pt in pump_pts {
            let temp_c = u8::try_from(pt.temp).map_err(|_| MigrationError::InvalidFanCurve {
                context: ctx.clone(),
                reason: format!("pump temp {} out of 0..=115 range", pt.temp),
            })?;
            let voltage = match pt.speed {
                0 => SafePumpVolt::Off,
                1 => SafePumpVolt::V7,
                2 => SafePumpVolt::V8,
                3 => SafePumpVolt::V11,
                other => {
                    return Err(MigrationError::InvalidFanCurve {
                        context: ctx,
                        reason: format!("unsupported pump speed level {other}"),
                    });
                }
            };
            pts.push(PumpPointV2::new(temp_c, voltage));
        }
        let c =
            SoftwarePumpCurve::try_new(pts).map_err(|reason| MigrationError::InvalidFanCurve {
                context: ctx,
                reason,
            })?;
        if c.len() > EC_FAN_CURVE_MAX_POINTS {
            report.stats.wc_curves_preserved += 1;
        }
        Some(c)
    };
    Ok((wc_fan, wc_pump))
}

pub(crate) fn resolve_fan_binding(
    profile: &UccProfile,
    fan_presets: &BTreeMap<FanPresetId, FanPresetV2>,
    name_index: &BTreeMap<String, Vec<FanPresetId>>,
    report: &mut MigrationReport,
) -> Result<FanBinding, MigrationError> {
    let fan = &profile.fan;
    let raw_name = fan.fan_profile.trim();
    if !raw_name.is_empty() {
        let direct = FanPresetId::new(raw_name);
        if fan_presets.contains_key(&direct) {
            return Ok(FanBinding::Preset(direct));
        }
        if let Some(matches) = name_index.get(&raw_name.to_ascii_lowercase()) {
            if matches.len() > 1 {
                return Err(MigrationError::AmbiguousFanPresetName {
                    profile_id: profile.id.clone(),
                    name: raw_name.to_string(),
                    candidates: matches.iter().map(|id| id.0.clone()).collect(),
                });
            }
            if let Some(found) = matches.first() {
                report.resolved_conflicts.push(format!(
                    "profile '{}' fan_profile name '{raw_name}' resolved to preset id '{found}'",
                    profile.id
                ));
                report.stats.conflicts_resolved += 1;
                return Ok(FanBinding::Preset(found.clone()));
            }
        }
    }

    let cpu_opt = convert_ec_curve(&fan.table_cpu, &profile.id, "tableCPU", report)?;
    let gpu_opt = convert_ec_curve(&fan.table_gpu, &profile.id, "tableGPU", report)?;
    let (wc_fan, wc_pump) = convert_wc_curves(
        &fan.table_water_cooler_fan,
        &fan.table_pump,
        &profile.id,
        report,
    )?;

    if cpu_opt.is_some() || gpu_opt.is_some() || wc_fan.is_some() || wc_pump.is_some() {
        let cpu = cpu_opt
            .or_else(|| gpu_opt.clone())
            .unwrap_or_else(|| FanPresetV2::default_balanced().curves.cpu);
        let gpu = gpu_opt.unwrap_or_else(|| cpu.clone());
        return Ok(FanBinding::Inline(FanCurvesV2 {
            sync_cpu_gpu: fan.same_speed,
            cpu,
            gpu,
            wc_fan,
            wc_pump,
            wc_auto_control: fan.auto_control_wc,
            manual_speed_pct: fan.manual_fan_speed,
            fan_switch_speed: None,
        }));
    }
    report.warnings.push(format!(
        "profile '{}' referenced unknown fan_profile '{raw_name}'; defaulting to 'balanced'",
        profile.id
    ));
    if fan.manual_fan_speed.is_some() || !fan.auto_control_wc {
        let mut c = FanPresetV2::default_balanced().curves;
        (c.sync_cpu_gpu, c.wc_auto_control) = (fan.same_speed, fan.auto_control_wc);
        c.manual_speed_pct = fan.manual_fan_speed;
        return Ok(FanBinding::Inline(c));
    }
    Ok(FanBinding::Preset(FanPresetId::new("balanced")))
}

fn parse_fan_profile_json_object<'a>(
    id: &FanPresetId,
    raw: &'a Value,
) -> Result<std::borrow::Cow<'a, serde_json::Map<String, Value>>, MigrationError> {
    match raw {
        Value::Object(map) => Ok(std::borrow::Cow::Borrowed(map)),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(std::borrow::Cow::Owned(serde_json::Map::new()));
            }
            let parsed: Value =
                serde_json::from_str(trimmed).map_err(|e| MigrationError::InvalidFanCurve {
                    context: format!("{id}.json"),
                    reason: format!("malformed stringified custom fan profile JSON: {e}"),
                })?;
            match parsed {
                Value::Object(map) => Ok(std::borrow::Cow::Owned(map)),
                other => Err(MigrationError::InvalidFanCurve {
                    context: format!("{id}.json"),
                    reason: format!(
                        "expected JSON object in stringified custom fan profile, got {}",
                        other
                    ),
                }),
            }
        }
        Value::Null => Ok(std::borrow::Cow::Owned(serde_json::Map::new())),
        other => Err(MigrationError::InvalidFanCurve {
            context: format!("{id}.json"),
            reason: format!("expected JSON object or string for custom fan profile, got {other}"),
        }),
    }
}

pub(crate) fn migrate_fan_presets(
    v1: &UccSettings,
    report: &mut MigrationReport,
) -> Result<BTreeMap<FanPresetId, FanPresetV2>, MigrationError> {
    let mut presets: BTreeMap<_, _> = [
        FanPresetV2::default_quiet(),
        FanPresetV2::default_balanced(),
        FanPresetV2::default_performance(),
    ]
    .into_iter()
    .map(|p| (p.id.clone(), p))
    .collect();
    if let Some(custom) = &v1.custom_fan_profiles {
        for (key, entry) in custom {
            let raw_id = Some(entry.id.as_str()).filter(|s| !s.trim().is_empty());
            let id = FanPresetId::new(raw_id.unwrap_or(key));
            let name = Some(entry.name.as_str()).filter(|s| !s.trim().is_empty());
            let name = name.unwrap_or(&id.0).to_string();
            let obj = parse_fan_profile_json_object(&id, &entry.json)?;
            let pts = |k: &str| -> Result<Vec<FanPoint>, MigrationError> {
                obj.get(k).map_or_else(
                    || Ok(Vec::new()),
                    |v| {
                        serde_json::from_value(v.clone()).map_err(|e| {
                            MigrationError::InvalidFanCurve {
                                context: format!("{id}.{k}"),
                                reason: e.to_string(),
                            }
                        })
                    },
                )
            };
            let pump_pts = |k: &str| -> Result<Vec<PumpPoint>, MigrationError> {
                obj.get(k).map_or_else(
                    || Ok(Vec::new()),
                    |v| {
                        serde_json::from_value(v.clone()).map_err(|e| {
                            MigrationError::InvalidFanCurve {
                                context: format!("{id}.{k}"),
                                reason: e.to_string(),
                            }
                        })
                    },
                )
            };
            let cpu_opt = convert_ec_curve(&pts("tableCPU")?, &id.0, "tableCPU", report)?;
            let gpu_opt = convert_ec_curve(&pts("tableGPU")?, &id.0, "tableGPU", report)?;
            let (wc_fan, wc_pump) = convert_wc_curves(
                &pts("tableWaterCoolerFan")?,
                &pump_pts("tablePump")?,
                &id.0,
                report,
            )?;
            let manual_speed_pct = obj
                .get("manualFanSpeed")
                .and_then(Value::as_u64)
                .and_then(|v| u8::try_from(v).ok());
            let wc_auto_control = obj
                .get("autoControlWC")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let cpu = cpu_opt
                .or_else(|| gpu_opt.clone())
                .unwrap_or_else(|| FanPresetV2::default_balanced().curves.cpu);
            let gpu = gpu_opt.unwrap_or_else(|| cpu.clone());
            if presets.contains_key(&id) {
                report.warnings.push(format!(
                    "duplicate custom fan preset id '{id}' from key '{key}' overwrites earlier entry"
                ));
            }
            presets.insert(
                id.clone(),
                FanPresetV2 {
                    id,
                    name,
                    builtin: false,
                    curves: FanCurvesV2 {
                        sync_cpu_gpu: obj
                            .get("sameSpeed")
                            .and_then(Value::as_bool)
                            .unwrap_or(true),
                        cpu,
                        gpu,
                        wc_fan,
                        wc_pump,
                        wc_auto_control,
                        manual_speed_pct,
                        fan_switch_speed: None,
                    },
                },
            );
            report.stats.fan_presets_migrated += 1;
        }
    }
    Ok(presets)
}

#[rustfmt::skip]
fn trim_usb_hex4(s: &str) -> Option<String> { let t = s.trim().trim_start_matches("0x").trim_start_matches("0X"); (t.len() == 4 && t.bytes().all(|b| b.is_ascii_hexdigit())).then(|| t.to_string()) }
#[rustfmt::skip]
fn parse_usb_match_key(key: &str, obj: &serde_json::Map<String, Value>) -> Option<DeviceMatchKey> {
    let mut p = key.split(':');
    let raw = p.next().zip(p.next()).or_else(|| obj.get("vid").and_then(Value::as_str).zip(obj.get("pid").and_then(Value::as_str)))?;
    Some(DeviceMatchKey::UsbVidPid { vid: trim_usb_hex4(raw.0)?, pid: trim_usb_hex4(raw.1)? })
}

pub(crate) fn migrate_power_devices(
    v1: &UccSettings,
    profiles: &BTreeMap<ProfileId, ProfileV2>,
    report: &mut MigrationReport,
) -> BTreeMap<DevicePolicyId, DevicePolicyV2> {
    let mut rules = Vec::new();
    if let Some(pd) = v1.power_devices.as_ref().and_then(Value::as_object) {
        if let Some(cpu_obj) = pd.get("cpu").and_then(Value::as_object) {
            for (k, v) in cpu_obj {
                let conflict = profiles.values().find_map(|p| match k.as_str() {
                    "governor" => p
                        .cpu
                        .governor
                        .as_deref()
                        .filter(|g| Some(*g) != v.as_str())
                        .map(|g| format!("profile '{}' governor='{g}'", p.id)),
                    "epp" | "energyPerformancePreference" => p
                        .cpu
                        .epp
                        .as_deref()
                        .filter(|e| Some(*e) != v.as_str())
                        .map(|e| format!("profile '{}' epp='{e}'", p.id)),
                    "noTurbo" => p
                        .cpu
                        .turbo_enabled
                        .zip(v.as_bool())
                        .filter(|(t, nt)| *t == *nt)
                        .map(|(t, _)| format!("profile '{}' turbo_enabled={t}", p.id)),
                    _ => None,
                });
                let msg = conflict
                    .map(|c| format!("powerDevices.cpu.{k}={v} overridden by {c}"))
                    .unwrap_or_else(|| {
                        format!(
                            "dropped legacy powerDevices.cpu.{k}={v}; CPU lives only in ProfileV2.cpu"
                        )
                    });
                report.resolved_conflicts.push(msg);
                report.stats.conflicts_resolved += 1;
            }
        }
        if let Some(arr) = pd.get("devices").and_then(Value::as_array) {
            for (idx, obj) in arr
                .iter()
                .enumerate()
                .filter_map(|(i, v)| Some((i, v.as_object()?)))
            {
                let key_str = obj
                    .get("id")
                    .or_else(|| obj.get("bdf"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if key_str.is_empty() {
                    continue;
                }
                let (kind, match_key) = match obj.get("kind").and_then(Value::as_str) {
                    Some("usb") => match parse_usb_match_key(key_str, obj) {
                        Some(mk) => (DeviceRuleKind::UsbAutosuspend, mk),
                        None => {
                            report
                                .warnings
                                .push(format!("skipped invalid USB power rule '{key_str}'"));
                            continue;
                        }
                    },
                    Some("wifi") => (
                        DeviceRuleKind::WifiPowersave,
                        DeviceMatchKey::InterfaceName(key_str.to_string()),
                    ),
                    Some("service") => (
                        DeviceRuleKind::ServiceState,
                        DeviceMatchKey::UnitName(key_str.to_string()),
                    ),
                    _ => (
                        DeviceRuleKind::PciRuntimePm,
                        DeviceMatchKey::PciBdf(key_str.to_string()),
                    ),
                };
                rules.push(DeviceRuleV2 {
                    id: format!("migrated-{idx}"),
                    kind,
                    match_key,
                    enabled: obj.get("enabled").and_then(Value::as_bool).unwrap_or(true),
                    description: None,
                });
            }
        }
    }
    report.stats.device_rules_migrated = rules.len();
    let default_id = DevicePolicyId::new("default");
    BTreeMap::from([(
        default_id.clone(),
        DevicePolicyV2 {
            id: default_id,
            name: "Default".to_string(),
            rules,
        },
    )])
}

pub(crate) use crate::legacy_kb::normalize_legacy_keyboard_brightness;

pub(crate) fn check_depth(raw: &str) -> Result<(), MigrationError> {
    ucc_contracts::check_json_depth(raw, ucc_contracts::MAX_ACTION_JSON_DEPTH)
        .map_err(|e| MigrationError::InvalidJson(e.message))
}

pub(crate) fn apply_battery_default_fix(
    state_map: &mut BTreeMap<PowerSlot, ProfileId>,
    profiles: &BTreeMap<ProfileId, ProfileV2>,
    report: &mut MigrationReport,
) {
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
}
