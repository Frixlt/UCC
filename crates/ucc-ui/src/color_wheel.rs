// SPDX-License-Identifier: GPL-3.0-or-later
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

const SIZE: u32 = 168;
const RADIUS: f32 = 80.0;

pub fn rgb_to_hsv(r: u8, g: u8, b: u8) -> (f32, f32, f32) {
    let rf = f32::from(r) / 255.0;
    let gf = f32::from(g) / 255.0;
    let bf = f32::from(b) / 255.0;
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let delta = max - min;
    let hue = if delta <= 1e-6 {
        0.0
    } else if (max - rf).abs() <= 1e-6 {
        60.0 * (((gf - bf) / delta).rem_euclid(6.0))
    } else if (max - gf).abs() <= 1e-6 {
        60.0 * ((bf - rf) / delta + 2.0)
    } else {
        60.0 * ((rf - gf) / delta + 4.0)
    };
    let sat = if max <= 1e-6 { 0.0 } else { delta / max };
    (hue, sat, max)
}

pub fn hsv_to_rgb(h: f32, s: f32, v: f32) -> [u8; 3] {
    let h = h.rem_euclid(360.0);
    let s = s.clamp(0.0, 1.0);
    let v = v.clamp(0.0, 1.0);
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0).rem_euclid(2.0) - 1.0).abs());
    let m = v - c;
    let (r1, g1, b1) = match (h / 60.0) as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    [
        ((r1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((g1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((b1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
    ]
}

pub fn wheel_image(val: f32) -> Image {
    let val = val.clamp(0.15, 1.0);
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(SIZE, SIZE);
    let center = (SIZE as f32 - 1.0) * 0.5;
    let pixels = buffer.make_mut_slice();
    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let dist = dx.hypot(dy);
            let dst = &mut pixels[(y * SIZE + x) as usize];
            if dist > RADIUS + 1.0 {
                *dst = Rgba8Pixel::new(0, 0, 0, 0);
                continue;
            }
            let sat = (dist / RADIUS).min(1.0);
            let hue = dy.atan2(dx).to_degrees().rem_euclid(360.0);
            let [r, g, b] = hsv_to_rgb(hue, sat, val);
            let alpha = ((RADIUS + 1.0 - dist).clamp(0.0, 1.5) / 1.5 * 255.0)
                .round()
                .clamp(0.0, 255.0) as u8;
            *dst = Rgba8Pixel::new(r, g, b, alpha);
        }
    }
    Image::from_rgba8(buffer)
}

pub fn pick_at(nx: f32, ny: f32, val: f32) -> Option<[u8; 3]> {
    if !nx.is_finite() || !ny.is_finite() || !val.is_finite() {
        return None;
    }
    let frac = RADIUS / (SIZE as f32 * 0.5);
    let dx = (nx - 0.5) * 2.0 / frac;
    let dy = (ny - 0.5) * 2.0 / frac;
    let sat = dx.hypot(dy).clamp(0.0, 1.0);
    let hue = dy.atan2(dx).to_degrees().rem_euclid(360.0);
    Some(hsv_to_rgb(hue, sat, val.clamp(0.05, 1.0)))
}

pub fn marker_pos(r: u8, g: u8, b: u8) -> (f32, f32) {
    let (h, s, _) = rgb_to_hsv(r, g, b);
    let rad = h.to_radians();
    let frac = RADIUS / SIZE as f32;
    (
        (0.5 + s * frac * rad.cos()).clamp(0.0, 1.0),
        (0.5 + s * frac * rad.sin()).clamp(0.0, 1.0),
    )
}

pub fn sv_square_image(hue: f32) -> Image {
    const W: u32 = 128;
    const H: u32 = 80;
    let hue = hue.rem_euclid(360.0);
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(W, H);
    let pixels = buffer.make_mut_slice();
    for y in 0..H {
        let val = 1.0 - (y as f32 / (H - 1) as f32);
        for x in 0..W {
            let sat = x as f32 / (W - 1) as f32;
            let [r, g, b] = hsv_to_rgb(hue, sat, val);
            pixels[(y * W + x) as usize] = Rgba8Pixel::new(r, g, b, 255);
        }
    }
    Image::from_rgba8(buffer)
}

pub fn hue_bar_image() -> Image {
    const W: u32 = 180;
    const H: u32 = 8;
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(W, H);
    let pixels = buffer.make_mut_slice();
    for x in 0..W {
        let hue = (x as f32 / (W - 1) as f32) * 360.0;
        let [r, g, b] = hsv_to_rgb(hue, 1.0, 1.0);
        for y in 0..H {
            pixels[(y * W + x) as usize] = Rgba8Pixel::new(r, g, b, 255);
        }
    }
    Image::from_rgba8(buffer)
}

pub fn pick_sv(nx: f32, ny: f32, hue: f32) -> Option<[u8; 3]> {
    if !nx.is_finite() || !ny.is_finite() || !hue.is_finite() {
        return None;
    }
    let sat = nx.clamp(0.0, 1.0);
    let val = (1.0 - ny).clamp(0.0, 1.0);
    Some(hsv_to_rgb(hue.rem_euclid(360.0), sat, val))
}

pub fn pick_hue(nx: f32, sat: f32, val: f32) -> Option<(f32, [u8; 3])> {
    if !nx.is_finite() || !sat.is_finite() || !val.is_finite() {
        return None;
    }
    let hue = nx.clamp(0.0, 1.0) * 360.0;
    Some((
        hue,
        hsv_to_rgb(hue, sat.clamp(0.0, 1.0), val.clamp(0.0, 1.0)),
    ))
}
