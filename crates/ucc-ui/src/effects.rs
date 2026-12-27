// SPDX-License-Identifier: GPL-3.0-or-later
//! Local preview only. A frame never owns a transport or sends an IPC request.
use crate::{color_wheel::hsv_to_rgb, keyboard, model::Vm};
use std::{f32::consts::TAU, time::Instant};
pub type Rgb = [u8; 3];
pub const KEYS: &[(u8, &str)] = &[
    (51, "UserMode"),
    (1, "Single"),
    (2, "Breathing"),
    (3, "Wave"),
    (4, "Reactive"),
    (5, "Rainbow"),
    (6, "Ripple"),
    (9, "Marquee"),
    (10, "Raindrop"),
    (12, "Stack"),
    (13, "Impact"),
    (14, "Aurora"),
    (15, "Neon"),
    (17, "Spark"),
    (18, "Flash"),
    (19, "Mix"),
    (21, "Gaming"),
    (22, "Ripple O"),
    (23, "Alphabet"),
    (24, "StarSpark"),
    (25, "StarHitting"),
    (33, "Thinking"),
    (34, "Music · Demo"),
    (52, "ColorfulWave"),
    (163, "Sine"),
    (164, "Interlace"),
    (165, "Diagonal"),
];
pub const BAR: &[(u8, &str)] = &[
    (1, "Static"),
    (2, "Breathing"),
    (3, "Wave"),
    (4, "Clash"),
    (5, "Catchup"),
    (6, "Meteor"),
    (255, "Off"),
];
pub fn theme_title(i: usize, english: bool) -> &'static str {
    match (i, english) {
        (0, true) => "Ocean",
        (0, false) => "Океан",
        (1, true) => "Arctic",
        (1, false) => "Лёд",
        (2, true) => "Aurora",
        (2, false) => "Аврора",
        (3, true) => "Cyber",
        (3, false) => "Киберпанк",
        (4, true) => "Ember",
        (4, false) => "Пламя",
        (5, true) => "Neon",
        (5, false) => "Неон",
        _ => "Custom",
    }
}
pub fn effect_title(tab: usize, code: u8, english: bool) -> &'static str {
    if tab != 0 {
        return match (code, english) {
            (1, true) => "Static",
            (1, false) => "Статичный",
            (2, true) => "Breathing",
            (2, false) => "Дыхание",
            (3, true) => "Wave",
            (3, false) => "Волна",
            (4, true) => "Clash",
            (4, false) => "Встречный импульс",
            (5, true) => "Catchup",
            (5, false) => "Погоня",
            (6, true) => "Meteor",
            (6, false) => "Метеор",
            (255, true) => "Off",
            (255, false) => "Выключено",
            _ => "Static",
        };
    }
    match (code, english) {
        (51, true) => "Per-key custom",
        (51, false) => "Поклавишная настройка",
        (1, true) => "Static color",
        (1, false) => "Статичный цвет",
        (2, true) => "Breathing",
        (2, false) => "Дыхание",
        (3, true) => "Wave",
        (3, false) => "Волна",
        (4, true) => "Reactive",
        (4, false) => "Отклик на нажатие",
        (5, true) => "Rainbow",
        (5, false) => "Радуга",
        (6, true) => "Ripple",
        (6, false) => "Рябь",
        (9, true) => "Marquee",
        (9, false) => "Бегущая строка",
        (10, true) => "Raindrop",
        (10, false) => "Капли",
        (12, true) => "Stack",
        (12, false) => "Накопление",
        (13, true) => "Impact",
        (13, false) => "Импульс",
        (14, true) => "Aurora",
        (14, false) => "Аврора",
        (15, true) => "Neon",
        (15, false) => "Неон",
        (17, true) => "Spark",
        (17, false) => "Искры",
        (18, true) => "Flash",
        (18, false) => "Вспышка",
        (19, true) => "Mix",
        (19, false) => "Микс",
        (21, true) => "Gaming (WASD)",
        (21, false) => "Игровой (WASD)",
        (22, true) => "Rings",
        (22, false) => "Кольца",
        (23, true) => "Alphabet",
        (23, false) => "Алфавит",
        (24, true) => "Starlight",
        (24, false) => "Звёздные искры",
        (25, true) => "Starburst",
        (25, false) => "Звёздный отклик",
        (33, true) => "Pulse",
        (33, false) => "Пульсация",
        (34, true) => "Music (demo)",
        (34, false) => "Музыка (демо)",
        (52, true) => "Color wave",
        (52, false) => "Цветная волна",
        (163, true) => "Sine wave",
        (163, false) => "Синусоида",
        (164, true) => "Interlace",
        (164, false) => "Чередование",
        (165, true) => "Diagonal",
        (165, false) => "Диагональ",
        _ => "Static",
    }
}
pub const PRESETS: [(&str, [Rgb; 3]); 6] = [
    ("Silent", [[29, 72, 97], [36, 109, 128], [93, 216, 197]]),
    (
        "Office",
        [[159, 183, 220], [212, 224, 255], [240, 248, 255]],
    ),
    (
        "Balanced",
        [[62, 213, 181], [75, 152, 242], [169, 130, 243]],
    ),
    ("Gaming", [[58, 44, 114], [249, 72, 96], [255, 196, 74]]),
    ("Turbo", [[241, 44, 85], [255, 110, 33], [254, 211, 91]]),
    ("Custom", [[43, 201, 240], [210, 88, 232], [249, 151, 186]]),
];
pub fn group(n: usize, label: &str, x: f32) -> bool {
    match n {
        0 => matches!(label, "W" | "A" | "S" | "D"),
        1 => label
            .strip_prefix('F')
            .is_some_and(|s| s.parse::<u8>().is_ok()),
        2 => x >= 0.82,
        3 => matches!(label, "↑" | "←" | "↓" | "→"),
        4 => matches!(label, "Ctrl" | "Alt" | "Fn" | "Win" | "⇧" | "Caps"),
        _ => false,
    }
}
pub fn mix(a: Rgb, b: Rgb, f: f32) -> Rgb {
    std::array::from_fn(|i| {
        (a[i] as f32 + (b[i] as f32 - a[i] as f32) * f.clamp(0., 1.)).round() as u8
    })
}
pub fn preset_rgb(n: usize, label: &str, x: f32, y: f32) -> Rgb {
    let [a, b, c] = PRESETS[n].1;
    match n {
        3 if group(0, label, x) => b,
        3 if group(3, label, x) || group(1, label, x) => c,
        3 => a,
        0 | 1 if group(0, label, x) || group(3, label, x) => c,
        0 | 1 => mix(a, b, y),
        _ => {
            let f = if n == 4 { 1. - y } else { x };
            if f < 0.5 {
                mix(a, b, 2. * f)
            } else {
                mix(b, c, 2. * f - 1.)
            }
        }
    }
}
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Scene {
    pub code: u8,
    pub speed: usize,
    pub dir: usize,
    pub slots: [Rgb; 7],
    pub cycle: bool,
    pub focus: Option<usize>,
    pub origin: (f32, f32),
    #[serde(skip, default = "monotonic_now")]
    start: Instant,
    #[serde(skip)]
    pub flash: Option<Instant>,
}
// UI animation timing source; no injectable clock needed for local frame interpolation.
#[allow(clippy::disallowed_methods)]
pub(crate) fn monotonic_now() -> Instant {
    Instant::now()
}

