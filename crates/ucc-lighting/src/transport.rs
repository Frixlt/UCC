// SPDX-License-Identifier: GPL-3.0-or-later

//! Pluggable hardware transport seam (`M6.7` / `ADR-05`) for keyboard & lightbar LEDs.

use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use thiserror::Error;
use ucc_hardware::{RealSysfs, Sysfs};

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct RgbColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl RgbColor {
    pub const BLACK: Self = Self { r: 0, g: 0, b: 0 };
    pub const WHITE: Self = Self {
        r: 255,
        g: 255,
        b: 255,
    };

    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }
}

/// Hardware lighting effect specification for ITE USB HID controllers (`048D:600B` and `048D:7001`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HwEffectSpec {
    /// Firmware effect code (`1..=6` for `048D:7001`, `1..=21` for `048D:600B`).
    pub code: u8,
    /// UI speed level `1..=5` (slowest to fastest).
    pub speed: u8,
    /// Direction (`0..=5`, mapped to controller direction `0..=4`).
    pub direction: u8,
    /// Brightness (`0..=255`).
    pub brightness: u8,
    /// 7-slot RGB palette uploaded via `0x14` slots `1..=7`.
    pub palette: [RgbColor; 7],
    /// When `true`, uses `color_arg = 0x08` (7-color palette cycle); otherwise `0x01` (slot 1).
    pub cycle: bool,
}

impl HwEffectSpec {
    /// Parses a JSON object `{ code, speed?, direction?, brightness?, palette?, cycle? }`
    /// where each palette entry may be either `[r, g, b]` or `{ "r": r, "g": g, "b": b }`.
    pub fn from_json(val: &serde_json::Value) -> Result<Self, LightingError> {
        let obj = val.as_object().ok_or_else(|| {
            LightingError::InvalidConfig("hw_effect must be a JSON object".into())
        })?;
        let parse_u8 = |key: &str, default: Option<u8>| -> Result<u8, LightingError> {
            match obj.get(key) {
                Some(v) => {
                    let n = v.as_i64().ok_or_else(|| {
                        LightingError::InvalidConfig(format!("Invalid hw_effect.{key}"))
                    })?;
                    if !(0..=255).contains(&n) {
                        return Err(LightingError::InvalidConfig(format!(
                            "hw_effect.{key} out of range 0..=255"
                        )));
                    }
                    Ok(n as u8)
                }
                None => default.ok_or_else(|| {
                    LightingError::InvalidConfig(format!("Missing hw_effect.{key}"))
                }),
            }
        };
        let code = parse_u8("code", None)?;
        let speed = parse_u8("speed", Some(3))?.clamp(1, 5);
        let direction = parse_u8("direction", Some(0))?.min(5);
        let brightness = parse_u8("brightness", Some(255))?;
        let cycle = match obj.get("cycle") {
            Some(v) => v
                .as_bool()
                .ok_or_else(|| LightingError::InvalidConfig("Invalid hw_effect.cycle".into()))?,
            None => true,
        };
        let mut palette = [RgbColor::WHITE; 7];
        if let Some(p_val) = obj.get("palette").filter(|v| !v.is_null()) {
            let arr = p_val.as_array().ok_or_else(|| {
                LightingError::InvalidConfig("hw_effect.palette must be an array".into())
            })?;
            if arr.is_empty() || arr.len() > 7 {
                return Err(LightingError::InvalidConfig(
                    "hw_effect.palette must have 1..=7 entries".into(),
                ));
            }
            for (idx, item) in arr.iter().enumerate() {
                let rgb = if let Some(rgb_arr) = item.as_array() {
                    if rgb_arr.len() != 3 {
                        return Err(LightingError::InvalidConfig(
                            "Invalid hw_effect.palette RGB entry".into(),
                        ));
                    }
                    let ch = |v: &serde_json::Value| -> Result<u8, LightingError> {
                        let n = v.as_i64().ok_or_else(|| {
                            LightingError::InvalidConfig("Invalid hw_effect RGB channel".into())
                        })?;
                        if !(0..=255).contains(&n) {
                            return Err(LightingError::InvalidConfig(
                                "hw_effect RGB channel out of range".into(),
                            ));
                        }
                        Ok(n as u8)
                    };
                    RgbColor::new(ch(&rgb_arr[0])?, ch(&rgb_arr[1])?, ch(&rgb_arr[2])?)
                } else {
                    serde_json::from_value::<RgbColor>(item.clone()).map_err(|_| {
                        LightingError::InvalidConfig("Invalid hw_effect.palette RGB entry".into())
                    })?
                };
                palette[idx] = rgb;
            }
            // Repeat last provided color to fill remaining slots if < 7 provided.
            let last = palette[arr.len() - 1];
            for slot in &mut palette[arr.len()..] {
                *slot = last;
            }
        }
        Ok(Self {
            code,
            speed,
            direction,
            brightness,
            palette,
            cycle,
        })
    }

    pub fn to_json(&self) -> serde_json::Value {
        let palette: Vec<[u8; 3]> = self.palette.iter().map(|c| [c.r, c.g, c.b]).collect();
        serde_json::json!({
            "code": self.code,
            "speed": self.speed,
            "direction": self.direction,
            "brightness": self.brightness,
            "palette": palette,
            "cycle": self.cycle,
        })
    }
}

/// Decoded ITE HID `0x88` (Get Effect) readback response from `048D:600B` or `048D:7001`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HwEffectReadback {
    /// Controller mode/zone byte (`rx[1]`: e.g. `0x01`=Off, `0x02`=Active, `0x03`=Welcome, `0x21..=0x23`=Lightbar zones).
    pub ctrl: u8,
    /// Firmware effect code (`rx[2]`).
    pub effect_code: u8,
    /// Raw ITE inverted speed (`rx[3]`, typically `1..=10`).
    pub speed_raw: u8,
    /// Raw hardware brightness (`rx[4]`: `0..=50` on keyboard, `0..=100` on `048D:7001`).
    pub brightness_raw: u8,
    /// Color argument (`rx[5]`: `0x01`=single slot, `0x08`=7-slot cycle).
    pub color_arg: u8,
    /// Hardware direction byte (`rx[6]`).
    pub direction: u8,
    /// Complete unframed 8-byte `0x88` response payload.
    pub raw: [u8; 8],
}

