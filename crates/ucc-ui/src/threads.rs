// SPDX-License-Identifier: GPL-3.0-or-later
//! 48-strand profile signature wave matching Phase A HTML geometry and theme colors.
use serde_json::Value;
use slint::{Color, Image, Rgba8Pixel, SharedPixelBuffer};
use std::f32::consts::TAU;

pub const PERIOD: usize = 720;
const WIDTH: usize = 2 * PERIOD;
const HEIGHT: usize = 136;
const COUNTS: [usize; 6] = [10, 6, 14, 9, 6, 3];
const MORPH_FRAMES: u8 = 16;
type Palette = [[u8; 3]; 6];
type Shape = Vec<[f32; PERIOD]>;

#[derive(PartialEq)]
struct Signature {
    id: String,
    turbo: bool,
    weights: [f32; 6],
}

#[derive(Clone, Default)]
struct Frame {
    lines: Shape,
    swell: f32,
}

struct Morph {
    from: Frame,
    to: Frame,
    frame: u8,
}

#[derive(Default)]
pub struct Wave {
    signature: Option<Signature>,
    palette: Palette,
    current: Frame,
    morph: Option<Morph>,
}

impl Wave {
    pub fn update(&mut self, profile: &Value, colors: [Color; 6], animate: bool) -> Option<Image> {
        let signature = signature(profile);
        let palette = colors.map(|c| [c.red(), c.green(), c.blue()]);
        let mut redraw = self.palette != palette;
        self.palette = palette;
        if self.signature.as_ref() != Some(&signature) {
            let to = Frame {
                lines: shape(&signature),
                swell: 0.0,
            };
            if animate && self.signature.is_some() {
                // Capture the visible curves even if the previous transition is unfinished.
                self.morph = Some(Morph {
                    from: self.current.clone(),
                    to,
                    frame: 0,
                });
            } else {
                self.current = to;
                self.morph = None;
                redraw = true;
            }
            self.signature = Some(signature);
        } else if !animate {
            if let Some(morph) = self.morph.take() {
                self.current = morph.to;
                redraw = true;
            }
        }
        redraw.then(|| self.image())
    }

    pub fn advance(&mut self) -> Option<Image> {
        let mut morph = self.morph.take()?;
        morph.frame += 1;
        if morph.frame == MORPH_FRAMES {
            self.current = morph.to;
        } else {
            let t = f32::from(morph.frame) / f32::from(MORPH_FRAMES);
            let mix = t * t * (3.0 - 2.0 * t);
            // Keep expansion separate from the curves so repeated clicks cannot compound it.
            let pulse = 4.0 * mix * (1.0 - mix);
            self.current.swell = if mix < 0.5 {
                morph.from.swell + (1.0 - morph.from.swell) * pulse
            } else {
                pulse
            };
            for ((line, from), to) in self
                .current
                .lines
                .iter_mut()
                .zip(&morph.from.lines)
                .zip(&morph.to.lines)
            {
                for x in 0..PERIOD {
                    line[x] = from[x] + (to[x] - from[x]) * mix;
                }
            }
            self.morph = Some(morph);
        }
        Some(self.image())
    }

    fn image(&self) -> Image {
        Image::from_rgba8_premultiplied(strip(&self.current, self.palette))
    }
}

// Stable band and strand order for profile geometry, animation and rasterization.
fn strands() -> impl Iterator<Item = (usize, f32, bool)> {
    COUNTS.into_iter().enumerate().flat_map(|(k, count)| {
        (0..count).map(move |n| {
            let j = n as f32 / (count - 1) as f32 - 0.5;
            (k, j, n == 0 || n + 1 == count)
        })
    })
}

