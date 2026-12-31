// SPDX-License-Identifier: GPL-3.0-or-later

//! Fan profiles, failsafe fan ticks, water cooler protocol & BlueZ GATT loop (`ISSUE-01`, `ISSUE-02`, `ISSUE-24`).

use super::{DbusSignalEvent, LiveUccdBackend};
use serde::Deserialize;
use serde_json::Value;
#[cfg(any(unix, test))]
use std::collections::VecDeque;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
#[cfg(any(unix, test))]
use std::time::Duration;
use std::time::Instant;
use tokio::sync::watch;
use tracing::{debug, warn};
use ucc_core::{FanCurve, FanPoint, FanProfile, PumpPoint, TemporaryFanCurves, UccProfile};
use ucc_hardware::cooler::{FanTarget, PumpTarget, PumpVoltage, RgbState};
#[cfg(unix)]
use ucc_hardware::{BluezCoolerClient, BluezGattSession, CoolerState};
use ucc_hardware::{CoolerMode, FanTickSnapshot, MockBleTransport, SavedCoolerIdentity};

#[cfg(not(windows))]
pub(super) const AQUARIS_CONFIG_PATH: &str = "/etc/ucc/aquaris.json";

pub(super) fn default_aquaris_config_path() -> std::path::PathBuf {
    #[cfg(windows)]
    {
        ucc_config::resolve_platform_paths(ucc_config::PathPlatform::host(), |k| {
            std::env::var(k).ok()
        })
        .system_config_dir
        .join("aquaris.json")
    }
    #[cfg(not(windows))]
    {
        std::path::PathBuf::from(AQUARIS_CONFIG_PATH)
    }
}
use super::MAX_CUSTOM_PROFILES as MAX_CUSTOM_FAN_PROFILES;
#[cfg(unix)]
const WC_CONNECT_DEBOUNCE: Duration = Duration::from_secs(3);
#[cfg(unix)]
const WC_DISCONNECT_DEBOUNCE: Duration = Duration::from_secs(10);
#[cfg(unix)]
const BLE_DISCOVER_CONNECT_TIMEOUT: Duration = Duration::from_secs(45);
#[cfg(unix)]
const BLE_CONN_CHECK_INTERVAL: Duration = Duration::from_secs(3);

fn round_point_array_coords(points: &mut [Value]) -> bool {
    for pt in points.iter_mut() {
        let Some(pt_obj) = pt.as_object_mut() else {
            return false;
        };
        if !pt_obj
            .keys()
            .all(|k| matches!(k.as_str(), "temp" | "speed"))
        {
            return false;
        }
        for coord in ["temp", "speed"] {
            if let Some(val) = pt_obj.get(coord) {
                if val.as_i64().is_none() {
                    let Some(f) = val.as_f64().filter(|f| f.is_finite()) else {
                        return false;
                    };
                    pt_obj.insert(coord.to_string(), Value::from(f.round() as i64));
                }
            }
        }
    }
    true
}

fn parse_custom_fan_profile_only(id: &str, outer_name: &str, raw: &Value) -> Option<FanProfile> {
    const ALLOWED_KEYS: &[&str] = &[
        "id",
        "name",
        "tableCPU",
        "cpu",
        "tableGPU",
        "gpu",
        "tableWaterCoolerFan",
        "waterCoolerFan",
        "tablePump",
        "pump",
        "manualPumpVoltage",
        "manualFanSpeed",
    ];
    let owned_parsed;
    let raw_obj = match raw {
        Value::Object(map) => map,
        Value::String(raw_str) => {
            owned_parsed = serde_json::from_str::<Value>(raw_str).ok()?;
            owned_parsed.as_object()?
        }
        _ => return None,
    };
    let id_trimmed = id.trim();
    if id_trimmed.is_empty()
        || !ucc_dbus::is_valid_profile_label(id_trimmed)
        || id.chars().any(char::is_control)
        || !ucc_dbus::is_valid_profile_label(outer_name.trim())
        || outer_name.chars().any(char::is_control)
    {
        return None;
    }
    if !raw_obj.keys().all(|k| ALLOWED_KEYS.contains(&k.as_str())) {
        return None;
    }
    if let Some(raw_voltage) = raw_obj.get("manualPumpVoltage") {
        if !raw_voltage.is_null() {
            let voltage = raw_voltage.as_i64()?;
            if !matches!(voltage, -1 | 0 | 2 | 3 | 4) {
                return None;
            }
        }
    }
    if let Some(raw_speed) = raw_obj.get("manualFanSpeed") {
        if !raw_speed.is_null() {
            let speed = raw_speed.as_i64()?;
            if speed != -1 && !(0..=100).contains(&speed) {
                return None;
            }
        }
    }
    let mut obj = raw_obj.clone();
    if obj
        .get("id")
        .and_then(|v| v.as_str())
        .is_none_or(|s| s.trim().is_empty())
    {
        obj.insert("id".to_string(), Value::String(id.to_string()));
    }
    let resolved_name = obj
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            let trimmed = outer_name.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        })
        .unwrap_or_else(|| id.to_string());
    if resolved_name.len() > 128 || resolved_name.chars().any(char::is_control) {
        return None;
    }
    obj.insert("name".to_string(), Value::String(resolved_name.clone()));

    for (target, alias) in [
        ("tableCPU", "cpu"),
        ("tableGPU", "gpu"),
        ("tableWaterCoolerFan", "waterCoolerFan"),
        ("tablePump", "pump"),
    ] {
        if !obj.contains_key(target) {
            if let Some(v) = obj.get(alias).cloned() {
                obj.insert(target.to_string(), v);
            }
        }
        if let Some(Value::Array(points)) = obj.get_mut(target) {
            if !round_point_array_coords(points) {
                return None;
            }
        }
    }

    let mut fp = serde_json::from_value::<FanProfile>(Value::Object(obj)).ok()?;
    if fp.validate().is_err() {
        return None;
    }
    fp.id = id.to_string();
    fp.name = resolved_name;
    Some(fp)
}

pub(super) fn normalize_and_parse_custom_fan_profile(
    id: &str,
    outer_name: &str,
    raw: &Value,
) -> Option<(FanProfile, Value)> {
    let fp = parse_custom_fan_profile_only(id, outer_name, raw)?;
    let canonical_val = serde_json::to_value(&fp).ok()?;
    Some((fp, canonical_val))
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ApplyFanProfilesDto {
    #[serde(default, alias = "tableCPU")]
    pub(super) cpu: Option<Vec<FanPoint>>,
    #[serde(default, alias = "tableGPU")]
    pub(super) gpu: Option<Vec<FanPoint>>,
    #[serde(default, alias = "tableWaterCoolerFan")]
    pub(super) water_cooler_fan: Option<Vec<FanPoint>>,
    #[serde(default, alias = "tablePump")]
    pub(super) pump: Option<Vec<PumpPoint>>,
    #[serde(default, alias = "name")]
    pub(super) fan_profile_id: Option<String>,
}

pub(super) fn builtin_fan_profiles_cached() -> &'static [FanProfile] {
    static BUILTINS: OnceLock<Vec<FanProfile>> = OnceLock::new();
    BUILTINS.get_or_init(build_builtin_fan_profiles)
}

pub(super) fn builtin_fan_profiles() -> Vec<FanProfile> {
    builtin_fan_profiles_cached().to_vec()
}

fn build_builtin_fan_profiles() -> Vec<FanProfile> {
    let pts = |pairs: &[(i32, u8)]| -> Vec<FanPoint> {
        pairs.iter().map(|&(t, s)| FanPoint::new(t, s)).collect()
    };
    let pump_pts = |pairs: &[(i32, u8)]| -> Vec<PumpPoint> {
        pairs
            .iter()
            .map(|&(t, s)| PumpPoint { temp: t, speed: s })
            .collect()
    };
    let default_pump = || pump_pts(&[(35, 1), (50, 2), (65, 3)]);

    vec![
        FanProfile {
            id: "fan-silent".to_string(),
            name: "Silent [Built-in]".to_string(),
            table_cpu: pts(&[
                (20, 0),
                (25, 0),
                (30, 0),
                (35, 0),
                (40, 0),
                (45, 0),
                (50, 0),
                (55, 0),
                (60, 0),
                (65, 20),
                (70, 28),
                (75, 40),
                (80, 53),
                (85, 65),
                (90, 83),
                (95, 96),
                (100, 100),
            ]),
            table_gpu: pts(&[
                (20, 0),
                (25, 0),
                (30, 0),
                (35, 0),
                (40, 0),
                (45, 0),
                (50, 0),
                (55, 0),
                (60, 10),
                (65, 24),
                (70, 34),
                (75, 46),
                (80, 58),
                (85, 70),
                (90, 91),
                (95, 95),
                (100, 100),
            ]),
            table_pump: default_pump(),
            table_water_cooler_fan: pts(&[
                (20, 0),
                (25, 0),
                (30, 0),
                (35, 0),
                (40, 0),
                (45, 0),
                (50, 0),
                (55, 0),
                (60, 5),
                (65, 22),
                (70, 31),
                (75, 43),
                (80, 56),
                (85, 68),
                (90, 87),
                (95, 96),
                (100, 100),
            ]),
        },
        FanProfile {
            id: "fan-quiet".to_string(),
            name: "Quiet [Built-in]".to_string(),
            table_cpu: pts(&[
                (20, 0),
                (25, 0),
                (30, 0),
                (35, 0),
                (40, 0),
                (45, 0),
                (50, 0),
                (55, 10),
                (60, 20),
                (65, 24),
                (70, 33),
                (75, 46),
                (80, 55),
                (85, 68),
                (90, 85),
                (95, 96),
                (100, 100),
            ]),
            table_gpu: pts(&[
                (20, 0),
                (25, 0),
                (30, 0),
                (35, 0),
                (40, 0),
                (45, 0),
                (50, 0),
                (55, 10),
                (60, 20),
                (65, 26),
                (70, 35),
                (75, 46),
                (80, 55),
                (85, 68),
                (90, 90),
                (95, 95),
                (100, 100),
            ]),
            table_pump: default_pump(),
            table_water_cooler_fan: pts(&[
                (20, 0),
                (25, 0),
                (30, 0),
                (35, 0),
                (40, 0),
                (45, 0),
                (50, 0),
                (55, 10),
                (60, 20),
                (65, 25),
                (70, 34),
                (75, 46),
                (80, 55),
                (85, 68),
                (90, 88),
                (95, 96),
                (100, 100),
            ]),
        },
        FanProfile {
            id: "fan-balanced".to_string(),
            name: "Balanced [Built-in]".to_string(),
            table_cpu: pts(&[
                (20, 0),
                (25, 0),
                (30, 0),
                (35, 0),
                (40, 0),
                (45, 0),
                (50, 17),
                (55, 25),
                (60, 31),
                (65, 38),
                (70, 50),
                (75, 55),
                (80, 65),
                (85, 78),
                (90, 88),
                (95, 96),
                (100, 100),
            ]),
            table_gpu: pts(&[
                (20, 0),
                (25, 0),
                (30, 0),
                (35, 0),
                (40, 0),
                (45, 0),
                (50, 17),
                (55, 25),
                (60, 31),
                (65, 38),
                (70, 50),
                (75, 55),
                (80, 65),
                (85, 78),
                (90, 90),
                (95, 95),
                (100, 100),
            ]),
            table_pump: default_pump(),
            table_water_cooler_fan: pts(&[
                (20, 0),
                (25, 0),
                (30, 0),
                (35, 0),
                (40, 0),
                (45, 0),
                (50, 17),
                (55, 25),
                (60, 31),
                (65, 38),
                (70, 50),
                (75, 55),
                (80, 65),
                (85, 78),
                (90, 89),
                (95, 96),
                (100, 100),
            ]),
        },
        FanProfile {
            id: "fan-cool".to_string(),
            name: "Cool [Built-in]".to_string(),
            table_cpu: pts(&[
                (20, 0),
                (25, 0),
                (30, 0),
                (35, 0),
                (40, 3),
                (45, 20),
                (50, 25),
                (55, 29),
                (60, 35),
                (65, 43),
                (70, 50),
                (75, 58),
                (80, 72),
                (85, 85),
                (90, 93),
                (95, 96),
                (100, 100),
            ]),
            table_gpu: pts(&[
                (20, 0),
                (25, 0),
                (30, 0),
                (35, 0),
                (40, 5),
                (45, 26),
                (50, 31),
                (55, 36),
                (60, 41),
                (65, 46),
                (70, 52),
                (75, 62),
                (80, 71),
                (85, 79),
                (90, 97),
                (95, 100),
                (100, 100),
            ]),
            table_pump: default_pump(),
            table_water_cooler_fan: pts(&[
                (20, 0),
                (25, 0),
                (30, 0),
                (35, 0),
                (40, 4),
                (45, 23),
                (50, 28),
                (55, 33),
                (60, 38),
                (65, 45),
                (70, 51),
                (75, 60),
                (80, 72),
                (85, 82),
                (90, 95),
                (95, 98),
                (100, 100),
            ]),
        },
        FanProfile {
            id: "fan-freezy".to_string(),
            name: "Freezy [Built-in]".to_string(),
            table_cpu: pts(&[
                (20, 20),
                (25, 20),
                (30, 21),
                (35, 23),
                (40, 26),
                (45, 30),
                (50, 40),
                (55, 40),
                (60, 45),
                (65, 50),
                (70, 55),
                (75, 60),
                (80, 73),
                (85, 85),
                (90, 91),
                (95, 96),
                (100, 100),
            ]),
            table_gpu: pts(&[
                (20, 25),
                (25, 25),
                (30, 25),
                (35, 25),
                (40, 30),
                (45, 35),
                (50, 40),
                (55, 45),
                (60, 50),
                (65, 60),
                (70, 65),
                (75, 70),
                (80, 75),
                (85, 85),
                (90, 95),
                (95, 98),
                (100, 100),
            ]),
            table_pump: default_pump(),
            table_water_cooler_fan: pts(&[
                (20, 23),
                (25, 23),
                (30, 23),
                (35, 24),
                (40, 28),
                (45, 33),
                (50, 40),
                (55, 43),
                (60, 48),
                (65, 55),
                (70, 60),
                (75, 65),
                (80, 74),
                (85, 85),
                (90, 93),
                (95, 97),
                (100, 100),
            ]),
        },
    ]
}

pub(super) fn default_custom_fan_profiles() -> BTreeMap<String, FanProfile> {
    let mut map = BTreeMap::new();
    for fp in builtin_fan_profiles() {
        map.insert(fp.id.clone(), fp);
    }
    map
}

/// Builds a serializable catalog of built-in fan profiles matching UCC defaults.
pub fn build_default_custom_fan_catalog() -> BTreeMap<String, FanProfile> {
    default_custom_fan_profiles()
}

/// Persisted aquaris.json device identity and last known RGB LED state (`M5.9`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedCoolerConfig {
    pub identity: Option<SavedCoolerIdentity>,
    pub led_rgb: Option<(u8, u8, u8, RgbState)>,
}

fn rgb_state_from_mode(mode_val: i32) -> Option<RgbState> {
    match mode_val {
        0 => Some(RgbState::Static),
        1 => Some(RgbState::Breathe),
        2 => Some(RgbState::Colorful),
        3 => Some(RgbState::BreatheColor),
        _ => None,
    }
}

/// Applies persisted `waterCoolerLed` preference from `settings.json` onto [`CoolerController`].
pub(super) fn apply_saved_wc_led_preference(
    cooler: &mut ucc_hardware::CoolerController,
    val: &Value,
) {
    let Some(obj) = val.as_object() else {
        return;
    };
    if obj.get("off").and_then(Value::as_bool) == Some(true) {
        let _ = cooler.turn_off_led();
        return;
    }
    let parse_channel = |key: &str| -> Option<u8> {
        let v = obj.get(key)?.as_i64()?;
        u8::try_from(v).ok()
    };
    if let (Some(r), Some(g), Some(b), Some(state)) = (
        parse_channel("red"),
        parse_channel("green"),
        parse_channel("blue"),
        obj.get("ledMode")
            .and_then(Value::as_i64)
            .and_then(|mode| i32::try_from(mode).ok())
            .and_then(rgb_state_from_mode),
    ) {
        cooler.seed_desired_rgb_if_unset(r, g, b, state);
    }
}

