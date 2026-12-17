// SPDX-License-Identifier: GPL-3.0-or-later
//! Display-only projection in temperature/duty space. One step is one cooling poll.
use crate::model::hw_fan_floor;
use std::{collections::VecDeque, fmt::Write};

pub type Point = (f32, f32);

pub fn target(
    points: &[(i32, u8)],
    temp: f32,
    water: bool,
    min_speed: u8,
    off_available: bool,
) -> f32 {
    let Some(&(mut t, mut duty)) = points.first() else {
        return 0.;
    };
    let mut level = f32::from(duty);
    for &(next, speed) in &points[1..] {
        if temp < next as f32 {
            // The air fan's off-to-on edge is vertical in the curve editor.
            if (water || min_speed == 0 || duty != 0) && next > t {
                let fraction = ((temp - t as f32) / (next - t) as f32).clamp(0., 1.);
                level += (f32::from(speed) - level) * fraction;
            }
            break;
        }
        (t, duty) = (next, speed);
        level = f32::from(speed);
    }
    if water {
        level
    } else {
        level.max(f32::from(hw_fan_floor(
            temp.floor() as i32,
            if level > 0. { min_speed } else { 0 },
            false,
            min_speed,
            off_available,
        )))
    }
}

// Least-squares slope over the last six valid polls. Limit short sensor spikes.
fn trend(history: &VecDeque<(i32, f32)>) -> f32 {
    let n = history.len().min(6);
    if n < 2 {
        return 0.;
    }
    let center = (n - 1) as f32 / 2.;
    let mut cov = 0.;
    let mut var = 0.;
    for (i, &(temp, _)) in history.iter().rev().take(n).enumerate() {
        let dt = center - i as f32;
        cov += dt * temp as f32;
        var += dt * dt;
    }
    (cov / var).clamp(-3., 3.)
}

pub fn project(
    points: &[(i32, u8)],
    water: bool,
    min_speed: u8,
    off_available: bool,
    history: &VecDeque<(i32, f32)>,
    start: Point,
) -> Vec<Point> {
    let (mut temp, mut duty) = start;
    let mut path = vec![start];
    let mut slope = trend(history);
    let mut gap = target(points, temp, water, min_speed, off_available) - duty;
    for _ in 0..16 {
        if gap.abs() <= 0.5 {
            break;
        }
        let next = (temp + slope).clamp(20., 100.);
        let goal = target(points, next, water, min_speed, off_available);
        // Use the same response weight as the historical EWMA. Let the temperature
        // trend decay instead of extrapolating a short ramp across the whole plot.
        if (goal - duty) * gap <= 0. {
            // The moving curve reached the projected speed before the next poll.
            let (mut lo, mut hi) = (temp, next);
            for _ in 0..10 {
                let mid = (lo + hi) * 0.5;
                if (target(points, mid, water, min_speed, off_available) - duty) * gap > 0. {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            temp = hi;
            break;
        }
        temp = next;
        slope *= 0.78;
        duty += crate::model::FAN_ALPHA * (goal - duty);
        gap = goal - duty;
        path.push((temp, duty));
    }
    path.push((temp, target(points, temp, water, min_speed, off_available)));
    path
}

// Space the dashes by distance along the entire polyline, including short steps.
pub fn dashed_path(samples: &[Point]) -> String {
    let mut path = String::new();
    let mut distance = 0.0;
    let mut dash = 0.0;
    for pair in samples.windows(2) {
        let (t, y) = pair[0];
        let dx = (pair[1].0 - t) * 10.;
        let dy = (y - pair[1].1) * 1.34;
        let len = dx.hypot(dy * 2.);
        if len < 0.001 {
            continue;
        }
        while dash < distance + len {
            let from = ((dash - distance) / len).max(0.);
            let to = ((dash + 4. - distance) / len).min(1.);
            let x = (t - 20.) * 10.;
            let y = 138. - y * 1.34;
            let _ = write!(
                path,
                "M{:.2} {:.2}L{:.2} {:.2}",
                x + from * dx,
                y + from * dy,
                x + to * dx,
                y + to * dy
            );
            if to >= 1. {
                break;
            }
            dash += 7.;
        }
        distance += len;
        if dash + 4. <= distance {
            dash += 7.;
        }
    }
    path
}