fn blend_aa_column(
    pixels: &mut [Rgba8Pixel],
    ix: usize,
    fy: f32,
    [red, green, blue]: [u8; 3],
    base_alpha: f32,
    half_y: f32,
) {
    let r = f32::from(red);
    let g = f32::from(green);
    let b = f32::from(blue);
    let y_min = ((fy - half_y - 0.8).floor() as isize).max(0) as usize;
    let y_max = ((fy + half_y + 0.8).ceil() as isize).min(HEIGHT as isize - 1) as usize;
    for py in y_min..=y_max {
        let dist = (py as f32 - fy).abs();
        let cov = ((half_y + 0.65 - dist) / 1.15).clamp(0.0, 1.0);
        let alpha = cov * cov * (3.0 - 2.0 * cov) * base_alpha;
        if alpha <= 0.002 {
            continue;
        }
        let a = (alpha * 255.0).round().clamp(0.0, 255.0) as u16;
        if a == 0 {
            continue;
        }
        let p = &mut pixels[py * WIDTH + ix];
        let inv = 255 - a;
        // Premultiplied alpha composite for clean smooth edges without dark fringes.
        let sr = (r * alpha).round() as u16;
        let sg = (g * alpha).round() as u16;
        let sb = (b * alpha).round() as u16;
        p.r = (sr + (u16::from(p.r) * inv + 127) / 255).min(255) as u8;
        p.g = (sg + (u16::from(p.g) * inv + 127) / 255).min(255) as u8;
        p.b = (sb + (u16::from(p.b) * inv + 127) / 255).min(255) as u8;
        p.a = (a + (u16::from(p.a) * inv + 127) / 255).min(255) as u8;
    }
}

fn clamp_band(v: f32) -> f32 {
    if v < 14.0 {
        14.0 - 9.0 * ((14.0 - v) / 9.0).tanh()
    } else if v > 122.0 {
        122.0 + 9.0 * ((v - 122.0) / 9.0).tanh()
    } else {
        v
    }
}

fn shape(signature: &Signature) -> Shape {
    let weights = signature.weights;
    let cycles = if signature.turbo { 2.0 } else { 1.0 };
    let drive = 0.42 * weights[0] + 0.21 * weights[1] + 0.27 * weights[2] + 0.10 * weights[4];
    strands()
        .map(|(k, j, _)| {
            let energy = weights[k];
            let pair = [0usize, 1, 0, 1, 2, 2][k];
            let side = [-1.0f32, -1.0, 1.0, 1.0, -1.0, 1.0][k];
            let phase = [0.1f32, 2.52, 4.36][pair]
                + side * 0.29
                + energy * 0.58
                + (1.0 - drive) * weights[4] * 4.7;
            let amp = (22.0 + 15.0 * drive + 9.0 * energy) * [1.0, 0.9, 0.72][pair];
            let spread = 9.0 + energy * 5.0 + if pair == 0 { 3.5 } else { 0.0 };
            let twist = energy * 0.45 + (k as f32) * 0.12;
            let offset = 0.78 * j + 0.23 * energy + 0.35 * twist;
            std::array::from_fn(|px| {
                let u = px as f32 / PERIOD as f32;
                let pair = pair as f32;
                let env = 0.5 - 0.5 * (TAU * u).cos();
                let a =
                    cycles * TAU * u + phase + offset + 0.35 * (TAU * u + pair + drive * 3.0).sin();
                let spine = 68.0 + side * 5.0 + 7.0 * (TAU * u + drive * 4.0).sin();
                let fold = spread
                    * (2.0 * j + 0.26 * (energy - drive))
                    * (a + 0.7 * pair + side * 0.4 + twist).sin();
                let sweep = amp * (0.82 * a.sin() + 0.18 * (a * 2.0 + twist * 3.0 - 1.6 * j).sin());
                spine + (0.81 + 0.32 * env) * (sweep + fold)
            })
        })
        .collect()
}

fn strip(frame: &Frame, colors: Palette) -> SharedPixelBuffer<Rgba8Pixel> {
    let mut image = SharedPixelBuffer::<Rgba8Pixel>::new(WIDTH as u32, HEIGHT as u32);
    let pixels = image.make_mut_slice();
    for (strand, (k, j, edge)) in frame.lines.iter().zip(strands()) {
        let opacity = if edge { 0.88 } else { 0.30 + 0.34 * (j + 0.5) };
        let thick = if edge { 1.45 } else { 1.05 };
        let ys = strand.map(|y| clamp_band(y + frame.swell * (0.25 * (y - 68.0) + 16.0 * j)));
        for px in 0..PERIOD {
            // Derive the stroke width from the current curve, including across the seam.
            let dy = (ys[(px + 1) % PERIOD] - ys[(px + PERIOD - 1) % PERIOD]) * 0.5;
            let half_y = (thick * 0.5) * (1.0 + dy * dy).sqrt().min(2.4);
            blend_aa_column(pixels, px, ys[px], colors[k], opacity, half_y);
        }
    }

    for line in pixels.as_chunks_mut::<WIDTH>().0 {
        line.copy_within(0..WIDTH - PERIOD, PERIOD);
    }
    image
}

