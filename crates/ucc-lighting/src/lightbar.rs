// SPDX-License-Identifier: GPL-3.0-or-later

//! Front lightbar controller (`M6.3`–`M6.6`) ported from `LightbarController.hpp`.

#[cfg(test)]
use crate::hid_transport::LIGHTBAR_FRONT_ZONES;
use crate::transport::{
    HwEffectSpec, LightbarCapabilities, LightingError, LightingTransport, RgbColor,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};
use ucc_hardware::traits::{Clock, RealClock};

/// Animation scheduler tick interval (`33 ms` / ~30 Hz) for smooth LED fades without USB HID saturation.
pub const LIGHTBAR_FRAME_INTERVAL: Duration = Duration::from_millis(33);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LightbarAnimation {
    #[default]
    Pulse,
    PulseOff,
    Flash,
    Rainbow,
    PoliceStrobe,
    Disco,
}

impl LightbarAnimation {
    pub const ALL: [Self; 6] = [
        Self::Pulse,
        Self::PulseOff,
        Self::Flash,
        Self::Rainbow,
        Self::PoliceStrobe,
        Self::Disco,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pulse => "Pulse (stays on)",
            Self::PulseOff => "Pulse (stays off)",
            Self::Flash => "Flash (stays off)",
            Self::Rainbow => "Rainbow",
            Self::PoliceStrobe => "Police Strobe",
            Self::Disco => "Disco",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "Pulse (stays on)" => Some(Self::Pulse),
            "Pulse (stays off)" => Some(Self::PulseOff),
            "Flash (stays off)" => Some(Self::Flash),
            "Rainbow" => Some(Self::Rainbow),
            "Police Strobe" => Some(Self::PoliceStrobe),
            "Disco" => Some(Self::Disco),
            _ => None,
        }
    }

    pub const fn duration_ms(self) -> u64 {
        match self {
            Self::Rainbow => 3000,
            Self::PoliceStrobe => 1440,
            Self::Disco => 1350,
            Self::Pulse | Self::PulseOff | Self::Flash => 1640,
        }
    }

    pub fn frame(self, elapsed_ms: u64, base: RgbColor) -> RgbColor {
        match self {
            Self::Rainbow => hue_to_rgb(elapsed_ms as f64 / 3000.0),
            Self::PoliceStrobe => match (elapsed_ms / 60) % 4 {
                0 => RgbColor::new(255, 0, 0),
                2 => RgbColor::new(0, 0, 255),
                _ => RgbColor::BLACK,
            },
            Self::Disco => {
                if elapsed_ms % 90 >= 60 {
                    RgbColor::BLACK
                } else {
                    let hue = (((elapsed_ms / 90) % 360) * 137 + 41) % 360;
                    hue_to_rgb(hue as f64 / 360.0)
                }
            }
            Self::Pulse | Self::PulseOff | Self::Flash => {
                let factor = match self {
                    Self::PulseOff => {
                        let phase = (elapsed_ms as f64 / 1640.0).clamp(0.0, 1.0);
                        0.5 * (1.0 - (std::f64::consts::TAU * phase).cos())
                    }
                    Self::Pulse => {
                        let phase = (elapsed_ms as f64 / 1640.0).clamp(0.0, 1.0);
                        0.5 * (1.0 + (std::f64::consts::TAU * phase).cos())
                    }
                    _ => (1.0 - (1.0 - elapsed_ms as f64 / 820.0).abs()).clamp(0.0, 1.0),
                }
                .clamp(0.0, 1.0);
                RgbColor::new(
                    (base.r as f64 * factor).round() as u8,
                    (base.g as f64 * factor).round() as u8,
                    (base.b as f64 * factor).round() as u8,
                )
            }
        }
    }
}

