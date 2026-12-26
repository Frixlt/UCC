// SPDX-License-Identifier: GPL-3.0-or-later
#[path = "preferences/import_qsettings.rs"]
pub mod import_qsettings;

use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf};
use ucc_i18n::Message;
use ucc_i18n::Message::*;

pub const HUBS: [Message; 10] = [
    Overview,
    Profiles,
    Cooling,
    Power,
    Devices,
    Extensions,
    Settings,
    Diagnostics,
    Messages,
    DgpuTab,
];
pub const INTERVALS: [u64; 5] = [500, 1000, 2000, 5000, 10000];

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
    #[serde(deserialize_with = "read_sizes")]
    pub home_sizes: [u8; HOME_MODULE_COUNT],
    pub pinned_profiles: Vec<String>,
    pub custom_colors: Vec<String>,
    pub hidden_builtin_profiles: Vec<String>,
    pub hidden_builtin_fan_profiles: Vec<String>,
    pub hidden_builtin_lighting_presets: Vec<String>,
    pub tray_enabled: bool,
    pub start_minimized: bool,
    pub fahrenheit: bool,
    pub window_size: Option<[i32; 2]>,
    pub window_pos: Option<[i32; 2]>,
    pub qsettings_imported: bool,
}

// IDs 0..6 are persisted in appearance.json. Split the old sensor group
// (1) into CPU / GPU / battery, and the graph (2) from cooling.
pub const HOME_MODULE_COUNT: usize = 15;
fn read_sizes<'de, D: serde::Deserializer<'de>>(d: D) -> Result<[u8; HOME_MODULE_COUNT], D::Error> {
    let mut sizes = [1; HOME_MODULE_COUNT];
    for (dest, val) in sizes.iter_mut().zip(Vec::<u8>::deserialize(d)?) {
        *dest = val.clamp(1, 3)
    }
    Ok(sizes)
}
pub struct HomeLayout {
    pub visible: Vec<bool>,
    pub order: Vec<u8>,
    pub sizes: [u8; HOME_MODULE_COUNT],
}

pub const HOME_CPU: u8 = 1;
pub const HOME_CHART: u8 = 2;
pub const HOME_GPU: u8 = 7;
pub const HOME_BATTERY: u8 = 8;
pub const HOME_COOLING: u8 = 9;
pub const HOME_LEASES: u8 = 10;

pub fn default_home_modules() -> Vec<bool> {
    vec![
        true, true, true, false, false, false, false, true, true, true, true, false, false, false,
        false,
    ]
}

pub fn default_home_order() -> Vec<u8> {
    vec![
        0,
        HOME_CPU,
        HOME_GPU,
        HOME_BATTERY,
        HOME_CHART,
        HOME_COOLING,
        3,
        4,
        5,
        6,
        HOME_LEASES,
        11,
        12,
        13,
        14,
    ]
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
            home_sizes: [1; HOME_MODULE_COUNT],
            pinned_profiles: vec!["quiet".into(), "office".into(), "turbo".into()],
            custom_colors: Vec::new(),
            hidden_builtin_profiles: Vec::new(),
            hidden_builtin_fan_profiles: Vec::new(),
            hidden_builtin_lighting_presets: Vec::new(),
            tray_enabled: true,
            start_minimized: false,
            fahrenheit: false,
            window_size: None,
            window_pos: None,
            qsettings_imported: false,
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

    pub fn normalize_home(&mut self) {
        if self.home_modules.len() == 4 {
            let old = self.home_modules.clone();
            self.home_modules = vec![true, true, true, old[0], old[1], old[2], old[3]];
        }
        if self.home_modules.len() == 7 {
            let sensors = self.home_modules[1];
            let cooling = self.home_modules[2];
            self.home_modules.extend([sensors, sensors, cooling, true]);
        }
        if self.home_modules.len() == 11 {
            self.home_modules.resize(HOME_MODULE_COUNT, false);
        }
        if self.home_modules.len() != HOME_MODULE_COUNT {
            self.home_modules = default_home_modules();
        }
        let order_ok = |order: &[u8], n: u8| {
            order.len() == usize::from(n) && (0..n).all(|id| order.contains(&id))
        };
        if order_ok(&self.home_order, 4) {
            let mut next = vec![0, 1, 2];
            next.extend(self.home_order.iter().map(|id| id + 3));
            self.home_order = next;
        }
        if order_ok(&self.home_order, 7) {
            let mut next = Vec::with_capacity(HOME_MODULE_COUNT);
            for &id in &self.home_order {
                next.push(id);
                match id {
                    HOME_CPU => next.extend([HOME_GPU, HOME_BATTERY]),
                    HOME_CHART => next.push(HOME_COOLING),
                    _ => {}
                }
            }
            next.push(HOME_LEASES);
            self.home_order = next;
        }
        if order_ok(&self.home_order, 11) {
            self.home_order.extend(11..HOME_MODULE_COUNT as u8);
        }
        if !order_ok(&self.home_order, HOME_MODULE_COUNT as u8) {
            self.home_order = default_home_order();
        }
        for size in &mut self.home_sizes {
            *size = (*size).clamp(1, 3);
        }
    }

    // Reading user-owned appearance.json from XDG config dir once during load.
    #[allow(clippy::disallowed_methods)]
    pub fn load() -> Self {
        let path = Self::file();
        let appearance_exists = path.as_ref().is_some_and(|p| p.exists());
        let mut v = path
            .and_then(|p| fs::read(p).ok())
            .and_then(|s| serde_json::from_slice::<Self>(&s).ok())
            .unwrap_or_default();
        let migrated = import_qsettings::import_qsettings_if_needed(&mut v, appearance_exists);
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
        if migrated {
            if let Err(e) = v.save() {
                eprintln!("ucc-ui: failed to save migrated preferences: {e}");
            }
        }
        v
    }

    pub fn save(&self) -> std::io::Result<()> {
        use std::io::Write;
        use std::sync::atomic::{AtomicU64, Ordering};
        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
        if let Some(p) = Self::file() {
            if let Some(dir) = p.parent() {
                fs::create_dir_all(dir)?
            }
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp = p.with_extension(format!("{}.{}.tmp", std::process::id(), seq));
            let mut file = fs::File::create_new(&tmp)?;
            let res = serde_json::to_vec_pretty(self)
                .map_err(std::io::Error::from)
                .and_then(|bytes| file.write_all(&bytes))
                .and_then(|()| file.sync_all());
            drop(file);
            let res = res.and_then(|()| fs::rename(&tmp, &p));
            if res.is_err() {
                let _ = fs::remove_file(&tmp);
            }
            res?;
        }
        Ok(())
    }

    pub fn import_qt(&mut self, contents: &str) -> bool {
        import_qsettings::apply_qsettings(self, contents)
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