impl HwEffectReadback {
    /// Parses an 8-byte unframed `0x88` response `[0x88, ctrl, effect, speed, bright, color_arg, dir, trailing]`.
    pub fn from_raw(raw: [u8; 8]) -> Option<Self> {
        if raw[0] != 0x88 {
            return None;
        }
        Some(Self {
            ctrl: raw[1],
            effect_code: raw[2],
            speed_raw: raw[3],
            brightness_raw: raw[4],
            color_arg: raw[5],
            direction: raw[6],
            raw,
        })
    }

    pub fn to_json(&self) -> serde_json::Value {
        let raw_hex = format!(
            "{:02X} {:02X} {:02X} {:02X} {:02X} {:02X} {:02X} {:02X}",
            self.raw[0],
            self.raw[1],
            self.raw[2],
            self.raw[3],
            self.raw[4],
            self.raw[5],
            self.raw[6],
            self.raw[7],
        );
        serde_json::json!({
            "ctrl": self.ctrl,
            "effect_code": self.effect_code,
            "speed_raw": self.speed_raw,
            "brightness_raw": self.brightness_raw,
            "color_arg": self.color_arg,
            "direction": self.direction,
            "raw_hex": raw_hex,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyboardCapabilities {
    pub zones: usize,
    pub max_brightness: u32,
    pub max_red: u8,
    pub max_green: u8,
    pub max_blue: u8,
    pub led_ids: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LightbarCapabilities {
    pub zones: usize,
    pub max_brightness: u32,
}

#[derive(Debug, Error)]
pub enum LightingError {
    #[error("Lighting I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Lighting hardware unavailable")]
    Unavailable,
    #[error("Invalid lighting configuration: {0}")]
    InvalidConfig(String),
    #[error("Lighting write failed: {0}")]
    WriteFailed(String),
}

/// Abstract lighting transport (`M6.7`) decoupling controller logic from sysfs vs `hidraw`.
pub trait LightingTransport: Send + Sync {
    fn detect_keyboard(&self) -> Result<Option<KeyboardCapabilities>, LightingError>;
    fn set_keyboard_buffer_input(&self, enabled: bool) -> Result<(), LightingError>;
    fn read_keyboard_brightness(&self) -> Result<Option<u32>, LightingError> {
        Ok(None)
    }
    fn write_keyboard_brightness(&self, brightness: u32) -> Result<(), LightingError>;
    fn write_keyboard_zones(&self, colors: &[RgbColor]) -> Result<(), LightingError>;
    fn read_keyboard_colors(&self) -> Result<Vec<RgbColor>, LightingError>;

    fn detect_lightbar(&self) -> Result<Option<LightbarCapabilities>, LightingError>;
    fn write_lightbar_brightness(&self, brightness: u32) -> Result<(), LightingError>;
    fn write_lightbar_color(&self, rgb: RgbColor) -> Result<(), LightingError>;

    /// Writes per-zone RGB colors to the front lightbar / chassis / lid-logo zones.
    ///
    /// Default implementation applies the first zone color uniformly via
    /// [`Self::write_lightbar_color`].
    fn write_lightbar_zones(&self, zones: &[RgbColor]) -> Result<(), LightingError> {
        let Some(&first) = zones.first() else {
            return Err(LightingError::InvalidConfig(
                "Lightbar zone colors cannot be empty".into(),
            ));
        };
        self.write_lightbar_color(first)
    }

    /// Returns `true` when the transport controls a backlit lid logo LED.
    fn has_lid_logo(&self) -> Result<bool, LightingError> {
        Ok(false)
    }

    /// Use a single held pulse on controllers that restart their static
    /// effect on every color update.
    fn needs_held_lightbar_pulse(&self) -> bool {
        false
    }

    /// Updates the RGB power budget limit percentage (`10..=100`, `100` = uncapped)
    /// for controllers with USB power constraints (e.g., ITE `048D:7001`).
    fn set_lightbar_power_limit_percent(&self, _percent: u8) {}

    /// Returns `true` when turning off the lid logo (`write_lid_logo(false, ...)`)
    /// extinguishes the front lightbar (e.g., `048D:7001` global `stop_fx` `0x08 0x05`).
    /// Returns `false` for independent/shared-zone topologies such as `048D:7000`.
    fn lid_logo_off_extinguishes_front(&self) -> bool {
        true
    }

    /// Applies lid logo LED state (`enabled`, RGB `0..=255`, brightness `0..=255`).
    fn write_lid_logo(
        &self,
        _enabled: bool,
        _rgb: RgbColor,
        _brightness: u8,
    ) -> Result<(), LightingError> {
        Err(LightingError::Unavailable)
    }

    /// Applies a native hardware lighting effect to the keyboard controller (`048D:600B` / `048D:CE00`).
    fn write_keyboard_effect(&self, _spec: &HwEffectSpec) -> Result<(), LightingError> {
        Err(LightingError::Unavailable)
    }

    /// Applies a native hardware lighting effect to the front lightbar (`is_logo = false`) or
    /// lid logo (`is_logo = true`) on `048D:7001` / `048D:7000`.
    fn write_lightbar_effect(
        &self,
        _is_logo: bool,
        _spec: &HwEffectSpec,
    ) -> Result<(), LightingError> {
        Err(LightingError::Unavailable)
    }

    /// Reads the current hardware effect packet (`0x88`) from the keyboard HID controller.
    fn read_keyboard_hw_effect(&self) -> Result<Option<HwEffectReadback>, LightingError> {
        Ok(None)
    }

    /// Reads the current hardware effect packet (`0x88`) from the lightbar HID controller.
    fn read_lightbar_hw_effect(&self) -> Result<Option<HwEffectReadback>, LightingError> {
        Ok(None)
    }

    /// Persists a pre-OS boot/welcome lighting animation into keyboard MCU Flash (`0x14` + `0x08 ctrl=0x03` + `0x1A` with `save=1`).
    fn save_keyboard_boot_effect(
        &self,
        _enabled: bool,
        _timeout: u8,
        _spec: &HwEffectSpec,
    ) -> Result<(), LightingError> {
        Err(LightingError::Unavailable)
    }

    /// Persists a pre-OS boot/welcome lighting animation into lightbar/logo MCU Flash (`0x1A` + `0x14` + `0x08` with `save=1`).
    fn save_lightbar_boot_effect(
        &self,
        _is_logo: bool,
        _enabled: bool,
        _timeout: u8,
        _spec: &HwEffectSpec,
    ) -> Result<(), LightingError> {
        Err(LightingError::Unavailable)
    }
}

#[derive(Debug)]
struct KbdLedPaths {
    brightness: PathBuf,
    multi_intensity: PathBuf,
    has_multi_intensity: bool,
}

impl KbdLedPaths {
    fn from_dir(dir: &Path, sysfs: &dyn Sysfs) -> Self {
        let brightness = dir.join("brightness");
        let multi_intensity = dir.join("multi_intensity");
        let has_multi_intensity = sysfs.exists(&multi_intensity);
        Self {
            brightness,
            multi_intensity,
            has_multi_intensity,
        }
    }
}

#[derive(Debug)]
struct LightbarLedPaths {
    brightness: PathBuf,
    multi_intensity: PathBuf,
    zones: usize,
}

#[derive(Debug)]
struct DiscoveredSysfsPaths {
    kbd_led_paths: Arc<[KbdLedPaths]>,
    kbd_buffer_input: Option<Arc<PathBuf>>,
    kbd_is_rgb: bool,
    last_kbd_brightness: Option<u32>,
    lightbar: Option<Arc<LightbarLedPaths>>,
    last_lightbar_brightness: Option<u32>,
}

impl Default for DiscoveredSysfsPaths {
    fn default() -> Self {
        Self {
            kbd_led_paths: Arc::from([]),
            kbd_buffer_input: None,
            kbd_is_rgb: false,
            last_kbd_brightness: None,
            lightbar: None,
            last_lightbar_brightness: None,
        }
    }
}

/// Sysfs LED-class transport implementing C++ `KeyboardBacklightController` + `LightbarController` discovery.
pub struct SysfsLedTransport {
    sysfs: Arc<dyn Sysfs>,
    root: PathBuf,
    cache: Mutex<DiscoveredSysfsPaths>,
}

impl Default for SysfsLedTransport {
    fn default() -> Self {
        Self::new(Arc::new(RealSysfs), "/")
    }
}

impl SysfsLedTransport {
    pub fn new(sysfs: Arc<dyn Sysfs>, root: impl AsRef<Path>) -> Self {
        Self {
            sysfs,
            root: root.as_ref().to_path_buf(),
            cache: Mutex::new(DiscoveredSysfsPaths::default()),
        }
    }

    fn path_under_root(&self, rel: &str) -> PathBuf {
        self.root.join(rel.trim_start_matches('/'))
    }

    fn parse_explicit_zone_id(name: &str) -> Option<u32> {
        if name == "rgb:kbd_backlight" || name.ends_with(":rgb:kbd_backlight") {
            return Some(0);
        }
        if let Some((_, rest)) = name.split_once("rgb:kbd_backlight_") {
            if let Ok(num) = rest.parse::<u32>() {
                return Some(num);
            }
        }
        None
    }

    fn parse_zone_id(name: &str, fallback_idx: usize) -> u32 {
        Self::parse_explicit_zone_id(name).unwrap_or(fallback_idx as u32)
    }

    fn read_trimmed(&self, path: &Path) -> Option<String> {
        self.sysfs.read(path).ok().map(|s| s.trim().to_string())
    }

    fn read_u32(&self, path: &Path) -> Option<u32> {
        self.sysfs.read(path).ok()?.trim().parse::<u32>().ok()
    }

    fn check_white_backlight(
        &self,
        rel_base: &str,
    ) -> Option<(Arc<[KbdLedPaths]>, KeyboardCapabilities)> {
        let base = self.path_under_root(rel_base);
        let max_b = self.read_u32(&base.join("max_brightness"))?;
        let caps = KeyboardCapabilities {
            zones: 1,
            max_brightness: max_b,
            max_red: 0,
            max_green: 0,
            max_blue: 0,
            led_ids: vec![0],
        };
        let entry = KbdLedPaths {
            brightness: base.join("brightness"),
            multi_intensity: base.join("multi_intensity"),
            has_multi_intensity: false,
        };
        Some((Arc::from([entry]), caps))
    }

    fn find_per_key_rgb_leds(&self) -> Vec<(PathBuf, u32)> {
        let driver_dirs = [
            "sys/bus/hid/drivers/tuxedo-keyboard-ite",
            "sys/bus/hid/drivers/ite_829x",
            "sys/bus/hid/drivers/ite_8291",
            "sys/bus/platform/drivers/tuxedo_nb04_kbd_backlight",
        ];

        for rel_driver in driver_dirs {
            let driver_path = self.path_under_root(rel_driver);
            let Ok(entries) = self.sysfs.read_dir(&driver_path) else {
                continue;
            };
            let mut sorted_entries = entries;
            sorted_entries.sort();

            for dev_entry in sorted_entries {
                let leds_path = dev_entry.join("leds");
                let Ok(mut led_entries) = self.sysfs.read_dir(&leds_path) else {
                    continue;
                };
                led_entries.sort();

                let mut matched: Vec<(PathBuf, Option<u32>)> = Vec::new();
                let mut used_ids: std::collections::HashSet<u32> = std::collections::HashSet::new();
                for led_path in led_entries {
                    let Some(name) = led_path.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    if !name.contains("rgb:kbd_backlight") {
                        continue;
                    }
                    let explicit = Self::parse_explicit_zone_id(name);
                    if let Some(id) = explicit {
                        used_ids.insert(id);
                    }
                    matched.push((led_path, explicit));
                }
                let mut next_fallback = 0u32;
                let mut found: Vec<(PathBuf, Option<u32>, u32)> = Vec::with_capacity(matched.len());
                for (led_path, explicit) in matched {
                    let zone_id = match explicit {
                        Some(id) => id,
                        None => {
                            while used_ids.contains(&next_fallback) {
                                next_fallback = next_fallback.saturating_add(1);
                            }
                            let assigned = next_fallback;
                            used_ids.insert(assigned);
                            next_fallback = next_fallback.saturating_add(1);
                            assigned
                        }
                    };
                    found.push((led_path, explicit, zone_id));
                }

                if !found.is_empty() {
                    found.sort_by(|(pa, ea, _), (pb, eb, _)| {
                        (ea.is_none(), ea.unwrap_or(u32::MAX), pa).cmp(&(
                            eb.is_none(),
                            eb.unwrap_or(u32::MAX),
                            pb,
                        ))
                    });
                    return found.into_iter().map(|(p, _, id)| (p, id)).collect();
                }
            }
        }
        Vec::new()
    }

    fn parse_rgb_triples_into(text: &str, out: &mut Vec<RgbColor>) {
        const MAX_TRIPLES: usize = 1024;
        let start_len = out.len();
        let mut iter = text.split_whitespace();
        let mut parsed_triples = 0usize;
        while let Some(r_str) = iter.next() {
            if parsed_triples >= MAX_TRIPLES {
                out.truncate(start_len);
                return;
            }
            let (Some(g_str), Some(b_str)) = (iter.next(), iter.next()) else {
                out.truncate(start_len);
                return;
            };
            let (Ok(r), Ok(g), Ok(b)) = (
                r_str.parse::<u8>(),
                g_str.parse::<u8>(),
                b_str.parse::<u8>(),
            ) else {
                out.truncate(start_len);
                return;
            };
            out.push(RgbColor::new(r, g, b));
            parsed_triples += 1;
        }
    }

    fn parse_rgb_triples(text: &str) -> Vec<RgbColor> {
        let mut colors = Vec::new();
        Self::parse_rgb_triples_into(text, &mut colors);
        colors
    }
}

impl LightingTransport for SysfsLedTransport {
    fn detect_keyboard(&self) -> Result<Option<KeyboardCapabilities>, LightingError> {
        // 1. White-only keyboard backlights
        for rel in [
            "sys/devices/platform/tuxedo_keyboard/leds/white:kbd_backlight",
            "sys/bus/platform/devices/tuxedo_nb05_kbd_backlight/leds/white:kbd_backlight",
        ] {
            if let Some((paths, caps)) = self.check_white_backlight(rel) {
                let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                cache.kbd_led_paths = paths;
                cache.kbd_buffer_input = None;
                cache.kbd_is_rgb = false;
                cache.last_kbd_brightness = None;
                return Ok(Some(caps));
            }
        }

        // 2. Per-key RGB drivers (HID / NB04)
        let per_key = self.find_per_key_rgb_leds();
        if !per_key.is_empty() {
            let led_ids: Vec<u32> = per_key.iter().map(|(_, id)| *id).collect();
            let max_brightness = self
                .read_u32(&per_key[0].0.join("max_brightness"))
                .unwrap_or(255);
            let buffer_path = per_key[0].0.join("device/controls/buffer_input");
            let has_buf = self.sysfs.exists(&buffer_path);
            let paths: Arc<[KbdLedPaths]> = per_key
                .iter()
                .map(|(p, _)| KbdLedPaths::from_dir(p, self.sysfs.as_ref()))
                .collect::<Vec<_>>()
                .into();

            let caps = KeyboardCapabilities {
                zones: paths.len(),
                max_brightness,
                max_red: 255,
                max_green: 255,
                max_blue: 255,
                led_ids,
            };
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.kbd_led_paths = paths;
            cache.kbd_buffer_input = has_buf.then(|| Arc::new(buffer_path));
            cache.kbd_is_rgb = true;
            cache.last_kbd_brightness = None;
            return Ok(Some(caps));
        }

        // 3. Fallback 1..3-zone RGB
        let candidates = [
            "sys/devices/platform/tuxedo_keyboard/leds/rgb:kbd_backlight",
            "sys/devices/platform/tuxedo_keyboard/leds/rgb:kbd_backlight_1",
            "sys/devices/platform/tuxedo_keyboard/leds/rgb:kbd_backlight_2",
        ];
        let mut zone_dirs = Vec::new();
        let mut led_ids = Vec::new();
        for (idx, rel) in candidates.iter().enumerate() {
            let p = self.path_under_root(rel);
            if self.sysfs.exists(&p.join("max_brightness")) {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                led_ids.push(Self::parse_zone_id(name, idx));
                zone_dirs.push(p);
            }
        }

        if zone_dirs.is_empty() {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.kbd_led_paths = Arc::from([]);
            cache.kbd_buffer_input = None;
            cache.kbd_is_rgb = false;
            cache.last_kbd_brightness = None;
            return Ok(None);
        }

        let max_brightness = self
            .read_u32(&zone_dirs[0].join("max_brightness"))
            .unwrap_or(255);
        let buffer_path = zone_dirs[0].join("device/controls/buffer_input");
        let has_buf = self.sysfs.exists(&buffer_path);
        let paths: Arc<[KbdLedPaths]> = zone_dirs
            .iter()
            .map(|p| KbdLedPaths::from_dir(p, self.sysfs.as_ref()))
            .collect::<Vec<_>>()
            .into();

        let caps = KeyboardCapabilities {
            zones: paths.len(),
            max_brightness,
            max_red: 255,
            max_green: 255,
            max_blue: 255,
            led_ids,
        };
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.kbd_led_paths = paths;
        cache.kbd_buffer_input = has_buf.then(|| Arc::new(buffer_path));
        cache.kbd_is_rgb = true;
        cache.last_kbd_brightness = None;
        Ok(Some(caps))
    }

    fn set_keyboard_buffer_input(&self, enabled: bool) -> Result<(), LightingError> {
        let buffer_path = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .kbd_buffer_input
            .clone();
        if let Some(path) = buffer_path {
            self.sysfs
                .write(path.as_ref(), if enabled { "1" } else { "0" })?;
        }
        Ok(())
    }

    fn read_keyboard_brightness(&self) -> Result<Option<u32>, LightingError> {
        let paths = Arc::clone(
            &self
                .cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .kbd_led_paths,
        );
        let Some(first) = paths.first() else {
            return Ok(None);
        };
        let mut parsed = None;
        self.sysfs.read_with_str(&first.brightness, &mut |raw| {
            parsed = raw.trim().parse::<u32>().ok();
        })?;
        Ok(parsed)
    }

    fn write_keyboard_brightness(&self, brightness: u32) -> Result<(), LightingError> {
        let (paths, prev_cached) = {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            (Arc::clone(&cache.kbd_led_paths), cache.last_kbd_brightness)
        };
        if paths.is_empty() {
            return Err(LightingError::Unavailable);
        }
        let prev_val =
            prev_cached.or_else(|| paths.first().and_then(|f| self.read_u32(&f.brightness)));
        let val = brightness.to_string();
        for (idx, p) in paths.iter().enumerate() {
            if let Err(err) = self.sysfs.write(&p.brightness, &val) {
                if idx > 0 {
                    if let Some(prev_b) = prev_val {
                        let prev_str = prev_b.to_string();
                        for prev_p in &paths[..idx] {
                            if let Err(e) = self.sysfs.write(&prev_p.brightness, &prev_str) {
                                eprintln!("ucc-lighting: sysfs brightness rollback failed: {e}");
                            }
                        }
                    }
                    let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                    if Arc::ptr_eq(&cache.kbd_led_paths, &paths) {
                        cache.last_kbd_brightness = None;
                    }
                }
                return Err(err.into());
            }
        }
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if Arc::ptr_eq(&cache.kbd_led_paths, &paths) {
            cache.last_kbd_brightness = Some(brightness);
        }
        Ok(())
    }

    fn write_keyboard_zones(&self, colors: &[RgbColor]) -> Result<(), LightingError> {
        let (paths, is_rgb, last_brightness) = {
            let c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            (
                Arc::clone(&c.kbd_led_paths),
                c.kbd_is_rgb,
                c.last_kbd_brightness,
            )
        };
        if paths.is_empty() {
            return Err(LightingError::Unavailable);
        }
        if !is_rgb {
            return Ok(());
        }
        let commit_brightness =
            last_brightness.or_else(|| paths.first().and_then(|f| self.read_u32(&f.brightness)));
        if paths
            .iter()
            .zip(colors.iter())
            .any(|(p, _)| !p.has_multi_intensity)
        {
            return Err(LightingError::Unavailable);
        }
        let commit_brightness_str = commit_brightness.map(|b| b.to_string());
        let mut prev_colors = Vec::with_capacity(colors.len().min(paths.len()));
        for (p, _) in paths.iter().zip(colors) {
            let mut raw = None;
            if let Err(e) = self.sysfs.read_with_str(&p.multi_intensity, &mut |s| {
                raw = Some(s.trim().to_string());
            }) {
                eprintln!("ucc-lighting: multi_intensity snapshot read failed: {e}");
            }
            prev_colors.push(raw);
        }
        let rollback_zones = |count: usize| {
            for (p, prev) in paths[..count].iter().zip(&prev_colors).rev() {
                if let Some(prev_payload) = prev {
                    if let Err(e) = self.sysfs.write(&p.multi_intensity, prev_payload) {
                        eprintln!("ucc-lighting: sysfs multi_intensity rollback failed: {e}");
                    }
                    if let Some(ref b_val) = commit_brightness_str {
                        if let Err(e) = self.sysfs.write(&p.brightness, b_val) {
                            eprintln!("ucc-lighting: sysfs brightness rollback failed: {e}");
                        }
                    }
                }
            }
        };
        let mut payload = String::with_capacity(12);
        for (idx, (p, color)) in paths.iter().zip(colors.iter()).enumerate() {
            payload.clear();
            let _ = write!(payload, "{} {} {}", color.r, color.g, color.b);
            if let Err(err) = self.sysfs.write(&p.multi_intensity, &payload) {
                if idx > 0 {
                    rollback_zones(idx);
                }
                return Err(err.into());
            }
            // Linux led-class-multicolor drivers such as ite_8291 copy subled_info intensities
            // into row_data inside brightness_set; rewrite brightness after multi_intensity so
            // color updates take effect on buffer_input=0 flush without changing existing colors.
            if let Some(ref b_val) = commit_brightness_str {
                if let Err(err) = self.sysfs.write(&p.brightness, b_val) {
                    rollback_zones(idx + 1);
                    return Err(err.into());
                }
            }
        }
        Ok(())
    }

    fn read_keyboard_colors(&self) -> Result<Vec<RgbColor>, LightingError> {
        let (cached, is_rgb) = {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            (Arc::clone(&cache.kbd_led_paths), cache.kbd_is_rgb)
        };
        if !cached.is_empty() {
            if !is_rgb {
                return Ok(Vec::new());
            }
            let mut out = Vec::with_capacity(cached.len());
            let mut complete = true;
            for p in cached.iter() {
                if !p.has_multi_intensity {
                    complete = false;
                    break;
                }
                let before = out.len();
                match self.sysfs.read_with_str(&p.multi_intensity, &mut |text| {
                    Self::parse_rgb_triples_into(text, &mut out);
                }) {
                    Ok(()) => {
                        if out.len() == before {
                            complete = false;
                            break;
                        }
                    }
                    Err(_) => {
                        complete = false;
                        break;
                    }
                }
            }
            if complete && !out.is_empty() {
                return Ok(out);
            }
            if !complete {
                return Ok(Vec::new());
            }
        }

        let leds_dir = self.path_under_root("sys/class/leds");
        let mut out = Vec::new();
        if let Ok(mut entries) = self.sysfs.read_dir(&leds_dir) {
            entries.sort();
            let mut kbd_entries: Vec<((bool, u32), PathBuf)> = entries
                .into_iter()
                .filter_map(|entry| {
                    let name = entry.file_name().and_then(|n| n.to_str())?;
                    if !name.contains("rgb:kbd_backlight") {
                        return None;
                    }
                    let explicit = Self::parse_explicit_zone_id(name);
                    Some(((explicit.is_none(), explicit.unwrap_or(u32::MAX)), entry))
                })
                .collect();
            kbd_entries.sort_by(|(ka, pa), (kb, pb)| ka.cmp(kb).then_with(|| pa.cmp(pb)));
            out.reserve(kbd_entries.len());
            for (_, entry) in kbd_entries {
                let before = out.len();
                match self.sysfs.read(&entry.join("multi_intensity")) {
                    Ok(text) => {
                        Self::parse_rgb_triples_into(&text, &mut out);
                        if out.len() == before {
                            return Ok(Vec::new());
                        }
                    }
                    Err(_) => return Ok(Vec::new()),
                }
            }
        }
        Ok(out)
    }

    fn detect_lightbar(&self) -> Result<Option<LightbarCapabilities>, LightingError> {
        let leds_dir = self.path_under_root("sys/class/leds");
        let Ok(mut entries) = self.sysfs.read_dir(&leds_dir) else {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.lightbar = None;
            cache.last_lightbar_brightness = None;
            return Ok(None);
        };
        entries.sort();

        // Prioritize `rgb:lightbar` ahead of plain `lightbar` (insert reverse order at index 0)
        for preferred in ["lightbar", "rgb:lightbar"] {
            if let Some(pos) = entries
                .iter()
                .position(|p| p.file_name().and_then(|n| n.to_str()) == Some(preferred))
            {
                let item = entries.remove(pos);
                entries.insert(0, item);
            }
        }

        for path in entries {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.contains("keyboard")
                || name.contains("kbd")
                || name.contains("input")
                || (!name.contains("lightbar") && !name.contains("front"))
            {
                continue;
            }
            let brightness_path = path.join("brightness");
            if !self.sysfs.exists(&brightness_path) {
                continue;
            }
            let Some(max_b) = self.read_u32(&path.join("max_brightness")) else {
                continue;
            };
            if max_b == 0 || max_b > 65535 {
                continue;
            }
            let multi_intensity_path = path.join("multi_intensity");
            let Some(mi_text) = self.read_trimmed(&multi_intensity_path) else {
                continue;
            };
            let triples = Self::parse_rgb_triples(&mi_text);
            if triples.is_empty() {
                continue;
            }
            let zones = triples.len();
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.lightbar = Some(Arc::new(LightbarLedPaths {
                brightness: brightness_path,
                multi_intensity: multi_intensity_path,
                zones,
            }));
            cache.last_lightbar_brightness = None;
            return Ok(Some(LightbarCapabilities {
                zones,
                max_brightness: max_b,
            }));
        }

        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.lightbar = None;
        cache.last_lightbar_brightness = None;
        Ok(None)
    }

    fn write_lightbar_brightness(&self, brightness: u32) -> Result<(), LightingError> {
        let lb = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lightbar
            .clone()
            .ok_or(LightingError::Unavailable)?;
        self.sysfs.write(&lb.brightness, &brightness.to_string())?;
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if cache
            .lightbar
            .as_ref()
            .is_some_and(|cur| Arc::ptr_eq(cur, &lb))
        {
            cache.last_lightbar_brightness = Some(brightness);
        }
        Ok(())
    }

    fn write_lightbar_color(&self, rgb: RgbColor) -> Result<(), LightingError> {
        let (lb, last_brightness) = {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            (cache.lightbar.clone(), cache.last_lightbar_brightness)
        };
        let lb = lb.ok_or(LightingError::Unavailable)?;
        if lb.zones == 0 {
            return Err(LightingError::Unavailable);
        }
        let mut payload = String::with_capacity(lb.zones.saturating_mul(12));
        for i in 0..lb.zones {
            if i > 0 {
                payload.push(' ');
            }
            let _ = write!(payload, "{} {} {}", rgb.r, rgb.g, rgb.b);
        }
        self.sysfs.write(&lb.multi_intensity, &payload)?;
        // Linux led-class-multicolor drivers (e.g. ite_8291_lb, tuxedo-keyboard) stage
        // multi_intensity in kernel memory and only flush to hardware on a brightness write.
        let commit_brightness = last_brightness.or_else(|| {
            let b = self.read_u32(&lb.brightness)?;
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if cache
                .lightbar
                .as_ref()
                .is_some_and(|cur| Arc::ptr_eq(cur, &lb))
            {
                Some(*cache.last_lightbar_brightness.get_or_insert(b))
            } else {
                Some(b)
            }
        });
        if let Some(b) = commit_brightness {
            self.sysfs.write(&lb.brightness, &b.to_string())?;
        }
        Ok(())
    }

    fn write_lightbar_zones(&self, zone_colors: &[RgbColor]) -> Result<(), LightingError> {
        if zone_colors.is_empty() {
            return Err(LightingError::InvalidConfig(
                "Lightbar zone colors cannot be empty".into(),
            ));
        }
        let (lb, last_brightness) = {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            (cache.lightbar.clone(), cache.last_lightbar_brightness)
        };
        let lb = lb.ok_or(LightingError::Unavailable)?;
        let zones = lb.zones;
        if zones == 0 {
            return Err(LightingError::Unavailable);
        }
        if zone_colors.len() > zones {
            return Err(LightingError::InvalidConfig(format!(
                "Lightbar zone count {} out of range 1..={zones}",
                zone_colors.len()
            )));
        }
        let mut payload = String::with_capacity(zones.saturating_mul(12));
        if zone_colors.len() == zones {
            for (i, c) in zone_colors.iter().enumerate() {
                if i > 0 {
                    payload.push(' ');
                }
                let _ = write!(payload, "{} {} {}", c.r, c.g, c.b);
            }
        } else {
            let existing = self
                .read_trimmed(&lb.multi_intensity)
                .map(|t| Self::parse_rgb_triples(&t))
                .unwrap_or_default();
            let mut resolved = vec![RgbColor::BLACK; zones];
            for (dst, src) in resolved.iter_mut().zip(existing) {
                *dst = src;
            }
            for (dst, &src) in resolved.iter_mut().zip(zone_colors.iter()) {
                *dst = src;
            }
            for (i, c) in resolved.iter().enumerate() {
                if i > 0 {
                    payload.push(' ');
                }
                let _ = write!(payload, "{} {} {}", c.r, c.g, c.b);
            }
        }
        self.sysfs.write(&lb.multi_intensity, &payload)?;
        let commit_brightness = last_brightness.or_else(|| {
            let b = self.read_u32(&lb.brightness)?;
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if cache
                .lightbar
                .as_ref()
                .is_some_and(|cur| Arc::ptr_eq(cur, &lb))
            {
                Some(*cache.last_lightbar_brightness.get_or_insert(b))
            } else {
                Some(b)
            }
        });
        if let Some(b) = commit_brightness {
            self.sysfs.write(&lb.brightness, &b.to_string())?;
        }
        Ok(())
    }
}

/// Recorded lighting write operation on [`MockLightingTransport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LightingOp {
    SetBufferInput(bool),
    WriteKeyboardBrightness(u32),
    WriteKeyboardZones(Vec<RgbColor>),
    WriteLightbarBrightness(u32),
    WriteLightbarColor(RgbColor),
}

/// Deterministic in-memory mock [`LightingTransport`] for unit tests.
#[derive(Debug, Default)]
pub struct MockLightingTransport {
    keyboard_caps: Mutex<Option<KeyboardCapabilities>>,
    keyboard_brightness: Mutex<Option<u32>>,
    keyboard_colors: Mutex<Vec<RgbColor>>,
    lightbar_caps: Mutex<Option<LightbarCapabilities>>,
    fail_on_buffer_enable: Mutex<bool>,
    fail_on_buffer_disable: Mutex<bool>,
    fail_on_keyboard_zones: Mutex<bool>,
    fail_on_lightbar_write: Mutex<bool>,
    ops: Arc<Mutex<Vec<LightingOp>>>,
}

impl MockLightingTransport {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_keyboard_caps(&self, caps: Option<KeyboardCapabilities>) {
        *self.keyboard_caps.lock().unwrap_or_else(|e| e.into_inner()) = caps;
    }

    pub fn set_keyboard_colors(&self, colors: Vec<RgbColor>) {
        *self
            .keyboard_colors
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = colors;
    }

    pub fn set_lightbar_caps(&self, caps: Option<LightbarCapabilities>) {
        *self.lightbar_caps.lock().unwrap_or_else(|e| e.into_inner()) = caps;
    }

    pub fn read_keyboard_brightness_state(&self) -> Option<u32> {
        *self
            .keyboard_brightness
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_fail_on_buffer_input(&self, fail_enable: bool, fail_disable: bool) {
        *self
            .fail_on_buffer_enable
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = fail_enable;
        *self
            .fail_on_buffer_disable
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = fail_disable;
    }

    pub fn set_fail_on_keyboard_zones(&self, fail: bool) {
        *self
            .fail_on_keyboard_zones
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = fail;
    }

    pub fn set_fail_on_lightbar_write(&self, fail: bool) {
        *self
            .fail_on_lightbar_write
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = fail;
    }

    pub fn ops(&self) -> Vec<LightingOp> {
        self.ops.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn clear_ops(&self) {
        self.ops.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

impl LightingTransport for MockLightingTransport {
    fn detect_keyboard(&self) -> Result<Option<KeyboardCapabilities>, LightingError> {
        Ok(self
            .keyboard_caps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone())
    }

    fn set_keyboard_buffer_input(&self, enabled: bool) -> Result<(), LightingError> {
        if enabled
            && *self
                .fail_on_buffer_enable
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        {
            return Err(LightingError::WriteFailed(
                "Simulated buffer_input enable failure".into(),
            ));
        }
        if !enabled
            && *self
                .fail_on_buffer_disable
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        {
            return Err(LightingError::WriteFailed(
                "Simulated buffer_input flush/disable failure".into(),
            ));
        }
        self.ops
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(LightingOp::SetBufferInput(enabled));
        Ok(())
    }

    fn read_keyboard_brightness(&self) -> Result<Option<u32>, LightingError> {
        Ok(*self
            .keyboard_brightness
            .lock()
            .unwrap_or_else(|e| e.into_inner()))
    }

    fn write_keyboard_brightness(&self, brightness: u32) -> Result<(), LightingError> {
        *self
            .keyboard_brightness
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(brightness);
        self.ops
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(LightingOp::WriteKeyboardBrightness(brightness));
        Ok(())
    }

    fn write_keyboard_zones(&self, colors: &[RgbColor]) -> Result<(), LightingError> {
        if *self
            .fail_on_keyboard_zones
            .lock()
            .unwrap_or_else(|e| e.into_inner())
        {
            return Err(LightingError::WriteFailed(
                "Simulated keyboard zone write failure".into(),
            ));
        }
        self.ops
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(LightingOp::WriteKeyboardZones(colors.to_vec()));
        *self
            .keyboard_colors
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = colors.to_vec();
        Ok(())
    }

    fn read_keyboard_colors(&self) -> Result<Vec<RgbColor>, LightingError> {
        Ok(self
            .keyboard_colors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone())
    }

    fn detect_lightbar(&self) -> Result<Option<LightbarCapabilities>, LightingError> {
        Ok(self
            .lightbar_caps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone())
    }

    fn write_lightbar_brightness(&self, brightness: u32) -> Result<(), LightingError> {
        if *self
            .fail_on_lightbar_write
            .lock()
            .unwrap_or_else(|e| e.into_inner())
        {
            return Err(LightingError::WriteFailed(
                "Simulated lightbar brightness failure".into(),
            ));
        }
        self.ops
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(LightingOp::WriteLightbarBrightness(brightness));
        Ok(())
    }

    fn write_lightbar_color(&self, rgb: RgbColor) -> Result<(), LightingError> {
        if *self
            .fail_on_lightbar_write
            .lock()
            .unwrap_or_else(|e| e.into_inner())
        {
            return Err(LightingError::WriteFailed(
                "Simulated lightbar color failure".into(),
            ));
        }
        self.ops
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(LightingOp::WriteLightbarColor(rgb));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    struct CustomOrderSysfs {
        files: BTreeMap<PathBuf, String>,
        dirs: BTreeMap<PathBuf, Vec<PathBuf>>,
    }

    impl Sysfs for CustomOrderSysfs {
        fn read(&self, path: &Path) -> Result<String, std::io::Error> {
            self.files
                .get(path)
                .cloned()
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "missing"))
        }

        fn write(&self, _path: &Path, _content: &str) -> Result<(), std::io::Error> {
            Ok(())
        }

        fn exists(&self, path: &Path) -> bool {
            self.files.contains_key(path) || self.dirs.contains_key(path)
        }

        fn read_dir(&self, path: &Path) -> Result<Vec<PathBuf>, std::io::Error> {
            self.dirs
                .get(path)
                .cloned()
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "missing dir"))
        }
    }

    fn build_sysfs(reverse_dir_order: bool) -> Arc<CustomOrderSysfs> {
        let mut files = BTreeMap::new();
        let mut dirs = BTreeMap::new();

        let driver_dir = PathBuf::from("/sys/bus/hid/drivers/ite_8291");
        let dev_dir = driver_dir.join("0003:048D:600B.0001");
        let leds_dir = dev_dir.join("leds");
        dirs.insert(driver_dir, vec![dev_dir.clone()]);

        let mut led_names = vec![
            ("rgb:kbd_backlight", "10 0 0"),
            ("rgb:kbd_backlight_1", "0 20 0"),
            ("rgb:kbd_backlight_2", "0 0 30"),
            ("rgb:kbd_backlight_alpha", "40 40 40"),
            ("rgb:kbd_backlight_beta", "50 50 50"),
        ];
        if reverse_dir_order {
            led_names.reverse();
        }

        let mut per_key_entries = Vec::new();
        let mut class_entries = Vec::new();
        let class_leds_dir = PathBuf::from("/sys/class/leds");

        for (name, color) in led_names {
            let p = leds_dir.join(name);
            files.insert(p.join("max_brightness"), "255".to_string());
            files.insert(p.join("brightness"), "100".to_string());
            files.insert(p.join("multi_intensity"), color.to_string());
            per_key_entries.push(p);

            let cp = class_leds_dir.join(name);
            files.insert(cp.join("multi_intensity"), color.to_string());
            class_entries.push(cp);
        }

        dirs.insert(leds_dir, per_key_entries);
        dirs.insert(class_leds_dir, class_entries);

        Arc::new(CustomOrderSysfs { files, dirs })
    }

    #[test]
    fn sysfs_led_discovery_and_color_read_are_deterministic() {
        let forward = SysfsLedTransport::new(build_sysfs(false), "/");
        let reversed = SysfsLedTransport::new(build_sysfs(true), "/");

        // Fallback /sys/class/leds read_keyboard_colors (before detect_keyboard) must match.
        let colors_fwd = forward.read_keyboard_colors().unwrap();
        let colors_rev = reversed.read_keyboard_colors().unwrap();
        assert_eq!(colors_fwd, colors_rev);
        assert_eq!(
            colors_fwd,
            vec![
                RgbColor::new(10, 0, 0),
                RgbColor::new(0, 20, 0),
                RgbColor::new(0, 0, 30),
                RgbColor::new(40, 40, 40),
                RgbColor::new(50, 50, 50),
            ]
        );

        // Per-key driver discovery must also produce identical led_ids and cached color order.
        let caps_fwd = forward.detect_keyboard().unwrap().unwrap();
        let caps_rev = reversed.detect_keyboard().unwrap().unwrap();
        assert_eq!(caps_fwd, caps_rev);
        assert_eq!(caps_fwd.led_ids, vec![0, 1, 2, 3, 4]);
        assert_eq!(
            forward.read_keyboard_colors().unwrap(),
            reversed.read_keyboard_colors().unwrap()
        );
    }
}
