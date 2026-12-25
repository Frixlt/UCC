// SPDX-License-Identifier: GPL-3.0-or-later
use crate::model::*;
use slint::{Model, ModelRc, SharedString};
use ucc_ui::CurveKnot;

pub(super) fn curve_hit(
    knots: ModelRc<CurveKnot>,
    pump: bool,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
) -> i32 {
    let mut prev = 138. / 140.;
    let mut edge = 0;
    let mut best = (f32::INFINITY, 0);
    for (i, k) in knots.iter().enumerate() {
        let dx = ((k.x - x) * width).abs();
        let dy = ((k.y - y) * height).abs();
        if dx <= 10. && dy <= 10. && dx + dy < best.0 {
            best = (dx + dy, i as i32 + 1);
        } else if pump && dx <= 7. && y > k.y && y < prev {
            edge = -(i as i32 + 1);
        }
        prev = k.y;
    }
    if best.1 != 0 {
        best.1
    } else {
        edge
    }
}

fn point_segment_dist(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let dx = bx - ax;
    let dy = by - ay;
    let len_sq = dx * dx + dy * dy;
    let t = if len_sq <= f32::EPSILON {
        0.0
    } else {
        (((px - ax) * dx + (py - ay) * dy) / len_sq).clamp(0.0, 1.0)
    };
    let cx = ax + t * dx;
    let cy = ay + t * dy;
    (px - cx).hypot(py - cy)
}

pub(crate) fn curve_line_hit(
    knots: ModelRc<CurveKnot>,
    pump: bool,
    step_edge: bool,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
) -> bool {
    let count = knots.row_count();
    if count == 0 || width <= 0.0 || height <= 0.0 {
        return false;
    }
    if curve_hit(knots.clone(), pump, x, y, width, height) != 0 {
        return false;
    }
    let temp = (20.0 + 80.0 * x.clamp(0.0, 1.0)).round() as i32;
    if knots
        .iter()
        .any(|k| (20.0 + 80.0 * k.x).round() as i32 == temp)
    {
        return false;
    }
    let px = x * width;
    let py = y * height;
    let mut best = f32::INFINITY;
    if pump {
        let mut cur_x = 0.0f32;
        let mut cur_y = (138.0 / 140.0) * height;
        for k in knots.iter() {
            let kx = k.x * width;
            let ky = k.y * height;
            best = best.min(point_segment_dist(px, py, cur_x, cur_y, kx, cur_y));
            if (ky - cur_y).abs() > 0.1 {
                best = best.min(point_segment_dist(px, py, kx, cur_y, kx, ky));
            }
            cur_x = kx;
            cur_y = ky;
        }
        best = best.min(point_segment_dist(px, py, cur_x, cur_y, width, cur_y));
    } else {
        if let Some(first) = knots.row_data(0) {
            let (x0, y0) = (first.x * width, first.y * height);
            if x0 > 0.0 {
                best = best.min(point_segment_dist(px, py, 0.0, y0, x0, y0));
            }
        }
        for i in 0..count.saturating_sub(1) {
            let Some(k0) = knots.row_data(i) else {
                continue;
            };
            let Some(k1) = knots.row_data(i + 1) else {
                continue;
            };
            let (x0, y0) = (k0.x * width, k0.y * height);
            let (x1, y1) = (k1.x * width, k1.y * height);
            if step_edge && (k0.y - 138.0 / 140.0).abs() < 0.002 && k1.y < 137.0 / 140.0 {
                best = best
                    .min(point_segment_dist(px, py, x0, y0, x1, y0))
                    .min(point_segment_dist(px, py, x1, y0, x1, y1));
            } else {
                best = best.min(point_segment_dist(px, py, x0, y0, x1, y1));
            }
        }
        if let Some(last) = knots.row_data(count - 1) {
            let (x_last, y_last) = (last.x * width, last.y * height);
            if x_last < width {
                best = best.min(point_segment_dist(px, py, x_last, y_last, width, y_last));
            }
        }
    }
    best <= 12.0
}

pub(super) fn curve_readout(
    knots: ModelRc<CurveKnot>,
    pump: bool,
    water: bool,
    min_speed: i32,
    off_ok: bool,
    x: f32,
) -> SharedString {
    let temp = (20. + 80. * x).round() as i32;
    let mut last = (20, 0.);
    for knot in knots.iter() {
        let t = (20. + 80. * knot.x).round() as i32;
        let level = ((138. - knot.y * 140.) / 134.).clamp(0., 1.);
        if temp < t {
            if !pump && t > last.0 {
                last.1 += (level - last.1) * (temp - last.0) as f32 / (t - last.0) as f32;
            }
            break;
        }
        last = (t, level);
    }
    let val = if pump {
        ["Off", "7 V", "8 V", "11 V"][(last.1 * 3.).round() as usize].to_string()
    } else {
        let requested = (last.1 * 100.).round() as u8;
        let target = hw_fan_floor(
            temp,
            requested,
            water,
            min_speed.clamp(0, 100) as u8,
            off_ok,
        );
        if requested != target {
            format!("{requested}% → {target}%")
        } else {
            format!("{target}%")
        }
    };
    format!("{temp} °C · {val}").into()
}

