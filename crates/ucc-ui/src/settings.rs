// SPDX-License-Identifier: GPL-3.0-or-later
use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf};
use ucc_i18n::Message;
use ucc_i18n::Message::*;

pub const HUBS: [Message; 9] = [
    Overview,
    Profiles,
    Cooling,
    Power,
    Devices,
    Extensions,
    Settings,
    Diagnostics,
    Messages,
];
pub const INTERVALS: [u64; 5] = [500, 1000, 2000, 5000, 10000];

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerSource {
    #[default]
    Unknown,
    Ac,
    Battery,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub english: bool,
    pub rail: bool,
    pub modular: bool,
    pub theme: i32,
    pub window: i32,
    pub side: i32,
    pub linked_side: bool,
    pub density: i32,
    pub tint: i32,
    pub blur_mode: i32,
    pub opaque: bool,
    /// 0 = Off, 1 = Economy, 2 = Full
    pub motion: i32,
    /// When true, wave and heavy animations pause on battery.
    pub motion_battery_save: bool,
    pub shortcut: String,
    pub interval: usize,
    pub fast: bool,
    pub iso: bool,
    pub home_modules: [bool; 4],
    pub home_order: [u8; 4],
    pub pinned_profiles: Vec<String>,
    pub custom_colors: Vec<String>,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            english: false,
            rail: false,
            modular: false,
            theme: 0,
            window: 85,
            side: 75,
            linked_side: true,
            density: 1,
            tint: 0,
            blur_mode: 0,
            opaque: false,
            motion: 2,
            motion_battery_save: true,
            shortcut: "Ctrl+Space".into(),
            interval: 2,
            fast: false,
            iso: false,
            home_modules: [true; 4],
            home_order: [0, 1, 2, 3],
            pinned_profiles: vec!["quiet".into(), "office".into(), "turbo".into()],
            custom_colors: Vec::new(),
        }
    }
}

impl Preferences {
    pub fn effective_side(&self) -> i32 {
        if self.linked_side {
            (self.window - 10).clamp(55, 100)
        } else {
            self.side.clamp(55, 100)
        }
    }

    pub fn effective_motion(&self, power: PowerSource) -> i32 {
        if self.motion_battery_save && power != PowerSource::Ac {
            self.motion.min(1)
        } else {
            self.motion.clamp(0, 2)
        }
    }

    pub fn animate(&self, power: PowerSource, visible: bool) -> bool {
        visible && self.effective_motion(power) == 2
    }

    pub fn interval_ms(&self, monitor_focused: bool) -> u64 {
        if monitor_focused && self.fast {
            250
        } else {
            INTERVALS.get(self.interval).copied().unwrap_or(2000)
        }
    }

    fn file() -> Option<PathBuf> {
        let root = std::env::var_os(if cfg!(windows) {
            "APPDATA"
        } else {
            "XDG_CONFIG_HOME"
        })
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|v| PathBuf::from(v).join(".config")))?;
        Some(root.join("ucc-ui").join("appearance.json"))
    }

    pub fn load() -> Self {
        let mut v = Self::file()
            .and_then(|p| fs::read(p).ok())
            .and_then(|s| serde_json::from_slice::<Self>(&s).ok())
            .unwrap_or_default();
        v.theme = v.theme.clamp(0, 3);
        v.motion = v.motion.clamp(0, 2);
        v.window = v.window.clamp(60, 100);
        v.side = v.side.clamp(55, 100);
        v.density = v.density.clamp(0, 3);
        v.tint = v.tint.clamp(0, 2);
        v.blur_mode = v.blur_mode.clamp(0, 2);
        v.interval = v.interval.min(INTERVALS.len() - 1);
        if v.home_order.iter().any(|&i| i >= 4) {
            v.home_order = [0, 1, 2, 3];
        }
        v
    }

    pub fn save(&self) -> std::io::Result<()> {
        if let Some(p) = Self::file() {
            if let Some(dir) = p.parent() {
                fs::create_dir_all(dir)?
            }
            let tmp = p.with_extension(format!("{}.tmp", std::process::id()));
            use std::io::Write;
            let mut file = fs::File::create_new(&tmp)?;
            file.write_all(&serde_json::to_vec_pretty(self)?)?;
            drop(file);
            fs::rename(tmp, p)?;
        }
        Ok(())
    }

    pub fn import_qt(&mut self, contents: &str) -> bool {
        let mut changed = false;
        for line in contents.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim().to_ascii_lowercase();
            match (
                key.trim()
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap_or_default()
                    .to_ascii_lowercase()
                    .as_str(),
                value.as_str(),
            ) {
                ("language" | "locale", "ru" | "ru_ru" | "en" | "en_us" | "en_gb") => {
                    self.english = value.starts_with("en")
                }
                ("theme", "dark" | "light" | "hcdark" | "hclight") => {
                    self.theme = ["dark", "light", "hcdark", "hclight"]
                        .iter()
                        .position(|v| *v == value)
                        .unwrap_or_default() as i32
                }
                ("animations" | "animationsenabled", "true" | "false") => {
                    self.motion = if value == "false" { 0 } else { 2 }
                }
                _ => continue,
            }
            changed = true;
        }
        changed
    }
}
