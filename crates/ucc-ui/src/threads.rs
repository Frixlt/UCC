// SPDX-License-Identifier: GPL-3.0-or-later
//! 48-strand profile signature wave matching Phase A HTML geometry and theme colors.
use slint::{Color, Image, Rgba8Pixel, SharedPixelBuffer};
use std::f32::consts::{PI, TAU};

pub const PERIOD: usize = 720;
const WIDTH: usize = PERIOD + 660;
const HEIGHT: usize = 136;

#[allow(clippy::too_many_arguments)]
fn draw_segment(
    pixels: &mut [Rgba8Pixel],
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    [red, green, blue]: [u8; 3],
    base_alpha: f32,
    thick: f32,
) {
    let steps = (x1 - x0).abs().max((y1 - y0).abs()).ceil().max(1.0) as i32;
    let r = u16::from(red);
    let g = u16::from(green);
    let b = u16::from(blue);
    let half = thick * 0.5;
    for s in 0..=steps {
        let u = s as f32 / steps as f32;
        let fx = x0 + (x1 - x0) * u;
        let fy = y0 + (y1 - y0) * u;
        let ix = (fx.round() as i32).rem_euclid(PERIOD as i32) as usize;
        let y_min = ((fy - half - 0.5).floor() as isize).max(0) as usize;
        let y_max = ((fy + half + 0.5).ceil() as isize).min(HEIGHT as isize - 1) as usize;
        for py in y_min..=y_max {
            let dist = (py as f32 - fy).abs();
            let cov = (half + 0.5 - dist).clamp(0.0, 1.0);
            if cov <= 0.0 {
                continue;
            }
            let a = (cov * base_alpha * 255.0).round().clamp(0.0, 255.0) as u16;
            if a == 0 {
                continue;
            }
            let p = &mut pixels[py * WIDTH + ix];
            let inv = 255 - a;
            p.r = ((r * a + u16::from(p.r) * inv + 127) / 255) as u8;
            p.g = ((g * a + u16::from(p.g) * inv + 127) / 255) as u8;
            p.b = ((b * a + u16::from(p.b) * inv + 127) / 255) as u8;
            p.a = (a + (u16::from(p.a) * inv + 127) / 255).min(255) as u8;
        }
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

fn strip(turbo: bool, weights: [f32; 6], colors: [[u8; 3]; 6]) -> SharedPixelBuffer<Rgba8Pixel> {
    let mut image = SharedPixelBuffer::<Rgba8Pixel>::new(WIDTH as u32, HEIGHT as u32);
    let pixels = image.make_mut_slice();
    let drive = 0.42 * weights[0] + 0.21 * weights[1] + 0.27 * weights[2] + 0.10 * weights[4];
    let counts = [10usize, 6, 14, 9, 6, 3];
    let samples = 96usize;
    let dx = PERIOD as f32 / samples as f32;

    for (k, &count) in counts.iter().enumerate() {
        let energy = weights[k];
        let pair = [0usize, 1, 0, 1, 2, 2][k];
        let side = [-1.0f32, -1.0, 1.0, 1.0, -1.0, 1.0][k];
        let phase = [0.1f32, 2.52, 4.36][pair]
            + side * 0.29
            + energy * 0.58
            + (1.0 - drive) * weights[4] * 4.7;
        let cycles = if turbo { 2.0 } else { 1.0 } + (energy * 0.2).round() * 0.0;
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
            let opacity = if edge { 0.92 } else { 0.36 + 0.38 * t };
            let thick = if edge { 1.35 } else { 0.95 };

            let mut prev_x = 0.0f32;
            let mut prev_y = 68.0f32;
            for step in 0..=samples {
                let u = step as f32 / samples as f32;
                let env = (PI * u).sin();
                let a = cycles * TAU * u
                    + phase
                    + offset
                    + 0.35 * (TAU * u + pair as f32 + drive * 3.0).sin();
                let spine = 68.0 + side * 5.0 + 7.0 * (TAU * u + drive * 4.0).sin();
                let fold = spread
                    * (2.0 * j + 0.26 * (energy - drive))
                    * (a + 0.7 * pair as f32 + side * 0.4 + twist).sin();
                let sweep = amp * (0.82 * a.sin() + 0.18 * (a * 2.0 + twist * 3.0 - 1.6 * j).sin());
                let y = clamp_band(spine + (0.4 + 0.6 * env) * (sweep + fold));
                let x = step as f32 * dx;
                if step > 0 {
                    draw_segment(pixels, prev_x, prev_y, x, y, rgb, opacity, thick);
                }
                prev_x = x;
                prev_y = y;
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
