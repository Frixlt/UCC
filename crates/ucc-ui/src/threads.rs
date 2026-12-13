// SPDX-License-Identifier: GPL-3.0-or-later
//! 48-strand profile signature wave matching Phase A HTML geometry and theme colors.
use slint::{Color, Image, Rgba8Pixel, SharedPixelBuffer};
use std::f32::consts::TAU;

pub const PERIOD: usize = 720;
const WIDTH: usize = PERIOD + 660;
const HEIGHT: usize = 136;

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

#[allow(clippy::too_many_arguments)]
fn eval_strand_y(
    u: f32,
    cycles: f32,
    phase: f32,
    offset: f32,
    pair: f32,
    side: f32,
    drive: f32,
    energy: f32,
    amp: f32,
    spread: f32,
    twist: f32,
    j: f32,
) -> f32 {
    let env = 0.5 - 0.5 * (TAU * u).cos();
    let a = cycles * TAU * u + phase + offset + 0.35 * (TAU * u + pair + drive * 3.0).sin();
    let spine = 68.0 + side * 5.0 + 7.0 * (TAU * u + drive * 4.0).sin();
    let fold =
        spread * (2.0 * j + 0.26 * (energy - drive)) * (a + 0.7 * pair + side * 0.4 + twist).sin();
    let sweep = amp * (0.82 * a.sin() + 0.18 * (a * 2.0 + twist * 3.0 - 1.6 * j).sin());
    clamp_band(spine + (0.4 + 0.6 * env) * (sweep + fold))
}

fn strip(turbo: bool, weights: [f32; 6], colors: [[u8; 3]; 6]) -> SharedPixelBuffer<Rgba8Pixel> {
    let mut image = SharedPixelBuffer::<Rgba8Pixel>::new(WIDTH as u32, HEIGHT as u32);
    let pixels = image.make_mut_slice();
    let drive = 0.42 * weights[0] + 0.21 * weights[1] + 0.27 * weights[2] + 0.10 * weights[4];
    let counts = [10usize, 6, 14, 9, 6, 3];

    for (k, &count) in counts.iter().enumerate() {
        let energy = weights[k];
        let pair = [0usize, 1, 0, 1, 2, 2][k];
        let side = [-1.0f32, -1.0, 1.0, 1.0, -1.0, 1.0][k];
        let phase = [0.1f32, 2.52, 4.36][pair]
            + side * 0.29
            + energy * 0.58
            + (1.0 - drive) * weights[4] * 4.7;
        let cycles = if turbo { 2.0 } else { 1.0 };
        let amp = (11.0 + 18.0 * drive + 10.0 * energy) * [1.0, 0.9, 0.72][pair];
        let spread = 7.0 + energy * 5.0 + if pair == 0 { 3.5 } else { 0.0 };
        let twist = energy * 0.45 + (k as f32) * 0.12;
        let rgb = colors[k];

        for n in 0..count {
            let t = if count > 1 {
                n as f32 / (count - 1) as f32
            } else {
                0.5
            };
            let j = t - 0.5;
            let offset = 0.78 * j + 0.23 * energy + 0.35 * twist;
            let edge = n == 0 || n + 1 == count;
            let opacity = if edge { 0.88 } else { 0.30 + 0.34 * t };
            let thick = if edge { 1.45 } else { 1.05 };

            for px in 0..PERIOD {
                let u = px as f32 / PERIOD as f32;
                let du = 0.5 / PERIOD as f32;
                let fy = eval_strand_y(
                    u,
                    cycles,
                    phase,
                    offset,
                    pair as f32,
                    side,
                    drive,
                    energy,
                    amp,
                    spread,
                    twist,
                    j,
                );
                let y_prev = eval_strand_y(
                    u - du,
                    cycles,
                    phase,
                    offset,
                    pair as f32,
                    side,
                    drive,
                    energy,
                    amp,
                    spread,
                    twist,
                    j,
                );
                let y_next = eval_strand_y(
                    u + du,
                    cycles,
                    phase,
                    offset,
                    pair as f32,
                    side,
                    drive,
                    energy,
                    amp,
                    spread,
                    twist,
                    j,
                );
                let dy = y_next - y_prev;
                let half_y = (thick * 0.5) * (1.0 + dy * dy).sqrt().min(2.4);
                blend_aa_column(pixels, px, fy, rgb, opacity, half_y);
            }
        }
    }

    for line in pixels.as_chunks_mut::<WIDTH>().0 {
        line.copy_within(0..WIDTH - PERIOD, PERIOD);
    }
    image
}

pub fn image(profile: &serde_json::Value, colors: [Color; 6]) -> Image {
    let fraction = |v: &serde_json::Value, max: f64| {
        (v.as_f64().unwrap_or_default() / max).clamp(0., 1.) as f32
    };
    let mean = |key: &str, max: f64| {
        profile["fan"][key]
            .as_array()
            .map(|a| {
                a.iter().map(|v| fraction(&v["speed"], max)).sum::<f32>() / (a.len().max(1) as f32)
            })
            .unwrap_or_default()
    };
    let weights = [
        fraction(&profile["odmPowerLimits"][0], 120.),
        fraction(&profile["nvidiaDynamicBoostW"], 30.),
        (mean("tableCPU", 100.) + mean("tableGPU", 100.)) * 0.5,
        (mean("tableWaterCoolerFan", 100.) + mean("tablePump", 3.)) * 0.5,
        f32::from(profile["cpu"]["energyPerformancePreference"] == "performance"),
        fraction(&profile["display"]["brightness"], 100.),
    ];
    let palette = colors.map(|c| [c.red(), c.green(), c.blue()]);
    Image::from_rgba8_premultiplied(strip(
        profile["cpu"]["governor"] == "performance",
        weights,
        palette,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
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
        for preset in [false, true] {
            let image = strip(preset, [0.5; 6], palette);
            for row in image.as_slice().as_chunks::<WIDTH>().0 {
                assert_eq!(&row[..WIDTH - PERIOD], &row[PERIOD..]);
            }
        }
        assert_ne!(
            strip(false, [0.; 6], palette).as_bytes(),
            strip(true, [1.; 6], palette).as_bytes()
        );
    }
}