pub(crate) fn fan_curve_path(points: &[(i32, u8)], channel: usize, min_speed: u8) -> String {
    if channel == 3 {
        return stepped_pump_path(points);
    }
    let mut p = String::new();
    let mut prev_y: Option<u8> = None;
    let mut prev_ax = 0.0f32;
    let mut prev_ay = 138.0f32;
    for (i, (x, y)) in points.iter().enumerate() {
        let tx = ((*x as f32) - 20.0) / 80.0;
        let ax = (tx * 800.0).clamp(0.0, 800.0);
        let ay = (138.0 - 134.0 * (*y as f32) / 100.0).clamp(2.0, 138.0);
        if i == 0 {
            if ax > 0.0 {
                p.push_str(&format!("M0.0 {ay:.1}L{ax:.1} {ay:.1}"));
            } else {
                p.push_str(&format!("M{ax:.1} {ay:.1}"));
            }
        } else {
            if channel < 2 && min_speed > 0 && prev_y == Some(0) && *y > 0 {
                p.push_str(&format!("L{ax:.1} {prev_ay:.1}"));
            }
            p.push_str(&format!("L{ax:.1} {ay:.1}"));
        }
        prev_y = Some(*y);
        prev_ax = ax;
        prev_ay = ay;
    }
    if !points.is_empty() && prev_ax < 800.0 {
        p.push_str(&format!("L800.0 {prev_ay:.1}"));
    }
    p
}

pub fn stepped_pump_path(points: &[(i32, u8)]) -> String {
    if points.is_empty() {
        return String::new();
    }
    let mut path = String::from("M0.0 138.0");
    let mut prev_y = 138.0f32;
    for &(t, lvl) in points {
        let x = (((t as f32) - 20.0) * 10.0).clamp(0.0, 800.0);
        let y = (138.0 - 134.0 * (f32::from(lvl.min(3)) / 3.0)).clamp(2.0, 138.0);
        path.push_str(&format!("H{x:.1}"));
        if (y - prev_y).abs() > 0.1 {
            path.push_str(&format!("V{y:.1}"));
            prev_y = y;
        }
    }
    path.push_str("H800.0");
    path
}

pub(crate) fn builtin_preset_curves(name: &str) -> ([u8; 17], [u8; 17], [u8; 17]) {
    match name.trim_end_matches(" [Built-in]") {
        "Silent" => (
            [0, 0, 0, 0, 0, 0, 0, 0, 0, 25, 28, 40, 80, 80, 100, 100, 100],
            [
                0, 0, 0, 0, 0, 0, 0, 0, 25, 25, 34, 46, 80, 80, 100, 100, 100,
            ],
            [0, 0, 0, 0, 0, 0, 0, 0, 5, 22, 31, 43, 80, 80, 100, 100, 100],
        ),
        "Quiet" => (
            [
                0, 0, 0, 0, 0, 0, 0, 0, 25, 25, 33, 46, 80, 80, 100, 100, 100,
            ],
            [
                0, 0, 0, 0, 0, 0, 0, 25, 25, 26, 35, 46, 80, 80, 100, 100, 100,
            ],
            [
                0, 0, 0, 0, 0, 0, 0, 10, 20, 25, 34, 46, 80, 80, 100, 100, 100,
            ],
        ),
        "Balanced" => (
            [
                0, 0, 0, 0, 0, 0, 25, 25, 31, 38, 50, 55, 80, 80, 100, 100, 100,
            ],
            [
                0, 0, 0, 0, 0, 0, 25, 25, 31, 38, 50, 55, 80, 80, 100, 100, 100,
            ],
            [
                0, 0, 0, 0, 0, 0, 17, 25, 31, 38, 50, 55, 80, 80, 100, 100, 100,
            ],
        ),
        "Cool" => (
            [
                0, 0, 0, 0, 0, 25, 25, 29, 35, 43, 50, 58, 80, 85, 100, 100, 100,
            ],
            [
                0, 0, 0, 0, 25, 26, 31, 36, 41, 46, 52, 62, 80, 80, 100, 100, 100,
            ],
            [
                0, 0, 0, 0, 4, 23, 28, 33, 38, 45, 51, 60, 80, 82, 100, 100, 100,
            ],
        ),
        _ => (
            [
                25, 25, 25, 25, 26, 30, 40, 40, 45, 50, 55, 60, 80, 85, 100, 100, 100,
            ],
            [
                25, 25, 25, 25, 30, 35, 40, 45, 50, 60, 65, 70, 80, 85, 100, 100, 100,
            ],
            [
                23, 23, 23, 24, 28, 33, 40, 43, 48, 55, 60, 65, 80, 85, 100, 100, 100,
            ],
        ),
    }
}

pub(super) fn mini_curve_path(values: &[u8; 17]) -> String {
    values
        .iter()
        .enumerate()
        .map(|(n, &v)| {
            format!(
                "{}{} {}",
                if n == 0 { 'M' } else { 'L' },
                n * 10,
                100 - i32::from(v)
            )
        })
        .collect()
}