/// Parses device identity and optional saved LED RGB settings from `aquaris.json` (`M5.9`).
pub fn load_saved_cooler_config(path: &Path) -> Option<SavedCoolerConfig> {
    use std::io::Read;
    const MAX_AQUARIS_CONFIG_BYTES: u64 = 64 * 1024;
    #[cfg(windows)]
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty()
            && crate::sleep_state::verify_windows_ancestors_no_reparse(parent).is_err()
        {
            return None;
        }
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(
            (nix::fcntl::OFlag::O_NOFOLLOW
                | nix::fcntl::OFlag::O_CLOEXEC
                | nix::fcntl::OFlag::O_NONBLOCK)
                .bits(),
        );
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(ucc_config::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[allow(clippy::disallowed_methods)] // O_NOFOLLOW/REPARSE_POINT sysfs read wrapper
    let file = opts.open(path).ok()?;
    let meta = file.metadata().ok()?;
    #[cfg(windows)]
    {
        if ucc_config::is_reparse_point_or_symlink(&meta) {
            return None;
        }
    }
    if !meta.is_file() || meta.len() > MAX_AQUARIS_CONFIG_BYTES {
        return None;
    }
    let mut buf = Vec::new();
    file.take(MAX_AQUARIS_CONFIG_BYTES + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() as u64 > MAX_AQUARIS_CONFIG_BYTES {
        return None;
    }
    let raw = String::from_utf8(buf).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let obj = val.as_object()?;
    let address = obj
        .get("address")
        .or_else(|| obj.get("macAddress"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let name = obj
        .get("name")
        .or_else(|| obj.get("deviceName"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let identity = if address.is_none() && name.is_none() {
        None
    } else {
        Some(SavedCoolerIdentity { address, name })
    };

    let parse_channel = |key: &str| -> Option<u8> {
        let v = obj.get(key)?.as_i64()?;
        u8::try_from(v).ok()
    };
    let led_rgb = match (
        parse_channel("red"),
        parse_channel("green"),
        parse_channel("blue"),
        obj.get("ledMode")
            .and_then(|v| v.as_i64())
            .and_then(|mode| i32::try_from(mode).ok())
            .and_then(rgb_state_from_mode),
    ) {
        (Some(r), Some(g), Some(b), Some(state)) => Some((r, g, b, state)),
        _ => None,
    };

    if identity.is_none() && led_rgb.is_none() {
        None
    } else {
        Some(SavedCoolerConfig { identity, led_rgb })
    }
}

#[cfg(unix)]
pub fn load_saved_cooler_identity(path: &Path) -> Option<SavedCoolerIdentity> {
    load_saved_cooler_config(path).and_then(|c| c.identity)
}

impl LiveUccdBackend {
    fn is_builtin_fan_profile_key(&self, key: &str) -> bool {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return false;
        }
        builtin_fan_profiles_cached().iter().any(|fp| {
            fp.id.eq_ignore_ascii_case(trimmed)
                || fp.name.eq_ignore_ascii_case(trimmed)
                || fp
                    .id
                    .strip_prefix("fan-")
                    .is_some_and(|short| short.eq_ignore_ascii_case(trimmed))
        })
    }

    pub(super) fn resolve_custom_fan_profile(&self, key: &str) -> Option<FanProfile> {
        let trimmed = key.trim();
        if trimmed.is_empty() || self.is_builtin_fan_profile_key(trimmed) {
            return None;
        }
        {
            let settings = self.read_rw(&self.settings);
            if let Some(entry) = settings.custom_fan_profiles.as_ref().and_then(|m| {
                m.get(trimmed)
                    .or_else(|| m.values().find(|e| e.name.eq_ignore_ascii_case(trimmed)))
            }) {
                {
                    let cache = self.lock_mutex(&self.custom_fan_profile_cache);
                    if let Some((cached_name, cached_json, cached_fp)) = cache.get(&entry.id) {
                        if cached_name == &entry.name && cached_json == &entry.json {
                            return Some(cached_fp.clone());
                        }
                    }
                }
                if let Some(fp) = parse_custom_fan_profile_only(&entry.id, &entry.name, &entry.json)
                {
                    self.lock_mutex(&self.custom_fan_profile_cache).insert(
                        entry.id.clone(),
                        (entry.name.clone(), entry.json.clone(), fp.clone()),
                    );
                    return Some(fp);
                }
            }
        }
        let custom = self.read_rw(&self.custom_fan_profiles);
        custom
            .get(trimmed)
            .or_else(|| {
                custom
                    .values()
                    .find(|fp| fp.name.eq_ignore_ascii_case(trimmed))
            })
            .filter(|fp| !self.is_builtin_fan_profile_key(&fp.id))
            .cloned()
    }

    pub(super) fn resolve_named_fan_profile(&self, key: &str) -> Option<FanProfile> {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return None;
        }
        let normalized_id = if trimmed.eq_ignore_ascii_case("balanced")
            || trimmed.eq_ignore_ascii_case("balanced [built-in]")
            || trimmed.eq_ignore_ascii_case("fan-balanced")
        {
            "fan-balanced"
        } else if trimmed.eq_ignore_ascii_case("silent")
            || trimmed.eq_ignore_ascii_case("silent [built-in]")
            || trimmed.eq_ignore_ascii_case("fan-silent")
        {
            "fan-silent"
        } else if trimmed.eq_ignore_ascii_case("quiet")
            || trimmed.eq_ignore_ascii_case("quiet [built-in]")
            || trimmed.eq_ignore_ascii_case("fan-quiet")
        {
            "fan-quiet"
        } else if trimmed.eq_ignore_ascii_case("cool")
            || trimmed.eq_ignore_ascii_case("cool [built-in]")
            || trimmed.eq_ignore_ascii_case("fan-cool")
        {
            "fan-cool"
        } else if trimmed.eq_ignore_ascii_case("freezy")
            || trimmed.eq_ignore_ascii_case("freezy [built-in]")
            || trimmed.eq_ignore_ascii_case("fan-freezy")
        {
            "fan-freezy"
        } else {
            trimmed
        };
        let builtins = builtin_fan_profiles_cached();
        if let Some(fp) = builtins.iter().find(|fp| {
            fp.id.eq_ignore_ascii_case(normalized_id)
                || fp.name.eq_ignore_ascii_case(trimmed)
                || fp.id.eq_ignore_ascii_case(trimmed)
        }) {
            return Some(fp.clone());
        }
        self.resolve_custom_fan_profile(trimmed)
    }

    fn apply_fan_tables_to_profile(
        out: &mut UccProfile,
        preset: &FanProfile,
        overwrite_non_empty: bool,
    ) {
        if !preset.table_cpu.is_empty() && (overwrite_non_empty || out.fan.table_cpu.is_empty()) {
            out.fan.table_cpu = preset.table_cpu.clone();
        }
        if !preset.table_gpu.is_empty() && (overwrite_non_empty || out.fan.table_gpu.is_empty()) {
            out.fan.table_gpu = preset.table_gpu.clone();
        }
        if !preset.table_water_cooler_fan.is_empty()
            && (overwrite_non_empty || out.fan.table_water_cooler_fan.is_empty())
        {
            out.fan.table_water_cooler_fan = preset.table_water_cooler_fan.clone();
        }
        if !preset.table_pump.is_empty() && (overwrite_non_empty || out.fan.table_pump.is_empty()) {
            out.fan.table_pump = preset.table_pump.clone();
        }
    }

    pub(super) fn resolve_profile_with_fan_preset(&self, p: &UccProfile) -> UccProfile {
        let mut out = p.clone();
        let fp_key = p.fan.fan_profile.trim();
        if fp_key.is_empty() {
            return out;
        }
        // User-defined custom fan profiles are authoritative over stale embedded curve tables
        // inside saved UCC profiles (e.g. edited Watercool Settings curves saved after profile creation).
        if let Some(custom) = self.resolve_custom_fan_profile(fp_key) {
            Self::apply_fan_tables_to_profile(&mut out, &custom, true);
            return out;
        }
        if out.fan.table_cpu.is_empty()
            || out.fan.table_gpu.is_empty()
            || out.fan.table_water_cooler_fan.is_empty()
            || out.fan.table_pump.is_empty()
        {
            if let Some(preset) = self.resolve_named_fan_profile(fp_key) {
                Self::apply_fan_tables_to_profile(&mut out, &preset, false);
            }
        }
        out
    }

    pub(super) fn fan_profile_from_ucc_profile(&self, p: &UccProfile) -> FanProfile {
        self.fan_profile_from_fan_control(&p.fan)
    }

    pub(super) fn fan_profile_from_fan_control(
        &self,
        fan: &ucc_core::ProfileFanControl,
    ) -> FanProfile {
        let fp_key = fan.fan_profile.trim();
        let mut fp = FanProfile::new(&fan.fan_profile, &fan.fan_profile);
        if !fp_key.is_empty() {
            if let Some(custom) = self.resolve_custom_fan_profile(fp_key) {
                fp.table_cpu = if custom.table_cpu.is_empty() {
                    fan.table_cpu.clone()
                } else {
                    custom.table_cpu
                };
                fp.table_gpu = if custom.table_gpu.is_empty() {
                    fan.table_gpu.clone()
                } else {
                    custom.table_gpu
                };
                fp.table_water_cooler_fan = if custom.table_water_cooler_fan.is_empty() {
                    fan.table_water_cooler_fan.clone()
                } else {
                    custom.table_water_cooler_fan
                };
                fp.table_pump = if custom.table_pump.is_empty() {
                    fan.table_pump.clone()
                } else {
                    custom.table_pump
                };
                return fp;
            }
        }
        fp.table_cpu = fan.table_cpu.clone();
        fp.table_gpu = fan.table_gpu.clone();
        fp.table_pump = fan.table_pump.clone();
        fp.table_water_cooler_fan = fan.table_water_cooler_fan.clone();
        if fp_key.is_empty() {
            return fp;
        }
        if fp.table_cpu.is_empty()
            || fp.table_gpu.is_empty()
            || fp.table_water_cooler_fan.is_empty()
            || fp.table_pump.is_empty()
        {
            if let Some(preset) = self.resolve_named_fan_profile(fp_key) {
                if !preset.table_cpu.is_empty() && fp.table_cpu.is_empty() {
                    fp.table_cpu = preset.table_cpu;
                }
                if !preset.table_gpu.is_empty() && fp.table_gpu.is_empty() {
                    fp.table_gpu = preset.table_gpu;
                }
                if !preset.table_water_cooler_fan.is_empty() && fp.table_water_cooler_fan.is_empty()
                {
                    fp.table_water_cooler_fan = preset.table_water_cooler_fan;
                }
                if !preset.table_pump.is_empty() && fp.table_pump.is_empty() {
                    fp.table_pump = preset.table_pump;
                }
            }
        }
        fp
    }

    fn fan_profile_from_owned_fan_control(&self, fan: ucc_core::ProfileFanControl) -> FanProfile {
        let fp_key = fan.fan_profile.trim();
        let mut fp = FanProfile::new(&fan.fan_profile, &fan.fan_profile);
        if !fp_key.is_empty() {
            if let Some(custom) = self.resolve_custom_fan_profile(fp_key) {
                fp.table_cpu = if custom.table_cpu.is_empty() {
                    fan.table_cpu
                } else {
                    custom.table_cpu
                };
                fp.table_gpu = if custom.table_gpu.is_empty() {
                    fan.table_gpu
                } else {
                    custom.table_gpu
                };
                fp.table_water_cooler_fan = if custom.table_water_cooler_fan.is_empty() {
                    fan.table_water_cooler_fan
                } else {
                    custom.table_water_cooler_fan
                };
                fp.table_pump = if custom.table_pump.is_empty() {
                    fan.table_pump
                } else {
                    custom.table_pump
                };
                return fp;
            }
        }
        fp.table_cpu = fan.table_cpu;
        fp.table_gpu = fan.table_gpu;
        fp.table_pump = fan.table_pump;
        fp.table_water_cooler_fan = fan.table_water_cooler_fan;
        if fp_key.is_empty() {
            return fp;
        }
        if fp.table_cpu.is_empty()
            || fp.table_gpu.is_empty()
            || fp.table_water_cooler_fan.is_empty()
            || fp.table_pump.is_empty()
        {
            if let Some(preset) = self.resolve_named_fan_profile(fp_key) {
                if !preset.table_cpu.is_empty() && fp.table_cpu.is_empty() {
                    fp.table_cpu = preset.table_cpu;
                }
                if !preset.table_gpu.is_empty() && fp.table_gpu.is_empty() {
                    fp.table_gpu = preset.table_gpu;
                }
                if !preset.table_water_cooler_fan.is_empty() && fp.table_water_cooler_fan.is_empty()
                {
                    fp.table_water_cooler_fan = preset.table_water_cooler_fan;
                }
                if !preset.table_pump.is_empty() && fp.table_pump.is_empty() {
                    fp.table_pump = preset.table_pump;
                }
            }
        }
        fp
    }

    pub(super) fn parse_fan_points_json(points_json: &str) -> Option<Vec<FanPoint>> {
        if points_json.len() > 1024 * 1024 {
            return None;
        }
        let mut val: Value = serde_json::from_str(points_json).ok()?;
        let arr = val.as_array_mut()?;
        if !round_point_array_coords(arr) {
            return None;
        }
        serde_json::from_value::<Vec<FanPoint>>(val).ok()
    }

    /// Confirmed-cycle contract for kernel dead-man lease renewal (`A1-RC-004`).
    ///
    /// Returns `true` ONLY when:
    /// 1. `thermal_safety` is `Normal` (not `SensorInvalid` / `Emergency`),
    /// 2. This cycle obtained fresh valid temperature readings (`1..=150°C`) for all
    ///    expected fan channels (`0..num_fans`) when `num_fans > 0`, and
    /// 3. When manual/curve fan control is `enabled`, the cycle did NOT fall back to
    ///    failsafe auto (`!tick.fallback_auto`) and every channel with a calculated target
    ///    has a confirmed applied speed in `tick.speeds_percent`.
    pub fn cooling_cycle_confirms_deadman_renewal(
        enabled: bool,
        num_fans: usize,
        tick: &FanTickSnapshot,
        thermal_safety: ucc_daemon_core::ThermalSafetyState,
    ) -> bool {
        if thermal_safety != ucc_daemon_core::ThermalSafetyState::Normal {
            return false;
        }
        let fresh_sensor_ok = if num_fans > 0 {
            tick.temps_c.len() >= num_fans
                && tick
                    .temps_c
                    .iter()
                    .take(num_fans)
                    .all(|t| t.is_some_and(|temp| (1..=150).contains(&temp)))
        } else {
            tick.temps_c
                .iter()
                .flatten()
                .any(|&t| (1..=150).contains(&t))
        };
        if !fresh_sensor_ok {
            return false;
        }
        if enabled {
            if tick.fallback_auto {
                return false;
            }
            let any_calculated = tick.calculated_speeds.iter().any(Option::is_some);
            if !any_calculated {
                return false;
            }
            for (idx, calc) in tick.calculated_speeds.iter().enumerate() {
                if calc.is_some() && tick.speeds_percent.get(idx).copied().flatten().is_none() {
                    return false;
                }
            }
        }
        true
    }

    /// Runs one synchronous fan control tick and records fan snapshots + auto WC target updates.
    /// Completes `Starting`/`Resuming`/`Running` lifecycle & arbiter ownership recovery when
    /// `thermal_watchdog_fenced` is armed, without touching EC fan hardware (`R7-P1 #1`, `R20-R4-02`).
    fn try_recover_watchdog_fence_no_hw(&self, fresh_auto_confirmed_epoch: Option<u64>) -> bool {
        // Lock `activation_wait` before `fence_transition_lock` (matching `backend.rs` acyclic
        // order `activation_wait -> fence_transition_lock -> starting_transition_lock ->
        // lifecycle.inner`) so `hardware_activation_pending` cannot clear between
        // `activate_hardware` releasing `fence_transition_lock` and this recovery check.
        let _activation_guard = self.lock_mutex(&self.activation_wait.0);
        let _fence_guard = self.lock_mutex(&self.fence_transition_lock);
        if !self.thermal_watchdog_fenced.load(Ordering::SeqCst)
            || self.shutting_down.load(Ordering::SeqCst)
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_ec_poisoned()
            || self.facade.thermal_safety_state() != ucc_daemon_core::ThermalSafetyState::Normal
        {
            return false;
        }
        if let Some(ep) = fresh_auto_confirmed_epoch {
            if self.sleep_epoch.load(Ordering::SeqCst) == ep {
                self.suspend_fans_auto_verified
                    .store(true, Ordering::SeqCst);
                self.watchdog_auto_verified.store(true, Ordering::SeqCst);
            }
        }
        let safety_check = self.current_resume_safety_check();
        let lifecycle = self.facade.state_store().load().observed.lifecycle;
        let recovered = match lifecycle {
            ucc_contracts::LifecycleState::Starting => {
                if safety_check == ucc_daemon_core::lifecycle::ResumeSafetyCheck::SafetyPending {
                    false
                } else if !self.hardware_activation_pending.load(Ordering::SeqCst) {
                    self.facade.try_mark_running(
                        self.is_vendor_unsupported()
                            || self.startup_degraded.load(Ordering::SeqCst),
                    )
                } else {
                    self.facade.claim_ownership_and_sync().is_ok()
                }
            }
            ucc_contracts::LifecycleState::Resuming => self.facade.try_mark_running_from_resume(
                self.is_vendor_unsupported() || self.startup_degraded.load(Ordering::SeqCst),
                safety_check,
                true,
            ),
            ucc_contracts::LifecycleState::Running => {
                safety_check != ucc_daemon_core::lifecycle::ResumeSafetyCheck::SafetyPending
                    && self.facade.claim_ownership_and_sync().is_ok()
            }
            _ => false,
        };
        if recovered {
            self.thermal_watchdog_fenced.store(false, Ordering::SeqCst);
        }
        recovered
    }

    pub fn tick_fans_once(&self) -> FanTickSnapshot {
        (*self.tick_fans_once_arc()).clone()
    }

    pub(crate) fn tick_fans_once_in_place(&self) {
        let _ = self.tick_fans_once_arc();
    }

    pub fn tick_fans_once_arc(&self) -> Arc<FanTickSnapshot> {
        let lifecycle = self.facade.state_store().load().observed.lifecycle;
        let watchdog_fenced_recovery = self.thermal_watchdog_fenced.load(Ordering::SeqCst)
            && matches!(
                lifecycle,
                ucc_contracts::LifecycleState::Starting
                    | ucc_contracts::LifecycleState::Running
                    | ucc_contracts::LifecycleState::Resuming
            );
        let require_claimed = !watchdog_fenced_recovery
            && self.was_hardware_activated()
            && lifecycle != ucc_contracts::LifecycleState::Starting;
        if self.shutting_down.load(Ordering::SeqCst)
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_ec_poisoned()
            || (!self.allows_runtime_mutation() && !watchdog_fenced_recovery)
            || (require_claimed && self.facade.allows_claimed_runtime_mutation().is_none())
        {
            return self.read_rw(&self.latest_fans).clone().unwrap_or_else(|| {
                Arc::new(FanTickSnapshot {
                    timestamp_ms: super::unix_ms(),
                    temps_c: Vec::new(),
                    speeds_percent: Vec::new(),
                    calculated_speeds: Vec::new(),
                    fallback_auto: true,
                })
            });
        }
        let ts = super::unix_ms();
        if self.is_vendor_unsupported() || ucc_config::is_read_only_preview() {
            let ec_blocked = || {
                self.write_aborted_by_shutdown()
                    || self.cooler_suspending.load(Ordering::SeqCst)
                    || self.is_ec_poisoned()
            };
            let aborted_tick = || {
                self.read_rw(&self.latest_fans).clone().unwrap_or_else(|| {
                    Arc::new(FanTickSnapshot {
                        timestamp_ms: ts,
                        temps_c: Vec::new(),
                        speeds_percent: Vec::new(),
                        calculated_speeds: Vec::new(),
                        fallback_auto: true,
                    })
                })
            };
            let num_fans = self.capabilities.device.number_of_fans;
            let mut temps = Vec::with_capacity(num_fans);
            let mut speeds = Vec::with_capacity(num_fans);
            let mut rpms = Vec::with_capacity(num_fans);
            for i in 0..num_fans {
                if ec_blocked() {
                    return aborted_tick();
                }
                temps.push(self.platform.read_fan_temp(i).ok());
                if ec_blocked() {
                    return aborted_tick();
                }
                speeds.push(self.platform.read_fan_speed_percent(i).ok());
                if ec_blocked() {
                    return aborted_tick();
                }
                rpms.push(self.platform.read_fan_rpm(i).ok());
            }
            if ec_blocked() {
                return aborted_tick();
            }
            *self.write_rw(&self.latest_fan_rpms) = rpms;
            let tick = Arc::new(FanTickSnapshot {
                timestamp_ms: ts,
                temps_c: temps,
                calculated_speeds: speeds.clone(),
                speeds_percent: speeds,
                fallback_auto: !self.fan_control_enabled.load(Ordering::SeqCst),
            });
            *self.write_rw(&self.latest_fans) = Some(Arc::clone(&tick));
            let cpu_temp_c = tick.temps_c.first().copied().flatten().map(f64::from);
            let gpu_temp_c = tick.temps_c.get(1).copied().flatten().map(f64::from);
            if (cpu_temp_c.is_some() || gpu_temp_c.is_some()) && !ec_blocked() {
                self.facade.record_thermal_sample(cpu_temp_c, gpu_temp_c);
            }
            if self.thermal_watchdog_fenced.load(Ordering::SeqCst)
                && !ec_blocked()
                && self.try_recover_watchdog_fence_no_hw(None)
            {
                self.notify_power_event();
                self.wake_lightbar_worker();
            }
            return tick;
        }
        let mut ctrl = self.lock_mutex(&self.fan_controller);
        let lifecycle = self.facade.state_store().load().observed.lifecycle;
        let watchdog_fenced_recovery = self.thermal_watchdog_fenced.load(Ordering::SeqCst)
            && matches!(
                lifecycle,
                ucc_contracts::LifecycleState::Starting
                    | ucc_contracts::LifecycleState::Running
                    | ucc_contracts::LifecycleState::Resuming
            );
        let require_claimed = !watchdog_fenced_recovery
            && self.was_hardware_activated()
            && lifecycle != ucc_contracts::LifecycleState::Starting;
        let claimed_epoch = if require_claimed {
            self.facade.allows_claimed_runtime_mutation()
        } else {
            None
        };
        if self.shutting_down.load(Ordering::SeqCst)
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_ec_poisoned()
            || (!self.allows_runtime_mutation() && !watchdog_fenced_recovery)
            || (require_claimed && claimed_epoch.is_none())
        {
            drop(ctrl);
            return self.read_rw(&self.latest_fans).clone().unwrap_or_else(|| {
                Arc::new(FanTickSnapshot {
                    timestamp_ms: ts,
                    temps_c: Vec::new(),
                    speeds_percent: Vec::new(),
                    calculated_speeds: Vec::new(),
                    fallback_auto: true,
                })
            });
        }
        let epoch_invalidated = || {
            claimed_epoch.is_some_and(|expected_epoch| {
                !matches!(
                    self.facade.arbiter().ownership_and_epoch(),
                    (ucc_contracts::OwnershipState::Claimed(_), cur) if cur == expected_epoch
                ) || self.facade.arbiter().p0_latch_active()
            })
        };
        let enabled = self.fan_control_enabled.load(Ordering::SeqCst)
            && self.capabilities.device.fan_control
            && !self.facade.is_manual_thermal_override_blocked()
            && !watchdog_fenced_recovery;
        let pre_tick_policy = if watchdog_fenced_recovery {
            ucc_hardware::ThermalPolicyVerdict::Emergency
        } else {
            match self.facade.thermal_safety_state() {
                ucc_daemon_core::ThermalSafetyState::Normal => {
                    ucc_hardware::ThermalPolicyVerdict::Normal
                }
                ucc_daemon_core::ThermalSafetyState::Warning => {
                    ucc_hardware::ThermalPolicyVerdict::Warning
                }
                ucc_daemon_core::ThermalSafetyState::Emergency => {
                    ucc_hardware::ThermalPolicyVerdict::Emergency
                }
                ucc_daemon_core::ThermalSafetyState::SensorInvalid => {
                    ucc_hardware::ThermalPolicyVerdict::Unknown
                }
            }
        };
        let tick_started = self.clock.now();
        let mut tick = {
            // R7-P2: Serialize active (`enabled == true`) dead-man heartbeats inside
            // `tick_cancellable_verified` against passive (`!enabled`) `heartbeat_deadman_with_proof`
            // calls so concurrent ticks cannot race on `cycle_seq` and trigger spurious
            // `PartialDegraded`. Acyclic lock order: `fan_controller -> deadman_heartbeat_lock` (leaf).
            let _hb_guard = enabled.then(|| self.lock_mutex(&self.deadman_heartbeat_lock));
            ctrl.tick_cancellable_verified(
                self.platform.as_ref(),
                enabled,
                ts,
                0,
                ucc_hardware::DEFAULT_THERMAL_SAMPLE_MAX_AGE_MS,
                pre_tick_policy,
                || {
                    self.shutting_down.load(Ordering::SeqCst)
                        || self.cooler_suspending.load(Ordering::SeqCst)
                        || self.is_ec_poisoned()
                        || epoch_invalidated()
                        || (!self.allows_runtime_mutation() && !watchdog_fenced_recovery)
                },
            )
        };
        drop(ctrl);

        if self.shutting_down.load(Ordering::SeqCst)
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_ec_poisoned()
            || epoch_invalidated()
            || (!self.allows_runtime_mutation() && !watchdog_fenced_recovery)
        {
            return Arc::new(tick);
        }

        let cpu_temp_c = tick.temps_c.first().copied().flatten().map(f64::from);
        let gpu_temp_c = tick.temps_c.get(1).copied().flatten().map(f64::from);
        let reported_cpu = if self.capabilities.device.number_of_fans > 0 {
            Some(cpu_temp_c.unwrap_or(f64::NAN))
        } else {
            cpu_temp_c
        };
        if reported_cpu.is_some() || gpu_temp_c.is_some() {
            self.facade.record_thermal_sample(reported_cpu, gpu_temp_c);
        }
        let thermal_safety = self.facade.evaluate_sensor_watchdog_with(|| {
            let mut fc = self.lock_mutex(&self.fan_controller);
            let should_fence_and_restore = {
                let _fence_guard = self.lock_mutex(&self.fence_transition_lock);
                if self.shutting_down.load(Ordering::SeqCst)
                    || self.shutdown_wait_expired.load(Ordering::SeqCst)
                    || self.cooler_suspending.load(Ordering::SeqCst)
                    || self.is_ec_poisoned()
                {
                    false
                } else {
                    // F-28 / R2-2: Engage P0 arbiter fence atomically under `fence_transition_lock`
                    // before restoring firmware auto so concurrent suspend or P1-P4 mutations
                    // cannot race with emergency fan restoration or overwrite `Revoking`.
                    let _ = self
                        .facade
                        .engage_p0_fence_and_sync(ucc_contracts::OwnershipState::Fenced(0));
                    self.thermal_watchdog_fenced.store(true, Ordering::SeqCst);
                    self.watchdog_auto_verified.store(false, Ordering::SeqCst);
                    true
                }
            };
            if !should_fence_and_restore {
                tick.fallback_auto = true;
                return;
            }
            let restored_ok = match fc.restore_auto(self.platform.as_ref()) {
                Ok(()) => true,
                Err(ucc_hardware::PlatformError::Unsupported(_))
                    if !self.capabilities.device.fan_control =>
                {
                    true
                }
                Err(err) => {
                    warn!(
                        %err,
                        "Thermal watchdog (>3s sensor loss) failed restoring fans to firmware auto"
                    );
                    match self.platform.set_fans_auto() {
                        Ok(()) => true,
                        Err(ucc_hardware::PlatformError::Unsupported(_))
                            if !self.capabilities.device.fan_control =>
                        {
                            true
                        }
                        Err(fallback_err) => {
                            tracing::error!(
                                %fallback_err,
                                "Thermal watchdog fallback platform.set_fans_auto() also failed"
                            );
                            false
                        }
                    }
                }
            };
            if restored_ok {
                self.watchdog_auto_verified.store(true, Ordering::SeqCst);
            }
            tick.fallback_auto = true;
        });
        let mut recovered = false;
        if thermal_safety == ucc_daemon_core::ThermalSafetyState::Normal
            && self.thermal_watchdog_fenced.load(Ordering::SeqCst)
        {
            // UCC-03: If the prior suspend handoff or watchdog fence failed to confirm
            // `set_fans_auto()`, require a fresh `Ok(())` confirmation in the current epoch at
            // `ThermalSafetyState::Normal` before clearing `SafetyPending` or dropping the fence.
            let mut fresh_auto_confirmed_epoch: Option<u64> = None;
            if !self.is_vendor_unsupported()
                && !ucc_config::is_read_only_preview()
                && !self.write_aborted_by_shutdown()
                && !self.cooler_suspending.load(Ordering::SeqCst)
                && !self.is_ec_poisoned()
                && !self.facade.is_manual_thermal_override_blocked()
                && (!self.suspend_fans_auto_verified.load(Ordering::SeqCst)
                    || !self.watchdog_auto_verified.load(Ordering::SeqCst))
            {
                let recovery_epoch = self.sleep_epoch.load(Ordering::SeqCst);
                let confirmed = {
                    let mut fc = self.lock_mutex(&self.fan_controller);
                    if self.write_aborted_by_shutdown()
                        || self.cooler_suspending.load(Ordering::SeqCst)
                        || self.is_ec_poisoned()
                        || self.facade.is_manual_thermal_override_blocked()
                        || self.sleep_epoch.load(Ordering::SeqCst) != recovery_epoch
                    {
                        false
                    } else {
                        match fc.restore_auto(self.platform.as_ref()) {
                            Ok(()) => true,
                            Err(ucc_hardware::PlatformError::Unsupported(_))
                                if !self.capabilities.device.fan_control =>
                            {
                                true
                            }
                            Err(err) => {
                                warn!(
                                    %err,
                                    "Thermal/resume safety recovery failed confirming set_fans_auto(); keeping fence active"
                                );
                                false
                            }
                        }
                    }
                };
                if confirmed {
                    fresh_auto_confirmed_epoch = Some(recovery_epoch);
                }
            }
            recovered = self.try_recover_watchdog_fence_no_hw(fresh_auto_confirmed_epoch);
        }
        if recovered {
            self.mode_reapply_pending.store(true, Ordering::SeqCst);
            self.flush_deferred_resume_ops();
            self.notify_power_event();
            self.wake_lightbar_worker();
        }
        if matches!(
            thermal_safety,
            ucc_daemon_core::ThermalSafetyState::SensorInvalid
                | ucc_daemon_core::ThermalSafetyState::Emergency
        ) {
            tick.fallback_auto = true;
        }

        // A1-RC-004 / R2-2: When manual fan control is enabled, `FanController::tick_cancellable`
        // renews the kernel dead-man lease after confirmed sensor reads + fan writes; keep
        // `deadman_cycle_seq` advancing in lockstep. When `!enabled` (e.g. `fan_control_enabled == false`
        // while another EC control holds a dead-man lease), renew via `heartbeat_deadman_with_proof`
        // ONLY after a confirmed fresh thermal cycle with `ThermalSafetyState::Normal`.
        if enabled {
            if self.platform.deadman_owner_generation().is_some()
                && Self::cooling_cycle_confirms_deadman_renewal(
                    true,
                    self.capabilities.device.number_of_fans,
                    &tick,
                    thermal_safety,
                )
            {
                let last_proof = self.platform.deadman_last_proof_cycle_seq();
                let current = self
                    .deadman_cycle_seq
                    .fetch_max(last_proof, Ordering::SeqCst);
                let next_seq = current.saturating_add(1).max(last_proof);
                self.deadman_cycle_seq.fetch_max(next_seq, Ordering::SeqCst);
            }
        } else if !watchdog_fenced_recovery
            && !self.shutting_down.load(Ordering::SeqCst)
            && !self.cooler_suspending.load(Ordering::SeqCst)
            && !self.is_ec_poisoned()
            && !epoch_invalidated()
            && self.allows_runtime_mutation()
            && thermal_safety == ucc_daemon_core::ThermalSafetyState::Normal
            && Self::cooling_cycle_confirms_deadman_renewal(
                false,
                self.capabilities.device.number_of_fans,
                &tick,
                thermal_safety,
            )
        {
            let heartbeat_failed = {
                let _hb_guard = self.lock_mutex(&self.deadman_heartbeat_lock);
                if self.shutting_down.load(Ordering::SeqCst)
                    || self.cooler_suspending.load(Ordering::SeqCst)
                    || self.is_ec_poisoned()
                    || epoch_invalidated()
                    || !self.allows_runtime_mutation()
                {
                    false
                } else if let Some(owner_gen) = self.platform.deadman_owner_generation() {
                    let last_proof = self.platform.deadman_last_proof_cycle_seq();
                    let current = self
                        .deadman_cycle_seq
                        .fetch_max(last_proof, Ordering::SeqCst);
                    if let Some(next_seq) = current.max(last_proof).checked_add(1) {
                        let live_safety = self.facade.thermal_safety_state();
                        let policy_verdict = match live_safety {
                            ucc_daemon_core::ThermalSafetyState::Normal => {
                                ucc_hardware::ThermalPolicyVerdict::Normal
                            }
                            ucc_daemon_core::ThermalSafetyState::Warning => {
                                ucc_hardware::ThermalPolicyVerdict::Warning
                            }
                            ucc_daemon_core::ThermalSafetyState::Emergency => {
                                ucc_hardware::ThermalPolicyVerdict::Emergency
                            }
                            ucc_daemon_core::ThermalSafetyState::SensorInvalid => {
                                ucc_hardware::ThermalPolicyVerdict::Unknown
                            }
                        };
                        let sample_age_ms = u64::try_from(
                            self.clock
                                .now()
                                .saturating_duration_since(tick_started)
                                .as_millis(),
                        )
                        .unwrap_or(u64::MAX);
                        let num_fans = self.capabilities.device.number_of_fans;
                        let actuator_readback_verified = if num_fans > 0 {
                            !tick.fallback_auto
                                && tick.speeds_percent.len() >= num_fans
                                && tick
                                    .speeds_percent
                                    .iter()
                                    .take(num_fans)
                                    .all(Option::is_some)
                        } else {
                            !tick.fallback_auto
                        };
                        let sensor_fresh = Self::cooling_cycle_confirms_deadman_renewal(
                            false,
                            num_fans,
                            &tick,
                            live_safety,
                        );
                        let evidence = ucc_hardware::ThermalCycleEvidence {
                            owner_generation: owner_gen,
                            cycle_seq: next_seq,
                            sample_age_ms,
                            max_sample_age_ms: ucc_hardware::DEFAULT_THERMAL_SAMPLE_MAX_AGE_MS,
                            policy: policy_verdict,
                            actuator_readback_verified,
                            sensor_fresh,
                        };
                        if let Some(proof) =
                            ucc_hardware::ThermalCycleProof::issue_verified(evidence)
                        {
                            if let Err(err) = self.platform.heartbeat_deadman_with_proof(proof) {
                                warn!(
                                    owner_gen,
                                    cycle_seq = next_seq,
                                    error = %err,
                                    "heartbeat_deadman_with_proof failed during passive cooling tick"
                                );
                                let refreshed_last = self.platform.deadman_last_proof_cycle_seq();
                                self.deadman_cycle_seq
                                    .fetch_max(refreshed_last, Ordering::SeqCst);
                                true
                            } else {
                                self.deadman_cycle_seq.fetch_max(next_seq, Ordering::SeqCst);
                                false
                            }
                        } else {
                            false
                        }
                    } else {
                        warn!(
                            owner_gen,
                            current,
                            last_proof,
                            "deadman_cycle_seq exhausted during passive cooling tick"
                        );
                        false
                    }
                } else {
                    false
                }
            };
            if heartbeat_failed
                && !self.shutting_down.load(Ordering::SeqCst)
                && !self.cooler_suspending.load(Ordering::SeqCst)
            {
                self.set_mode_reapply_pending(true);
                self.facade.state_store().commit_transition(|st| {
                    st.applied.mode_reapply_pending = true;
                    if *st.transition_status != ucc_daemon_core::TransitionStatus::Unknown {
                        *st.transition_status = ucc_daemon_core::TransitionStatus::PartialDegraded;
                    }
                });
            }
        }

        let num_fans = tick
            .speeds_percent
            .len()
            .max(self.capabilities.device.number_of_fans);
        let rpms = self.sample_fan_rpms(num_fans);
        *self.write_rw(&self.latest_fan_rpms) = rpms;
        let tick = Arc::new(tick);
        *self.write_rw(&self.latest_fans) = Some(Arc::clone(&tick));

        if self.water_cooler_enabled.load(Ordering::SeqCst) {
            let primary_cpu_unreadable = self.capabilities.device.number_of_fans > 0
                && tick
                    .temps_c
                    .first()
                    .copied()
                    .flatten()
                    .is_none_or(|t| !(1..=150).contains(&t));
            let max_temp = if (enabled && tick.fallback_auto)
                || primary_cpu_unreadable
                || self.facade.is_manual_thermal_override_blocked()
                || self.thermal_watchdog_fenced.load(Ordering::SeqCst)
            {
                Some(0)
            } else {
                tick.temps_c
                    .iter()
                    .flatten()
                    .copied()
                    .max()
                    .or_else(|| (self.capabilities.device.number_of_fans > 0).then_some(0))
            };
            if let Some(max_temp) = max_temp {
                let active_fan = self.read_rw(&self.active_profile).fan.clone();
                let fan_profile = self.effective_fan_profile_from_owned_fan_control(active_fan);
                let mut cooler = self.lock_mutex(&self.cooler_controller);
                if !self.shutting_down.load(Ordering::SeqCst)
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                    && !self.is_ec_poisoned()
                    && self.water_cooler_enabled.load(Ordering::SeqCst)
                {
                    let watchdog_fenced = self.thermal_watchdog_fenced.load(Ordering::SeqCst);
                    let thermal_blocked = self.facade.is_manual_thermal_override_blocked();
                    let emergency_temp = !(1..=150).contains(&max_temp)
                        || max_temp >= ucc_hardware::cooler::OVERHEAT_TRIGGER_TEMP_C;
                    if (!epoch_invalidated()
                        && self.allows_runtime_mutation()
                        && !self.is_ble_cooler_poisoned())
                        || watchdog_fenced
                        || thermal_blocked
                        || emergency_temp
                    {
                        // R7-P1 #2 / R23-R7-01: While P0 watchdog-fenced or thermally overridden,
                        // force failsafe `0` inside the cooler lock so a concurrent tick can never
                        // clear `overheat_override` or enqueue normal/quiet curves.
                        let effective_temp = if watchdog_fenced || thermal_blocked {
                            0
                        } else {
                            max_temp
                        };
                        if let Err(err) =
                            cooler.apply_profile_temperature(&fan_profile, effective_temp)
                        {
                            tracing::warn!(
                                %err,
                                effective_temp,
                                watchdog_fenced,
                                thermal_blocked,
                                emergency_temp,
                                "failed to apply cooler profile temperature"
                            );
                        }
                    }
                }
            }
        }

        if self.pwup_disable_pending.load(Ordering::SeqCst)
            && !self.water_cooler_connected.load(Ordering::SeqCst)
            && self.allows_runtime_mutation()
            && !self.is_ec_poisoned()
            && !self.shutting_down.load(Ordering::SeqCst)
            && !self.cooler_suspending.load(Ordering::SeqCst)
        {
            self.sync_water_cooler_pwup(false);
        }

        if self.sensor_data_collection.load(Ordering::SeqCst) {
            if let Some(cpu_duty) = tick.speeds_percent.first().copied().flatten() {
                self.history
                    .push(ucc_hardware::MetricId::CpuFanDuty, ts, f64::from(cpu_duty));
            }
            if let Some(gpu_duty) = tick.speeds_percent.get(1).copied().flatten() {
                self.history
                    .push(ucc_hardware::MetricId::GpuFanDuty, ts, f64::from(gpu_duty));
            }
        }
        tick
    }

    /// Persists manual WC target fields to `active_profile` and settings BEFORE mutating
    /// `cooler_controller` so failed saves never enqueue unpersisted BLE packets, and rolls back
    /// `active_profile` + settings if the controller rejects the command (e.g. overheat override).
    fn persist_and_apply_wc_manual_locked<F>(
        &self,
        reconcile_guard: std::sync::MutexGuard<'_, ()>,
        fan_speed: Option<u8>,
        pump_voltage: Option<i32>,
        apply_ctrl: F,
    ) -> bool
    where
        F: FnOnce(&mut ucc_hardware::CoolerController) -> bool,
    {
        if self.is_tx_journal_blocked()
            || self.is_ble_cooler_poisoned()
            || self.facade.is_manual_thermal_override_blocked()
        {
            return false;
        }
        let (prev_fan, was_auto) = {
            let active = self.read_rw(&self.active_profile);
            (active.fan.clone(), active.fan.auto_control_wc)
        };
        let (persisted, mut durability_unknown) = self
            .persist_active_profile_and_settings_deferred(
                |_| {},
                |prof| {
                    prof.fan.auto_control_wc = false;
                    if let Some(spd) = fan_speed {
                        prof.fan.manual_fan_speed = Some(spd);
                    }
                    if let Some(code) = pump_voltage {
                        prof.fan.manual_pump_voltage = Some(code);
                    }
                },
            );
        if !persisted || self.is_tx_journal_blocked() {
            drop(reconcile_guard);
            if durability_unknown {
                self.facade.mark_journal_durability_unknown();
            }
            return false;
        }
        let ok = {
            let mut ctrl = self.lock_mutex(&self.cooler_controller);
            if self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_ble_cooler_poisoned()
                || !self.allows_runtime_mutation()
                || self.is_tx_journal_blocked()
                || self.facade.is_manual_thermal_override_blocked()
            {
                false
            } else {
                apply_ctrl(&mut ctrl)
            }
        };
        if !ok {
            if !self.write_aborted_by_shutdown() {
                if !self.cooler_suspending.load(Ordering::SeqCst)
                    && !self.is_tx_journal_blocked()
                    && self.allows_runtime_mutation()
                {
                    let (rb_ok, rb_durability_unknown) = self
                        .persist_active_profile_and_settings_deferred(
                            |_| {},
                            |prof| {
                                prof.fan.auto_control_wc = prev_fan.auto_control_wc;
                                prof.fan.manual_fan_speed = prev_fan.manual_fan_speed;
                                prof.fan.manual_pump_voltage = prev_fan.manual_pump_voltage;
                            },
                        );
                    durability_unknown |= rb_durability_unknown;
                    if !rb_ok {
                        tracing::error!(
                            "Failed to roll back persisted water cooler manual settings after hardware apply failure"
                        );
                        drop(reconcile_guard);
                        self.set_mode_reapply_pending(true);
                        self.facade.mark_journal_durability_unknown();
                        return false;
                    }
                } else if self.cooler_suspending.load(Ordering::SeqCst)
                    || !self.allows_runtime_mutation()
                {
                    warn!(
                        "Skipped water cooler manual settings rollback due to suspend/lifecycle gate; marking mode_reapply_pending and PartialDegraded"
                    );
                    drop(reconcile_guard);
                    if durability_unknown {
                        self.facade.mark_journal_durability_unknown();
                    }
                    self.set_mode_reapply_pending(true);
                    self.facade.state_store().commit_transition(|st| {
                        st.applied.mode_reapply_pending = true;
                        if *st.transition_status != ucc_daemon_core::TransitionStatus::Unknown {
                            *st.transition_status =
                                ucc_daemon_core::TransitionStatus::PartialDegraded;
                        }
                    });
                    return false;
                }
            }
            drop(reconcile_guard);
            if durability_unknown {
                self.facade.mark_journal_durability_unknown();
            }
            return false;
        }
        let updated = {
            let mut active = self.write_rw(&self.active_profile);
            active.fan.auto_control_wc = false;
            if let Some(spd) = fan_speed {
                active.fan.manual_fan_speed = Some(spd);
            }
            if let Some(code) = pump_voltage {
                active.fan.manual_pump_voltage = Some(code);
            }
            active.clone()
        };
        self.sync_latest_committed_profile(&updated);
        if !durability_unknown && !self.is_tx_journal_blocked() {
            self.emit_profile_changed(&updated);
            if was_auto {
                self.emit_signal(DbusSignalEvent::WaterCoolerStatusChanged {
                    status: "manual".to_string(),
                });
            }
        }
        drop(reconcile_guard);
        if durability_unknown {
            self.facade.mark_journal_durability_unknown();
        }
        !self.is_tx_journal_blocked()
    }

    fn current_wc_control_temp_c(&self) -> i32 {
        if self.facade.is_manual_thermal_override_blocked()
            || self.thermal_watchdog_fenced.load(Ordering::SeqCst)
        {
            return 0;
        }
        let (fallback_auto, primary_cpu_unreadable, tick_temp) = {
            let latest = self.read_rw(&self.latest_fans);
            match latest.as_ref() {
                Some(tick) => (
                    tick.fallback_auto,
                    self.capabilities.device.number_of_fans > 0
                        && tick
                            .temps_c
                            .first()
                            .copied()
                            .flatten()
                            .is_none_or(|t| !(1..=150).contains(&t)),
                    tick.temps_c
                        .iter()
                        .flatten()
                        .copied()
                        .filter(|t| (1..=150).contains(t))
                        .max(),
                ),
                None => (false, false, None),
            }
        };
        if (fallback_auto
            && self.fan_control_enabled.load(Ordering::SeqCst)
            && self.capabilities.device.fan_control)
            || primary_cpu_unreadable
        {
            return 0;
        }
        if let Some(temp) = tick_temp {
            return temp;
        }
        if self.capabilities.device.number_of_fans > 0 {
            let ec_blocked = || {
                self.write_aborted_by_shutdown()
                    || self.is_ec_poisoned()
                    || self.cooler_suspending.load(Ordering::SeqCst)
            };
            if !ec_blocked() {
                let Some(mut max_temp) = self
                    .platform
                    .read_fan_temp(0)
                    .ok()
                    .filter(|t| (1..=150).contains(t))
                else {
                    return 0;
                };
                for i in 1..self.capabilities.device.number_of_fans {
                    if ec_blocked() {
                        return 0;
                    }
                    if let Some(t) = self
                        .platform
                        .read_fan_temp(i)
                        .ok()
                        .filter(|t| (1..=150).contains(t))
                    {
                        max_temp = max_temp.max(t);
                    }
                }
                return max_temp;
            }
            return 0;
        }
        50
    }

    fn effective_fan_profile_for_ucc_profile(&self, profile: &UccProfile) -> FanProfile {
        self.effective_fan_profile_for_fan_control(&profile.fan)
    }

    fn apply_temporary_fan_curves(&self, fan_profile: &mut FanProfile) {
        if let Some(ref curves) = *self.lock_mutex(&self.temporary_fan_curves) {
            if !curves.cpu.is_empty() {
                fan_profile.table_cpu = curves.cpu.clone();
            }
            if !curves.gpu.is_empty() {
                fan_profile.table_gpu = curves.gpu.clone();
            }
            if !curves.water_cooler_fan.is_empty() {
                fan_profile.table_water_cooler_fan = curves.water_cooler_fan.clone();
            }
            if !curves.pump.is_empty() {
                fan_profile.table_pump = curves.pump.clone();
            }
        }
    }

    fn effective_fan_profile_for_fan_control(
        &self,
        fan: &ucc_core::ProfileFanControl,
    ) -> FanProfile {
        let mut fan_profile = self.fan_profile_from_fan_control(fan);
        self.apply_temporary_fan_curves(&mut fan_profile);
        fan_profile
    }

    fn effective_fan_profile_from_owned_fan_control(
        &self,
        fan: ucc_core::ProfileFanControl,
    ) -> FanProfile {
        let mut fan_profile = self.fan_profile_from_owned_fan_control(fan);
        self.apply_temporary_fan_curves(&mut fan_profile);
        fan_profile
    }

    fn apply_lid_blank_to_wc_if_closed_locked(&self, cooler: &mut ucc_hardware::CoolerController) {
        if self.is_lid_closed() && self.effective_lid_lighting_policy().1 {
            let current_rgb = cooler.desired_rgb_target();
            if current_rgb != ucc_hardware::RgbTarget::Off {
                let mut saved = self.lock_mutex(&self.lid_saved_wc_rgb);
                if saved.is_none() {
                    *saved = Some(current_rgb);
                }
                let _ = cooler.turn_off_led();
            }
        }
    }

    /// Evaluates active WC curve/manual targets and queues hardware packets deterministically (`M5.9`).
    pub(super) fn apply_active_cooler_targets_locked(
        &self,
        cooler: &mut ucc_hardware::CoolerController,
        profile: &UccProfile,
    ) {
        let temp_c = self.current_wc_control_temp_c();
        let fan_profile = self.effective_fan_profile_for_ucc_profile(profile);
        let _ = cooler.apply_profile_temperature_force(&fan_profile, temp_c, true);
        self.apply_lid_blank_to_wc_if_closed_locked(cooler);
        cooler.force_reapply_active_targets();
    }

    /// Re-applies active WC fan, pump, and RGB targets onto the controller queue (`M5.9`).
    pub fn replay_active_cooler_profile(&self) {
        if self.shutting_down.load(Ordering::SeqCst)
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_ec_poisoned()
            || self.is_ble_cooler_poisoned()
            || !self.allows_runtime_mutation()
        {
            return;
        }
        let _ = self.run_arbited_write(
            ucc_daemon_core::HardwareDomain::BleCooler,
            ucc_daemon_core::ArbiterPriority::P2Interactive,
            || {
                let Some(_op_guard) = self.enter_hardware_op() else {
                    return;
                };
                let active = self.read_rw(&self.active_profile).clone();
                let mut cooler = self.lock_mutex(&self.cooler_controller);
                if self.shutting_down.load(Ordering::SeqCst)
                    || self.cooler_suspending.load(Ordering::SeqCst)
                    || self.is_ec_poisoned()
                    || self.is_ble_cooler_poisoned()
                    || !self.allows_runtime_mutation()
                {
                    return;
                }
                self.apply_active_cooler_targets_locked(&mut cooler, &active);
            },
        );
    }

    /// Loads persisted RGB preferences from `aquaris.json` if no explicit LED command was issued yet (`M5.9`).
    pub fn load_aquaris_saved_state_from(&self, path: &Path) {
        if let Some(cfg) = load_saved_cooler_config(path) {
            if let Some((r, g, b, state)) = cfg.led_rgb {
                self.lock_mutex(&self.cooler_controller)
                    .seed_desired_rgb_if_unset(r, g, b, state);
            }
        }
    }

    pub(super) fn get_water_cooler_fan_speed_impl(&self) -> i32 {
        match self
            .lock_mutex(&self.cooler_controller)
            .desired_fan_target()
        {
            FanTarget::Speed(pct) => i32::from(pct),
            FanTarget::Off | FanTarget::Unset => -1,
        }
    }

    /// Returns exact UCC D-Bus pump discrete codes (`0=11V, 2=7V, 3=8V, 4=Off, -1=Unset`) (`ISSUE-01`).
    pub(super) fn get_water_cooler_pump_level_impl(&self) -> i32 {
        match self
            .lock_mutex(&self.cooler_controller)
            .desired_pump_target()
        {
            PumpTarget::Unset => -1,
            PumpTarget::Voltage(v) => ucc_core::SafePumpVoltage::from_hw_code(v as u8)
                .map_or(-1, ucc_core::SafePumpVoltage::to_discrete_code),
        }
    }

    pub(super) fn set_water_cooler_fan_speed_impl(&self, duty_cycle_percent: i32) -> bool {
        let Some(_op_guard) = self.enter_hardware_op() else {
            return false;
        };
        if !(0..=100).contains(&duty_cycle_percent) {
            return false;
        }
        let Ok(pct) = u8::try_from(duty_cycle_percent) else {
            return false;
        };
        let reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
        if self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || !self.allows_runtime_mutation()
            || self.facade.is_manual_thermal_override_blocked()
        {
            return false;
        }
        self.persist_and_apply_wc_manual_locked(reconcile_guard, Some(pct), None, |ctrl| {
            ctrl.set_manual_fan_speed(pct).is_ok()
        })
    }

    pub(super) fn set_water_cooler_pump_voltage_impl(&self, voltage: i32) -> bool {
        let Some(_op_guard) = self.enter_hardware_op() else {
            return false;
        };
        let Ok(safe_v) = ucc_core::SafePumpVoltage::from_discrete_code(voltage) else {
            return false;
        };
        let hw_v = match safe_v {
            ucc_core::SafePumpVoltage::V11 => PumpVoltage::V11,
            ucc_core::SafePumpVoltage::V7 => PumpVoltage::V7,
            ucc_core::SafePumpVoltage::V8 => PumpVoltage::V8,
            ucc_core::SafePumpVoltage::Off => PumpVoltage::Off,
        };
        let reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
        if self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || !self.allows_runtime_mutation()
            || self.facade.is_manual_thermal_override_blocked()
        {
            return false;
        }
        self.persist_and_apply_wc_manual_locked(reconcile_guard, None, Some(voltage), |ctrl| {
            ctrl.set_manual_pump_voltage(hw_v).is_ok()
        })
    }

    pub(super) fn set_water_cooler_led_color_impl(
        &self,
        red: i32,
        green: i32,
        blue: i32,
        mode_val: i32,
    ) -> bool {
        let Some(_op_guard) = self.enter_hardware_op() else {
            return false;
        };
        let (Ok(r), Ok(g), Ok(b)) = (u8::try_from(red), u8::try_from(green), u8::try_from(blue))
        else {
            return false;
        };
        let Some(state) = rgb_state_from_mode(mode_val) else {
            return false;
        };
        let persisted_mode = mode_val;
        let blank_wc = self.effective_lid_lighting_policy().1;
        let desired_led = serde_json::json!({
            "red": r,
            "green": g,
            "blue": b,
            "ledMode": persisted_mode,
        });
        let mut ok = false;
        let Some(prev_led) = self.update_settings_with_commit(
            |s| {
                if self.write_aborted_by_shutdown()
                    || self.cooler_suspending.load(Ordering::SeqCst)
                    || self.is_ble_cooler_poisoned()
                    || !self.allows_runtime_mutation()
                {
                    return None;
                }
                let prev = s.water_cooler_led.clone();
                s.water_cooler_led = Some(desired_led.clone());
                Some(prev)
            },
            || {
                let mut cooler = self.lock_mutex(&self.cooler_controller);
                if self.write_aborted_by_shutdown()
                    || self.cooler_suspending.load(Ordering::SeqCst)
                    || self.is_ble_cooler_poisoned()
                    || self.is_tx_journal_blocked()
                    || !self.allows_runtime_mutation()
                {
                    ok = false;
                    return;
                }
                ok = if self.is_lid_closed() && blank_wc {
                    let res = cooler.turn_off_led().is_ok();
                    if res {
                        *self.lock_mutex(&self.lid_saved_wc_rgb) =
                            Some(ucc_hardware::RgbTarget::Color {
                                red: r,
                                green: g,
                                blue: b,
                                state,
                            });
                    }
                    res
                } else {
                    let res = cooler.set_rgb(r, g, b, state).is_ok();
                    if res {
                        *self.lock_mutex(&self.lid_saved_wc_rgb) = None;
                    }
                    res
                };
            },
        ) else {
            warn!("Failed to persist water_cooler_led color preference to settings");
            return false;
        };
        if !ok && !self.write_aborted_by_shutdown() {
            if !self.cooler_suspending.load(Ordering::SeqCst)
                && !self.is_tx_journal_blocked()
                && self.allows_runtime_mutation()
            {
                self.rollback_water_cooler_led_setting(&desired_led, &prev_led);
            } else if self.cooler_suspending.load(Ordering::SeqCst)
                || !self.allows_runtime_mutation()
            {
                warn!(
                    "Skipped water_cooler_led settings rollback due to suspend/lifecycle gate; marking mode_reapply_pending and PartialDegraded"
                );
                self.set_mode_reapply_pending(true);
                self.facade.state_store().commit_transition(|st| {
                    st.applied.mode_reapply_pending = true;
                    if *st.transition_status != ucc_daemon_core::TransitionStatus::Unknown {
                        *st.transition_status = ucc_daemon_core::TransitionStatus::PartialDegraded;
                    }
                });
            }
        }
        ok && !self.is_tx_journal_blocked()
    }

    fn rollback_water_cooler_led_setting(
        &self,
        desired_led: &serde_json::Value,
        prev_led: &Option<serde_json::Value>,
    ) {
        let mut superseded = false;
        let rollback_res = self.update_settings(|s| {
            if s.water_cooler_led.as_ref() != Some(desired_led) {
                superseded = true;
                return None;
            }
            s.water_cooler_led = prev_led.clone();
            Some(())
        });
        if rollback_res.is_none() && !superseded {
            warn!(
                "Failed to roll back persisted water_cooler_led preference after hardware apply failure; marking mode_reapply_pending and PartialDegraded"
            );
            self.set_mode_reapply_pending(true);
            self.facade.state_store().commit_transition(|st| {
                st.applied.mode_reapply_pending = true;
                if *st.transition_status != ucc_daemon_core::TransitionStatus::Unknown {
                    *st.transition_status = ucc_daemon_core::TransitionStatus::PartialDegraded;
                }
            });
        }
    }

    pub(super) fn turn_off_water_cooler_led_impl(&self) -> bool {
        let Some(_op_guard) = self.enter_hardware_op() else {
            return false;
        };
        let desired_led = serde_json::json!({ "off": true });
        let mut ok = false;
        let Some(prev_led) = self.update_settings_with_commit(
            |s| {
                if self.write_aborted_by_shutdown()
                    || self.cooler_suspending.load(Ordering::SeqCst)
                    || self.is_ble_cooler_poisoned()
                    || !self.allows_runtime_mutation()
                {
                    return None;
                }
                let prev = s.water_cooler_led.clone();
                s.water_cooler_led = Some(desired_led.clone());
                Some(prev)
            },
            || {
                let mut cooler = self.lock_mutex(&self.cooler_controller);
                if self.write_aborted_by_shutdown()
                    || self.cooler_suspending.load(Ordering::SeqCst)
                    || self.is_ble_cooler_poisoned()
                    || self.is_tx_journal_blocked()
                    || !self.allows_runtime_mutation()
                {
                    ok = false;
                    return;
                }
                let res = cooler.turn_off_led().is_ok();
                if res {
                    *self.lock_mutex(&self.lid_saved_wc_rgb) = None;
                }
                ok = res;
            },
        ) else {
            warn!("Failed to persist water_cooler_led off preference to settings");
            return false;
        };
        if !ok && !self.write_aborted_by_shutdown() {
            if !self.cooler_suspending.load(Ordering::SeqCst)
                && !self.is_tx_journal_blocked()
                && self.allows_runtime_mutation()
            {
                self.rollback_water_cooler_led_setting(&desired_led, &prev_led);
            } else if self.cooler_suspending.load(Ordering::SeqCst)
                || !self.allows_runtime_mutation()
            {
                warn!(
                    "Skipped water_cooler_led settings rollback due to suspend/lifecycle gate; marking mode_reapply_pending and PartialDegraded"
                );
                self.set_mode_reapply_pending(true);
                self.facade.state_store().commit_transition(|st| {
                    st.applied.mode_reapply_pending = true;
                    if *st.transition_status != ucc_daemon_core::TransitionStatus::Unknown {
                        *st.transition_status = ucc_daemon_core::TransitionStatus::PartialDegraded;
                    }
                });
            }
        }
        ok && !self.is_tx_journal_blocked()
    }

    pub(super) fn turn_off_water_cooler_fan_impl(&self) -> bool {
        let Some(_op_guard) = self.enter_hardware_op() else {
            return false;
        };
        let reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
        if self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || !self.allows_runtime_mutation()
            || self.facade.is_manual_thermal_override_blocked()
        {
            return false;
        }
        self.persist_and_apply_wc_manual_locked(reconcile_guard, Some(0), None, |ctrl| {
            ctrl.turn_off_manual_fan().is_ok()
        })
    }

    pub(super) fn turn_off_water_cooler_pump_impl(&self) -> bool {
        let Some(_op_guard) = self.enter_hardware_op() else {
            return false;
        };
        let reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
        if self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || !self.allows_runtime_mutation()
            || self.facade.is_manual_thermal_override_blocked()
        {
            return false;
        }
        self.persist_and_apply_wc_manual_locked(reconcile_guard, None, Some(4), |ctrl| {
            ctrl.turn_off_manual_pump().is_ok()
        })
    }

    pub(super) fn set_water_cooler_auto_control_impl(&self, enabled: bool) -> bool {
        if !enabled && self.facade.is_manual_thermal_override_blocked() {
            return false;
        }
        let Some(_op_guard) = self.enter_hardware_op() else {
            return false;
        };
        if self.is_tx_journal_blocked()
            || self.is_ble_cooler_poisoned()
            || (!enabled && self.facade.is_manual_thermal_override_blocked())
        {
            return false;
        }
        let reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
        if self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_ble_cooler_poisoned()
            || !self.allows_runtime_mutation()
            || self.is_tx_journal_blocked()
            || (!enabled && self.facade.is_manual_thermal_override_blocked())
        {
            return false;
        }
        let prev_auto = self.read_rw(&self.active_profile).fan.auto_control_wc;
        let (persisted, mut durability_unknown) = self
            .persist_active_profile_and_settings_deferred(
                |_| {},
                |prof| {
                    prof.fan.auto_control_wc = enabled;
                },
            );
        if !persisted || self.is_tx_journal_blocked() {
            drop(reconcile_guard);
            if durability_unknown {
                self.facade.mark_journal_durability_unknown();
            }
            return false;
        }
        let applied_result = {
            let mut ctrl = self.lock_mutex(&self.cooler_controller);
            if self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_ble_cooler_poisoned()
                || !self.allows_runtime_mutation()
                || self.is_tx_journal_blocked()
                || (!enabled && self.facade.is_manual_thermal_override_blocked())
            {
                None
            } else {
                let updated = {
                    let mut active = self.write_rw(&self.active_profile);
                    active.fan.auto_control_wc = enabled;
                    active.clone()
                };
                self.sync_latest_committed_profile(&updated);
                let next_mode = if enabled {
                    CoolerMode::Auto
                } else {
                    CoolerMode::Manual
                };
                let ch = ctrl.mode() != next_mode;
                ctrl.set_mode(next_mode);
                self.apply_active_cooler_targets_locked(&mut ctrl, &updated);
                Some((updated, ch))
            }
        };
        let Some((updated, changed)) = applied_result else {
            if !self.write_aborted_by_shutdown() {
                if !self.cooler_suspending.load(Ordering::SeqCst)
                    && !self.is_tx_journal_blocked()
                    && self.allows_runtime_mutation()
                {
                    let (rb_ok, rb_durability_unknown) = self
                        .persist_active_profile_and_settings_deferred(
                            |_| {},
                            |prof| {
                                prof.fan.auto_control_wc = prev_auto;
                            },
                        );
                    durability_unknown |= rb_durability_unknown;
                    if !rb_ok {
                        tracing::error!(
                            "Failed to roll back persisted water cooler auto_control_wc after gate abort"
                        );
                        drop(reconcile_guard);
                        self.set_mode_reapply_pending(true);
                        self.facade.mark_journal_durability_unknown();
                        return false;
                    }
                } else if self.cooler_suspending.load(Ordering::SeqCst)
                    || !self.allows_runtime_mutation()
                {
                    warn!(
                        "Skipped water cooler auto_control_wc rollback due to suspend/lifecycle gate; marking mode_reapply_pending and PartialDegraded"
                    );
                    drop(reconcile_guard);
                    if durability_unknown {
                        self.facade.mark_journal_durability_unknown();
                    }
                    self.set_mode_reapply_pending(true);
                    self.facade.state_store().commit_transition(|st| {
                        st.applied.mode_reapply_pending = true;
                        if *st.transition_status != ucc_daemon_core::TransitionStatus::Unknown {
                            *st.transition_status =
                                ucc_daemon_core::TransitionStatus::PartialDegraded;
                        }
                    });
                    return false;
                }
            }
            drop(reconcile_guard);
            if durability_unknown {
                self.facade.mark_journal_durability_unknown();
            }
            return false;
        };
        if !durability_unknown && !self.is_tx_journal_blocked() {
            self.emit_profile_changed(&updated);
            if changed {
                self.emit_signal(DbusSignalEvent::WaterCoolerStatusChanged {
                    status: if enabled { "auto" } else { "manual" }.to_string(),
                });
            }
        }
        drop(reconcile_guard);
        if durability_unknown {
            self.facade.mark_journal_durability_unknown();
        }
        !self.is_tx_journal_blocked()
    }

    /// Resolves base temporary fan curves under `hw_reconcile_lock` + `temporary_fan_curves`:
    /// uses `resolved_named` when a named fan profile is requested, otherwise preserves existing
    /// `temporary_fan_curves` if present, falling back to `active_profile` (`R10-3`).
    fn resolve_base_temporary_fan_curves_locked(
        &self,
        existing: Option<TemporaryFanCurves>,
        resolved_named: Option<&FanProfile>,
    ) -> TemporaryFanCurves {
        if let Some(fp) = resolved_named {
            return TemporaryFanCurves {
                cpu: fp.table_cpu.clone(),
                gpu: fp.table_gpu.clone(),
                water_cooler_fan: fp.table_water_cooler_fan.clone(),
                pump: fp.table_pump.clone(),
            };
        }
        if let Some(curves) = existing {
            return curves;
        }
        let active = self.read_rw(&self.active_profile).clone();
        let fallback = self.fan_profile_from_ucc_profile(&active);
        TemporaryFanCurves {
            cpu: fallback.table_cpu,
            gpu: fallback.table_gpu,
            water_cooler_fan: fallback.table_water_cooler_fan,
            pump: fallback.table_pump,
        }
    }

    pub(super) fn set_fan_profile_cpu_impl(&self, points_json: &str) -> bool {
        if self.facade.is_manual_thermal_override_blocked() {
            return false;
        }
        let Some(_op_guard) = self.enter_hardware_op() else {
            return false;
        };
        let Some(points) = Self::parse_fan_points_json(points_json) else {
            return false;
        };
        if FanCurve::new(points.clone())
            .and_then(|c| c.validate())
            .is_err()
        {
            return false;
        }
        let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
        if self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || !self.allows_runtime_mutation()
            || self.is_tx_journal_blocked()
            || self.facade.is_manual_thermal_override_blocked()
            || self.has_active_temp_fan_curves_lease()
        {
            return false;
        }
        let stale_lease_applied = self.facade.needs_temp_fan_curves_reconcile();
        let restored_profile = if stale_lease_applied {
            let prev_fp_id = self.lock_mutex(&self.temporary_saved_fan_profile_id).take();
            prev_fp_id.map(|prev_fp_id| {
                let mut active = self.write_rw(&self.active_profile);
                active.fan.fan_profile = prev_fp_id;
                active.clone()
            })
        } else {
            None
        };
        let mut temp_curves = self.lock_mutex(&self.temporary_fan_curves);
        let base_existing = if stale_lease_applied {
            let _ = temp_curves.take();
            None
        } else {
            temp_curves.take()
        };
        let mut curves = self.resolve_base_temporary_fan_curves_locked(base_existing, None);
        curves.cpu = points;
        *temp_curves = Some(curves.clone());
        self.lock_mutex(&self.fan_controller)
            .apply_temporary_curves(curves);
        self.facade.clear_applied_temp_fan_lease();
        if let Some(updated) = restored_profile {
            self.sync_latest_committed_profile(&updated);
            self.emit_profile_changed(&updated);
        }
        true
    }

    pub(super) fn set_fan_profile_dgpu_impl(&self, points_json: &str) -> bool {
        if self.facade.is_manual_thermal_override_blocked() {
            return false;
        }
        let Some(_op_guard) = self.enter_hardware_op() else {
            return false;
        };
        let Some(points) = Self::parse_fan_points_json(points_json) else {
            return false;
        };
        if FanCurve::new(points.clone())
            .and_then(|c| c.validate())
            .is_err()
        {
            return false;
        }
        let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
        if self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || !self.allows_runtime_mutation()
            || self.is_tx_journal_blocked()
            || self.facade.is_manual_thermal_override_blocked()
            || self.has_active_temp_fan_curves_lease()
        {
            return false;
        }
        let stale_lease_applied = self.facade.needs_temp_fan_curves_reconcile();
        let restored_profile = if stale_lease_applied {
            let prev_fp_id = self.lock_mutex(&self.temporary_saved_fan_profile_id).take();
            prev_fp_id.map(|prev_fp_id| {
                let mut active = self.write_rw(&self.active_profile);
                active.fan.fan_profile = prev_fp_id;
                active.clone()
            })
        } else {
            None
        };
        let mut temp_curves = self.lock_mutex(&self.temporary_fan_curves);
        let base_existing = if stale_lease_applied {
            let _ = temp_curves.take();
            None
        } else {
            temp_curves.take()
        };
        let mut curves = self.resolve_base_temporary_fan_curves_locked(base_existing, None);
        curves.gpu = points;
        *temp_curves = Some(curves.clone());
        self.lock_mutex(&self.fan_controller)
            .apply_temporary_curves(curves);
        self.facade.clear_applied_temp_fan_lease();
        if let Some(updated) = restored_profile {
            self.sync_latest_committed_profile(&updated);
            self.emit_profile_changed(&updated);
        }
        true
    }

    pub(super) fn apply_fan_profiles_impl(&self, fan_profiles_json: &str) -> bool {
        self.apply_fan_profiles_impl_inner(fan_profiles_json, false, false)
    }

    pub(super) fn apply_fan_profiles_legacy_impl(&self, fan_profiles_json: &str) -> bool {
        self.apply_fan_profiles_impl_inner(fan_profiles_json, true, true)
    }

    fn apply_fan_profiles_impl_inner(
        &self,
        fan_profiles_json: &str,
        reject_if_leased: bool,
        clear_applied_lease: bool,
    ) -> bool {
        if self.facade.is_manual_thermal_override_blocked() {
            return false;
        }
        let Some(_op_guard) = self.enter_hardware_op() else {
            return false;
        };
        if fan_profiles_json.len() > 1024 * 1024 {
            return false;
        }
        let Ok(mut raw_val) = serde_json::from_str::<Value>(fan_profiles_json) else {
            return false;
        };
        if let Some(obj) = raw_val.as_object_mut() {
            for key in [
                "cpu",
                "tableCPU",
                "gpu",
                "tableGPU",
                "waterCoolerFan",
                "tableWaterCoolerFan",
                "pump",
                "tablePump",
            ] {
                if let Some(Value::Array(pts)) = obj.get_mut(key) {
                    if !round_point_array_coords(pts) {
                        return false;
                    }
                }
            }
        }
        let Ok(dto) = serde_json::from_value::<ApplyFanProfilesDto>(raw_val) else {
            return false;
        };

        let mut any_curve = false;
        for pts in [&dto.cpu, &dto.gpu, &dto.water_cooler_fan]
            .into_iter()
            .flatten()
        {
            if !pts.is_empty() {
                if FanCurve::new(pts.clone())
                    .and_then(|c| c.validate())
                    .is_err()
                {
                    return false;
                }
                any_curve = true;
            }
        }
        if let Some(ref pts) = dto.pump {
            if !pts.is_empty() {
                if PumpPoint::validate_slice(pts).is_err() {
                    return false;
                }
                any_curve = true;
            }
        }

        let fan_profile_id = dto
            .fan_profile_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        if !any_curve && fan_profile_id.is_none() {
            return false;
        }

        let resolved_named = match fan_profile_id.as_deref() {
            Some(fp_id) => {
                let Some(fp) = self.resolve_named_fan_profile(fp_id) else {
                    return false;
                };
                Some(fp)
            }
            None => None,
        };

        {
            let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
            if self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || !self.allows_runtime_mutation()
                || self.is_tx_journal_blocked()
                || self.facade.is_manual_thermal_override_blocked()
                || (reject_if_leased && self.has_active_temp_fan_curves_lease())
            {
                return false;
            }
            let stale_lease_applied = self.facade.needs_temp_fan_curves_reconcile();
            let discard_stale = !clear_applied_lease || stale_lease_applied;
            let mut temp_guard = self.lock_mutex(&self.temporary_fan_curves);
            let restored_profile = if discard_stale && resolved_named.is_none() {
                let prev_fp_id = self.lock_mutex(&self.temporary_saved_fan_profile_id).take();
                prev_fp_id.map(|prev_fp_id| {
                    let mut active = self.write_rw(&self.active_profile);
                    active.fan.fan_profile = prev_fp_id;
                    active.clone()
                })
            } else {
                None
            };
            let base_existing = if !discard_stale {
                temp_guard.take()
            } else {
                let _ = temp_guard.take();
                None
            };
            let mut curves = self
                .resolve_base_temporary_fan_curves_locked(base_existing, resolved_named.as_ref());
            if any_curve {
                if let Some(cpu) = dto.cpu.filter(|v| !v.is_empty()) {
                    curves.cpu = cpu;
                }
                if let Some(gpu) = dto.gpu.filter(|v| !v.is_empty()) {
                    curves.gpu = gpu;
                }
                if let Some(wc_fan) = dto.water_cooler_fan.filter(|v| !v.is_empty()) {
                    curves.water_cooler_fan = wc_fan;
                }
                if let Some(pump) = dto.pump.filter(|v| !v.is_empty()) {
                    curves.pump = pump;
                }
            }
            *temp_guard = Some(curves.clone());
            self.lock_mutex(&self.fan_controller)
                .apply_temporary_curves(curves);
            if clear_applied_lease {
                self.facade.clear_applied_temp_fan_lease();
            }

            if let Some(fp) = resolved_named {
                let updated = {
                    let mut saved = self.lock_mutex(&self.temporary_saved_fan_profile_id);
                    let mut active = self.write_rw(&self.active_profile);
                    if saved.is_none() {
                        *saved = Some(active.fan.fan_profile.clone());
                    }
                    active.fan.fan_profile = fp.id;
                    active.clone()
                };
                self.emit_profile_changed(&updated);
            } else if let Some(updated) = restored_profile {
                self.sync_latest_committed_profile(&updated);
                self.emit_profile_changed(&updated);
            }
            drop(temp_guard);
        }

        self.tick_fans_once_in_place();
        true
    }

    pub(super) fn has_temporary_fan_curves_impl(&self) -> bool {
        self.lock_mutex(&self.fan_controller).has_temporary_curves()
    }

    pub(super) fn revert_fan_profiles_impl(&self) -> bool {
        self.revert_fan_profiles_impl_inner(false)
    }

    pub(super) fn revert_fan_profiles_legacy_impl(&self) -> bool {
        self.revert_fan_profiles_impl_inner(true)
    }

    fn revert_fan_profiles_impl_inner(&self, reject_if_leased: bool) -> bool {
        let Some(_op_guard) = self.enter_hardware_op() else {
            return false;
        };
        {
            let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
            if self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || !self.allows_runtime_mutation()
                || self.is_tx_journal_blocked()
                || (reject_if_leased && self.has_active_temp_fan_curves_lease())
            {
                return false;
            }
            {
                let mut temp_guard = self.lock_mutex(&self.temporary_fan_curves);
                *temp_guard = None;
                self.lock_mutex(&self.fan_controller)
                    .clear_temporary_curves();
                self.facade.clear_applied_temp_fan_lease();
            }
            let orig_fp_id = self.lock_mutex(&self.temporary_saved_fan_profile_id).take();
            if let Some(orig_fp_id) = orig_fp_id {
                let updated = {
                    let mut active = self.write_rw(&self.active_profile);
                    active.fan.fan_profile = orig_fp_id;
                    active.clone()
                };
                self.sync_latest_committed_profile(&updated);
                let resolved = self.fan_profile_from_ucc_profile(&updated);
                self.lock_mutex(&self.fan_controller).set_profile(resolved);
                self.emit_profile_changed(&updated);
            }
        }
        self.tick_fans_once_in_place();
        true
    }

    pub(super) fn save_custom_fan_profile_impl(
        &self,
        id: &str,
        name: &str,
        json_str: &str,
    ) -> bool {
        let Some(_op_guard) = self.enter_hardware_op() else {
            return false;
        };
        if ucc_config::is_read_only_preview()
            || self.shutting_down.load(Ordering::SeqCst)
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_tx_journal_blocked()
            || !self.allows_runtime_mutation()
            || json_str.len() > 1024 * 1024
        {
            return false;
        }
        let id = id.trim();
        if id.is_empty()
            || !ucc_dbus::is_valid_profile_label(id)
            || !ucc_dbus::is_valid_profile_label(name.trim())
            || name.chars().any(char::is_control)
            || json_str.trim().is_empty()
        {
            return false;
        }
        if self.is_builtin_fan_profile_key(id) || self.is_builtin_fan_profile_key(name) {
            return false;
        }
        let Ok(parsed_val) = serde_json::from_str::<Value>(json_str) else {
            return false;
        };
        let Some((fp, normalized_val)) =
            normalize_and_parse_custom_fan_profile(id, name, &parsed_val)
        else {
            return false;
        };
        if self.is_builtin_fan_profile_key(&fp.id) || self.is_builtin_fan_profile_key(&fp.name) {
            return false;
        }

        let normalized_for_cache = normalized_val.clone();
        if self
            .update_settings_with_commit(
                |s| {
                    if self.is_tx_journal_blocked()
                        || self.cooler_suspending.load(Ordering::SeqCst)
                        || !self.allows_runtime_mutation()
                    {
                        return None;
                    }
                    let map = s.custom_fan_profiles.get_or_insert_with(HashMap::new);
                    if !map.contains_key(id) && map.len() >= MAX_CUSTOM_FAN_PROFILES {
                        warn!(
                            id,
                            limit = MAX_CUSTOM_FAN_PROFILES,
                            "save_custom_fan_profile rejected: custom fan profile limit reached"
                        );
                        return None;
                    }
                    map.insert(
                        id.to_string(),
                        ucc_config::CustomFanProfile {
                            id: id.to_string(),
                            name: fp.name.clone(),
                            json: normalized_val,
                        },
                    );
                    for prof in s.profiles.values_mut() {
                        let key = prof.fan.fan_profile.trim();
                        if key.eq_ignore_ascii_case(id) || key.eq_ignore_ascii_case(&fp.name) {
                            Self::apply_fan_tables_to_profile(prof, &fp, true);
                        }
                    }
                    Some(())
                },
                || {
                    self.write_rw(&self.custom_fan_profiles)
                        .insert(id.to_string(), fp.clone());
                    self.lock_mutex(&self.custom_fan_profile_cache).insert(
                        id.to_string(),
                        (fp.name.clone(), normalized_for_cache, fp.clone()),
                    );
                },
            )
            .is_none()
            || self.is_tx_journal_blocked()
        {
            return false;
        }

        let mut live_update_aborted = false;
        let should_tick = {
            let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
            if self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_tx_journal_blocked()
                || !self.allows_runtime_mutation()
            {
                let affects_active = {
                    let active = self.read_rw(&self.active_profile);
                    let key = active.fan.fan_profile.trim();
                    key.eq_ignore_ascii_case(id) || key.eq_ignore_ascii_case(&fp.name)
                };
                if affects_active {
                    live_update_aborted = true;
                }
                false
            } else {
                let lease_active = self.has_active_temp_fan_curves_lease();
                let has_temporary_override = self
                    .lock_mutex(&self.temporary_saved_fan_profile_id)
                    .is_some();
                if has_temporary_override {
                    if lease_active {
                        false
                    } else {
                        let matches_active = {
                            let active = self.read_rw(&self.active_profile);
                            let key = active.fan.fan_profile.trim();
                            key.eq_ignore_ascii_case(id) || key.eq_ignore_ascii_case(&fp.name)
                        };
                        if matches_active {
                            let curves = TemporaryFanCurves {
                                cpu: fp.table_cpu.clone(),
                                gpu: fp.table_gpu.clone(),
                                water_cooler_fan: fp.table_water_cooler_fan.clone(),
                                pump: fp.table_pump.clone(),
                            };
                            let mut temp_guard = self.lock_mutex(&self.temporary_fan_curves);
                            *temp_guard = Some(curves.clone());
                            self.lock_mutex(&self.fan_controller)
                                .apply_temporary_curves(curves);
                            true
                        } else {
                            false
                        }
                    }
                } else {
                    let updated_active = {
                        let mut active = self.write_rw(&self.active_profile);
                        let key = active.fan.fan_profile.trim();
                        if key.eq_ignore_ascii_case(id) || key.eq_ignore_ascii_case(&fp.name) {
                            Self::apply_fan_tables_to_profile(&mut active, &fp, true);
                            Some(active.clone())
                        } else {
                            None
                        }
                    };
                    if let Some(updated) = updated_active {
                        self.sync_latest_committed_profile(&updated);
                        if !lease_active {
                            let mut temp_guard = self.lock_mutex(&self.temporary_fan_curves);
                            *temp_guard = None;
                            self.lock_mutex(&self.fan_controller)
                                .clear_temporary_curves();
                            self.facade.clear_applied_temp_fan_lease();
                        }
                        let resolved = self.fan_profile_from_ucc_profile(&updated);
                        self.lock_mutex(&self.fan_controller).set_profile(resolved);
                        self.emit_profile_changed(&updated);
                        !lease_active
                    } else {
                        false
                    }
                }
            }
        };
        if live_update_aborted {
            self.set_mode_reapply_pending(true);
            let _ = self
                .facade
                .state_store()
                .try_commit_transition_result(None, |st| {
                    st.applied.mode_reapply_pending = true;
                    if *st.transition_status != ucc_daemon_core::TransitionStatus::Unknown {
                        *st.transition_status = ucc_daemon_core::TransitionStatus::PartialDegraded;
                    }
                    Ok::<_, ()>(())
                });
        }
        if should_tick {
            if self.water_cooler_enabled.load(Ordering::SeqCst) {
                self.replay_active_cooler_profile();
            }
            self.tick_fans_once_in_place();
        }
        if self.facade.needs_temp_fan_curves_reconcile() {
            self.notify_power_event();
        }
        !live_update_aborted && !self.is_tx_journal_blocked()
    }

    pub(super) fn delete_custom_fan_profile_impl(&self, id: &str) -> bool {
        let id = id.trim();
        let Some(_op_guard) = self.enter_hardware_op() else {
            return false;
        };
        if ucc_config::is_read_only_preview()
            || self.shutting_down.load(Ordering::SeqCst)
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_tx_journal_blocked()
            || !self.allows_runtime_mutation()
        {
            return false;
        }
        if self
            .update_settings_with_commit(
                |s| {
                    if self.is_tx_journal_blocked()
                        || self.cooler_suspending.load(Ordering::SeqCst)
                        || !self.allows_runtime_mutation()
                    {
                        return None;
                    }
                    s.custom_fan_profiles
                        .as_mut()
                        .and_then(|m| m.remove(id))
                        .map(|_| ())
                },
                || {
                    self.write_rw(&self.custom_fan_profiles).remove(id);
                    self.lock_mutex(&self.custom_fan_profile_cache).remove(id);
                },
            )
            .is_none()
        {
            return false;
        }
        !self.is_tx_journal_blocked()
    }

    /// Toggles platform water-cooler `PWUP` when supported by the active backend (`M14` / `ADR-05`).
    pub(super) fn sync_water_cooler_pwup(&self, enabled: bool) {
        if ucc_config::is_read_only_preview() || self.is_vendor_unsupported() {
            return;
        }
        if self.is_ec_poisoned()
            || self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || !self.allows_runtime_mutation()
        {
            if !enabled && !self.water_cooler_connected.load(Ordering::SeqCst) {
                self.pwup_disable_pending.store(true, Ordering::SeqCst);
            }
            return;
        }
        if enabled
            && (!self.water_cooler_connected.load(Ordering::SeqCst) || self.is_tx_journal_blocked())
        {
            return;
        }
        if !enabled && self.water_cooler_connected.load(Ordering::SeqCst) {
            return;
        }
        let mut completed = false;
        let arbited = self.run_arbited_write(
            ucc_daemon_core::HardwareDomain::Ec,
            ucc_daemon_core::ArbiterPriority::P2Interactive,
            || {
                let Some(_op_guard) = self.enter_hardware_op() else {
                    return;
                };
                let _cooler_guard = self.lock_mutex(&self.cooler_controller);
                if self.is_ec_poisoned()
                    || self.write_aborted_by_shutdown()
                    || self.cooler_suspending.load(Ordering::SeqCst)
                    || !self.allows_runtime_mutation()
                {
                    return;
                }
                if enabled
                    && (!self.water_cooler_connected.load(Ordering::SeqCst)
                        || self.is_tx_journal_blocked())
                {
                    return;
                }
                if !enabled && self.water_cooler_connected.load(Ordering::SeqCst) {
                    self.pwup_disable_pending.store(false, Ordering::SeqCst);
                    completed = true;
                    return;
                }
                let level = if enabled {
                    match self.platform.read_pwup_level() {
                        Ok(raw) if raw > 0 => {
                            raw.min(ucc_hardware::uwcc::uapi::UWCC_PWUP_MAX_LEVEL)
                        }
                        Ok(_) | Err(ucc_hardware::PlatformError::Unsupported(_)) => 1,
                        Err(err) => {
                            debug!(
                                "Failed to read EC PWUP level (0x07C7 BIT(4..2)), falling back to level 1: {err}"
                            );
                            1
                        }
                    }
                } else {
                    0
                };
                match self.platform.set_pwup(enabled, level) {
                    Ok(()) => {
                        completed = true;
                        let still_connected = self.water_cooler_connected.load(Ordering::SeqCst);
                        self.pwup_disable_pending
                            .store(enabled && !still_connected, Ordering::SeqCst);
                        self.invalidate_nvml_power_caches();
                        debug!(
                            enabled,
                            level, "Updated platform PWUP state for water cooler"
                        );
                    }
                    Err(ucc_hardware::PlatformError::Unsupported(_)) => {
                        completed = true;
                        self.pwup_disable_pending.store(false, Ordering::SeqCst);
                    }
                    Err(err) => {
                        warn!(
                            enabled,
                            level, "Failed to update platform PWUP state: {err}"
                        );
                    }
                }
            },
        );
        if !enabled
            && (!completed || arbited.is_none())
            && !self.water_cooler_connected.load(Ordering::SeqCst)
        {
            self.pwup_disable_pending.store(true, Ordering::SeqCst);
        }
    }

    pub fn set_cooler_connected_state(&self, connected: bool) {
        self.water_cooler_connected
            .store(connected, Ordering::SeqCst);
        let skip_hw = self.shutting_down.load(Ordering::SeqCst)
            || self.cooler_suspending.load(Ordering::SeqCst);
        let mut cooler = self.lock_mutex(&self.cooler_controller);
        if connected {
            if !skip_hw {
                self.apply_lid_blank_to_wc_if_closed_locked(&mut cooler);
            }
            cooler.on_connected();
        } else {
            cooler.on_disconnected();
        }
        drop(cooler);
        if skip_hw {
            if !connected {
                self.pwup_disable_pending.store(true, Ordering::SeqCst);
            }
            return;
        }
        self.sync_water_cooler_pwup(connected);
    }

    pub fn cooler_desired_rgb(&self) -> ucc_hardware::RgbTarget {
        self.lock_mutex(&self.cooler_controller)
            .desired_rgb_target()
    }

    /// Flushes ready BLE cooler commands using the current monotonic clock,
    /// enforcing the 80ms [`ucc_hardware::BLE_WRITE_GAP`] rate-limiter.
    pub fn drain_cooler_commands(&self) -> Vec<[u8; 8]> {
        self.drain_cooler_commands_at(self.clock.now())
    }

    /// Flushes ready BLE cooler commands evaluated at an explicit monotonic timestamp `now`.
    ///
    /// Preserves the 80ms [`ucc_hardware::BLE_WRITE_GAP`] rate-limiter identically to
    /// [`Self::drain_cooler_commands`] while enabling deterministic, sleep-free tests.
    pub fn drain_cooler_commands_at(&self, now: Instant) -> Vec<[u8; 8]> {
        let mut cooler = self.lock_mutex(&self.cooler_controller);
        if cooler.pending_len() == 0 {
            return Vec::new();
        }
        let sink = MockBleTransport::new(true);
        let _ = cooler.flush_ready(&sink, now);
        sink.packets()
    }

    /// Atomically checks `is_overheat_override_active()` and drains ready packets
    /// under a single `cooler_controller` lock acquisition (`R23-R7-04`, `R2-R4-01`).
    ///
    /// Returns all ready packets without dropping non-emergency ones; the BLE worker's
    /// [`BlePendingPacketQueue`] retains non-emergency packets until runtime admission
    /// resumes while immediately emitting emergency failsafe packets.
    #[cfg(unix)]
    fn drain_cooler_commands_if_overheat(&self) -> Vec<[u8; 8]> {
        let now = self.clock.now();
        let mut cooler = self.lock_mutex(&self.cooler_controller);
        if !cooler.is_overheat_override_active() || cooler.pending_len() == 0 {
            return Vec::new();
        }
        let sink = MockBleTransport::new(true);
        let _ = cooler.flush_ready(&sink, now);
        sink.packets()
    }
}

#[cfg(unix)]
async fn sync_wc_power_and_targets(
    backend: &Arc<LiveUccdBackend>,
    replay_targets: bool,
    stop_rx: &mut tokio::sync::watch::Receiver<bool>,
) {
    let b = Arc::clone(backend);
    let res = tokio::select! {
        biased;
        _ = stop_rx.wait_for(|&stopped| stopped) => return,
        r = tokio::time::timeout(
            Duration::from_secs(10),
            crate::orchestrator::run_detached_blocking("uccd-wc-sync", move || {
                if let Some(_g) = b.enter_worker_hw_op() {
                    if !b.cooler_suspending.load(Ordering::SeqCst) {
                        b.reconcile_power_state(false);
                        if replay_targets {
                            b.replay_active_cooler_profile();
                        }
                    }
                }
            }),
        ) => r,
    };
    match res {
        Ok(Ok(())) => {}
        Ok(Err(err)) => warn!("sync_wc_power_and_targets blocking task failed: {err}"),
        Err(_) => warn!("sync_wc_power_and_targets blocking task timed out"),
    }
}

#[cfg(unix)]
async fn sync_wc_pwup_blocking(
    backend: &Arc<LiveUccdBackend>,
    enabled: bool,
    stop_rx: &mut tokio::sync::watch::Receiver<bool>,
) {
    let b = Arc::clone(backend);
    let res = tokio::select! {
        biased;
        _ = stop_rx.wait_for(|&stopped| stopped) => return,
        r = tokio::time::timeout(
            Duration::from_secs(10),
            crate::orchestrator::run_detached_blocking("uccd-wc-pwup", move || {
                if let Some(_guard) = b.enter_worker_hw_op() {
                    b.sync_water_cooler_pwup(enabled);
                }
            }),
        ) => r,
    };
    match res {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            if !enabled && !backend.water_cooler_connected.load(Ordering::SeqCst) {
                backend.pwup_disable_pending.store(true, Ordering::SeqCst);
            }
            warn!(
                enabled,
                "sync_water_cooler_pwup blocking task failed: {err}"
            );
        }
        Err(_) => {
            if !enabled && !backend.water_cooler_connected.load(Ordering::SeqCst) {
                backend.pwup_disable_pending.store(true, Ordering::SeqCst);
            }
            warn!(enabled, "sync_water_cooler_pwup blocking task timed out");
        }
    }
}

#[cfg(any(unix, test))]
fn is_emergency_wc_packet(pkt: &[u8; 8]) -> bool {
    let fan_100 = ucc_hardware::CoolerPacketEncoder::fan_speed(100).ok();
    let pump_v11 =
        ucc_hardware::CoolerPacketEncoder::pump_voltage(ucc_hardware::PumpVoltage::V11).ok();
    Some(*pkt) == fan_100 || Some(*pkt) == pump_v11
}

/// Local BLE worker buffer that preserves drained packets across transient admission
/// aborts and overheat emergency-only filtering (`R2-R4-01`).
///
/// Coalesces by the LCT command opcode (`pkt[1]`) so newer target state for a subsystem
/// supersedes older queued packets while unrelated subsystems remain preserved.
#[cfg(any(unix, test))]
#[derive(Default)]
struct BlePendingPacketQueue {
    packets: VecDeque<[u8; 8]>,
}

#[cfg(any(unix, test))]
impl BlePendingPacketQueue {
    fn push_coalesced(&mut self, pkt: [u8; 8]) {
        let opcode = pkt[1];
        if !is_emergency_wc_packet(&pkt)
            && self
                .packets
                .iter()
                .any(|existing| existing[1] == opcode && is_emergency_wc_packet(existing))
        {
            return;
        }
        self.packets.retain(|existing| existing[1] != opcode);
        self.packets.push_back(pkt);
    }

    fn extend_coalesced(&mut self, packets: impl IntoIterator<Item = [u8; 8]>) {
        for pkt in packets {
            self.push_coalesced(pkt);
        }
    }

    fn requeue_front(&mut self, pkt: [u8; 8]) {
        let opcode = pkt[1];
        if !self.packets.iter().any(|existing| existing[1] == opcode) {
            self.packets.push_front(pkt);
        }
    }

    fn pop_next(&mut self, allow_runtime: bool, allow_emergency: bool) -> Option<[u8; 8]> {
        if allow_runtime {
            self.packets.pop_front()
        } else if allow_emergency {
            let idx = self.packets.iter().position(is_emergency_wc_packet)?;
            self.packets.remove(idx)
        } else {
            None
        }
    }

    fn has_eligible(&self, allow_runtime: bool, allow_emergency: bool) -> bool {
        if allow_runtime {
            !self.packets.is_empty()
        } else if allow_emergency {
            self.packets.iter().any(is_emergency_wc_packet)
        } else {
            false
        }
    }

    #[cfg(unix)]
    fn clear(&mut self) {
        self.packets.clear();
    }
}

/// Asynchronous BlueZ BLE GATT worker loop for external liquid coolers (`ISSUE-02`).
#[cfg(not(unix))]
pub async fn run_water_cooler_ble_loop(
    _connection: zbus::Connection,
    _backend: Arc<LiveUccdBackend>,
    _stop_rx: watch::Receiver<bool>,
) {
    // BlueZ D-Bus is Unix-only; Windows uses WinRT GATT (`LiveWinRtGattBridge`).
}

/// Asynchronous BlueZ BLE GATT worker loop for external liquid coolers (`ISSUE-02`).
#[cfg(unix)]
pub async fn run_water_cooler_ble_loop(
    connection: zbus::Connection,
    backend: Arc<LiveUccdBackend>,
    mut stop_rx: watch::Receiver<bool>,
) {
    const BLE_BACKOFF_MS: &[u64] = &[500, 2000, 5000, 10000];
    let client = BluezCoolerClient::new_system(connection);
    let mut active_session: Option<BluezGattSession> = None;
    let mut connect_since: Option<Instant> = None;
    let mut disconnect_since: Option<Instant> = None;
    let mut last_conn_check: Option<Instant> = None;
    let mut last_ble_write_done: Option<Instant> = None;
    let mut backoff_idx: usize = 0;
    let mut last_wc_enabled = backend.water_cooler_enabled.load(Ordering::SeqCst);
    let mut sig_rx = backend.subscribe_signals();
    let mut sig_closed = false;
    let mut pending_ble_packets = BlePendingPacketQueue::default();

    loop {
        if *stop_rx.borrow() || backend.shutting_down.load(Ordering::SeqCst) {
            break;
        }
        if backend.cooler_suspending.load(Ordering::SeqCst) {
            let had_session = if let Some(sess) = active_session.take() {
                let _ = tokio::time::timeout(Duration::from_secs(3), sess.disconnect()).await;
                true
            } else {
                false
            };
            connect_since = None;
            disconnect_since = None;
            last_conn_check = None;
            last_ble_write_done = None;
            pending_ble_packets.clear();
            backoff_idx = 0;
            {
                let mut cooler = backend.lock_mutex(&backend.cooler_controller);
                if had_session || cooler.state() != CoolerState::Disconnected {
                    cooler.on_disconnected();
                }
            }
            // P0 suspend handoff (`on_system_suspend_epoch`) already fenced EC and cleared
            // PWUP via the P0 triad; never issue an extra EC write while `cooler_suspending`
            // is active.
            let was_connected = backend.water_cooler_connected.swap(false, Ordering::SeqCst);
            if was_connected {
                backend.emit_signal(DbusSignalEvent::WaterCoolerStatusChanged {
                    status: "disconnected".to_string(),
                });
            }
            tokio::select! {
                biased;
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() {
                        break;
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
            continue;
        }
        let wc_enabled = backend.water_cooler_enabled.load(Ordering::SeqCst);
        if wc_enabled != last_wc_enabled {
            last_wc_enabled = wc_enabled;
            backoff_idx = 0;
        }
        let mut had_activity = false;
        if !wc_enabled {
            let had_session = if let Some(sess) = active_session.take() {
                let _ = tokio::time::timeout(Duration::from_secs(3), sess.disconnect()).await;
                had_activity = true;
                true
            } else {
                false
            };
            connect_since = None;
            disconnect_since = None;
            last_conn_check = None;
            last_ble_write_done = None;
            pending_ble_packets.clear();
            {
                let mut cooler = backend.lock_mutex(&backend.cooler_controller);
                if had_session || cooler.state() != CoolerState::Disconnected {
                    cooler.on_disconnected();
                }
            }
            if backend.water_cooler_connected.swap(false, Ordering::SeqCst) {
                sync_wc_pwup_blocking(&backend, false, &mut stop_rx).await;
                backend.emit_signal(DbusSignalEvent::WaterCoolerStatusChanged {
                    status: "disconnected".to_string(),
                });
                sync_wc_power_and_targets(&backend, false, &mut stop_rx).await;
                had_activity = true;
            }
        } else if active_session.is_none()
            && backend.allows_runtime_mutation()
            && !backend.is_tx_journal_blocked()
            && !backend.is_ble_cooler_poisoned()
        {
            let debounce_remaining = disconnect_since.and_then(|since| {
                backend
                    .water_cooler_connected
                    .load(Ordering::SeqCst)
                    .then(|| {
                        WC_DISCONNECT_DEBOUNCE.saturating_sub(backend.clock.elapsed_since(since))
                    })
            });
            let connect_timeout = match debounce_remaining {
                Some(rem) if rem.is_zero() => None,
                Some(rem) => Some(BLE_DISCOVER_CONNECT_TIMEOUT.min(rem)),
                None => Some(BLE_DISCOVER_CONNECT_TIMEOUT),
            };
            if let Some(connect_timeout) = connect_timeout {
                let saved = tokio::select! {
                    biased;
                    changed = stop_rx.changed() => {
                        if changed.is_err() || *stop_rx.borrow() {
                            break;
                        }
                        continue;
                    }
                    res = tokio::time::timeout(
                        Duration::from_secs(2),
                        crate::orchestrator::run_detached_blocking_value("uccd-wc-cfg", || {
                            load_saved_cooler_identity(&default_aquaris_config_path())
                        }),
                    ) => match res {
                        Ok(Ok(v)) => v,
                        Ok(Err(err)) => {
                            warn!("load_saved_cooler_identity blocking task failed: {err}");
                            None
                        }
                        Err(_) => {
                            warn!("load_saved_cooler_identity blocking task timed out");
                            None
                        }
                    },
                };
                let connect_res = tokio::select! {
                    biased;
                    changed = stop_rx.changed() => {
                        if changed.is_err()
                            || *stop_rx.borrow()
                            || backend.shutting_down.load(Ordering::SeqCst)
                        {
                            break;
                        }
                        continue;
                    }
                    res = tokio::time::timeout(
                        connect_timeout,
                        client.discover_and_connect(saved.as_ref(), 4, Duration::from_millis(250)),
                    ) => res,
                };
                match connect_res {
                    Ok(Ok((chosen, sess))) => {
                        if backend.cooler_suspending.load(Ordering::SeqCst)
                            || !backend.water_cooler_enabled.load(Ordering::SeqCst)
                            || !backend.allows_runtime_mutation()
                            || backend.is_tx_journal_blocked()
                            || backend.is_ble_cooler_poisoned()
                            || *stop_rx.borrow()
                            || backend.shutting_down.load(Ordering::SeqCst)
                        {
                            let _ = tokio::time::timeout(Duration::from_secs(3), sess.disconnect())
                                .await;
                            continue;
                        }
                        active_session = Some(sess);
                        disconnect_since = None;
                        connect_since.get_or_insert_with(|| backend.clock.now());
                        last_conn_check = None;
                        last_ble_write_done = None;
                        had_activity = true;
                        {
                            let mut cooler = backend.lock_mutex(&backend.cooler_controller);
                            backend.apply_lid_blank_to_wc_if_closed_locked(&mut cooler);
                            cooler.on_connected();
                        }
                        debug!("Connected to BLE water cooler {}", chosen.name);
                    }
                    Ok(Err(ucc_hardware::CoolerError::NotConnected)) => {
                        connect_since = None;
                    }
                    Ok(Err(e)) => {
                        warn!("BLE water cooler discover_and_connect failed: {e}");
                        connect_since = None;
                    }
                    Err(_) => {
                        if debounce_remaining.is_some() {
                            debug!(
                            "BLE water cooler reconnect paused at disconnect debounce deadline ({}ms)",
                            connect_timeout.as_millis()
                        );
                        } else {
                            warn!(
                                "BLE water cooler discover_and_connect timed out after {}s",
                                connect_timeout.as_secs()
                            );
                        }
                        connect_since = None;
                    }
                }
            }
        } else if active_session.is_some() {
            had_activity = true;
            let controller_connected =
                backend.lock_mutex(&backend.cooler_controller).state() == CoolerState::Connected;
            let confirmed_connected = backend.water_cooler_connected.load(Ordering::SeqCst);
            let need_conn_check = !confirmed_connected
                || last_conn_check
                    .is_none_or(|t| backend.clock.elapsed_since(t) >= BLE_CONN_CHECK_INTERVAL);
            let session_connected = if controller_connected {
                if need_conn_check {
                    let connected = match active_session.as_ref() {
                        Some(sess) => {
                            let check_res = tokio::select! {
                                biased;
                                changed = stop_rx.changed() => {
                                    if changed.is_err()
                                        || *stop_rx.borrow()
                                        || backend.shutting_down.load(Ordering::SeqCst)
                                    {
                                        break;
                                    }
                                    continue;
                                }
                                res = tokio::time::timeout(
                                    Duration::from_secs(3),
                                    sess.is_connected(),
                                ) => res,
                            };
                            match check_res {
                                Ok(v) => v,
                                Err(_) => {
                                    warn!("BLE water cooler is_connected timed out after 3s");
                                    false
                                }
                            }
                        }
                        None => false,
                    };
                    if connected {
                        last_conn_check = Some(backend.clock.now());
                    }
                    connected
                } else {
                    true
                }
            } else {
                false
            };

            if backend.cooler_suspending.load(Ordering::SeqCst)
                || !backend.water_cooler_enabled.load(Ordering::SeqCst)
                || *stop_rx.borrow()
                || backend.shutting_down.load(Ordering::SeqCst)
            {
                continue;
            }

            if !controller_connected || !session_connected {
                if let Some(sess) = active_session.take() {
                    let _ = tokio::time::timeout(Duration::from_secs(3), sess.disconnect()).await;
                }
                connect_since = None;
                last_conn_check = None;
                last_ble_write_done = None;
                pending_ble_packets.clear();
                disconnect_since.get_or_insert_with(|| backend.clock.now());
                backend
                    .lock_mutex(&backend.cooler_controller)
                    .on_disconnected();
            } else {
                if let Some(since) = connect_since {
                    if backend.clock.elapsed_since(since) >= WC_CONNECT_DEBOUNCE
                        && backend.allows_runtime_mutation()
                        && !backend.is_tx_journal_blocked()
                        && !backend.is_ble_cooler_poisoned()
                        && !backend.water_cooler_connected.swap(true, Ordering::SeqCst)
                    {
                        sync_wc_pwup_blocking(&backend, true, &mut stop_rx).await;
                        if backend.cooler_suspending.load(Ordering::SeqCst)
                            || !backend.water_cooler_enabled.load(Ordering::SeqCst)
                            || *stop_rx.borrow()
                            || backend.shutting_down.load(Ordering::SeqCst)
                        {
                            continue;
                        }
                        backend.emit_signal(DbusSignalEvent::WaterCoolerStatusChanged {
                            status: "connected".to_string(),
                        });
                        sync_wc_power_and_targets(&backend, true, &mut stop_rx).await;
                        if backend.cooler_suspending.load(Ordering::SeqCst)
                            || !backend.water_cooler_enabled.load(Ordering::SeqCst)
                            || *stop_rx.borrow()
                            || backend.shutting_down.load(Ordering::SeqCst)
                        {
                            continue;
                        }
                    }
                }

                let allow_runtime = backend.allows_runtime_mutation()
                    && !backend.is_tx_journal_blocked()
                    && !backend.is_ble_cooler_poisoned();
                if allow_runtime {
                    pending_ble_packets.extend_coalesced(backend.drain_cooler_commands());
                } else {
                    // R7-P1 #2 / R21-R7-02 / R23-R7-04 / R2-R4-01: Without runtime mutation
                    // admission (e.g. watchdog-fenced or journal-blocked during overheat),
                    // atomically verify `is_overheat_override_active()` under the same
                    // `cooler_controller` lock, buffer all drained packets without losing
                    // non-emergency commands, and admit only emergency failsafe packets
                    // (100% fan / 11V pump) while blocked.
                    pending_ble_packets
                        .extend_coalesced(backend.drain_cooler_commands_if_overheat());
                }
                let mut failed = false;
                let mut aborted = false;
                let mut should_exit = false;
                if let Some(ref sess) = active_session {
                    loop {
                        let pop_runtime = backend.allows_runtime_mutation()
                            && !backend.is_tx_journal_blocked()
                            && !backend.is_ble_cooler_poisoned();
                        let pop_emergency = !pop_runtime
                            && (backend.thermal_watchdog_fenced.load(Ordering::SeqCst)
                                || backend.facade.is_manual_thermal_override_blocked()
                                || backend
                                    .lock_mutex(&backend.cooler_controller)
                                    .is_overheat_override_active());
                        let Some(pkt) = pending_ble_packets.pop_next(pop_runtime, pop_emergency)
                        else {
                            break;
                        };
                        if let Some(prev_done) = last_ble_write_done {
                            let wait = ucc_hardware::BLE_WRITE_GAP
                                .saturating_sub(backend.clock.elapsed_since(prev_done));
                            if !wait.is_zero() {
                                tokio::select! {
                                    biased;
                                    changed = stop_rx.changed() => {
                                        pending_ble_packets.requeue_front(pkt);
                                        if changed.is_err() || *stop_rx.borrow() {
                                            should_exit = true;
                                        }
                                        aborted = true;
                                        break;
                                    }
                                    _ = tokio::time::sleep(wait) => {}
                                }
                            }
                        }
                        let runtime_allowed = backend.allows_runtime_mutation()
                            && !backend.is_tx_journal_blocked()
                            && !backend.is_ble_cooler_poisoned();
                        let emergency_only_allowed = !runtime_allowed
                            && is_emergency_wc_packet(&pkt)
                            && (backend.thermal_watchdog_fenced.load(Ordering::SeqCst)
                                || backend.facade.is_manual_thermal_override_blocked()
                                || backend
                                    .lock_mutex(&backend.cooler_controller)
                                    .is_overheat_override_active());
                        if backend.cooler_suspending.load(Ordering::SeqCst)
                            || !backend.water_cooler_enabled.load(Ordering::SeqCst)
                            || (!runtime_allowed && !emergency_only_allowed)
                            || *stop_rx.borrow()
                            || backend.shutting_down.load(Ordering::SeqCst)
                        {
                            pending_ble_packets.requeue_front(pkt);
                            aborted = true;
                            break;
                        }
                        if sess.write_packet(pkt).await.is_err() {
                            failed = true;
                            break;
                        }
                        let done_at = backend.clock.now();
                        last_ble_write_done = Some(done_at);
                        last_conn_check = Some(done_at);
                    }
                }
                if should_exit {
                    break;
                }
                if aborted {
                    continue;
                }
                if failed {
                    if let Some(sess) = active_session.take() {
                        let _ =
                            tokio::time::timeout(Duration::from_secs(3), sess.disconnect()).await;
                    }
                    connect_since = None;
                    last_conn_check = None;
                    last_ble_write_done = None;
                    pending_ble_packets.clear();
                    disconnect_since.get_or_insert_with(|| backend.clock.now());
                    backend
                        .lock_mutex(&backend.cooler_controller)
                        .on_disconnected();
                } else {
                    disconnect_since = None;
                }
            }
        }

        if let Some(since) = disconnect_since {
            if backend.clock.elapsed_since(since) >= WC_DISCONNECT_DEBOUNCE
                && backend.water_cooler_connected.swap(false, Ordering::SeqCst)
            {
                sync_wc_pwup_blocking(&backend, false, &mut stop_rx).await;
                backend.emit_signal(DbusSignalEvent::WaterCoolerStatusChanged {
                    status: "disconnected".to_string(),
                });
                sync_wc_power_and_targets(&backend, false, &mut stop_rx).await;
            }
        }

        let sleep_dur = if had_activity || active_session.is_some() {
            backoff_idx = 0;
            let base = Duration::from_millis(BLE_BACKOFF_MS[0]);
            let allow_runtime_sleep = backend.allows_runtime_mutation()
                && !backend.is_tx_journal_blocked()
                && !backend.is_ble_cooler_poisoned();
            if active_session.is_some() {
                let cooler = backend.lock_mutex(&backend.cooler_controller);
                let emergency_sleep_allowed = !allow_runtime_sleep
                    && (backend.thermal_watchdog_fenced.load(Ordering::SeqCst)
                        || backend.facade.is_manual_thermal_override_blocked()
                        || cooler.is_overheat_override_active());
                let has_local_eligible =
                    pending_ble_packets.has_eligible(allow_runtime_sleep, emergency_sleep_allowed);
                if has_local_eligible
                    || (cooler.pending_len() > 0
                        && (allow_runtime_sleep || cooler.is_overheat_override_active()))
                {
                    let flush_delay = if has_local_eligible {
                        Duration::ZERO
                    } else {
                        cooler.next_flush_delay_at(backend.clock.now())
                    };
                    let gap_delay = last_ble_write_done
                        .map(|t| {
                            ucc_hardware::BLE_WRITE_GAP
                                .saturating_sub(backend.clock.elapsed_since(t))
                        })
                        .unwrap_or(Duration::ZERO);
                    flush_delay.max(gap_delay).min(base)
                } else {
                    base
                }
            } else {
                base
            }
        } else {
            let dur = Duration::from_millis(BLE_BACKOFF_MS[backoff_idx]);
            backoff_idx = (backoff_idx + 1).min(BLE_BACKOFF_MS.len() - 1);
            dur
        };

        let sleep = tokio::time::sleep(sleep_dur);
        tokio::pin!(sleep);
        let mut should_exit = false;
        loop {
            tokio::select! {
                biased;
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() {
                        should_exit = true;
                    }
                    break;
                }
                sig = sig_rx.recv(), if !sig_closed => {
                    match sig {
                        Ok(DbusSignalEvent::ProfileChanged { .. }
                        | DbusSignalEvent::WaterCoolerStatusChanged { .. })
                        | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            backoff_idx = 0;
                            break;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            sig_closed = true;
                        }
                        Ok(_) => {}
                    }
                }
                _ = &mut sleep => break,
            }
        }
        if should_exit {
            break;
        }
    }

    if let Some(sess) = active_session {
        shutdown_water_cooler_session(
            |pkt| sess.write_packet(pkt),
            || sess.disconnect(),
            Duration::from_millis(1500),
            Duration::from_secs(2),
            ucc_hardware::BLE_WRITE_GAP,
        )
        .await;
    }
}

/// Explicitly stops the water cooler fan and pump before tearing down BLE so the
/// LCT/Aquaris firmware does not trigger its lost-link watchdog spin-up on reboot/shutdown.
#[cfg(any(unix, test))]
async fn shutdown_water_cooler_session<W, WF, D, DF, E>(
    mut write_packet: W,
    disconnect: D,
    write_timeout: Duration,
    disconnect_timeout: Duration,
    write_gap: Duration,
) -> (bool, bool, bool)
where
    W: FnMut([u8; 8]) -> WF,
    WF: std::future::Future<Output = Result<(), E>>,
    D: FnOnce() -> DF,
    DF: std::future::Future<Output = Result<(), E>>,
    E: std::fmt::Display,
{
    let fan_off = ucc_hardware::CoolerPacketEncoder::turn_off(ucc_hardware::cooler::CMD_FAN);
    let pump_off = ucc_hardware::CoolerPacketEncoder::turn_off(ucc_hardware::cooler::CMD_PUMP);
    let fan_ok = matches!(
        tokio::time::timeout(write_timeout, write_packet(fan_off)).await,
        Ok(Ok(()))
    );
    if fan_ok {
        tokio::time::sleep(write_gap).await;
    } else {
        tracing::warn!("Failed or timed out sending water cooler fan-off command during shutdown");
    }
    let pump_ok = matches!(
        tokio::time::timeout(write_timeout, write_packet(pump_off)).await,
        Ok(Ok(()))
    );
    if pump_ok {
        tokio::time::sleep(write_gap).await;
    } else {
        tracing::warn!("Failed or timed out sending water cooler pump-off command during shutdown");
    }
    let disc_ok = match tokio::time::timeout(disconnect_timeout, disconnect()).await {
        Ok(Ok(())) => true,
        Ok(Err(err)) => {
            tracing::warn!(%err, "Failed to disconnect water cooler BLE session during shutdown");
            false
        }
        Err(_) => {
            tracing::warn!("Timed out disconnecting water cooler BLE session during shutdown");
            false
        }
    };
    (fan_ok, pump_ok, disc_ok)
}

#[cfg(test)]
mod ble_pending_queue_tests {
    use super::*;

    #[test]
    fn r2_r4_01_emergency_filter_preserves_non_emergency_packets_for_later_flush() {
        let mut q = BlePendingPacketQueue::default();
        let led_pkt = ucc_hardware::CoolerPacketEncoder::rgb(0x10, 0x20, 0x30, RgbState::Static);
        let fan_40 = ucc_hardware::CoolerPacketEncoder::fan_speed(40).unwrap();
        let fan_100 = ucc_hardware::CoolerPacketEncoder::fan_speed(100).unwrap();
        let pump_11 = ucc_hardware::CoolerPacketEncoder::pump_voltage(PumpVoltage::V11).unwrap();

        q.extend_coalesced([led_pkt, fan_40, fan_100, pump_11]);

        // While runtime is blocked and only emergency packets are admitted, emit only
        // 100% fan and 11V pump while preserving the non-emergency LED packet.
        assert!(q.has_eligible(false, true));
        assert_eq!(q.pop_next(false, true), Some(fan_100));
        assert_eq!(q.pop_next(false, true), Some(pump_11));
        assert_eq!(q.pop_next(false, true), None);
        assert!(!q.has_eligible(false, true));

        // Once runtime admission resumes, the preserved LED packet is still eligible and flushed.
        assert!(q.has_eligible(true, false));
        assert_eq!(q.pop_next(true, false), Some(led_pkt));
        assert_eq!(q.pop_next(true, false), None);
    }

    #[test]
    fn r2_r4_01_requeue_front_preserves_aborted_packet_and_coalesces_newer_opcode() {
        let mut q = BlePendingPacketQueue::default();
        let led_old = ucc_hardware::CoolerPacketEncoder::rgb(1, 2, 3, RgbState::Static);
        let led_new = ucc_hardware::CoolerPacketEncoder::rgb(4, 5, 6, RgbState::Breathe);
        let fan_60 = ucc_hardware::CoolerPacketEncoder::fan_speed(60).unwrap();

        q.extend_coalesced([led_old, fan_60]);

        // Simulate popping led_old and aborting before BLE write because gate flipped.
        let popped = q.pop_next(true, false).unwrap();
        assert_eq!(popped, led_old);
        q.requeue_front(popped);
        assert!(!q.has_eligible(false, false));
        assert!(q.has_eligible(true, false));

        // Newer LED command supersedes the older queued LED packet while keeping fan_60.
        q.push_coalesced(led_new);
        assert_eq!(q.pop_next(true, false), Some(fan_60));
        assert_eq!(q.pop_next(true, false), Some(led_new));
        assert_eq!(q.pop_next(true, false), None);
    }

    #[test]
    fn wave11_non_emergency_packet_cannot_evict_queued_emergency_packet() {
        let mut q = BlePendingPacketQueue::default();
        let fan_100 = ucc_hardware::CoolerPacketEncoder::fan_speed(100).unwrap();
        let fan_30 = ucc_hardware::CoolerPacketEncoder::fan_speed(30).unwrap();
        let pump_11 = ucc_hardware::CoolerPacketEncoder::pump_voltage(PumpVoltage::V11).unwrap();
        let pump_8 = ucc_hardware::CoolerPacketEncoder::pump_voltage(PumpVoltage::V8).unwrap();

        q.extend_coalesced([fan_100, pump_11]);
        // Non-emergency packets with matching opcodes must not replace emergency packets.
        q.push_coalesced(fan_30);
        q.push_coalesced(pump_8);

        assert_eq!(q.pop_next(false, true), Some(fan_100));
        assert_eq!(q.pop_next(false, true), Some(pump_11));
        assert_eq!(q.pop_next(true, false), None);
    }

    #[test]
    fn parse_custom_fan_profile_only_validates_manual_pump_v12_speed_and_stringified_json() {
        let base_tables = serde_json::json!({
            "name": "CustomWC",
            "tableCPU": [{"temp": 40, "speed": 30}, {"temp": 80, "speed": 80}],
            "tableGPU": [{"temp": 40, "speed": 30}, {"temp": 80, "speed": 80}],
            "tableWaterCoolerFan": [{"temp": 30, "speed": 30}, {"temp": 60, "speed": 80}],
            "tablePump": [{"temp": 30, "speed": 1}, {"temp": 60, "speed": 3}]
        });

        for valid_voltage in [
            serde_json::json!(-1),
            serde_json::json!(0),
            serde_json::json!(2),
            serde_json::json!(3),
            serde_json::json!(4),
            serde_json::Value::Null,
        ] {
            let mut obj = base_tables.clone();
            obj.as_object_mut()
                .unwrap()
                .insert("manualPumpVoltage".to_string(), valid_voltage.clone());
            assert!(
                parse_custom_fan_profile_only("custom-wc", "CustomWC", &obj).is_some(),
                "expected valid manualPumpVoltage {valid_voltage} to be accepted"
            );
        }

        for valid_speed in [
            serde_json::json!(-1),
            serde_json::json!(0),
            serde_json::json!(50),
            serde_json::json!(100),
            serde_json::Value::Null,
        ] {
            let mut obj = base_tables.clone();
            obj.as_object_mut()
                .unwrap()
                .insert("manualFanSpeed".to_string(), valid_speed.clone());
            assert!(
                parse_custom_fan_profile_only("custom-wc", "CustomWC", &obj).is_some(),
                "expected valid manualFanSpeed {valid_speed} to be accepted"
            );
        }

        let mut stringified_obj = base_tables.clone();
        stringified_obj
            .as_object_mut()
            .unwrap()
            .insert("manualPumpVoltage".to_string(), serde_json::json!(2));
        stringified_obj
            .as_object_mut()
            .unwrap()
            .insert("manualFanSpeed".to_string(), serde_json::json!(65));
        let stringified = Value::String(stringified_obj.to_string());
        assert!(
            parse_custom_fan_profile_only("custom-wc", "CustomWC", &stringified).is_some(),
            "expected valid stringified JSON custom fan profile to be accepted"
        );

        // Forbidden V12 (1), out-of-range voltages, and non-integer types must be rejected.
        for bad_voltage in [
            serde_json::json!(1),
            serde_json::json!(-2),
            serde_json::json!(5),
            serde_json::json!("2"),
            serde_json::json!(2.5),
            serde_json::json!(true),
        ] {
            let mut obj = base_tables.clone();
            obj.as_object_mut()
                .unwrap()
                .insert("manualPumpVoltage".to_string(), bad_voltage.clone());
            assert!(
                parse_custom_fan_profile_only("custom-wc", "CustomWC", &obj).is_none(),
                "expected invalid manualPumpVoltage {bad_voltage} to be rejected"
            );
            let as_str = Value::String(obj.to_string());
            assert!(
                parse_custom_fan_profile_only("custom-wc", "CustomWC", &as_str).is_none(),
                "expected invalid stringified manualPumpVoltage {bad_voltage} to be rejected"
            );
        }

        // Out-of-range or non-integer manualFanSpeed must be rejected.
        for bad_speed in [
            serde_json::json!(-2),
            serde_json::json!(101),
            serde_json::json!("50"),
            serde_json::json!(50.5),
            serde_json::json!(false),
        ] {
            let mut obj = base_tables.clone();
            obj.as_object_mut()
                .unwrap()
                .insert("manualFanSpeed".to_string(), bad_speed.clone());
            assert!(
                parse_custom_fan_profile_only("custom-wc", "CustomWC", &obj).is_none(),
                "expected invalid manualFanSpeed {bad_speed} to be rejected"
            );
        }

        // Malformed JSON strings and non-object JSON strings must be rejected.
        assert!(parse_custom_fan_profile_only(
            "custom-wc",
            "CustomWC",
            &Value::String("{not-json".to_string())
        )
        .is_none());
        assert!(parse_custom_fan_profile_only(
            "custom-wc",
            "CustomWC",
            &Value::String("[]".to_string())
        )
        .is_none());
    }

    #[tokio::test]
    async fn p1_25_shutdown_water_cooler_orders_fan_off_pump_off_then_disconnect() {
        use std::sync::{Arc, Mutex};
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let ev_w = Arc::clone(&events);
        let ev_d = Arc::clone(&events);
        let expected_fan =
            ucc_hardware::CoolerPacketEncoder::turn_off(ucc_hardware::cooler::CMD_FAN);
        let expected_pump =
            ucc_hardware::CoolerPacketEncoder::turn_off(ucc_hardware::cooler::CMD_PUMP);

        let (fan_ok, pump_ok, disc_ok) = shutdown_water_cooler_session(
            move |pkt| {
                let ev = Arc::clone(&ev_w);
                async move {
                    if pkt == expected_fan {
                        ev.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push("fan_off".to_string());
                    } else if pkt == expected_pump {
                        ev.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push("pump_off".to_string());
                    } else {
                        ev.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(format!("unexpected:{pkt:?}"));
                    }
                    Ok::<(), &'static str>(())
                }
            },
            move || {
                let ev = Arc::clone(&ev_d);
                async move {
                    ev.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push("disconnect".to_string());
                    Ok::<(), &'static str>(())
                }
            },
            Duration::from_millis(200),
            Duration::from_millis(200),
            Duration::from_millis(1),
        )
        .await;

        assert_eq!((fan_ok, pump_ok, disc_ok), (true, true, true));
        assert_eq!(
            *events.lock().unwrap_or_else(|e| e.into_inner()),
            vec!["fan_off", "pump_off", "disconnect"]
        );
    }

    #[tokio::test]
    async fn p1_25_shutdown_water_cooler_handles_write_and_disconnect_errors() {
        use std::sync::{Arc, Mutex};
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let ev_w = Arc::clone(&events);
        let ev_d = Arc::clone(&events);
        let expected_fan =
            ucc_hardware::CoolerPacketEncoder::turn_off(ucc_hardware::cooler::CMD_FAN);
        let expected_pump =
            ucc_hardware::CoolerPacketEncoder::turn_off(ucc_hardware::cooler::CMD_PUMP);

        let (fan_ok, pump_ok, disc_ok) = shutdown_water_cooler_session(
            move |pkt| {
                let ev = Arc::clone(&ev_w);
                async move {
                    if pkt == expected_fan {
                        ev.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push("fan_off_err".to_string());
                        Err("fan write failed")
                    } else if pkt == expected_pump {
                        ev.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push("pump_off_ok".to_string());
                        Ok(())
                    } else {
                        Err("unexpected packet")
                    }
                }
            },
            move || {
                let ev = Arc::clone(&ev_d);
                async move {
                    ev.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push("disconnect_err".to_string());
                    Err("disconnect failed")
                }
            },
            Duration::from_millis(200),
            Duration::from_millis(200),
            Duration::from_millis(1),
        )
        .await;

        assert_eq!((fan_ok, pump_ok, disc_ok), (false, true, false));
        assert_eq!(
            *events.lock().unwrap_or_else(|e| e.into_inner()),
            vec!["fan_off_err", "pump_off_ok", "disconnect_err"]
        );
    }

    #[tokio::test]
    async fn p1_25_shutdown_water_cooler_handles_write_timeout() {
        use std::sync::{Arc, Mutex};
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let ev_w = Arc::clone(&events);
        let ev_d = Arc::clone(&events);
        let expected_fan =
            ucc_hardware::CoolerPacketEncoder::turn_off(ucc_hardware::cooler::CMD_FAN);
        let expected_pump =
            ucc_hardware::CoolerPacketEncoder::turn_off(ucc_hardware::cooler::CMD_PUMP);

        let (fan_ok, pump_ok, disc_ok) = shutdown_water_cooler_session(
            move |pkt| {
                let ev = Arc::clone(&ev_w);
                async move {
                    if pkt == expected_fan {
                        ev.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push("fan_off_timeout".to_string());
                        std::future::pending::<()>().await;
                        Ok::<(), &'static str>(())
                    } else if pkt == expected_pump {
                        ev.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push("pump_off_ok".to_string());
                        Ok(())
                    } else {
                        Err("unexpected packet")
                    }
                }
            },
            move || {
                let ev = Arc::clone(&ev_d);
                async move {
                    ev.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push("disconnect_ok".to_string());
                    Ok::<(), &'static str>(())
                }
            },
            Duration::from_millis(20),
            Duration::from_millis(200),
            Duration::from_millis(1),
        )
        .await;

        assert_eq!((fan_ok, pump_ok, disc_ok), (false, true, true));
        assert_eq!(
            *events.lock().unwrap_or_else(|e| e.into_inner()),
            vec!["fan_off_timeout", "pump_off_ok", "disconnect_ok"]
        );
    }
}
