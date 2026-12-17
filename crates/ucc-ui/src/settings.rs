// SPDX-License-Identifier: GPL-3.0-or-later
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{Read, Write},
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};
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
    pub theme_auto: bool,
    pub renderer_mode: i32,
    pub renderer_battery_eco: bool,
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
    pub home_modules: Vec<bool>,
    pub home_order: Vec<u8>,
    pub pinned_profiles: Vec<String>,
    pub custom_colors: Vec<String>,
    pub hidden_builtin_profiles: Vec<String>,
    pub hidden_builtin_fan_profiles: Vec<String>,
}

pub const HOME_MODULE_COUNT: usize = 7;

pub fn default_home_modules() -> Vec<bool> {
    vec![true, true, true, false, false, false, false]
}

pub fn default_home_order() -> Vec<u8> {
    vec![0, 1, 2, 3, 4, 5, 6]
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            english: false,
            rail: false,
            modular: false,
            theme: 0,
            theme_auto: false,
            renderer_mode: 0,
            renderer_battery_eco: true,
            window: 85,
            side: 75,
            linked_side: true,
            density: 1,
            tint: 0,
            blur_mode: 0,
            opaque: false,
            motion: 2,
            motion_battery_save: true,
            shortcut: "Ctrl+K".into(),
            interval: 2,
            fast: false,
            iso: false,
            home_modules: default_home_modules(),
            home_order: default_home_order(),
            pinned_profiles: vec!["quiet".into(), "office".into(), "turbo".into()],
            custom_colors: Vec::new(),
            hidden_builtin_profiles: Vec::new(),
            hidden_builtin_fan_profiles: Vec::new(),
        }
    }
}

impl Preferences {
    pub fn effective_theme(&self, system_dark: bool) -> i32 {
        if self.theme_auto {
            if system_dark {
                0
            } else {
                1
            }
        } else {
            self.theme.clamp(0, 3)
        }
    }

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
        #[cfg(windows)]
        let root = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| {
                std::env::var_os("USERPROFILE")
                    .map(PathBuf::from)
                    .filter(|p| p.is_absolute())
                    .map(|p| p.join("AppData").join("Roaming"))
            })?;
        #[cfg(not(windows))]
        let root = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .filter(|p| p.is_absolute())
                    .map(|p| p.join(".config"))
            })?;
        Some(root.join("ucc-ui").join("appearance.json"))
    }

    pub fn normalize_home(&mut self) {
        if self.home_modules.len() == 4 {
            let old = self.home_modules.clone();
            self.home_modules = vec![true, true, true, old[0], old[1], old[2], old[3]];
        }
        while self.home_modules.len() < HOME_MODULE_COUNT {
            self.home_modules.push(false);
        }
        self.home_modules.truncate(HOME_MODULE_COUNT);

        let valid_order = self.home_order.len() == HOME_MODULE_COUNT
            && (0..HOME_MODULE_COUNT as u8).all(|id| self.home_order.contains(&id));
        if !valid_order {
            if self.home_order.len() == 4 && (0..4u8).all(|id| self.home_order.contains(&id)) {
                let mut next = vec![0, 1, 2];
                next.extend(self.home_order.iter().map(|id| id + 3));
                self.home_order = next;
            } else {
                self.home_order = default_home_order();
            }
        }
    }

    pub fn load() -> Self {
        let mut v = Self::file()
            .and_then(|p| {
                let meta = fs::symlink_metadata(&p).ok()?;
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return None;
                }
                let file = open_user_file(&p)?;
                let fd_meta = file.metadata().ok()?;
                if !fd_meta.file_type().is_file() {
                    return None;
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if (meta.dev(), meta.ino()) != (fd_meta.dev(), fd_meta.ino()) {
                        return None;
                    }
                }
                let mut buf = Vec::new();
                file.take(64 * 1024).read_to_end(&mut buf).ok()?;
                serde_json::from_slice::<Self>(&buf).ok()
            })
            .unwrap_or_default();
        v.theme = v.theme.clamp(0, 3);
        v.renderer_mode = v.renderer_mode.clamp(0, 2);
        v.motion = v.motion.clamp(0, 2);
        v.window = v.window.clamp(60, 100);
        v.side = v.side.clamp(55, 100);
        v.density = v.density.clamp(0, 3);
        v.tint = v.tint.clamp(0, 2);
        v.blur_mode = v.blur_mode.clamp(0, 2);
        v.interval = v.interval.min(INTERVALS.len() - 1);
        v.normalize_home();
        v
    }

    pub fn save(&self) -> std::io::Result<()> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        if crate::is_read_only_preview() {
            return Ok(());
        }
        let p = Self::file().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "Missing configuration directory",
            )
        })?;
        if let Some(dir) = p.parent() {
            fs::create_dir_all(dir)?
        }
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = p.with_extension(format!("{}.{}.tmp", std::process::id(), seq));
        let bytes = serde_json::to_vec_pretty(self)?;
        let mut file = fs::File::create_new(&tmp)?;
        let write_res = (|| -> std::io::Result<()> {
            file.write_all(&bytes)?;
            file.sync_all()?;
            Ok(())
        })();
        drop(file);
        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        if let Err(err) = fs::rename(&tmp, &p) {
            let _ = fs::remove_file(&tmp);
            return Err(err);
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
                        .unwrap_or_default() as i32;
                    self.theme_auto = false;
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

pub fn resolve_renderer(
    mode: i32,
    battery_eco: bool,
    on_battery: bool,
    has_igpu: bool,
    has_gpu_backend: bool,
) -> (&'static str, &'static str) {
    if !has_gpu_backend || mode == 0 {
        return ("software", "CPU");
    }
    if mode == 1 || (mode == 2 && battery_eco && on_battery) {
        if has_igpu {
            ("femtovg", "iGPU")
        } else {
            ("software", "CPU")
        }
    } else {
        ("femtovg", "dGPU")
    }
}

#[cfg(target_os = "linux")]
pub(crate) use ucc_desktop::open_user_file;
#[cfg(not(target_os = "linux"))]
pub(crate) fn open_user_file(path: &std::path::Path) -> Option<fs::File> {
    if !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    file.metadata().ok()?.is_file().then_some(file)
}