impl Default for Scene {
    fn default() -> Self {
        Self {
            code: 1,
            speed: 3,
            dir: 0,
            slots: [
                [65, 235, 191],
                [63, 179, 255],
                [107, 94, 241],
                [216, 99, 249],
                [255, 98, 137],
                [255, 174, 71],
                [240, 238, 104],
            ],
            cycle: true,
            focus: None,
            origin: (0.36, 0.5),
            start: monotonic_now(),
            flash: None,
        }
    }
}
impl Scene {
    pub fn catalog(tab: usize) -> &'static [(u8, &'static str)] {
        if tab == 0 {
            KEYS
        } else {
            BAR
        }
    }

    /// Returns `true` when the effect code can be applied directly to hardware via `uccd`
    /// (`048D:7001` Lightbar/Logo `1..=6 | 255`, `048D:600B` Keyboard `51` per-key or any native
    /// ITE firmware effect in `KEYS` except `34` (`Music · Demo`, which has no audio FFT daemon)).
    pub fn is_hardware_supported(tab: usize, code: u8) -> bool {
        if tab != 0 {
            return matches!(code, 1..=6 | 255);
        }
        code != 34 && KEYS.iter().any(|&(c, _)| c == code)
    }

    pub fn restart(&mut self) {
        self.start = monotonic_now();
    }
    pub fn trigger_flash(&mut self) {
        self.flash = Some(monotonic_now());
    }
    pub fn time(&self) -> f32 {
        self.start.elapsed().as_secs_f32() * [0.0, 0.28, 0.55, 0.9, 1.35, 2.1][self.speed]
    }
    pub fn tap(&mut self, x: f32, y: f32) {
        self.origin = (x, y);
        self.restart();
    }
    pub fn reactive(&self) -> bool {
        matches!(self.code, 4 | 6 | 13 | 15 | 18 | 22 | 25)
    }
    pub fn animated(&self) -> bool {
        !matches!(self.code, 1 | 21 | 23 | 51 | 255)
            || self.flash.is_some_and(|t| t.elapsed().as_secs_f32() < 1.7)
    }
    fn palette(&self, t: f32) -> Rgb {
        let p = t.rem_euclid(1.) * 7.;
        let i = p as usize % 7;
        mix(self.slots[i], self.slots[(i + 1) % 7], p.fract())
    }
}
pub struct Frame {
    pub scene: Scene,
    pub tab: usize,
    pub base: Rgb,
    pub level: f32,
}
impl Frame {
    pub fn new(v: &Vm) -> Self {
        let tab = v.route.1;
        let (rgb, b) = keyboard::current(v);
        let mut scene = v.draft.scenes[tab].clone();
        let base = keyboard::parse_rgb(&rgb).unwrap_or(scene.slots[0]);
        if let Some(i) = scene.focus {
            scene.slots[i] = base
        }
        Self {
            scene,
            tab,
            base,
            level: b.parse::<f32>().unwrap_or(100.) / keyboard::max_brightness(v) as f32,
        }
    }
    pub fn sample(&self, label: &str, x: f32, y: f32, t: f32) -> Rgb {
        let s = &self.scene;
        let (ox, oy) = s.origin;
        let dx = x - ox;
        let dy = (y - oy) * 0.38;
        let d = dx.hypot(dy);
        let u = match s.dir {
            1 => 1. - x,
            2 => 1. - y,
            3 => y,
            4 => d,
            5 => 0.,
            _ => x,
        };
        let pulse = |z: f32| 0.5 + 0.5 * (TAU * z).cos();
        let spot = |distance: f32, width: f32| (1. - distance.abs() / width).clamp(0., 1.);
        let hash = |x: f32| ((x * 317.17).sin() * 4189.31).rem_euclid(1.);
        let seed = hash(x + y * 7.9);
        let wave = u - t * 0.32;
        let tint = |p: f32| if s.cycle { s.palette(p) } else { self.base };
        let hit = (t * 0.47).fract();
        let (rgb, f) = if self.tab != 0 {
            match s.code {
                255 => ([0; 3], 0.),
                2 => (tint((t * 0.5).floor() / 7.), pulse(t * 0.5)),
                3 => (tint(wave), if s.cycle { 1. } else { pulse(wave) }),
                4 => (
                    tint(t * 0.28),
                    ((t * 0.6).fract() * 1.25 - (u - 0.5).abs() * 2.)
                        .mul_add(12., 0.)
                        .clamp(0., 1.),
                ),
                5 => (tint(u), spot((wave * 4.).rem_euclid(1.) - 0.5, 0.26)),
                6 => (tint(u + t * 0.15), (wave * 2.).rem_euclid(1.).powi(4)),
                _ => (self.base, 1.),
            }
        } else {
            match s.code {
                2 => (self.base, pulse(t * 0.5)),
                3 => (self.base, pulse(wave)),
                4 => (self.base, spot(d, 0.055) * (1. - hit).powi(3)),
                5 => (hsv_to_rgb(360. * (x + t * 0.14), 0.84, 1.), 1.),
                6 => (tint(d - t * 0.3), spot(d - hit, 0.09)),
                9 => (
                    tint(u),
                    spot(
                        (if (y * 7.) as i32 % 2 == 0 {
                            wave
                        } else {
                            u + t * 0.32
                        })
                        .rem_euclid(0.5)
                            - 0.25,
                        0.1,
                    ),
                ),
                10 => (
                    tint(x),
                    ((y - t * (0.6 + hash(x) * 0.6) + hash(x + 1.)).rem_euclid(1.)).powi(5),
                ),
                12 => (
                    tint(u),
                    if u < (t * 0.32).fract() {
                        1.
                    } else {
                        spot(u - 1. + (t * 3.).fract(), 0.07)
                    },
                ),
                13 => (tint(d), spot(d - hit, 0.24) * (1. - hit)),
                14 => (
                    tint(y * 0.66 + t * 0.16),
                    pulse(y * 0.68 - t * 0.36 + x * 0.14),
                ),
                15 => (self.base, spot(dx.abs() - hit, 0.12)),
                17 => {
                    let k = (t * 3.).floor();
                    (
                        tint(k / 7.),
                        spot((x - hash(k)).hypot((y - hash(k + 9.)) * 0.4), 0.2),
                    )
                }
                18 => (self.base, (1. - hit).powi(7)),
                19 => (
                    mix(tint(wave), tint(y + t * 0.16), pulse(x + t * 0.4)),
                    pulse(y + t * 0.15),
                ),
                21 => (preset_rgb(3, label, x, y), 1.),
                22 => (tint(d + t * 0.1), pulse(d * 5. - t * 1.6).powi(3)),
                23 => (
                    self.base,
                    if label.len() == 1 && label.starts_with(|c: char| c.is_ascii_alphabetic()) {
                        1.
                    } else {
                        0.06
                    },
                ),
                24 => (tint(seed), pulse(seed + t * (0.35 + seed)).powi(8)),
                25 => (
                    tint(seed + hit),
                    spot(d - hit, 0.26) * pulse(7. * seed + hit * 2.),
                ),
                33 => (tint(t * 0.22), pulse(u * 0.3 - t * 0.55).powi(2)),
                34 => (
                    tint(y * 0.5),
                    if 1. - y < 0.21 + 0.46 * pulse(x * 2. + t * 0.83) + 0.3 * pulse(x * 7. - t) {
                        1.
                    } else {
                        0.05
                    },
                ),
                52 => (tint(wave), 1.),
                163 => (tint(wave), spot(y - 0.2 - 0.6 * pulse(wave), 0.32)),
                164 => (
                    tint(if (y * 7.) as i32 % 2 == 0 {
                        wave
                    } else {
                        u + t * 0.32
                    }),
                    1.,
                ),
                165 => (tint(wave + y * 0.41), 1.),
                _ => (self.base, 1.),
            }
        };
        let flash = s
            .flash
            .map_or(0., |i| spot(i.elapsed().as_secs_f32() - 0.44, 0.44));
        mix(
            mix([9, 15, 24], rgb, f * self.level),
            [234, 255, 255],
            flash,
        )
    }
}