fn signature(profile: &Value) -> Signature {
    let fraction =
        |v: &Value, max: f64| (v.as_f64().unwrap_or_default() / max).clamp(0., 1.) as f32;
    let mean = |key: &str, max: f64| {
        profile["fan"][key]
            .as_array()
            .map(|a| {
                a.iter().map(|v| fraction(&v["speed"], max)).sum::<f32>() / (a.len().max(1) as f32)
            })
            .unwrap_or_default()
    };
    let limits = &profile["odmPowerLimits"];
    let tdp = limits.get("tdpValues").unwrap_or(limits);
    let weights = [
        fraction(&tdp[0], 120.),
        fraction(&profile["nvidiaDynamicBoostW"], 30.),
        (mean("tableCPU", 100.) + mean("tableGPU", 100.)) * 0.5,
        (mean("tableWaterCoolerFan", 100.) + mean("tablePump", 3.)) * 0.5,
        f32::from(profile["cpu"]["energyPerformancePreference"] == "performance"),
        fraction(&profile["display"]["brightness"], 100.),
    ];
    Signature {
        id: profile["id"].as_str().unwrap_or_default().into(),
        turbo: profile["cpu"]["governor"] == "performance",
        weights,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn exact_wrap_for_every_scanline() {
        let palette = [
            [102, 238, 209],
            [194, 172, 255],
            [184, 235, 131],
            [144, 204, 255],
            [255, 195, 112],
            [255, 151, 197],
        ];
        let mut presets = Vec::new();
        for turbo in [false, true] {
            let lines = shape(&Signature {
                id: String::new(),
                turbo,
                weights: [0.5; 6],
            });
            assert_eq!(lines.len(), 48);
            let mut frame = Frame { lines, swell: 0.0 };
            for swell in [0.0, 1.0] {
                frame.swell = swell;
                let image = strip(&frame, palette);
                for row in image.as_slice().as_chunks::<WIDTH>().0 {
                    assert_eq!(&row[..PERIOD], &row[PERIOD..]);
                }
                presets.push(image);
            }
        }
        assert_ne!(presets[0].as_bytes(), presets[1].as_bytes());
        assert_ne!(presets[0].as_bytes(), presets[2].as_bytes());
    }

    #[test]
    fn interrupted_morph_keeps_each_strand_and_settles_on_latest_profile() {
        let colors = [Color::from_rgb_u8(102, 238, 209); 6];
        let quiet = json!({"id":"quiet","odmPowerLimits":[20]});
        let turbo = json!({"id":"turbo","cpu":{"governor":"performance"}});
        let office = json!({"id":"office","odmPowerLimits":{"tdpValues":[60]}});
        assert_eq!(signature(&office).weights[0], 0.5);

        let mut wave = Wave::default();
        assert!(wave.update(&quiet, colors, true).is_some());
        let start = wave.current.lines.clone();
        assert!(wave.update(&turbo, colors, true).is_none());
        for _ in 0..MORPH_FRAMES / 2 {
            assert!(wave.advance().is_some());
        }
        let target = shape(&signature(&turbo));
        assert_eq!(wave.current.swell, 1.0);
        for ((line, a), b) in wave.current.lines.iter().zip(&start).zip(&target) {
            for x in 0..PERIOD {
                assert!((line[x] - (a[x] + b[x]) * 0.5).abs() < 0.0001);
            }
        }

        let midway = wave.current.clone();
        assert!(wave.update(&office, colors, true).is_none());
        assert_eq!(wave.current.lines, midway.lines);
        assert_eq!(wave.current.swell, midway.swell);
        for _ in 0..MORPH_FRAMES {
            // Periodic telemetry must not restart the transition.
            assert!(wave.update(&office, colors, true).is_none());
            assert!(wave.advance().is_some());
            assert!((0.0..=1.0).contains(&wave.current.swell));
        }
        assert_eq!(wave.current.lines, shape(&signature(&office)));
        assert_eq!(wave.current.swell, 0.0);
        assert!(wave.advance().is_none());
    }
}