fn hue_to_rgb(h: f64) -> RgbColor {
    let v = (h - h.floor()) * 6.0;
    let sector = v as i32;
    let up = ((v - sector as f64) * 255.0) as u8;
    let down = 255u8.saturating_sub(up);
    match sector {
        0 => RgbColor::new(255, up, 0),
        1 => RgbColor::new(down, 255, 0),
        2 => RgbColor::new(0, 255, up),
        3 => RgbColor::new(0, down, 255),
        4 => RgbColor::new(up, 0, 255),
        _ => RgbColor::new(255, 0, down),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LightbarPowerMode {
    #[default]
    Ac,
    TypeC,
    Bat,
}

impl LightbarPowerMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ac => "ac",
            Self::TypeC => "type_c",
            Self::Bat => "bat",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "ac" => Some(Self::Ac),
            "type_c" => Some(Self::TypeC),
            "bat" => Some(Self::Bat),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LightbarColorMode {
    #[default]
    Auto,
    Fixed(RgbColor),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LightbarPowerProfile {
    pub enabled: bool,
    pub brightness_val: u8,
    pub mode: LightbarAnimation,
    pub color_mode: LightbarColorMode,
    pub hw_effect: Option<HwEffectSpec>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LidLogoSettings {
    pub enabled: bool,
    pub brightness: u8,
    pub color: RgbColor,
    pub silent_mode: bool,
    pub respect_dnd: bool,
    pub welcome_anim: bool,
    pub notify_enabled: bool,
    pub hw_effect: Option<HwEffectSpec>,
    pub ac: Option<LightbarPowerProfile>,
    pub type_c: Option<LightbarPowerProfile>,
    pub bat: Option<LightbarPowerProfile>,
}

impl Default for LidLogoSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            brightness: 255,
            color: RgbColor::WHITE,
            silent_mode: false,
            respect_dnd: true,
            welcome_anim: false,
            notify_enabled: false,
            hw_effect: None,
            ac: None,
            type_c: None,
            bat: None,
        }
    }
}

impl LidLogoSettings {
    /// Returns the effective profile for `power_mode`, falling back to legacy static fields when
    /// no per-power-mode profile is configured (issue #32).
    #[must_use]
    pub const fn effective_profile(&self, power_mode: LightbarPowerMode) -> LightbarPowerProfile {
        let mode_profile = match power_mode {
            LightbarPowerMode::Ac => self.ac,
            LightbarPowerMode::TypeC => self.type_c,
            LightbarPowerMode::Bat => self.bat,
        };
        match mode_profile {
            Some(p) => p,
            None => LightbarPowerProfile {
                enabled: self.enabled,
                brightness_val: self.brightness,
                mode: LightbarAnimation::Pulse,
                color_mode: LightbarColorMode::Fixed(self.color),
                hw_effect: self.hw_effect,
            },
        }
    }

    #[must_use]
    pub const fn has_extended_fields(&self) -> bool {
        self.silent_mode
            || !self.respect_dnd
            || self.welcome_anim
            || self.notify_enabled
            || self.hw_effect.is_some()
            || self.ac.is_some()
            || self.type_c.is_some()
            || self.bat.is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LightbarSettings {
    pub managed: bool,
    pub silent_mode: bool,
    pub welcome_anim: bool,
    pub ac: LightbarPowerProfile,
    pub type_c: LightbarPowerProfile,
    pub bat: LightbarPowerProfile,
    pub lid_logo: Option<LidLogoSettings>,
}

impl Default for LightbarSettings {
    fn default() -> Self {
        Self {
            managed: false,
            silent_mode: false,
            welcome_anim: false,
            ac: LightbarPowerProfile {
                enabled: true,
                brightness_val: 255,
                mode: LightbarAnimation::Pulse,
                color_mode: LightbarColorMode::Auto,
                hw_effect: None,
            },
            type_c: LightbarPowerProfile {
                enabled: true,
                brightness_val: 150,
                mode: LightbarAnimation::Pulse,
                color_mode: LightbarColorMode::Auto,
                hw_effect: None,
            },
            bat: LightbarPowerProfile {
                enabled: false,
                brightness_val: 50,
                mode: LightbarAnimation::Pulse,
                color_mode: LightbarColorMode::Auto,
                hw_effect: None,
            },
            lid_logo: None,
        }
    }
}

fn parse_u8_range(val: &Value, err_msg: &str) -> Result<u8, LightingError> {
    let n = val
        .as_i64()
        .ok_or_else(|| LightingError::InvalidConfig(err_msg.into()))?;
    if !(0..=255).contains(&n) {
        return Err(LightingError::InvalidConfig(err_msg.into()));
    }
    Ok(n as u8)
}

fn parse_rgb_array(
    val: &Value,
    arr_err_msg: &str,
    ch_err_msg: &str,
) -> Result<RgbColor, LightingError> {
    let arr = val
        .as_array()
        .ok_or_else(|| LightingError::InvalidConfig(arr_err_msg.into()))?;
    if arr.len() != 3 {
        return Err(LightingError::InvalidConfig(arr_err_msg.into()));
    }
    Ok(RgbColor::new(
        parse_u8_range(&arr[0], ch_err_msg)?,
        parse_u8_range(&arr[1], ch_err_msg)?,
        parse_u8_range(&arr[2], ch_err_msg)?,
    ))
}

impl LightbarSettings {
    pub fn profile(&self, mode: LightbarPowerMode) -> &LightbarPowerProfile {
        match mode {
            LightbarPowerMode::Ac => &self.ac,
            LightbarPowerMode::TypeC => &self.type_c,
            LightbarPowerMode::Bat => &self.bat,
        }
    }

    fn profile_mut(&mut self, mode: LightbarPowerMode) -> &mut LightbarPowerProfile {
        match mode {
            LightbarPowerMode::Ac => &mut self.ac,
            LightbarPowerMode::TypeC => &mut self.type_c,
            LightbarPowerMode::Bat => &mut self.bat,
        }
    }

    pub fn normalize_json(input: &Value) -> Result<Self, LightingError> {
        let obj = input.as_object().ok_or_else(|| {
            LightingError::InvalidConfig("Lightbar settings must be an object".into())
        })?;
        let mut result = Self::default();
        if let Some(v) = obj.get("managed") {
            result.managed = v
                .as_bool()
                .ok_or_else(|| LightingError::InvalidConfig("Invalid lightbar flag".into()))?;
        }
        if let Some(v) = obj.get("silent_mode") {
            result.silent_mode = v
                .as_bool()
                .ok_or_else(|| LightingError::InvalidConfig("Invalid lightbar flag".into()))?;
        }
        if let Some(v) = obj.get("welcome_anim") {
            result.welcome_anim = v
                .as_bool()
                .ok_or_else(|| LightingError::InvalidConfig("Invalid lightbar flag".into()))?;
        }
        if let Some(ps) = obj.get("power_settings").filter(|v| !v.is_null()) {
            let ps_obj = ps.as_object().ok_or_else(|| {
                LightingError::InvalidConfig("Invalid lightbar power settings".into())
            })?;
            for (mode_key, prof_val) in ps_obj {
                let power_mode = LightbarPowerMode::parse(mode_key).ok_or_else(|| {
                    LightingError::InvalidConfig("Invalid lightbar power mode".into())
                })?;
                let prof_obj = prof_val.as_object().ok_or_else(|| {
                    LightingError::InvalidConfig("Invalid lightbar power mode".into())
                })?;
                let target = result.profile_mut(power_mode);
                if let Some(en) = prof_obj.get("enabled") {
                    target.enabled = en.as_bool().ok_or_else(|| {
                        LightingError::InvalidConfig("Invalid enabled flag".into())
                    })?;
                }
                if let Some(br) = prof_obj.get("brightness_val") {
                    target.brightness_val = parse_u8_range(br, "Brightness must be 0..255")?;
                }
                if let Some(m) = prof_obj.get("mode") {
                    let s = m.as_str().ok_or_else(|| {
                        LightingError::InvalidConfig("Invalid lightbar animation".into())
                    })?;
                    target.mode = LightbarAnimation::parse(s).ok_or_else(|| {
                        LightingError::InvalidConfig("Invalid lightbar animation".into())
                    })?;
                }
                if let Some(cm) = prof_obj.get("color_mode") {
                    if cm.as_str() == Some("Auto") {
                        target.color_mode = LightbarColorMode::Auto;
                    } else {
                        target.color_mode = LightbarColorMode::Fixed(parse_rgb_array(
                            cm,
                            "Invalid lightbar color",
                            "Invalid RGB channel",
                        )?);
                    }
                }
                if let Some(fx) = prof_obj.get("hw_effect") {
                    target.hw_effect = if fx.is_null() {
                        None
                    } else {
                        Some(HwEffectSpec::from_json(fx)?)
                    };
                }
            }
        }
        if let Some(logo_val) = obj.get("lid_logo").filter(|v| !v.is_null()) {
            let logo_obj = logo_val
                .as_object()
                .ok_or_else(|| LightingError::InvalidConfig("lid_logo must be an object".into()))?;
            let mut logo = result.lid_logo.unwrap_or_default();
            if let Some(en) = logo_obj.get("enabled") {
                logo.enabled = en.as_bool().ok_or_else(|| {
                    LightingError::InvalidConfig("Invalid lid_logo enabled flag".into())
                })?;
            }
            if let Some(br) = logo_obj.get("brightness") {
                logo.brightness = parse_u8_range(br, "lid_logo brightness must be 0..255")?;
            }
            if let Some(col) = logo_obj.get("color") {
                logo.color = parse_rgb_array(
                    col,
                    "Invalid lid_logo color",
                    "Invalid lid_logo RGB channel",
                )?;
            }
            if let Some(sm) = logo_obj.get("silent_mode") {
                logo.silent_mode = sm.as_bool().ok_or_else(|| {
                    LightingError::InvalidConfig("Invalid lid_logo silent_mode flag".into())
                })?;
            }
            if let Some(dnd) = logo_obj.get("respect_dnd") {
                logo.respect_dnd = dnd.as_bool().ok_or_else(|| {
                    LightingError::InvalidConfig("Invalid lid_logo respect_dnd flag".into())
                })?;
            }
            if let Some(wa) = logo_obj.get("welcome_anim") {
                logo.welcome_anim = wa.as_bool().ok_or_else(|| {
                    LightingError::InvalidConfig("Invalid lid_logo welcome_anim flag".into())
                })?;
            }
            if let Some(ne) = logo_obj.get("notify_enabled") {
                logo.notify_enabled = ne.as_bool().ok_or_else(|| {
                    LightingError::InvalidConfig("Invalid lid_logo notify_enabled flag".into())
                })?;
            }
            if let Some(fx) = logo_obj.get("hw_effect") {
                logo.hw_effect = if fx.is_null() {
                    None
                } else {
                    Some(HwEffectSpec::from_json(fx)?)
                };
            }
            if let Some(ps_val) = logo_obj.get("power_settings").filter(|v| !v.is_null()) {
                let ps = ps_val.as_object().ok_or_else(|| {
                    LightingError::InvalidConfig(
                        "lid_logo power_settings must be a JSON object".into(),
                    )
                })?;
                for (key, prof_val) in ps {
                    let prof_obj = prof_val.as_object().ok_or_else(|| {
                        LightingError::InvalidConfig(format!(
                            "lid_logo power_settings.{key} must be a JSON object"
                        ))
                    })?;
                    let mode = LightbarPowerMode::parse(key).ok_or_else(|| {
                        LightingError::InvalidConfig(format!(
                            "Unknown lid_logo power_settings mode: {key}"
                        ))
                    })?;
                    let slot = match mode {
                        LightbarPowerMode::Ac => &mut logo.ac,
                        LightbarPowerMode::TypeC => &mut logo.type_c,
                        LightbarPowerMode::Bat => &mut logo.bat,
                    };
                    let mut target = slot.unwrap_or(LightbarPowerProfile {
                        enabled: logo.enabled,
                        brightness_val: logo.brightness,
                        mode: LightbarAnimation::Pulse,
                        color_mode: LightbarColorMode::Fixed(logo.color),
                        hw_effect: logo.hw_effect,
                    });
                    if let Some(en) = prof_obj.get("enabled") {
                        target.enabled = en.as_bool().ok_or_else(|| {
                            LightingError::InvalidConfig(
                                "Invalid lid_logo profile enabled flag".into(),
                            )
                        })?;
                    }
                    if let Some(br) = prof_obj.get("brightness_val") {
                        target.brightness_val =
                            parse_u8_range(br, "lid_logo brightness must be 0..255")?;
                    }
                    if let Some(m) = prof_obj.get("mode") {
                        let s = m.as_str().ok_or_else(|| {
                            LightingError::InvalidConfig("Invalid lid_logo animation".into())
                        })?;
                        target.mode = LightbarAnimation::parse(s).ok_or_else(|| {
                            LightingError::InvalidConfig("Invalid lid_logo animation".into())
                        })?;
                    }
                    if let Some(cm) = prof_obj.get("color_mode") {
                        if cm.as_str() == Some("Auto") {
                            target.color_mode = LightbarColorMode::Auto;
                        } else {
                            target.color_mode = LightbarColorMode::Fixed(parse_rgb_array(
                                cm,
                                "Invalid lid_logo color",
                                "Invalid lid_logo RGB channel",
                            )?);
                        }
                    }
                    if let Some(fx) = prof_obj.get("hw_effect") {
                        target.hw_effect = if fx.is_null() {
                            None
                        } else {
                            Some(HwEffectSpec::from_json(fx)?)
                        };
                    }
                    *slot = Some(target);
                }
            }
            result.lid_logo = Some(logo);
        }
        Ok(result)
    }

    pub fn to_json(&self) -> Value {
        let profile_to_json = |p: &LightbarPowerProfile| -> Value {
            let color_mode = match p.color_mode {
                LightbarColorMode::Auto => json!("Auto"),
                LightbarColorMode::Fixed(c) => json!([c.r, c.g, c.b]),
            };
            let mut obj = serde_json::Map::new();
            obj.insert("enabled".into(), json!(p.enabled));
            obj.insert("brightness_val".into(), json!(p.brightness_val));
            obj.insert("mode".into(), json!(p.mode.as_str()));
            obj.insert("color_mode".into(), color_mode);
            if let Some(ref fx) = p.hw_effect {
                obj.insert("hw_effect".into(), fx.to_json());
            }
            Value::Object(obj)
        };
        let mut out = json!({
            "managed": self.managed,
            "silent_mode": self.silent_mode,
            "welcome_anim": self.welcome_anim,
            "power_settings": {
                "ac": profile_to_json(&self.ac),
                "type_c": profile_to_json(&self.type_c),
                "bat": profile_to_json(&self.bat),
            }
        });
        if let Some(logo) = self.lid_logo {
            let mut logo_map = serde_json::Map::new();
            logo_map.insert("enabled".into(), json!(logo.enabled));
            logo_map.insert("brightness".into(), json!(logo.brightness));
            logo_map.insert(
                "color".into(),
                json!([logo.color.r, logo.color.g, logo.color.b]),
            );
            if logo.has_extended_fields() {
                logo_map.insert("silent_mode".into(), json!(logo.silent_mode));
                logo_map.insert("respect_dnd".into(), json!(logo.respect_dnd));
                logo_map.insert("welcome_anim".into(), json!(logo.welcome_anim));
                logo_map.insert("notify_enabled".into(), json!(logo.notify_enabled));
                if let Some(ref fx) = logo.hw_effect {
                    logo_map.insert("hw_effect".into(), fx.to_json());
                }
                let mut ps_map = serde_json::Map::new();
                if let Some(ref p) = logo.ac {
                    ps_map.insert("ac".into(), profile_to_json(p));
                }
                if let Some(ref p) = logo.type_c {
                    ps_map.insert("type_c".into(), profile_to_json(p));
                }
                if let Some(ref p) = logo.bat {
                    ps_map.insert("bat".into(), profile_to_json(p));
                }
                if !ps_map.is_empty() {
                    logo_map.insert("power_settings".into(), Value::Object(ps_map));
                }
            }
            out["lid_logo"] = Value::Object(logo_map);
        }
        out
    }

    fn deep_merge_objects(
        base: &mut serde_json::Map<String, Value>,
        patch: &serde_json::Map<String, Value>,
    ) {
        for (k, v) in patch {
            if let Some(patch_obj) = v.as_object() {
                if let Some(Value::Object(base_obj)) = base.get_mut(k) {
                    Self::deep_merge_objects(base_obj, patch_obj);
                    continue;
                }
            }
            base.insert(k.clone(), v.clone());
        }
    }

    /// Applies a front-lightbar-scoped JSON update while preserving any omitted front fields and
    /// concurrent `lid_logo` changes on `self` (issue #58).
    pub fn merge_front_from_json(&mut self, val: &Value) -> Result<(), LightingError> {
        let patch = val.as_object().ok_or_else(|| {
            LightingError::InvalidConfig("Lightbar config must be a JSON object".into())
        })?;
        let mut base = self.to_json();
        if let Some(base_obj) = base.as_object_mut() {
            base_obj.remove("lid_logo");
            for (k, v) in patch {
                if k == "lid_logo" {
                    continue;
                }
                if let (Some(patch_obj), Some(Value::Object(existing_obj))) =
                    (v.as_object(), base_obj.get_mut(k))
                {
                    Self::deep_merge_objects(existing_obj, patch_obj);
                } else {
                    base_obj.insert(k.clone(), v.clone());
                }
            }
        }
        let parsed = Self::normalize_json(&base)?;
        self.managed = parsed.managed;
        self.silent_mode = parsed.silent_mode;
        self.welcome_anim = parsed.welcome_anim;
        self.ac = parsed.ac;
        self.type_c = parsed.type_c;
        self.bat = parsed.bat;
        Ok(())
    }

    /// Applies a lid-logo-scoped JSON update (accepting either `{ "lid_logo": ... }` or a bare
    /// lid-logo object) while preserving all front-lightbar fields and omitted `lid_logo` fields
    /// on `self` (issue #58).
    pub fn merge_lid_logo_from_json(&mut self, val: &Value) -> Result<(), LightingError> {
        let obj = val.as_object().ok_or_else(|| {
            LightingError::InvalidConfig("lid_logo scoped update must be a JSON object".into())
        })?;
        let patch_val = if let Some(logo_val) = obj.get("lid_logo") {
            if logo_val.is_null() {
                self.lid_logo = None;
                return Ok(());
            }
            logo_val
        } else if obj.contains_key("managed") {
            // Full LightbarSettings snapshot without a `lid_logo` key: leave `self.lid_logo` unchanged.
            return Ok(());
        } else {
            val
        };
        let patch_obj = patch_val.as_object().ok_or_else(|| {
            LightingError::InvalidConfig("lid_logo config must be a JSON object".into())
        })?;
        let mut logo_base = self
            .to_json()
            .get("lid_logo")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        Self::deep_merge_objects(&mut logo_base, patch_obj);
        let wrapper = serde_json::json!({ "lid_logo": Value::Object(logo_base) });
        let parsed = Self::normalize_json(&wrapper)?;
        self.lid_logo = parsed.lid_logo;
        Ok(())
    }
}

/// Front lightbar controller supporting animations, `Flash (stays off)`, `Auto` majority color,
/// `Silent` mode, and deterministic animation stepping.
pub struct LightbarController {
    transport: Arc<dyn LightingTransport>,
    clock: Arc<dyn Clock>,
    config: LightbarSettings,
    caps: Option<LightbarCapabilities>,
    detect_failed: bool,
    has_lid_logo: bool,
    lid_logo_probe_failed: bool,
    pending_front_off: bool,
    pending_lid_logo_off: bool,
    lid_closed: bool,
    dnd_active: bool,
    lid_logo_animating: bool,
    lid_logo_anim_started: Option<Instant>,
    lid_logo_base_color: RgbColor,
    lid_logo_anim_brightness: u8,
    lid_logo_active_anim: LightbarAnimation,
    lid_logo_welcome_done: bool,
    lid_logo_last_written_color: Option<RgbColor>,
    lid_logo_consecutive_anim_errors: u8,
    power_mode: LightbarPowerMode,
    active_animation: LightbarAnimation,
    held_pulse: Option<RgbColor>,
    base_color: RgbColor,
    animating: bool,
    anim_started: Option<Instant>,
    flash_off: bool,
    welcome_done: bool,
    last_written_color: Option<RgbColor>,
    last_written_brightness: Option<u32>,
    consecutive_anim_errors: u8,
    detect_error: Option<String>,
    detect_error_obj: Option<LightingError>,
    lid_logo_probe_error: Option<String>,
    lid_logo_probe_error_obj: Option<LightingError>,
    front_error: Option<String>,
    lid_logo_error: Option<String>,
    last_ok: bool,
    last_error: String,
}

fn clone_lighting_error(err: &LightingError) -> LightingError {
    match err {
        LightingError::Io(io_err) => {
            LightingError::Io(std::io::Error::new(io_err.kind(), io_err.to_string()))
        }
        LightingError::Unavailable => LightingError::Unavailable,
        LightingError::InvalidConfig(msg) => LightingError::InvalidConfig(msg.clone()),
        LightingError::WriteFailed(msg) => LightingError::WriteFailed(msg.clone()),
    }
}
const MAX_CONSECUTIVE_ANIM_ERRORS: u8 = 5;

impl LightbarController {
    pub fn new(transport: Arc<dyn LightingTransport>) -> Self {
        Self::new_with_clock(transport, Arc::new(RealClock))
    }

    pub fn new_with_clock(transport: Arc<dyn LightingTransport>, clock: Arc<dyn Clock>) -> Self {
        let mut ctrl = Self {
            transport,
            clock,
            config: LightbarSettings::default(),
            caps: None,
            detect_failed: false,
            has_lid_logo: false,
            lid_logo_probe_failed: false,
            pending_front_off: false,
            pending_lid_logo_off: false,
            lid_closed: false,
            dnd_active: false,
            lid_logo_animating: false,
            lid_logo_anim_started: None,
            lid_logo_base_color: RgbColor::WHITE,
            lid_logo_anim_brightness: 255,
            lid_logo_active_anim: LightbarAnimation::Pulse,
            lid_logo_welcome_done: false,
            lid_logo_last_written_color: None,
            lid_logo_consecutive_anim_errors: 0,
            power_mode: LightbarPowerMode::Ac,
            active_animation: LightbarAnimation::Pulse,
            held_pulse: None,
            base_color: RgbColor::WHITE,
            animating: false,
            anim_started: None,
            flash_off: false,
            welcome_done: false,
            last_written_color: None,
            last_written_brightness: None,
            consecutive_anim_errors: 0,
            detect_error: None,
            detect_error_obj: None,
            lid_logo_probe_error: None,
            lid_logo_probe_error_obj: None,
            front_error: None,
            lid_logo_error: None,
            last_ok: true,
            last_error: String::new(),
        };
        ctrl.discover();
        ctrl
    }

    fn sync_error_status(&mut self) {
        let active_err = self
            .detect_error
            .as_deref()
            .or_else(|| {
                (self.lid_logo_probe_failed && self.config.lid_logo.is_some())
                    .then_some(self.lid_logo_probe_error.as_deref())
                    .flatten()
            })
            .or(self.front_error.as_deref())
            .or(self.lid_logo_error.as_deref())
            .or_else(|| {
                self.lid_logo_probe_failed
                    .then_some(self.lid_logo_probe_error.as_deref())
                    .flatten()
            });
        if let Some(msg) = active_err {
            self.last_ok = false;
            self.last_error = msg.to_owned();
        } else {
            self.last_ok = true;
            self.last_error.clear();
        }
    }

    fn set_front_error(&mut self, msg: impl Into<String>) {
        self.front_error = Some(msg.into());
        self.sync_error_status();
    }

    fn clear_front_error(&mut self) {
        if !self.pending_front_off {
            self.front_error = None;
            self.sync_error_status();
        }
    }

    fn set_lid_logo_error(&mut self, msg: impl Into<String>) {
        self.lid_logo_error = Some(msg.into());
        self.sync_error_status();
    }

    fn clear_lid_logo_error(&mut self) {
        if !self.pending_lid_logo_off && !self.lid_logo_probe_failed {
            self.lid_logo_error = None;
            self.sync_error_status();
        }
    }

    pub fn discover(&mut self) {
        match self.transport.detect_lightbar() {
            Ok(caps) => {
                self.detect_failed = false;
                self.detect_error = None;
                self.detect_error_obj = None;
                if caps.is_some() {
                    match self.transport.has_lid_logo() {
                        Ok(has) => {
                            self.has_lid_logo = has;
                            self.lid_logo_probe_failed = false;
                            self.lid_logo_probe_error = None;
                            self.lid_logo_probe_error_obj = None;
                            if !has && !self.pending_lid_logo_off {
                                self.lid_logo_error = None;
                            }
                            self.sync_error_status();
                        }
                        Err(e) => {
                            self.has_lid_logo = false;
                            self.lid_logo_probe_failed = true;
                            self.lid_logo_probe_error = Some(e.to_string());
                            self.lid_logo_probe_error_obj = Some(clone_lighting_error(&e));
                            self.sync_error_status();
                        }
                    }
                } else {
                    self.has_lid_logo = false;
                    self.lid_logo_probe_failed = false;
                    self.lid_logo_probe_error = None;
                    self.lid_logo_probe_error_obj = None;
                    if !self.config.managed && !self.pending_front_off {
                        self.front_error = None;
                    }
                    if !self.pending_lid_logo_off {
                        self.lid_logo_error = None;
                    }
                    self.sync_error_status();
                }
                self.caps = caps;
            }
            Err(e) => {
                self.caps = None;
                self.detect_failed = true;
                self.detect_error = Some(e.to_string());
                self.detect_error_obj = Some(clone_lighting_error(&e));
                self.has_lid_logo = false;
                self.lid_logo_probe_failed = false;
                self.lid_logo_probe_error = None;
                self.lid_logo_probe_error_obj = None;
                self.sync_error_status();
            }
        }
    }

    pub fn restore_config_preserving_error(&mut self, prev: LightbarSettings) {
        if prev.managed {
            self.pending_front_off = false;
        } else if self.config.managed
            && (self.last_written_color.is_some()
                || self.last_written_brightness.is_some()
                || !self.last_ok)
        {
            self.pending_front_off = true;
        }
        if prev.lid_logo.is_some() {
            self.pending_lid_logo_off = false;
        } else if self.config.lid_logo.is_some()
            && (self.has_lid_logo || self.lid_logo_probe_failed)
            && (self.lid_logo_last_written_color.is_some() || !self.last_ok)
        {
            self.pending_lid_logo_off = true;
        }
        self.animating = false;
        self.anim_started = None;
        self.consecutive_anim_errors = 0;
        self.lid_logo_animating = false;
        self.lid_logo_anim_started = None;
        self.lid_logo_consecutive_anim_errors = 0;
        self.flash_off = prev.managed
            && matches!(
                prev.profile(self.power_mode).mode,
                LightbarAnimation::Flash | LightbarAnimation::PulseOff
            );
        self.last_written_color = None;
        self.last_written_brightness = None;
        self.lid_logo_last_written_color = None;
        self.config = prev;
    }

    fn write_lid_logo_raw(
        &mut self,
        enabled: bool,
        rgb: RgbColor,
        brightness: u8,
    ) -> Result<(), LightingError> {
        match self.transport.write_lid_logo(enabled, rgb, brightness) {
            Ok(()) => {
                self.lid_logo_last_written_color = if enabled { Some(rgb) } else { None };
                Ok(())
            }
            Err(err) => {
                self.lid_logo_last_written_color = None;
                Err(err)
            }
        }
    }

    fn flush_pending_lid_logo_off(&mut self) -> Result<(), LightingError> {
        if !self.pending_lid_logo_off || self.config.lid_logo.is_some() {
            return Ok(());
        }
        if self.caps.is_none() || self.detect_failed || self.lid_logo_probe_failed {
            self.discover();
        }
        if self.detect_failed || self.lid_logo_probe_failed {
            if let Some(err) = self
                .detect_error_obj
                .as_ref()
                .or(self.lid_logo_probe_error_obj.as_ref())
            {
                return Err(clone_lighting_error(err));
            }
            return Err(LightingError::Io(std::io::Error::other(
                self.last_error.clone(),
            )));
        }
        if !self.has_lid_logo {
            self.pending_lid_logo_off = false;
            self.clear_lid_logo_error();
            return Ok(());
        }
        if let Err(e) = self.write_lid_logo_raw(false, RgbColor::BLACK, 0) {
            self.set_lid_logo_error(e.to_string());
            return Err(e);
        }
        self.pending_lid_logo_off = false;
        self.clear_lid_logo_error();
        Ok(())
    }

    fn flush_pending_front_off(&mut self) -> Result<(), LightingError> {
        if !self.pending_front_off || self.config.managed {
            return Ok(());
        }
        if self.caps.is_none() || self.detect_failed {
            self.discover();
        }
        if self.detect_failed {
            if let Some(ref err) = self.detect_error_obj {
                return Err(clone_lighting_error(err));
            }
            return Err(LightingError::Io(std::io::Error::other(
                self.last_error.clone(),
            )));
        }
        if self.caps.is_some() {
            self.write_color_result(RgbColor::BLACK)?;
            self.write_brightness_result(0)?;
        }
        self.pending_front_off = false;
        self.clear_front_error();
        Ok(())
    }

    /// Seeds persisted settings in memory without performing hardware I/O (used during daemon startup).
    pub fn seed_settings(&mut self, input: &Value) {
        if let Ok(normalized) = LightbarSettings::normalize_json(input) {
            self.config = normalized;
        }
    }

    /// Validates, stores, and applies lightbar configuration (`W1-07`).
    ///
    /// Returns `Err` if applying hardware state fails (`last_ok` becomes `false` with `last_error`),
    /// while preserving normalized configuration for retry via [`Self::apply_current`].
    pub fn configure(&mut self, input: &Value) -> Result<(), LightingError> {
        let normalized = LightbarSettings::normalize_json(input)?;
        let was_managed = self.config.managed;
        let had_lid_logo = self.config.lid_logo.is_some();
        self.animating = false;
        self.anim_started = None;
        self.lid_logo_animating = false;
        self.lid_logo_anim_started = None;
        self.lid_logo_last_written_color = None;
        self.lid_logo_consecutive_anim_errors = 0;
        self.flash_off = false;
        self.last_written_color = None;
        self.last_written_brightness = None;
        self.consecutive_anim_errors = 0;
        self.config = normalized;
        if self.caps.is_none() || self.detect_failed || self.lid_logo_probe_failed {
            self.discover();
        }
        if self.config.managed {
            self.pending_front_off = false;
        } else if was_managed {
            self.pending_front_off = true;
        }
        if self.config.lid_logo.is_none() && had_lid_logo {
            self.pending_lid_logo_off = true;
        }
        self.flush_pending_lid_logo_off()?;
        if self.config.managed {
            self.apply_idle_result()?;
            if !self.welcome_done {
                self.welcome_done = true;
                if self.config.welcome_anim {
                    self.trigger_result(true)?;
                }
            }
        } else {
            self.flush_pending_front_off()?;
            self.clear_front_error();
            self.apply_unmanaged_lid_logo_result()?;
            if self.config.lid_logo.is_none() {
                self.clear_lid_logo_error();
            }
        }
        if !self.lid_logo_welcome_done {
            if let Some(logo) = self.config.lid_logo {
                self.lid_logo_welcome_done = true;
                if logo.welcome_anim && self.has_lid_logo && !self.lid_closed {
                    let front_started = self.animating;
                    if let Err(err) = self.start_lid_logo_animation(&logo) {
                        self.animating = false;
                        self.anim_started = None;
                        self.consecutive_anim_errors = 0;
                        self.flash_off = self.config.managed
                            && matches!(
                                self.current_profile().mode,
                                LightbarAnimation::Flash | LightbarAnimation::PulseOff
                            );
                        if front_started {
                            self.restore_front_idle_hardware();
                        }
                        return Err(err);
                    }
                }
            }
        }
        Ok(())
    }

    fn apply_unmanaged_lid_logo_result(&mut self) -> Result<(), LightingError> {
        let Some(logo) = self.config.lid_logo else {
            return Ok(());
        };
        if self.caps.is_none() || self.detect_failed || self.lid_logo_probe_failed {
            self.discover();
        }
        if self.detect_failed || self.lid_logo_probe_failed {
            return Err(LightingError::Io(std::io::Error::other(
                self.last_error.clone(),
            )));
        }
        if !self.has_lid_logo {
            self.pending_lid_logo_off = false;
            self.clear_lid_logo_error();
            return Ok(());
        }
        let (on, rgb, br) = self.resolve_lid_logo_idle(&logo);
        let logo_fx = on
            .then(|| logo.effective_profile(self.power_mode).hw_effect)
            .flatten();
        let apply_res = if let Some(mut spec) = logo_fx {
            spec.brightness = br;
            match self.transport.write_lightbar_effect(true, &spec) {
                Ok(()) => {
                    self.lid_logo_last_written_color = Some(rgb);
                    Ok(())
                }
                Err(LightingError::Unavailable) => self.write_lid_logo_raw(on, rgb, br),
                Err(err) => {
                    self.lid_logo_last_written_color = None;
                    Err(err)
                }
            }
        } else {
            self.write_lid_logo_raw(on, rgb, br)
        };
        if let Err(e) = apply_res {
            self.set_lid_logo_error(e.to_string());
            return Err(e);
        }
        self.pending_lid_logo_off = false;
        self.clear_lid_logo_error();
        if !on && self.transport.lid_logo_off_extinguishes_front() {
            // 048D:7001 `write_lid_logo(false)` issues `0x08 0x05` (`stop_fx`), which
            // extinguishes the front bar; invalidate dedup caches and restore an active
            // front animation immediately.
            let prev_front_color = self.last_written_color;
            self.last_written_brightness = None;
            self.last_written_color = None;
            if self.config.managed && self.animating {
                let front_br = self.current_profile().brightness_val;
                if front_br > 0 {
                    if let Some(front_rgb) = prev_front_color.filter(|&c| c != RgbColor::BLACK) {
                        self.write_brightness_result(front_br)?;
                        self.write_color_result(front_rgb)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Re-applies currently stored configuration (e.g. retry after transient hardware I/O error).
    pub fn apply_current(&mut self) -> Result<(), LightingError> {
        // W23-01: Disarm active front/lid-logo animations before re-applying idle state,
        // matching configure(), on_resume(), shutdown(), and set_power_mode().
        self.animating = false;
        self.anim_started = None;
        self.lid_logo_animating = false;
        self.lid_logo_anim_started = None;
        self.lid_logo_last_written_color = None;
        self.lid_logo_consecutive_anim_errors = 0;
        self.last_written_color = None;
        self.last_written_brightness = None;
        self.consecutive_anim_errors = 0;
        if self.config.managed {
            self.discover();
            self.flush_pending_lid_logo_off()?;
            self.apply_idle_result()
        } else {
            if self.caps.is_none() || self.detect_failed || self.lid_logo_probe_failed {
                self.discover();
            }
            self.flush_pending_lid_logo_off()?;
            self.flush_pending_front_off()?;
            self.apply_unmanaged_lid_logo_result()
        }
    }

    /// Updates the RGB power limit percentage (`10..=100`, `100` = uncapped) on the underlying
    /// transport and re-applies the active idle state when managed.
    pub fn set_power_limit_percent(&mut self, percent: u8) -> Result<(), LightingError> {
        self.transport.set_lightbar_power_limit_percent(percent);
        if self.config.managed && self.caps.is_some() {
            self.apply_current()
        } else {
            Ok(())
        }
    }

    /// Handles system resume: refreshes discovery and restores idle state without repeating welcome animation (`W1-13`).
    pub fn on_resume(&mut self) -> Result<(), LightingError> {
        self.animating = false;
        self.anim_started = None;
        self.lid_logo_animating = false;
        self.lid_logo_anim_started = None;
        self.lid_logo_last_written_color = None;
        self.lid_logo_consecutive_anim_errors = 0;
        self.last_written_color = None;
        self.last_written_brightness = None;
        self.consecutive_anim_errors = 0;
        self.discover();
        self.flush_pending_lid_logo_off()?;
        if self.config.managed {
            self.apply_idle_result()
        } else {
            self.flush_pending_front_off()?;
            self.apply_unmanaged_lid_logo_result()
        }
    }

    pub fn shutdown(&mut self) -> Result<(), LightingError> {
        self.animating = false;
        self.anim_started = None;
        self.lid_logo_animating = false;
        self.lid_logo_anim_started = None;
        self.lid_logo_last_written_color = None;
        self.lid_logo_consecutive_anim_errors = 0;
        self.last_written_color = None;
        self.last_written_brightness = None;
        self.consecutive_anim_errors = 0;
        let need_front = self.config.managed || self.pending_front_off;
        let need_logo = self.config.lid_logo.is_some() || self.pending_lid_logo_off;
        if (need_front && (self.caps.is_none() || self.detect_failed))
            || (need_logo
                && (self.caps.is_none() || self.detect_failed || self.lid_logo_probe_failed))
        {
            self.discover();
        }
        let mut front_err = None;
        if need_front {
            self.config.managed = false;
            if self.caps.is_some() {
                self.pending_front_off = true;
                if let Err(e) = self.write_color_result(RgbColor::BLACK) {
                    self.pending_front_off = true;
                    front_err = Some(e);
                } else if let Err(e) = self.write_brightness_result(0) {
                    self.pending_front_off = true;
                    front_err = Some(e);
                } else {
                    self.pending_front_off = false;
                    self.clear_front_error();
                }
            } else if self.detect_failed {
                self.pending_front_off = true;
                front_err = Some(LightingError::Io(std::io::Error::other(
                    self.last_error.clone(),
                )));
            } else {
                self.pending_front_off = false;
                self.clear_front_error();
            }
        }
        let mut logo_err = None;
        if need_logo {
            self.config.lid_logo = None;
            if self.detect_failed || self.lid_logo_probe_failed {
                self.pending_lid_logo_off = true;
                logo_err = Some(LightingError::Io(std::io::Error::other(
                    self.last_error.clone(),
                )));
            } else if self.has_lid_logo {
                self.pending_lid_logo_off = true;
                match self.write_lid_logo_raw(false, RgbColor::BLACK, 0) {
                    Ok(()) => {
                        self.pending_lid_logo_off = false;
                        self.clear_lid_logo_error();
                    }
                    Err(e) => {
                        self.set_lid_logo_error(e.to_string());
                        logo_err = Some(e);
                    }
                }
            } else {
                self.pending_lid_logo_off = false;
                self.clear_lid_logo_error();
            }
        }
        if let Some(err) = front_err.or(logo_err) {
            return Err(err);
        }
        self.clear_front_error();
        self.clear_lid_logo_error();
        Ok(())
    }

    pub fn skip_welcome(&mut self) {
        self.welcome_done = true;
        self.lid_logo_welcome_done = true;
    }

    /// Updates laptop lid state: blanks the lid logo immediately when closed and restores when opened (issue #32).
    pub fn set_lid_closed(&mut self, closed: bool) -> Result<(), LightingError> {
        if self.lid_closed == closed {
            return Ok(());
        }
        if closed {
            if self.config.lid_logo.is_some() || self.pending_lid_logo_off {
                if self.caps.is_none() || self.detect_failed || self.lid_logo_probe_failed {
                    self.discover();
                }
                if self.detect_failed || self.lid_logo_probe_failed {
                    return Err(LightingError::Io(std::io::Error::other(
                        self.last_error.clone(),
                    )));
                }
                if self.has_lid_logo {
                    if let Err(err) = self.write_lid_logo_raw(false, RgbColor::BLACK, 0) {
                        self.set_lid_logo_error(err.to_string());
                        return Err(err);
                    }
                    self.pending_lid_logo_off = false;
                    let shared_zone_logo = !self.transport.lid_logo_off_extinguishes_front();
                    if !shared_zone_logo {
                        // 048D:7001 `write_lid_logo(false)` issues `0x08 0x05` which extinguishes
                        // the front bar; invalidate dedup cache so lid-open restores it cleanly.
                        self.last_written_brightness = None;
                        self.last_written_color = None;
                    }
                    self.clear_lid_logo_error();
                } else if self.pending_lid_logo_off {
                    self.pending_lid_logo_off = false;
                    self.clear_lid_logo_error();
                }
            }
            self.lid_closed = true;
            self.lid_logo_animating = false;
            self.lid_logo_anim_started = None;
            self.lid_logo_last_written_color = None;
            self.lid_logo_consecutive_anim_errors = 0;
            return Ok(());
        }
        self.lid_closed = false;
        let res = if self.config.managed && !self.animating {
            self.apply_idle_result()
        } else {
            self.apply_unmanaged_lid_logo_result()
        };
        if res.is_err() {
            self.lid_closed = true;
        }
        res
    }

    /// Updates desktop Do Not Disturb state used to suppress notification flashes when `respect_dnd` is set.
    pub fn set_dnd_active(&mut self, active: bool) {
        self.dnd_active = active;
    }

    /// Resolves the active lid logo `(enabled, rgb, brightness)` for the current power mode & lid state.
    fn resolve_lid_logo_idle(&self, logo: &LidLogoSettings) -> (bool, RgbColor, u8) {
        self.resolve_lid_logo_idle_with_kbd(logo, None)
    }

    fn resolve_lid_logo_idle_with_kbd(
        &self,
        logo: &LidLogoSettings,
        kbd_majority: Option<RgbColor>,
    ) -> (bool, RgbColor, u8) {
        if self.lid_closed {
            return (false, RgbColor::BLACK, 0);
        }
        let prof = logo.effective_profile(self.power_mode);
        let flash_off = matches!(
            prof.mode,
            LightbarAnimation::Flash | LightbarAnimation::PulseOff
        );
        if !prof.enabled || prof.brightness_val == 0 || flash_off {
            return (false, RgbColor::BLACK, 0);
        }
        let rgb = match prof.color_mode {
            LightbarColorMode::Fixed(c) => c,
            LightbarColorMode::Auto => {
                kbd_majority.unwrap_or_else(|| self.resolve_keyboard_majority_color())
            }
        };
        (true, rgb, prof.brightness_val)
    }

    fn start_lid_logo_animation(&mut self, logo: &LidLogoSettings) -> Result<bool, LightingError> {
        let prof = logo.effective_profile(self.power_mode);
        if !prof.enabled || prof.brightness_val == 0 || self.lid_logo_animating {
            return Ok(false);
        }
        let base = match prof.color_mode {
            LightbarColorMode::Fixed(c) => c,
            LightbarColorMode::Auto => self.resolve_keyboard_majority_color(),
        };
        let frame0 = prof.mode.frame(0, base);
        if let Err(err) = self.write_lid_logo_raw(true, frame0, prof.brightness_val) {
            self.set_lid_logo_error(err.to_string());
            return Err(err);
        }
        self.pending_lid_logo_off = false;
        self.lid_logo_active_anim = prof.mode;
        self.lid_logo_base_color = base;
        self.lid_logo_anim_brightness = prof.brightness_val;
        self.lid_logo_animating = true;
        self.lid_logo_anim_started = Some(self.clock.now());
        self.lid_logo_consecutive_anim_errors = 0;
        self.clear_lid_logo_error();
        Ok(true)
    }

    fn restore_front_idle_hardware(&mut self) {
        let prof = *self.current_profile();
        let idle_color = if prof.enabled && !self.flash_off {
            self.resolve_color()
        } else {
            RgbColor::BLACK
        };
        let (saved_front_err, saved_ok) = (self.front_error.clone(), self.last_ok);
        let saved_err = std::mem::take(&mut self.last_error);
        self.last_written_color = None;
        self.last_written_brightness = None;
        let (b, blk) = (prof.brightness_val, RgbColor::BLACK);
        let eb = |e| eprintln!("ucc-lighting: lightbar idle restore brightness failed: {e}");
        let ec = |e| eprintln!("ucc-lighting: lightbar idle restore color failed: {e}");
        if !prof.enabled || b == 0 {
            self.write_brightness_result(0).unwrap_or_else(eb);
        } else if idle_color == blk {
            self.write_color_result(blk).unwrap_or_else(ec);
            self.write_brightness_result(b).unwrap_or_else(eb);
        } else {
            self.write_brightness_result(b).unwrap_or_else(eb);
            self.write_color_result(idle_color).unwrap_or_else(ec);
        }
        (self.front_error, self.last_ok, self.last_error) = (saved_front_err, saved_ok, saved_err);
    }

    /// Triggers a desktop notification animation on the lightbar and/or lid logo, respecting
    /// `silent_mode`, `respect_dnd` + `dnd_active`, and `lid_closed` (issue #32).
    pub fn trigger_notification(&mut self) -> Result<bool, LightingError> {
        let prev_flash_off = self.flash_off;
        let mut started_any = false;
        if !self.dnd_active && self.trigger_result(false)? {
            started_any = true;
        }
        if let Some(logo) = self.config.lid_logo {
            let dnd_blocked = logo.respect_dnd && self.dnd_active;
            if !self.lid_closed && logo.notify_enabled && !logo.silent_mode && !dnd_blocked {
                if self.caps.is_none() || self.detect_failed || self.lid_logo_probe_failed {
                    self.discover();
                }
                if self.detect_failed || self.lid_logo_probe_failed {
                    if started_any {
                        self.animating = false;
                        self.anim_started = None;
                        self.consecutive_anim_errors = 0;
                        self.flash_off = prev_flash_off;
                        self.restore_front_idle_hardware();
                    }
                    return Err(LightingError::Io(std::io::Error::other(
                        self.last_error.clone(),
                    )));
                }
                if self.has_lid_logo {
                    match self.start_lid_logo_animation(&logo) {
                        Ok(true) => started_any = true,
                        Ok(false) => {}
                        Err(err) => {
                            if started_any {
                                self.animating = false;
                                self.anim_started = None;
                                self.consecutive_anim_errors = 0;
                                self.flash_off = prev_flash_off;
                                self.restore_front_idle_hardware();
                            }
                            return Err(err);
                        }
                    }
                } else if self.pending_lid_logo_off {
                    self.pending_lid_logo_off = false;
                    self.clear_lid_logo_error();
                }
            }
        }
        Ok(started_any)
    }

    pub fn is_animating(&self) -> bool {
        self.animating || self.lid_logo_animating
    }

    pub fn is_flash_off(&self) -> bool {
        self.flash_off
    }

    pub fn is_available(&self) -> bool {
        self.caps.is_some()
    }

    pub fn settings(&self) -> &LightbarSettings {
        &self.config
    }

    pub fn settings_json(&self) -> Value {
        self.config.to_json()
    }

    pub fn status_json(&self) -> Value {
        let (zones, max_brightness) = self
            .caps
            .as_ref()
            .map(|c| (c.zones, c.max_brightness))
            .unwrap_or((0, 0));
        json!({
            "available": self.caps.is_some(),
            "managed": self.config.managed,
            "mode": self.power_mode.as_str(),
            "animating": self.is_animating(),
            "zones": zones,
            "maxBrightness": max_brightness,
            "hasLidLogo": self.has_lid_logo,
            "ok": self.last_ok,
            "error": self.last_error,
        })
    }

    /// Reads the current ITE `0x88` hardware effect register from the lightbar controller.
    pub fn read_hw_effect(
        &self,
    ) -> Result<Option<crate::transport::HwEffectReadback>, LightingError> {
        self.transport.read_lightbar_hw_effect()
    }

    /// Saves a pre-OS welcome/boot animation into lightbar/logo MCU Flash (`0x1A` + `0x14` + `0x08`, `save=1`).
    pub fn save_boot_effect(
        &mut self,
        is_logo: bool,
        enabled: bool,
        timeout: u8,
        spec: &crate::transport::HwEffectSpec,
    ) -> Result<(), LightingError> {
        let res = self
            .transport
            .save_lightbar_boot_effect(is_logo, enabled, timeout, spec);
        if let Err(ref err) = res {
            if is_logo {
                self.set_lid_logo_error(err.to_string());
            } else {
                self.set_front_error(err.to_string());
            }
        } else {
            if is_logo {
                self.lid_logo_error = None;
            } else {
                self.front_error = None;
            }
            self.sync_error_status();
        }
        res
    }

    pub fn set_power_mode(&mut self, mode: LightbarPowerMode) {
        if self.power_mode == mode {
            return;
        }
        self.animating = false;
        self.anim_started = None;
        self.flash_off = false;
        self.last_written_color = None;
        self.consecutive_anim_errors = 0;
        self.power_mode = mode;
        self.lid_logo_animating = false;
        self.lid_logo_anim_started = None;
        self.lid_logo_last_written_color = None;
        self.lid_logo_consecutive_anim_errors = 0;
        if self.config.managed {
            self.apply_idle();
        } else {
            let front_err = if self.pending_front_off {
                self.flush_pending_front_off().err()
            } else {
                None
            };
            if self.config.lid_logo.is_some() {
                let _ = self.apply_unmanaged_lid_logo_result();
            } else if self.pending_lid_logo_off {
                let _ = self.flush_pending_lid_logo_off();
            }
            if let Some(err) = front_err {
                self.set_front_error(err.to_string());
            }
        }
    }

    pub fn keyboard_changed(&mut self) {
        let mut front_applied = false;
        let mut kbd_majority = None;
        if self.config.managed
            && !self.animating
            && self.current_profile().enabled
            && self.current_profile().brightness_val > 0
            && self.current_profile().color_mode == LightbarColorMode::Auto
            && !self.flash_off
        {
            let resolved = self.resolve_color();
            kbd_majority = Some(resolved);
            if self.last_written_color != Some(resolved)
                && self.apply_idle_result_with_color(Some(resolved)).is_ok()
            {
                front_applied = true;
            }
        }
        if !front_applied && !self.lid_logo_animating && !self.lid_closed && self.has_lid_logo {
            if let Some(logo) = self.config.lid_logo {
                if logo.effective_profile(self.power_mode).color_mode == LightbarColorMode::Auto {
                    let (on, rgb, br) = self.resolve_lid_logo_idle_with_kbd(&logo, kbd_majority);
                    if on && self.lid_logo_last_written_color != Some(rgb) {
                        match self.write_lid_logo_raw(true, rgb, br) {
                            Ok(()) => {
                                self.pending_lid_logo_off = false;
                                self.clear_lid_logo_error();
                            }
                            Err(e) => {
                                self.set_lid_logo_error(e.to_string());
                            }
                        }
                    }
                }
            }
        }
    }

    pub fn trigger(&mut self, force: bool) -> bool {
        matches!(self.trigger_result(force), Ok(true))
    }

    pub fn trigger_result(&mut self, force: bool) -> Result<bool, LightingError> {
        let prof = *self.current_profile();
        if !self.config.managed
            || !prof.enabled
            || prof.brightness_val == 0
            || self.animating
            || (!force && self.config.silent_mode)
        {
            return Ok(false);
        }
        if self.caps.is_none() || self.detect_failed {
            self.discover();
        }
        if self.caps.is_none() {
            if self.detect_failed {
                self.sync_error_status();
                return Err(LightingError::Io(std::io::Error::other(
                    self.last_error.clone(),
                )));
            }
            self.set_front_error("Lightbar hardware unavailable");
            return Err(LightingError::Unavailable);
        }

        self.active_animation = prof.mode;
        self.base_color = self.resolve_color();
        // ITE 7001 applies each RGB frame as a fresh static effect. A stream
        // of palette/apply pairs causes visible strobing and USB failures.
        // Hold one contrasting color, then restore idle once at completion.
        self.held_pulse = if self.transport.needs_held_lightbar_pulse() {
            let c = self.base_color;
            match prof.mode {
                LightbarAnimation::Pulse => Some(RgbColor::new(
                    c.r.div_ceil(4),
                    c.g.div_ceil(4),
                    c.b.div_ceil(4),
                )),
                LightbarAnimation::PulseOff | LightbarAnimation::Flash => Some(c),
                _ => None,
            }
        } else {
            None
        };

        self.last_written_color = None;
        self.consecutive_anim_errors = 0;
        self.write_brightness_result(prof.brightness_val)?;
        self.animating = true;
        self.anim_started = Some(self.clock.now());
        if let Err(err) = self.advance_split_result(Some(0), None) {
            self.animating = false;
            self.anim_started = None;
            self.consecutive_anim_errors = 0;
            return Err(err);
        }
        self.flash_off = false;
        Ok(true)
    }

    /// Advances any active front lightbar and/or lid-logo animation using independent start timestamps.
    pub fn tick_now(&mut self) {
        if !self.animating {
            self.anim_started = None;
        }
        if !self.lid_logo_animating {
            self.lid_logo_anim_started = None;
        }
        if !self.animating && !self.lid_logo_animating {
            return;
        }
        let clock = &self.clock;
        let front_elapsed = if self.animating {
            let origin = *self.anim_started.get_or_insert_with(|| clock.now());
            Some(clock.elapsed_since(origin).as_millis() as u64)
        } else {
            None
        };
        let logo_elapsed = if self.lid_logo_animating {
            let origin = *self
                .lid_logo_anim_started
                .get_or_insert_with(|| clock.now());
            Some(clock.elapsed_since(origin).as_millis() as u64)
        } else {
            None
        };
        let _ = self.advance_split_result(front_elapsed, logo_elapsed);
        if !self.animating {
            self.anim_started = None;
        }
        if !self.lid_logo_animating {
            self.lid_logo_anim_started = None;
        }
    }

    /// Steps active animation(s) deterministically by `elapsed_ms`.
    ///
    /// Records any hardware write failure into `status_json()["ok"]` / `status_json()["error"]`
    /// without silently swallowing errors.
    pub fn advance(&mut self, elapsed_ms: u64) {
        let _ = self.advance_result(elapsed_ms);
    }

    /// Steps active animation(s) deterministically by `elapsed_ms`, returning any hardware write error.
    pub fn advance_result(&mut self, elapsed_ms: u64) -> Result<(), LightingError> {
        let front_elapsed = self.animating.then_some(elapsed_ms);
        let logo_elapsed = self.lid_logo_animating.then_some(elapsed_ms);
        self.advance_split_result(front_elapsed, logo_elapsed)
    }

    fn advance_split_result(
        &mut self,
        front_elapsed: Option<u64>,
        logo_elapsed: Option<u64>,
    ) -> Result<(), LightingError> {
        if front_elapsed.is_none() && logo_elapsed.is_none() {
            if !self.animating {
                self.anim_started = None;
            }
            if !self.lid_logo_animating {
                self.lid_logo_anim_started = None;
            }
            return Ok(());
        }

        let front_completing =
            front_elapsed.is_some_and(|e| e >= self.active_animation.duration_ms());
        let logo_completing =
            logo_elapsed.is_some_and(|e| e >= self.lid_logo_active_anim.duration_ms());
        let shared_zone_logo = if front_completing || logo_completing {
            !self.transport.lid_logo_off_extinguishes_front()
        } else {
            false
        };

        let mut first_err: Option<LightingError> = None;
        let mut front_failed = false;
        let mut front_written = false;
        let mut logo_failed = false;
        let mut logo_written = false;

        // 1. If a non-shared (048D:7001) lid-logo animation is finishing into an OFF idle state,
        // turn off the lid logo BEFORE restoring/updating the front lightbar so `0x08 0x05`
        // (`stop_fx`) never extinguishes the front bar.
        let mut logo_turn_off_handled = false;
        let mut logo_idle_target: Option<(bool, RgbColor, u8)> = None;
        if logo_completing {
            self.lid_logo_animating = false;
            self.lid_logo_anim_started = None;
            self.lid_logo_consecutive_anim_errors = 0;
            if let Some(logo) = self.config.lid_logo {
                if self.has_lid_logo {
                    let target = self.resolve_lid_logo_idle(&logo);
                    logo_idle_target = Some(target);
                    if !target.0 && !shared_zone_logo {
                        match self.write_lid_logo_raw(false, RgbColor::BLACK, 0) {
                            Ok(()) => {
                                logo_turn_off_handled = true;
                                logo_written = true;
                                self.last_written_brightness = None;
                                self.last_written_color = None;
                            }
                            Err(err) => {
                                logo_failed = true;
                                self.set_lid_logo_error(err.to_string());
                                first_err = Some(err);
                            }
                        }
                    }
                }
            } else if self.has_lid_logo {
                // Config removed lid_logo while animating: turn it off cleanly.
                match self.write_lid_logo_raw(false, RgbColor::BLACK, 0) {
                    Ok(()) => {
                        logo_turn_off_handled = true;
                        logo_written = true;
                        if !shared_zone_logo {
                            self.last_written_brightness = None;
                            self.last_written_color = None;
                        }
                    }
                    Err(err) => {
                        logo_failed = true;
                        self.set_lid_logo_error(err.to_string());
                        first_err = Some(err);
                    }
                }
            }
        }

        // 2. Step or complete front lightbar animation independently.
        if front_completing {
            self.animating = false;
            self.anim_started = None;
            self.consecutive_anim_errors = 0;
            self.flash_off = matches!(
                self.active_animation,
                LightbarAnimation::Flash | LightbarAnimation::PulseOff
            );
            let final_color = if self.flash_off {
                RgbColor::BLACK
            } else {
                self.resolve_color()
            };
            self.last_written_color = None;
            let restore_br = (logo_turn_off_handled || self.last_written_brightness.is_none())
                && !shared_zone_logo
                && self.config.managed;
            if final_color == RgbColor::BLACK {
                match self.write_color_result(final_color) {
                    Ok(()) => front_written = true,
                    Err(err) => {
                        front_failed = true;
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    }
                }
                if restore_br {
                    let prof = *self.current_profile();
                    if prof.brightness_val > 0 {
                        match self.write_brightness_result(prof.brightness_val) {
                            Ok(()) => front_written = true,
                            Err(err) => {
                                front_failed = true;
                                if first_err.is_none() {
                                    first_err = Some(err);
                                }
                            }
                        }
                    }
                }
            } else {
                if restore_br {
                    let prof = *self.current_profile();
                    if prof.brightness_val > 0 {
                        match self.write_brightness_result(prof.brightness_val) {
                            Ok(()) => front_written = true,
                            Err(err) => {
                                front_failed = true;
                                if first_err.is_none() {
                                    first_err = Some(err);
                                }
                            }
                        }
                    }
                }
                match self.write_color_result(final_color) {
                    Ok(()) => front_written = true,
                    Err(err) => {
                        front_failed = true;
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    }
                }
            }
        } else if let Some(elapsed_ms) = front_elapsed {
            let restore_br = (logo_turn_off_handled || self.last_written_brightness.is_none())
                && !shared_zone_logo
                && self.config.managed;
            let frame_rgb = self
                .held_pulse
                .unwrap_or_else(|| self.active_animation.frame(elapsed_ms, self.base_color));
            let write_frame_color = |this: &mut Self,
                                     first_err: &mut Option<LightingError>,
                                     failed: &mut bool,
                                     written: &mut bool| {
                if this.last_written_color != Some(frame_rgb) {
                    match this.write_color_result(frame_rgb) {
                        Ok(()) => {
                            *written = true;
                            this.consecutive_anim_errors = 0;
                        }
                        Err(err) => {
                            *failed = true;
                            this.consecutive_anim_errors =
                                this.consecutive_anim_errors.saturating_add(1);
                            if this.consecutive_anim_errors >= MAX_CONSECUTIVE_ANIM_ERRORS {
                                this.animating = false;
                                this.anim_started = None;
                                this.flash_off = matches!(
                                    this.active_animation,
                                    LightbarAnimation::Flash | LightbarAnimation::PulseOff
                                );
                            }
                            if first_err.is_none() {
                                *first_err = Some(err);
                            }
                        }
                    }
                }
            };
            let restore_brightness = |this: &mut Self,
                                      first_err: &mut Option<LightingError>,
                                      failed: &mut bool,
                                      written: &mut bool| {
                if restore_br {
                    let prof = *this.current_profile();
                    if prof.brightness_val > 0 {
                        match this.write_brightness_result(prof.brightness_val) {
                            Ok(()) => *written = true,
                            Err(err) => {
                                *failed = true;
                                if first_err.is_none() {
                                    *first_err = Some(err);
                                }
                            }
                        }
                    }
                }
            };
            if frame_rgb == RgbColor::BLACK {
                write_frame_color(self, &mut first_err, &mut front_failed, &mut front_written);
                restore_brightness(self, &mut first_err, &mut front_failed, &mut front_written);
            } else {
                restore_brightness(self, &mut first_err, &mut front_failed, &mut front_written);
                write_frame_color(self, &mut first_err, &mut front_failed, &mut front_written);
            }
        } else if logo_turn_off_handled && !shared_zone_logo && self.config.managed {
            // Front lightbar was idle (not animating) when 048D:7001 lid_logo turned off via stop_fx:
            // restore front idle state so it isn't left dark.
            let prof = *self.current_profile();
            let idle_color = if prof.enabled && !self.flash_off {
                self.resolve_color()
            } else {
                RgbColor::BLACK
            };
            if prof.brightness_val > 0 && idle_color != RgbColor::BLACK {
                if let Err(err) = self.write_brightness_result(prof.brightness_val) {
                    front_failed = true;
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                } else if let Err(err) = self.write_color_result(idle_color) {
                    front_failed = true;
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                } else {
                    front_written = true;
                }
            }
        }

        // 3. Complete lid-logo ON/shared-zone restore or step in-progress lid-logo frame.
        if logo_completing {
            if !logo_turn_off_handled {
                if let Some((logo_on, logo_rgb, logo_br)) = logo_idle_target {
                    let did_logo_io = logo_on || shared_zone_logo;
                    let logo_res = if logo_on {
                        self.write_lid_logo_raw(true, logo_rgb, logo_br)
                    } else if shared_zone_logo {
                        self.write_lid_logo_raw(false, RgbColor::BLACK, 0)
                    } else {
                        self.lid_logo_last_written_color = None;
                        Ok(())
                    };
                    match logo_res {
                        Ok(()) => {
                            if did_logo_io {
                                logo_written = true;
                            }
                        }
                        Err(err) => {
                            logo_failed = true;
                            self.set_lid_logo_error(err.to_string());
                            if first_err.is_none() {
                                first_err = Some(err);
                            }
                        }
                    }
                }
            }
        } else if let Some(elapsed_ms) = logo_elapsed {
            if self.lid_logo_animating
                && self.has_lid_logo
                && !self.lid_closed
                && self.config.lid_logo.is_some()
            {
                let logo_rgb = self
                    .lid_logo_active_anim
                    .frame(elapsed_ms, self.lid_logo_base_color);
                if self.lid_logo_last_written_color != Some(logo_rgb) {
                    match self.write_lid_logo_raw(true, logo_rgb, self.lid_logo_anim_brightness) {
                        Ok(()) => {
                            logo_written = true;
                            self.lid_logo_consecutive_anim_errors = 0;
                        }
                        Err(err) => {
                            logo_failed = true;
                            self.set_lid_logo_error(err.to_string());
                            self.lid_logo_consecutive_anim_errors =
                                self.lid_logo_consecutive_anim_errors.saturating_add(1);
                            if self.lid_logo_consecutive_anim_errors >= MAX_CONSECUTIVE_ANIM_ERRORS
                            {
                                self.lid_logo_animating = false;
                                self.lid_logo_anim_started = None;
                            }
                            if first_err.is_none() {
                                first_err = Some(err);
                            }
                        }
                    }
                }
            } else if self.config.lid_logo.is_none() || self.lid_closed || !self.has_lid_logo {
                self.lid_logo_animating = false;
                self.lid_logo_anim_started = None;
                self.lid_logo_consecutive_anim_errors = 0;
            }
        } else if front_completing && shared_zone_logo && self.has_lid_logo {
            // On shared-zone 048D:7000, front write_color_result may touch shared state; re-assert idle lid logo.
            if let Some(logo) = self.config.lid_logo {
                let (logo_on, logo_rgb, logo_br) = self.resolve_lid_logo_idle(&logo);
                let logo_res = if logo_on {
                    self.write_lid_logo_raw(true, logo_rgb, logo_br)
                } else {
                    self.write_lid_logo_raw(false, RgbColor::BLACK, 0)
                };
                match logo_res {
                    Ok(()) => {
                        logo_written = true;
                    }
                    Err(err) => {
                        logo_failed = true;
                        self.set_lid_logo_error(err.to_string());
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    }
                }
            }
        }

        if !front_failed && front_written {
            self.clear_front_error();
        }
        if !logo_failed && logo_written {
            self.clear_lid_logo_error();
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(())
    }

    /// Resolves either the configured fixed RGB or the majority non-black keyboard LED color.
    pub fn resolve_color(&self) -> RgbColor {
        if let LightbarColorMode::Fixed(rgb) = self.current_profile().color_mode {
            return rgb;
        }
        self.resolve_keyboard_majority_color()
    }

    fn resolve_keyboard_majority_color(&self) -> RgbColor {
        let Ok(mut colors) = self.transport.read_keyboard_colors() else {
            return RgbColor::WHITE;
        };
        if colors.is_empty() {
            return RgbColor::WHITE;
        }
        colors.sort_unstable();
        let mut best_non_black: Option<(RgbColor, usize)> = None;
        let mut i = 0;
        while i < colors.len() {
            let color = colors[i];
            let start = i;
            while i < colors.len() && colors[i] == color {
                i += 1;
            }
            if color != RgbColor::BLACK {
                let count = i - start;
                if match best_non_black {
                    None => true,
                    Some((_, best_count)) => count >= best_count,
                } {
                    best_non_black = Some((color, count));
                }
            }
        }
        best_non_black
            .map(|(rgb, _)| rgb)
            .unwrap_or(RgbColor::BLACK)
    }

    fn current_profile(&self) -> &LightbarPowerProfile {
        self.config.profile(self.power_mode)
    }

    fn apply_idle(&mut self) {
        let _ = self.apply_idle_result();
    }

    fn apply_idle_result(&mut self) -> Result<(), LightingError> {
        self.apply_idle_result_with_color(None)
    }

    fn apply_idle_result_with_color(
        &mut self,
        pre_resolved: Option<RgbColor>,
    ) -> Result<(), LightingError> {
        let prof = *self.current_profile();
        self.flash_off = matches!(
            prof.mode,
            LightbarAnimation::Flash | LightbarAnimation::PulseOff
        );
        if self.caps.is_none()
            || self.detect_failed
            || (self.lid_logo_probe_failed
                && (self.config.lid_logo.is_some() || self.pending_lid_logo_off))
        {
            self.discover();
        }
        if self.caps.is_none() {
            if self.detect_failed {
                self.sync_error_status();
                return Err(LightingError::Io(std::io::Error::other(
                    self.last_error.clone(),
                )));
            }
            self.set_front_error("Lightbar hardware unavailable");
            return Err(LightingError::Unavailable);
        }
        let lid_logo_probe_err = (self.lid_logo_probe_failed
            && (self.config.lid_logo.is_some() || self.pending_lid_logo_off))
            .then(|| {
                self.lid_logo_probe_error
                    .clone()
                    .unwrap_or_else(|| self.last_error.clone())
            });

        let idle_color = if prof.enabled && !self.flash_off {
            pre_resolved.unwrap_or_else(|| self.resolve_color())
        } else {
            RgbColor::BLACK
        };
        let kbd_majority = pre_resolved.or_else(|| {
            (prof.enabled && !self.flash_off && prof.color_mode == LightbarColorMode::Auto)
                .then_some(idle_color)
        });
        let has_logo = self.has_lid_logo;
        if !has_logo && !self.lid_logo_probe_failed {
            self.pending_lid_logo_off = false;
        }
        let shared_zone_logo = !self.transport.lid_logo_off_extinguishes_front();
        let lid_logo_idle = if !self.lid_logo_animating && has_logo {
            self.config
                .lid_logo
                .map(|logo| self.resolve_lid_logo_idle_with_kbd(&logo, kbd_majority))
                .or_else(|| {
                    self.pending_lid_logo_off
                        .then_some((false, RgbColor::BLACK, 0))
                })
        } else {
            None
        };
        let front_off = !prof.enabled || prof.brightness_val == 0;
        if front_off && shared_zone_logo {
            self.write_brightness_result(0)?;
        }
        // Disable non-shared lid logo BEFORE enabling front lightbar so 048D:7001 stop_fx (0x08 0x05)
        // never extinguishes the front bar.
        if let Some((false, _, _)) = lid_logo_idle {
            if !shared_zone_logo {
                if let Err(e) = self.write_lid_logo_raw(false, RgbColor::BLACK, 0) {
                    self.set_lid_logo_error(e.to_string());
                    return Err(e);
                }
                // 048D:7001 stop_fx extinguishes the front bar until brightness is re-sent.
                self.last_written_brightness = None;
                self.last_written_color = None;
                self.pending_lid_logo_off = false;
                self.clear_lid_logo_error();
            }
        }
        if front_off {
            if !shared_zone_logo {
                self.write_brightness_result(0)?;
            }
        } else if let Some(mut fx) = prof.hw_effect {
            fx.brightness = prof.brightness_val;
            match self.transport.write_lightbar_effect(false, &fx) {
                Ok(()) => {
                    self.last_written_brightness = Some(u32::from(prof.brightness_val));
                    self.last_written_color = Some(fx.palette[0]);
                }
                Err(LightingError::Unavailable) => {
                    self.write_brightness_result(prof.brightness_val)?;
                    self.write_color_result(idle_color)?;
                }
                Err(err) => {
                    self.last_written_brightness = None;
                    self.last_written_color = None;
                    self.set_front_error(err.to_string());
                    return Err(err);
                }
            }
        } else if idle_color == RgbColor::BLACK {
            // Clear Flash/PulseOff or disabled idle color before restoring front lightbar brightness.
            self.write_color_result(RgbColor::BLACK)?;
            self.write_brightness_result(prof.brightness_val)?;
        } else {
            // Apply brightness before color so 048D:7001 does not flash at 100% default brightness.
            self.write_brightness_result(prof.brightness_val)?;
            self.write_color_result(idle_color)?;
        }
        self.clear_front_error();
        // Apply enabled lid logo (or disabled shared-zone 048D:7000 zone 5) AFTER front lightbar
        // so 048D:7000 zone 5 is not overwritten by write_lightbar_color.
        if let Some((logo_on, logo_rgb, logo_br)) = lid_logo_idle {
            if logo_on {
                let logo_fx = self
                    .config
                    .lid_logo
                    .and_then(|l| l.effective_profile(self.power_mode).hw_effect);
                let logo_res = if let Some(mut spec) = logo_fx {
                    spec.brightness = logo_br;
                    match self.transport.write_lightbar_effect(true, &spec) {
                        Ok(()) => {
                            self.lid_logo_last_written_color = Some(logo_rgb);
                            Ok(())
                        }
                        Err(LightingError::Unavailable) => {
                            self.write_lid_logo_raw(true, logo_rgb, logo_br)
                        }
                        Err(err) => {
                            self.lid_logo_last_written_color = None;
                            Err(err)
                        }
                    }
                } else {
                    self.write_lid_logo_raw(true, logo_rgb, logo_br)
                };
                if let Err(e) = logo_res {
                    self.set_lid_logo_error(e.to_string());
                    return Err(e);
                }
            } else if shared_zone_logo {
                if let Err(e) = self.write_lid_logo_raw(false, RgbColor::BLACK, 0) {
                    self.set_lid_logo_error(e.to_string());
                    return Err(e);
                }
            }
            self.pending_lid_logo_off = false;
            self.clear_lid_logo_error();
        } else if !has_logo && !self.lid_logo_probe_failed {
            self.clear_lid_logo_error();
        }
        if let Some(err_msg) = lid_logo_probe_err {
            self.lid_logo_probe_error = Some(err_msg.clone());
            self.sync_error_status();
            return Err(LightingError::Io(std::io::Error::other(err_msg)));
        }
        Ok(())
    }

    fn write_color_result(&mut self, rgb: RgbColor) -> Result<(), LightingError> {
        if self.last_written_color == Some(rgb) {
            return Ok(());
        }
        match self.transport.write_lightbar_color(rgb) {
            Ok(()) => {
                self.last_written_color = Some(rgb);
                Ok(())
            }
            Err(e) => {
                self.last_written_color = None;
                self.set_front_error(e.to_string());
                Err(e)
            }
        }
    }

    fn write_brightness_result(&mut self, brightness_val: u8) -> Result<(), LightingError> {
        let Some(caps) = self.caps.as_ref() else {
            self.set_front_error("Lightbar hardware unavailable");
            return Err(LightingError::Unavailable);
        };
        let scaled = if brightness_val == 0 || caps.max_brightness == 0 {
            0
        } else {
            (((brightness_val as f64) * (caps.max_brightness as f64) / 255.0).round() as u32)
                .clamp(1, caps.max_brightness)
        };
        if self.last_written_brightness == Some(scaled) {
            return Ok(());
        }
        match self.transport.write_lightbar_brightness(scaled) {
            Ok(()) => {
                self.last_written_brightness = Some(scaled);
                Ok(())
            }
            Err(e) => {
                self.last_written_brightness = None;
                self.set_front_error(e.to_string());
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::KeyboardCapabilities;
    use std::sync::Mutex;

    #[derive(Default)]
    struct LidLogoRecordingTransport {
        lid_logo_writes: Mutex<Vec<(bool, RgbColor, u8)>>,
        color_writes: Mutex<Vec<RgbColor>>,
        fail_lid_logo: std::sync::atomic::AtomicBool,
        fail_detect_lightbar: std::sync::atomic::AtomicBool,
        fail_has_lid_logo: std::sync::atomic::AtomicBool,
        fail_front_color: std::sync::atomic::AtomicBool,
        shared_zone_logo: bool,
    }

    impl LidLogoRecordingTransport {
        fn lid_logo_writes(&self) -> Vec<(bool, RgbColor, u8)> {
            self.lid_logo_writes.lock().unwrap().clone()
        }

        fn clear(&self) {
            self.lid_logo_writes.lock().unwrap().clear();
            self.color_writes.lock().unwrap().clear();
        }
    }

    impl LightingTransport for LidLogoRecordingTransport {
        fn detect_keyboard(&self) -> Result<Option<KeyboardCapabilities>, LightingError> {
            Ok(None)
        }
        fn set_keyboard_buffer_input(&self, _enabled: bool) -> Result<(), LightingError> {
            Ok(())
        }
        fn write_keyboard_brightness(&self, _brightness: u32) -> Result<(), LightingError> {
            Ok(())
        }
        fn write_keyboard_zones(&self, _colors: &[RgbColor]) -> Result<(), LightingError> {
            Ok(())
        }
        fn read_keyboard_colors(&self) -> Result<Vec<RgbColor>, LightingError> {
            Ok(Vec::new())
        }
        fn detect_lightbar(&self) -> Result<Option<LightbarCapabilities>, LightingError> {
            if self
                .fail_detect_lightbar
                .load(std::sync::atomic::Ordering::Acquire)
            {
                return Err(LightingError::Io(std::io::Error::other(
                    "injected detect_lightbar I/O failure",
                )));
            }
            Ok(Some(LightbarCapabilities {
                zones: LIGHTBAR_FRONT_ZONES,
                max_brightness: 255,
            }))
        }
        fn write_lightbar_brightness(&self, _brightness: u32) -> Result<(), LightingError> {
            Ok(())
        }
        fn write_lightbar_color(&self, rgb: RgbColor) -> Result<(), LightingError> {
            if self
                .fail_front_color
                .load(std::sync::atomic::Ordering::Acquire)
            {
                return Err(LightingError::Io(std::io::Error::other(
                    "injected front lightbar color write failure",
                )));
            }
            self.color_writes.lock().unwrap().push(rgb);
            Ok(())
        }
        fn has_lid_logo(&self) -> Result<bool, LightingError> {
            if self
                .fail_has_lid_logo
                .load(std::sync::atomic::Ordering::Acquire)
            {
                return Err(LightingError::Io(std::io::Error::other(
                    "injected has_lid_logo probe failure",
                )));
            }
            Ok(true)
        }
        fn lid_logo_off_extinguishes_front(&self) -> bool {
            !self.shared_zone_logo
        }
        fn write_lid_logo(
            &self,
            enabled: bool,
            rgb: RgbColor,
            brightness: u8,
        ) -> Result<(), LightingError> {
            self.lid_logo_writes
                .lock()
                .unwrap()
                .push((enabled, rgb, brightness));
            if self
                .fail_lid_logo
                .load(std::sync::atomic::Ordering::Acquire)
            {
                return Err(LightingError::Io(std::io::Error::other(
                    "injected lid logo write failure",
                )));
            }
            Ok(())
        }
    }

    #[test]
    fn configure_turns_off_lid_logo_on_some_to_none_for_unmanaged_and_managed() {
        let transport = Arc::new(LidLogoRecordingTransport::default());
        let mut ctrl = LightbarController::new(transport.clone());

        // 1. Unmanaged -> Unmanaged with lid_logo: Some -> None
        ctrl.configure(&json!({
            "managed": false,
            "lid_logo": { "enabled": true, "brightness": 200, "color": [255, 0, 0] }
        }))
        .unwrap();
        assert_eq!(
            transport.lid_logo_writes(),
            vec![(true, RgbColor::new(255, 0, 0), 200)]
        );
        transport.clear();

        ctrl.configure(&json!({ "managed": false })).unwrap();
        assert_eq!(
            transport.lid_logo_writes(),
            vec![(false, RgbColor::BLACK, 0)]
        );
        transport.clear();

        // 2. Managed -> Managed with lid_logo: Some -> None
        ctrl.configure(&json!({
            "managed": true,
            "lid_logo": { "enabled": true, "brightness": 180, "color": [0, 255, 0] }
        }))
        .unwrap();
        assert_eq!(
            transport.lid_logo_writes(),
            vec![(true, RgbColor::new(0, 255, 0), 180)]
        );
        transport.clear();

        ctrl.configure(&json!({ "managed": true })).unwrap();
        assert_eq!(
            transport.lid_logo_writes(),
            vec![(false, RgbColor::BLACK, 0)]
        );
    }

    #[test]
    fn shutdown_turns_off_lid_logo_when_unmanaged() {
        let transport = Arc::new(LidLogoRecordingTransport::default());
        let mut ctrl = LightbarController::new(transport.clone());

        ctrl.configure(&json!({
            "managed": false,
            "lid_logo": { "enabled": true, "brightness": 150, "color": [0, 0, 255] }
        }))
        .unwrap();
        assert_eq!(
            transport.lid_logo_writes(),
            vec![(true, RgbColor::new(0, 0, 255), 150)]
        );
        transport.clear();

        ctrl.shutdown().unwrap();
        assert_eq!(
            transport.lid_logo_writes(),
            vec![(false, RgbColor::BLACK, 0)]
        );
    }

    #[test]
    fn lid_logo_errors_propagate_on_configure_disable_and_managed_shutdown() {
        let transport = Arc::new(LidLogoRecordingTransport::default());
        let mut ctrl = LightbarController::new(transport.clone());

        ctrl.configure(&json!({
            "managed": true,
            "lid_logo": { "enabled": true, "brightness": 180, "color": [0, 255, 0] }
        }))
        .unwrap();
        transport.clear();

        // (a) configure(Some -> None) propagates write_lid_logo error and updates last_ok/last_error.
        transport
            .fail_lid_logo
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(ctrl.configure(&json!({ "managed": true })).is_err());
        assert!(!ctrl.last_ok);
        assert!(ctrl.last_error.contains("injected lid logo write failure"));

        // (b) shutdown on managed lightbar with lid_logo: Some(...) still writes BLACK to lightbar
        //     before returning the lid_logo error.
        transport
            .fail_lid_logo
            .store(false, std::sync::atomic::Ordering::Release);
        ctrl.configure(&json!({
            "managed": true,
            "lid_logo": { "enabled": true, "brightness": 180, "color": [0, 255, 0] }
        }))
        .unwrap();
        transport.clear();
        transport
            .fail_lid_logo
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(ctrl.shutdown().is_err());
        assert_eq!(
            *transport.color_writes.lock().unwrap(),
            vec![RgbColor::BLACK]
        );
    }

    #[test]
    fn pending_lid_logo_off_retries_on_apply_current_after_configure_failure() {
        let transport = Arc::new(LidLogoRecordingTransport::default());
        let mut ctrl = LightbarController::new(transport.clone());

        ctrl.configure(&json!({
            "managed": true,
            "lid_logo": { "enabled": true, "brightness": 180, "color": [0, 255, 0] }
        }))
        .unwrap();
        transport.clear();

        // Removing lid_logo fails transiently; pending_lid_logo_off must stay armed.
        transport
            .fail_lid_logo
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(ctrl.configure(&json!({ "managed": true })).is_err());
        assert!(ctrl.pending_lid_logo_off);

        // Once hardware recovers, apply_current retries turning lid_logo off.
        transport.clear();
        transport
            .fail_lid_logo
            .store(false, std::sync::atomic::Ordering::Release);
        ctrl.apply_current().unwrap();
        assert!(!ctrl.pending_lid_logo_off);
        assert_eq!(
            *transport.lid_logo_writes.lock().unwrap(),
            vec![(false, RgbColor::BLACK, 0)]
        );
    }

    #[test]
    fn pending_lid_logo_off_clears_stale_error_in_unmanaged_mode_on_retry() {
        let transport = Arc::new(LidLogoRecordingTransport::default());
        let mut ctrl = LightbarController::new(transport.clone());

        ctrl.configure(&json!({
            "managed": false,
            "lid_logo": { "enabled": true, "brightness": 180, "color": [0, 255, 0] }
        }))
        .unwrap();
        transport.clear();

        // Removing lid_logo in unmanaged mode fails transiently.
        transport
            .fail_lid_logo
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(ctrl.configure(&json!({ "managed": false })).is_err());
        assert!(ctrl.pending_lid_logo_off);
        assert_eq!(ctrl.status_json()["ok"], json!(false));

        // Successful retry via apply_current clears both pending_lid_logo_off and stale error.
        transport.clear();
        transport
            .fail_lid_logo
            .store(false, std::sync::atomic::Ordering::Release);
        ctrl.apply_current().unwrap();
        assert!(!ctrl.pending_lid_logo_off);
        assert_eq!(ctrl.status_json()["ok"], json!(true));
        assert_eq!(ctrl.status_json()["error"], json!(""));
        assert_eq!(
            *transport.lid_logo_writes.lock().unwrap(),
            vec![(false, RgbColor::BLACK, 0)]
        );
    }

    #[test]
    fn pending_lid_logo_off_survives_failed_re_enable_configure_and_rollback() {
        let transport = Arc::new(LidLogoRecordingTransport::default());
        let mut ctrl = LightbarController::new(transport.clone());

        ctrl.configure(&json!({
            "managed": false,
            "lid_logo": { "enabled": true, "brightness": 180, "color": [0, 255, 0] }
        }))
        .unwrap();
        transport.clear();

        // Step 1: Some -> None fails transiently, arming pending_lid_logo_off.
        transport
            .fail_lid_logo
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(ctrl.configure(&json!({ "managed": false })).is_err());
        assert!(ctrl.pending_lid_logo_off);
        let prev = ctrl.settings().clone();
        assert!(prev.lid_logo.is_none());

        // Step 2: Re-enabling lid_logo also fails on hardware I/O; caller rolls back to prev (None).
        assert!(ctrl
            .configure(&json!({
                "managed": false,
                "lid_logo": { "enabled": true, "brightness": 120, "color": [255, 0, 0] }
            }))
            .is_err());
        ctrl.restore_config_preserving_error(prev);
        assert!(ctrl.pending_lid_logo_off);

        // Step 3: Hardware recovers; apply_current must still flush lid_logo off.
        transport.clear();
        transport
            .fail_lid_logo
            .store(false, std::sync::atomic::Ordering::Release);
        ctrl.apply_current().unwrap();
        assert!(!ctrl.pending_lid_logo_off);
        assert_eq!(ctrl.status_json()["ok"], json!(true));
        assert_eq!(
            *transport.lid_logo_writes.lock().unwrap(),
            vec![(false, RgbColor::BLACK, 0)]
        );
    }

    #[test]
    fn issue_58_scoped_merge_preserves_concurrent_front_and_lid_logo_edits() {
        let mut store = LightbarSettings::default();
        let initial_snapshot = store.to_json();

        // Client A edits only the front lightbar from the initial snapshot.
        let mut client_a = initial_snapshot.clone();
        client_a["managed"] = serde_json::json!(true);
        client_a["silent_mode"] = serde_json::json!(true);
        client_a["power_settings"]["ac"]["brightness_val"] = serde_json::json!(180);

        // Client B concurrently edits only lid_logo from the SAME initial snapshot.
        let mut client_b = initial_snapshot;
        client_b["lid_logo"] = serde_json::json!({
            "enabled": true,
            "brightness": 210,
            "color": [0, 128, 255],
            "notify_enabled": true
        });

        store
            .merge_front_from_json(&client_a)
            .expect("front merge succeeds");
        store
            .merge_lid_logo_from_json(&client_b)
            .expect("lid_logo merge succeeds");

        // Both concurrent edits must survive without overwriting each other.
        assert!(store.managed);
        assert!(store.silent_mode);
        assert_eq!(store.ac.brightness_val, 180);
        let logo = store.lid_logo.expect("lid_logo must survive front save");
        assert!(logo.enabled);
        assert_eq!(logo.brightness, 210);
        assert_eq!(logo.color, RgbColor::new(0, 128, 255));
        assert!(logo.notify_enabled);

        // Reverse order (lid_logo saved first, then front saved from stale snapshot) also preserves both.
        let mut store2 = LightbarSettings::default();
        store2
            .merge_lid_logo_from_json(&client_b)
            .expect("lid_logo merge first");
        store2
            .merge_front_from_json(&client_a)
            .expect("front merge second");
        assert_eq!(store2, store);
    }

    #[test]
    fn issue_32_lid_logo_power_profiles_notifications_dnd_and_lid_close() {
        let transport = Arc::new(LidLogoRecordingTransport::default());
        let mut ctrl = LightbarController::new(Arc::clone(&transport) as _);

        let cfg = json!({
            "managed": true,
            "lid_logo": {
                "enabled": true,
                "brightness": 200,
                "color": [255, 255, 255],
                "silent_mode": false,
                "respect_dnd": true,
                "notify_enabled": true,
                "power_settings": {
                    "ac": { "enabled": true, "brightness_val": 255, "mode": "Pulse (stays on)", "color_mode": [0, 128, 255] },
                    "bat": { "enabled": true, "brightness_val": 60, "mode": "Flash (stays off)", "color_mode": [255, 100, 0] }
                }
            }
        });
        ctrl.configure(&cfg).unwrap();
        assert_eq!(
            transport.lid_logo_writes().last(),
            Some(&(true, RgbColor::new(0, 128, 255), 255))
        );

        transport.clear();
        ctrl.set_power_mode(LightbarPowerMode::Bat);
        assert_eq!(
            transport.lid_logo_writes().last(),
            Some(&(false, RgbColor::BLACK, 0))
        );

        transport.clear();
        ctrl.set_dnd_active(true);
        assert!(!ctrl.trigger_notification().unwrap());
        assert!(transport.lid_logo_writes().is_empty());

        ctrl.set_dnd_active(false);
        assert!(ctrl.trigger_notification().unwrap());
        ctrl.advance_result(200).unwrap();
        assert!(transport
            .lid_logo_writes()
            .iter()
            .any(|(on, _, br)| *on && *br == 60));
        ctrl.advance_result(10_000).unwrap();
        assert_eq!(
            transport.lid_logo_writes().last(),
            Some(&(false, RgbColor::BLACK, 0))
        );

        ctrl.set_power_mode(LightbarPowerMode::Ac);
        transport.clear();
        ctrl.set_lid_closed(true).unwrap();
        assert_eq!(
            transport.lid_logo_writes().last(),
            Some(&(false, RgbColor::BLACK, 0))
        );
        transport.clear();
        let _ = ctrl.trigger_notification().unwrap();
        assert!(!ctrl.lid_logo_animating);
        assert!(transport.lid_logo_writes().is_empty());
        transport.clear();
        ctrl.set_lid_closed(false).unwrap();
        assert_eq!(
            transport.lid_logo_writes().last(),
            Some(&(true, RgbColor::new(0, 128, 255), 255))
        );

        let roundtrip = LightbarSettings::normalize_json(&ctrl.settings_json()).unwrap();
        assert_eq!(roundtrip.lid_logo, ctrl.settings().lid_logo);
    }

    #[test]
    fn step7_independent_lid_logo_animation_scoped_merge_and_power_settings_validation() {
        // 1. Invalid lid_logo.power_settings rejected.
        assert!(LightbarSettings::normalize_json(&serde_json::json!({
            "lid_logo": { "power_settings": "bad" }
        }))
        .is_err());
        assert!(LightbarSettings::normalize_json(&serde_json::json!({
            "lid_logo": { "power_settings": { "battery": { "enabled": true } } }
        }))
        .is_err());

        // 2. Partial scoped merges preserve omitted fields and full snapshots without lid_logo do not clobber.
        let mut settings = LightbarSettings::normalize_json(&serde_json::json!({
            "managed": true,
            "silent_mode": true,
            "power_settings": { "ac": { "brightness_val": 180 } },
            "lid_logo": { "enabled": true, "brightness": 200, "notify_enabled": true }
        }))
        .unwrap();
        settings
            .merge_front_from_json(&serde_json::json!({ "welcome_anim": true }))
            .unwrap();
        assert!(settings.managed);
        assert!(settings.silent_mode);
        assert!(settings.welcome_anim);
        assert_eq!(settings.ac.brightness_val, 180);

        settings
            .merge_lid_logo_from_json(&serde_json::json!({ "brightness": 120 }))
            .unwrap();
        let logo = settings.lid_logo.expect("lid_logo preserved");
        assert!(logo.enabled);
        assert!(logo.notify_enabled);
        assert_eq!(logo.brightness, 120);

        let front_only_snapshot = LightbarSettings::default().to_json();
        settings
            .merge_lid_logo_from_json(&front_only_snapshot)
            .unwrap();
        assert_eq!(settings.lid_logo.unwrap().brightness, 120);
    }

    #[test]
    fn issue_69_lid_logo_write_failure_restores_front_lightbar_idle_color() {
        let transport = Arc::new(LidLogoRecordingTransport::default());
        let clock = Arc::new(ucc_hardware::MockClock::new());
        let mut ctrl =
            LightbarController::new_with_clock(Arc::clone(&transport) as _, clock.clone());

        let green_idle = RgbColor::new(0, 255, 0);
        let red_frame0 = RgbColor::new(255, 0, 0);
        let cfg = json!({
            "managed": true,
            "power_settings": {
                "ac": {
                    "enabled": true,
                    "brightness_val": 200,
                    "mode": "Police Strobe",
                    "color_mode": [0, 255, 0]
                }
            },
            "lid_logo": {
                "enabled": true,
                "brightness": 180,
                "color": [0, 128, 255],
                "silent_mode": false,
                "respect_dnd": false,
                "notify_enabled": true,
                "power_settings": {
                    "ac": {
                        "enabled": true,
                        "brightness_val": 200,
                        "mode": "Police Strobe",
                        "color_mode": [0, 128, 255]
                    }
                }
            }
        });
        ctrl.configure(&cfg).unwrap();
        assert_eq!(
            transport.color_writes.lock().unwrap().last().copied(),
            Some(green_idle)
        );

        transport.clear();
        transport
            .fail_lid_logo
            .store(true, std::sync::atomic::Ordering::Release);

        let res = ctrl.trigger_notification();
        assert!(
            res.is_err(),
            "lid-logo write failure must stay visible to caller"
        );
        assert!(!ctrl.is_animating());
        assert_eq!(ctrl.status_json()["ok"], json!(false));
        assert!(
            !ctrl.status_json()["error"]
                .as_str()
                .unwrap_or_default()
                .is_empty(),
            "original lid-logo error must stay visible in status_json"
        );

        let front_writes = transport.color_writes.lock().unwrap().clone();
        assert_eq!(
            front_writes,
            vec![red_frame0, green_idle],
            "front lightbar must restore green idle color immediately after lid-logo failure"
        );

        clock.advance(std::time::Duration::from_secs(5));
        ctrl.tick_now();
        assert_eq!(
            transport.color_writes.lock().unwrap().last().copied(),
            Some(green_idle)
        );
    }

    #[test]
    fn round4_shared_zone_front_off_with_lid_logo_off_stays_off() {
        let transport = Arc::new(LidLogoRecordingTransport {
            shared_zone_logo: true,
            ..Default::default()
        });
        let clock = Arc::new(ucc_hardware::MockClock::new());
        let mut ctrl = LightbarController::new_with_clock(Arc::clone(&transport) as _, clock);
        ctrl.set_power_mode(LightbarPowerMode::Bat);

        // On 048D:7000 (shared_zone_logo = true), bat has enabled=false, brightness_val=50.
        // With lid_logo also disabled, front lightbar must stay at brightness 0 (not turn back on to 50).
        let cfg = json!({
            "managed": true,
            "power_settings": {
                "bat": {
                    "enabled": false,
                    "brightness_val": 50
                }
            },
            "lid_logo": {
                "enabled": false
            }
        });
        ctrl.configure(&cfg).unwrap();
        assert_eq!(ctrl.last_written_brightness, Some(0));
        assert!(
            transport.color_writes.lock().unwrap().is_empty(),
            "front lightbar must not write idle color when enabled=false"
        );
    }

    #[test]
    fn w18_03_04_05_06_lightbar_shutdown_retry_reprobe_and_lid_open_anim() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Mutex;

        #[derive(Default)]
        struct W18Transport {
            fail_detect: AtomicBool,
            fail_has_lid_logo: AtomicBool,
            fail_front: AtomicBool,
            color_writes: Mutex<Vec<RgbColor>>,
            brightness_writes: Mutex<Vec<u32>>,
            lid_logo_writes: Mutex<Vec<(bool, RgbColor, u8)>>,
        }

        impl LightingTransport for W18Transport {
            fn detect_keyboard(
                &self,
            ) -> Result<Option<crate::transport::KeyboardCapabilities>, LightingError> {
                Ok(None)
            }
            fn set_keyboard_buffer_input(&self, _enabled: bool) -> Result<(), LightingError> {
                Ok(())
            }
            fn write_keyboard_zones(&self, _colors: &[RgbColor]) -> Result<(), LightingError> {
                Err(LightingError::Unavailable)
            }
            fn read_keyboard_colors(&self) -> Result<Vec<RgbColor>, LightingError> {
                Ok(Vec::new())
            }
            fn write_keyboard_brightness(&self, _brightness: u32) -> Result<(), LightingError> {
                Err(LightingError::Unavailable)
            }
            fn detect_lightbar(
                &self,
            ) -> Result<Option<crate::transport::LightbarCapabilities>, LightingError> {
                if self.fail_detect.load(Ordering::Acquire) {
                    return Err(LightingError::Io(std::io::Error::other(
                        "transient detect failure",
                    )));
                }
                Ok(Some(crate::transport::LightbarCapabilities {
                    zones: 1,
                    max_brightness: 255,
                }))
            }
            fn write_lightbar_color(&self, rgb: RgbColor) -> Result<(), LightingError> {
                if self.fail_front.load(Ordering::Acquire) {
                    return Err(LightingError::Io(std::io::Error::other(
                        "transient front error",
                    )));
                }
                self.color_writes.lock().unwrap().push(rgb);
                Ok(())
            }
            fn write_lightbar_brightness(&self, brightness: u32) -> Result<(), LightingError> {
                if self.fail_front.load(Ordering::Acquire) {
                    return Err(LightingError::Io(std::io::Error::other(
                        "transient front error",
                    )));
                }
                self.brightness_writes.lock().unwrap().push(brightness);
                Ok(())
            }
            fn has_lid_logo(&self) -> Result<bool, LightingError> {
                if self.fail_has_lid_logo.load(Ordering::Acquire) {
                    return Err(LightingError::Io(std::io::Error::other(
                        "transient lid logo probe error",
                    )));
                }
                Ok(true)
            }
            fn write_lid_logo(
                &self,
                enabled: bool,
                rgb: RgbColor,
                brightness: u8,
            ) -> Result<(), LightingError> {
                self.lid_logo_writes
                    .lock()
                    .unwrap()
                    .push((enabled, rgb, brightness));
                Ok(())
            }
            fn lid_logo_off_extinguishes_front(&self) -> bool {
                true
            }
        }

        // 1. W18-03: shutdown() preserves pending_front_off on transient I/O error so retry succeeds.
        let transport = Arc::new(W18Transport::default());
        let clock = Arc::new(ucc_hardware::MockClock::new());
        let mut ctrl = LightbarController::new_with_clock(Arc::clone(&transport) as _, clock);
        ctrl.configure(&json!({
            "managed": true,
            "welcome_anim": false,
            "power_settings": { "ac": { "enabled": true, "brightness_val": 180 } }
        }))
        .unwrap();
        transport.fail_front.store(true, Ordering::Release);
        assert!(ctrl.shutdown().is_err());
        assert!(
            ctrl.pending_front_off,
            "shutdown error must set pending_front_off"
        );
        transport.fail_front.store(false, Ordering::Release);
        transport.color_writes.lock().unwrap().clear();
        ctrl.shutdown().unwrap();
        assert!(!ctrl.pending_front_off);
        assert_eq!(
            transport.color_writes.lock().unwrap().as_slice(),
            &[RgbColor::BLACK],
            "retried shutdown must turn front lightbar off"
        );

        // 2. W18-04: lid_logo_probe_failed recovers on set_lid_closed(false) / apply_idle_result_with_color
        // and trigger_result() does not blank last_error while lid_logo_probe_failed is set.
        let transport = Arc::new(W18Transport::default());
        transport.fail_has_lid_logo.store(true, Ordering::Release);
        let clock = Arc::new(ucc_hardware::MockClock::new());
        let mut ctrl = LightbarController::new_with_clock(Arc::clone(&transport) as _, clock);
        let err = ctrl.configure(&json!({
            "managed": true,
            "welcome_anim": false,
            "power_settings": { "ac": { "enabled": true, "brightness_val": 180 } },
            "lid_logo": { "enabled": true, "brightness_val": 100 }
        }));
        assert!(matches!(err, Err(LightingError::Io(_))));
        assert!(ctrl.lid_logo_probe_failed);
        assert!(ctrl.trigger_result(true).unwrap());
        assert!(
            !ctrl.last_error.is_empty(),
            "trigger_result must not blank lid_logo_probe_failed error"
        );
        // Once probe recovers, lid-open re-probes and succeeds.
        ctrl.animating = false;
        ctrl.lid_closed = true;
        transport.fail_has_lid_logo.store(false, Ordering::Release);
        ctrl.set_lid_closed(false).unwrap();
        assert!(!ctrl.lid_logo_probe_failed);
        assert!(ctrl.has_lid_logo);

        // 3. W18-05: opening lid during active front animation on 048D:7001 restores front brightness/color.
        let transport = Arc::new(W18Transport::default());
        let clock = Arc::new(ucc_hardware::MockClock::new());
        let mut ctrl = LightbarController::new_with_clock(Arc::clone(&transport) as _, clock);
        ctrl.configure(&json!({
            "managed": true,
            "welcome_anim": false,
            "power_settings": { "ac": { "enabled": true, "brightness_val": 180 } },
            "lid_logo": { "enabled": false }
        }))
        .unwrap();
        ctrl.set_lid_closed(true).unwrap();
        assert!(ctrl.trigger_result(true).unwrap());
        assert!(ctrl.is_animating());
        transport.color_writes.lock().unwrap().clear();
        transport.brightness_writes.lock().unwrap().clear();
        ctrl.set_lid_closed(false).unwrap();
        assert_eq!(
            ctrl.last_written_brightness,
            Some(180),
            "opening lid during front animation on 048D:7001 must restore front brightness"
        );
        assert!(
            !transport.brightness_writes.lock().unwrap().is_empty(),
            "opening lid during front animation on 048D:7001 must re-send front brightness"
        );
        assert!(
            !transport.color_writes.lock().unwrap().is_empty(),
            "opening lid during front animation on 048D:7001 must restore front color"
        );

        // 4. W18-06: detect_lightbar() I/O failure is preserved as LightingError::Io, not masked as Unavailable.
        let transport = Arc::new(W18Transport::default());
        transport.fail_detect.store(true, Ordering::Release);
        let clock = Arc::new(ucc_hardware::MockClock::new());
        let mut ctrl = LightbarController::new_with_clock(Arc::clone(&transport) as _, clock);
        let cfg_err = ctrl.configure(&json!({
            "managed": true,
            "welcome_anim": false,
            "power_settings": { "ac": { "enabled": true, "brightness_val": 180 } }
        }));
        assert!(
            matches!(cfg_err, Err(LightingError::Io(_))),
            "detect_lightbar I/O error in configure must not be masked as Unavailable, got {cfg_err:?}"
        );
        let trig_err = ctrl.trigger_result(true);
        assert!(
            matches!(trig_err, Err(LightingError::Io(_))),
            "detect_lightbar I/O error in trigger_result must not be masked as Unavailable, got {trig_err:?}"
        );

        // 5. W19-02 & W19-04: shutdown() fails closed on lid_logo_probe_failed, re-probes on retry,
        // and clears stale last_ok/last_error on successful retry.
        let transport = Arc::new(W18Transport::default());
        let clock = Arc::new(ucc_hardware::MockClock::new());
        let mut ctrl = LightbarController::new_with_clock(Arc::clone(&transport) as _, clock);
        ctrl.configure(&json!({
            "managed": false,
            "lid_logo": { "enabled": true, "brightness_val": 100 }
        }))
        .unwrap();
        transport.fail_has_lid_logo.store(true, Ordering::Release);
        ctrl.discover();
        assert!(ctrl.lid_logo_probe_failed);
        let shut_err = ctrl.shutdown();
        assert!(matches!(shut_err, Err(LightingError::Io(_))));
        assert!(ctrl.pending_lid_logo_off);
        transport.fail_has_lid_logo.store(false, Ordering::Release);
        transport.lid_logo_writes.lock().unwrap().clear();
        ctrl.shutdown().unwrap();
        assert!(!ctrl.pending_lid_logo_off);
        assert!(ctrl.last_ok);
        assert!(ctrl.last_error.is_empty());
        assert_eq!(
            transport.lid_logo_writes.lock().unwrap().as_slice(),
            &[(false, RgbColor::BLACK, 0)],
            "shutdown retry must re-probe and turn off lid logo"
        );

        // 6. W19-03: apply_idle_result_with_color flushes pending_lid_logo_off on power-mode transition.
        let transport = Arc::new(W18Transport::default());
        let clock = Arc::new(ucc_hardware::MockClock::new());
        let mut ctrl = LightbarController::new_with_clock(Arc::clone(&transport) as _, clock);
        ctrl.configure(&json!({
            "managed": true,
            "welcome_anim": false,
            "power_settings": {
                "ac": { "enabled": true, "brightness_val": 180 },
                "bat": { "enabled": true, "brightness_val": 120 }
            },
            "lid_logo": { "enabled": true, "brightness_val": 100 }
        }))
        .unwrap();
        transport.fail_has_lid_logo.store(true, Ordering::Release);
        ctrl.discover();
        let rm_err = ctrl.configure(&json!({
            "managed": true,
            "welcome_anim": false,
            "power_settings": {
                "ac": { "enabled": true, "brightness_val": 180 },
                "bat": { "enabled": true, "brightness_val": 120 }
            }
        }));
        assert!(matches!(rm_err, Err(LightingError::Io(_))));
        assert!(ctrl.pending_lid_logo_off);
        transport.fail_has_lid_logo.store(false, Ordering::Release);
        transport.lid_logo_writes.lock().unwrap().clear();
        ctrl.set_power_mode(LightbarPowerMode::Bat);
        assert!(
            !ctrl.pending_lid_logo_off,
            "set_power_mode -> apply_idle_result_with_color must flush pending_lid_logo_off"
        );
        assert_eq!(
            transport.lid_logo_writes.lock().unwrap().as_slice(),
            &[(false, RgbColor::BLACK, 0)],
            "pending_lid_logo_off must actually turn off lid logo on hardware"
        );

        // 7. W20-04: set_lid_closed(true) re-probes and returns Io error when lid_logo_probe_failed.
        let transport = Arc::new(W18Transport::default());
        let clock = Arc::new(ucc_hardware::MockClock::new());
        let mut ctrl = LightbarController::new_with_clock(Arc::clone(&transport) as _, clock);
        ctrl.configure(&json!({
            "managed": false,
            "lid_logo": { "enabled": true, "brightness_val": 100 }
        }))
        .unwrap();
        transport.fail_has_lid_logo.store(true, Ordering::Release);
        ctrl.discover();
        let lid_err = ctrl.set_lid_closed(true);
        assert!(matches!(lid_err, Err(LightingError::Io(_))));
        assert!(
            !ctrl.lid_closed,
            "failed set_lid_closed(true) must not latch lid_closed=true"
        );
        transport.fail_has_lid_logo.store(false, Ordering::Release);
        transport.lid_logo_writes.lock().unwrap().clear();
        ctrl.set_lid_closed(true).unwrap();
        assert!(ctrl.lid_closed);
        assert_eq!(
            transport.lid_logo_writes.lock().unwrap().as_slice(),
            &[(false, RgbColor::BLACK, 0)]
        );

        // 8. W20-05: shutdown() clears config.lid_logo so repeat shutdown is a no-op and late events do not re-light.
        let transport = Arc::new(W18Transport::default());
        let clock = Arc::new(ucc_hardware::MockClock::new());
        let mut ctrl = LightbarController::new_with_clock(Arc::clone(&transport) as _, clock);
        ctrl.configure(&json!({
            "managed": false,
            "lid_logo": { "enabled": true, "brightness_val": 100 }
        }))
        .unwrap();
        ctrl.shutdown().unwrap();
        assert!(ctrl.config.lid_logo.is_none());
        transport.lid_logo_writes.lock().unwrap().clear();
        ctrl.shutdown().unwrap();
        ctrl.set_power_mode(LightbarPowerMode::Bat);
        assert!(
            transport.lid_logo_writes.lock().unwrap().is_empty(),
            "post-shutdown repeat shutdown and set_power_mode must not write lid logo"
        );

        // 9. W20-06: trigger_notification() re-probes and propagates lid_logo probe error.
        let transport = Arc::new(W18Transport::default());
        let clock = Arc::new(ucc_hardware::MockClock::new());
        let mut ctrl = LightbarController::new_with_clock(Arc::clone(&transport) as _, clock);
        ctrl.configure(&json!({
            "managed": false,
            "lid_logo": { "enabled": true, "notify_enabled": true, "silent_mode": false, "brightness_val": 100 }
        }))
        .unwrap();
        transport.fail_has_lid_logo.store(true, Ordering::Release);
        ctrl.discover();
        let trig_err = ctrl.trigger_notification();
        assert!(matches!(trig_err, Err(LightingError::Io(_))));
        transport.fail_has_lid_logo.store(false, Ordering::Release);
        assert!(ctrl.trigger_notification().unwrap());

        // 10. W20-07: set_power_mode() flushes pending_lid_logo_off when !managed.
        let transport = Arc::new(W18Transport::default());
        let clock = Arc::new(ucc_hardware::MockClock::new());
        let mut ctrl = LightbarController::new_with_clock(Arc::clone(&transport) as _, clock);
        ctrl.configure(&json!({
            "managed": false,
            "lid_logo": { "enabled": true, "brightness_val": 100 }
        }))
        .unwrap();
        transport.fail_has_lid_logo.store(true, Ordering::Release);
        ctrl.discover();
        let _ = ctrl.configure(&json!({ "managed": false }));
        assert!(ctrl.pending_lid_logo_off);
        transport.fail_has_lid_logo.store(false, Ordering::Release);
        transport.lid_logo_writes.lock().unwrap().clear();
        ctrl.set_power_mode(LightbarPowerMode::Bat);
        assert!(!ctrl.pending_lid_logo_off);
        assert_eq!(
            transport.lid_logo_writes.lock().unwrap().as_slice(),
            &[(false, RgbColor::BLACK, 0)]
        );

        // 11. W21-02: set_power_mode() preserves front_err in last_ok/last_error when lid-logo succeeds.
        let transport = Arc::new(W18Transport::default());
        let clock = Arc::new(ucc_hardware::MockClock::new());
        let mut ctrl = LightbarController::new_with_clock(Arc::clone(&transport) as _, clock);
        ctrl.configure(&json!({
            "managed": true,
            "welcome_anim": false,
            "power_settings": {
                "ac": { "enabled": true, "brightness_val": 180 },
                "bat": { "enabled": true, "brightness_val": 120 }
            },
            "lid_logo": { "enabled": true, "brightness_val": 100 }
        }))
        .unwrap();
        transport.fail_front.store(true, Ordering::Release);
        let _ = ctrl.configure(&json!({
            "managed": false,
            "lid_logo": { "enabled": true, "brightness_val": 100 }
        }));
        assert!(ctrl.pending_front_off);
        ctrl.set_power_mode(LightbarPowerMode::Bat);
        assert!(ctrl.pending_front_off);
        assert!(
            !ctrl.last_ok,
            "lid-logo success must not clobber front-off failure"
        );
        assert!(!ctrl.last_error.is_empty());

        // 12. W21-03: set_lid_closed(true) flushes pending_lid_logo_off when config.lid_logo is None.
        let transport = Arc::new(W18Transport::default());
        let clock = Arc::new(ucc_hardware::MockClock::new());
        let mut ctrl = LightbarController::new_with_clock(Arc::clone(&transport) as _, clock);
        ctrl.configure(&json!({
            "managed": false,
            "lid_logo": { "enabled": true, "brightness_val": 100 }
        }))
        .unwrap();
        transport.fail_has_lid_logo.store(true, Ordering::Release);
        ctrl.discover();
        let _ = ctrl.configure(&json!({ "managed": false }));
        assert!(ctrl.pending_lid_logo_off);
        assert!(ctrl.config.lid_logo.is_none());
        let err = ctrl.set_lid_closed(true);
        assert!(matches!(err, Err(LightingError::Io(_))));
        assert!(!ctrl.lid_closed);
        transport.fail_has_lid_logo.store(false, Ordering::Release);
        transport.lid_logo_writes.lock().unwrap().clear();
        ctrl.set_lid_closed(true).unwrap();
        assert!(ctrl.lid_closed);
        assert!(!ctrl.pending_lid_logo_off);
        assert_eq!(
            transport.lid_logo_writes.lock().unwrap().as_slice(),
            &[(false, RgbColor::BLACK, 0)]
        );

        // 13. W23-01: apply_current() disarms active front/lid-logo animations before re-applying idle state.
        let transport = Arc::new(W18Transport::default());
        let clock = Arc::new(ucc_hardware::MockClock::new());
        let mut ctrl = LightbarController::new_with_clock(Arc::clone(&transport) as _, clock);
        ctrl.configure(&json!({
            "managed": true,
            "welcome_anim": false,
            "notify_enabled": true,
            "power_settings": {
                "ac": { "enabled": true, "brightness_val": 180 }
            },
            "lid_logo": {
                "enabled": true,
                "notify_enabled": true,
                "brightness_val": 120
            }
        }))
        .unwrap();
        ctrl.trigger_notification().unwrap();
        assert!(ctrl.animating);
        assert!(ctrl.lid_logo_animating);
        transport.lid_logo_writes.lock().unwrap().clear();
        ctrl.apply_current().unwrap();
        assert!(!ctrl.animating);
        assert!(ctrl.anim_started.is_none());
        assert!(!ctrl.lid_logo_animating);
        assert!(ctrl.lid_logo_anim_started.is_none());
        assert_eq!(ctrl.consecutive_anim_errors, 0);
        assert_eq!(ctrl.lid_logo_consecutive_anim_errors, 0);
        assert!(
            !transport.lid_logo_writes.lock().unwrap().is_empty(),
            "apply_current() must re-apply lid logo idle state once animation is disarmed"
        );
    }

    #[test]
    fn unmanaged_apply_current_and_on_resume_propagate_detect_lightbar_io_error() {
        let transport = Arc::new(LidLogoRecordingTransport::default());
        let clock = Arc::new(ucc_hardware::MockClock::new());
        let mut ctrl = LightbarController::new_with_clock(Arc::clone(&transport) as _, clock);

        // Configure unmanaged front + managed lid_logo while transport is healthy.
        let cfg = json!({
            "managed": false,
            "lid_logo": {
                "enabled": true,
                "brightness": 80,
                "color": [0, 128, 255]
            }
        });
        ctrl.configure(&cfg).unwrap();

        // Now inject detect_lightbar() transport I/O error: both on_resume() and apply_current()
        // must surface Err(...) instead of silently returning Ok(()).
        transport
            .fail_detect_lightbar
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(
            ctrl.on_resume().is_err(),
            "on_resume must propagate detect_lightbar I/O error when lid_logo is configured"
        );
        assert!(
            ctrl.apply_current().is_err(),
            "apply_current must propagate detect_lightbar I/O error when lid_logo is configured"
        );
        assert_eq!(ctrl.status_json()["ok"], json!(false));
    }

    #[test]
    fn unmanaged_pending_front_off_and_pending_lid_logo_off_error_parity_and_recovery() {
        // Case 1: configure(managed: true -> false) with lid_logo: None must propagate
        // detect_lightbar() error while pending_front_off is armed.
        let transport = Arc::new(LidLogoRecordingTransport::default());
        let clock = Arc::new(ucc_hardware::MockClock::new());
        let mut ctrl = LightbarController::new_with_clock(Arc::clone(&transport) as _, clock);
        ctrl.configure(&json!({ "managed": true })).unwrap();
        transport
            .fail_detect_lightbar
            .store(true, std::sync::atomic::Ordering::Release);
        let _ = ctrl.on_resume(); // clears caps and sets last_ok = false
        assert!(
            ctrl.configure(&json!({ "managed": false })).is_err(),
            "configure(managed: false) must propagate discovery failure while pending_front_off is armed"
        );
        assert_eq!(ctrl.status_json()["ok"], json!(false));

        // Case 2: apply_current() recovery of pending_front_off with lid_logo: None must clear
        // stale last_ok = false / last_error.
        let transport2 = Arc::new(LidLogoRecordingTransport::default());
        let clock2 = Arc::new(ucc_hardware::MockClock::new());
        let mut ctrl2 = LightbarController::new_with_clock(Arc::clone(&transport2) as _, clock2);
        ctrl2.configure(&json!({ "managed": true })).unwrap();
        transport2
            .fail_front_color
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(ctrl2.configure(&json!({ "managed": false })).is_err());
        assert_eq!(ctrl2.status_json()["ok"], json!(false));
        transport2
            .fail_front_color
            .store(false, std::sync::atomic::Ordering::Release);
        ctrl2.apply_current().unwrap();
        assert_eq!(ctrl2.status_json()["ok"], json!(true));
        assert_eq!(ctrl2.status_json()["error"], json!(""));

        // Case 3: pending_lid_logo_off must propagate detect_lightbar() failure in on_resume(),
        // apply_current(), and configure() even though config.lid_logo is now None.
        let transport3 = Arc::new(LidLogoRecordingTransport::default());
        let clock3 = Arc::new(ucc_hardware::MockClock::new());
        let mut ctrl3 = LightbarController::new_with_clock(Arc::clone(&transport3) as _, clock3);
        ctrl3
            .configure(&json!({
                "managed": false,
                "lid_logo": { "enabled": true, "brightness": 50, "color": [10, 20, 30] }
            }))
            .unwrap();
        transport3
            .fail_lid_logo
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(ctrl3
            .configure(&json!({ "managed": false, "lid_logo": null }))
            .is_err());
        transport3
            .fail_lid_logo
            .store(false, std::sync::atomic::Ordering::Release);
        transport3
            .fail_detect_lightbar
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(ctrl3.on_resume().is_err());
        assert!(ctrl3.apply_current().is_err());
        assert!(ctrl3
            .configure(&json!({ "managed": false, "lid_logo": null }))
            .is_err());
    }

    #[test]
    fn managed_pending_lid_logo_off_propagates_probe_failure_and_recovers() {
        let transport = Arc::new(LidLogoRecordingTransport::default());
        let clock = Arc::new(ucc_hardware::MockClock::new());
        let mut ctrl = LightbarController::new_with_clock(Arc::clone(&transport) as _, clock);

        ctrl.configure(&json!({
            "managed": true,
            "lid_logo": { "enabled": true, "brightness": 50, "color": [10, 20, 30] }
        }))
        .unwrap();

        // Removing lid_logo fails transiently, arming pending_lid_logo_off while config.lid_logo is None.
        transport
            .fail_lid_logo
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(ctrl
            .configure(&json!({ "managed": true, "lid_logo": null }))
            .is_err());
        assert!(ctrl.pending_lid_logo_off);
        transport
            .fail_lid_logo
            .store(false, std::sync::atomic::Ordering::Release);

        // Subsequent lid_logo probe failures in managed mode must fail closed and preserve error status
        // while pending_lid_logo_off remains armed.
        transport
            .fail_has_lid_logo
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(ctrl.on_resume().is_err());
        assert_eq!(ctrl.status_json()["ok"], json!(false));
        assert!(ctrl.pending_lid_logo_off);

        assert!(ctrl.apply_current().is_err());
        assert_eq!(ctrl.status_json()["ok"], json!(false));
        assert!(ctrl.pending_lid_logo_off);

        assert!(ctrl
            .configure(&json!({ "managed": true, "lid_logo": null }))
            .is_err());
        assert_eq!(ctrl.status_json()["ok"], json!(false));
        assert!(ctrl.pending_lid_logo_off);

        // Once the lid_logo probe recovers, pending_lid_logo_off flushes and clears stale error state.
        transport
            .fail_has_lid_logo
            .store(false, std::sync::atomic::Ordering::Release);
        ctrl.on_resume().unwrap();
        assert!(!ctrl.pending_lid_logo_off);
        assert_eq!(ctrl.status_json()["ok"], json!(true));
        assert_eq!(ctrl.status_json()["error"], json!(""));
    }

    #[test]
    fn shutdown_flushes_pending_front_off_in_unmanaged_mode() {
        let transport = Arc::new(LidLogoRecordingTransport::default());
        let clock = Arc::new(ucc_hardware::MockClock::new());
        let mut ctrl = LightbarController::new_with_clock(Arc::clone(&transport) as _, clock);

        ctrl.configure(&json!({ "managed": true })).unwrap();
        transport
            .fail_front_color
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(ctrl.configure(&json!({ "managed": false })).is_err());
        assert!(ctrl.pending_front_off);

        // First shutdown still fails while front write fails and keeps pending_front_off armed.
        assert!(ctrl.shutdown().is_err());
        assert!(ctrl.pending_front_off);

        // Once front write recovers, shutdown turns off the front lightbar and clears pending_front_off.
        transport
            .fail_front_color
            .store(false, std::sync::atomic::Ordering::Release);
        transport.clear();
        ctrl.shutdown().unwrap();
        assert!(!ctrl.pending_front_off);
        assert_eq!(
            *transport.color_writes.lock().unwrap(),
            vec![RgbColor::BLACK]
        );

        // Second shutdown is a no-op.
        transport.clear();
        ctrl.shutdown().unwrap();
        assert!(transport.color_writes.lock().unwrap().is_empty());
    }

    #[test]
    fn restore_config_preserving_error_reconciles_pending_front_off() {
        // Case 1: Unmanaged -> Managed fails after front writes (e.g. lid logo write fails).
        // Rolling back to unmanaged must arm pending_front_off so shutdown() extinguishes front.
        let transport = Arc::new(LidLogoRecordingTransport::default());
        let clock = Arc::new(ucc_hardware::MockClock::new());
        let mut ctrl = LightbarController::new_with_clock(Arc::clone(&transport) as _, clock);
        let prev_unmanaged = ctrl.config.clone();
        assert!(!prev_unmanaged.managed);

        transport
            .fail_lid_logo
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(ctrl
            .configure(&json!({
                "managed": true,
                "lid_logo": { "enabled": true, "brightness": 50, "color": [10, 20, 30] }
            }))
            .is_err());
        ctrl.restore_config_preserving_error(prev_unmanaged);
        assert!(!ctrl.config.managed);
        assert!(ctrl.pending_front_off);

        transport
            .fail_lid_logo
            .store(false, std::sync::atomic::Ordering::Release);
        transport.clear();
        ctrl.shutdown().unwrap();
        assert!(!ctrl.pending_front_off);
        assert_eq!(
            *transport.color_writes.lock().unwrap(),
            vec![RgbColor::BLACK]
        );

        // Case 2: Managed -> Unmanaged fails on front write (arming pending_front_off).
        // Rolling back to managed must clear stale pending_front_off.
        let transport2 = Arc::new(LidLogoRecordingTransport::default());
        let clock2 = Arc::new(ucc_hardware::MockClock::new());
        let mut ctrl2 = LightbarController::new_with_clock(Arc::clone(&transport2) as _, clock2);
        ctrl2.configure(&json!({ "managed": true })).unwrap();
        let prev_managed = ctrl2.config.clone();
        assert!(prev_managed.managed);

        transport2
            .fail_front_color
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(ctrl2.configure(&json!({ "managed": false })).is_err());
        assert!(ctrl2.pending_front_off);
        ctrl2.restore_config_preserving_error(prev_managed);
        assert!(ctrl2.config.managed);
        assert!(!ctrl2.pending_front_off);
    }

    #[test]
    fn w27_pending_front_off_error_preserved_across_discover_lid_open_and_anim_tick() {
        let transport = Arc::new(LidLogoRecordingTransport::default());
        let clock = Arc::new(ucc_hardware::MockClock::new());
        let mut ctrl = LightbarController::new_with_clock(
            Arc::clone(&transport) as _,
            Arc::clone(&clock) as _,
        );

        ctrl.configure(&json!({
            "managed": true,
            "lid_logo": {
                "enabled": true,
                "notify_enabled": true,
                "silent_mode": false,
                "brightness": 50,
                "color": [10, 20, 30]
            }
        }))
        .unwrap();

        // Transition managed -> unmanaged while front writes fail, arming pending_front_off.
        transport
            .fail_front_color
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(ctrl
            .configure(&json!({
                "managed": false,
                "lid_logo": {
                    "enabled": true,
                    "notify_enabled": true,
                    "silent_mode": false,
                    "brightness": 50,
                    "color": [10, 20, 30]
                }
            }))
            .is_err());
        assert!(ctrl.pending_front_off);
        assert!(!ctrl.last_ok);
        assert!(!ctrl.last_error.is_empty());

        // 1. discover() must not clear last_ok / last_error while pending_front_off is armed.
        ctrl.discover();
        assert!(!ctrl.last_ok);
        assert!(!ctrl.last_error.is_empty());

        // 2. Lid close + lid open (apply_unmanaged_lid_logo_result) must preserve last_ok = false.
        ctrl.set_lid_closed(true).unwrap();
        assert!(!ctrl.last_ok);
        ctrl.set_lid_closed(false).unwrap();
        assert!(!ctrl.last_ok);
        assert!(!ctrl.last_error.is_empty());

        // 3. Lid-logo animation tick (advance_split_result) must preserve last_ok = false.
        ctrl.trigger_notification().unwrap();
        assert!(ctrl.lid_logo_animating);
        clock.advance(Duration::from_millis(50));
        ctrl.advance_result(50).unwrap();
        assert!(!ctrl.last_ok);
        assert!(!ctrl.last_error.is_empty());
    }
}
