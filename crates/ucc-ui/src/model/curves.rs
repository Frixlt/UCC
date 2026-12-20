// SPDX-License-Identifier: GPL-3.0-or-later
use super::Vm;
use ucc_core::{FanProfile, ThermalSafetyPolicy};

/// Maximum control points for EC-managed CPU/GPU fan curves (RamFan 1.5 limit).
pub const MAX_EC_CURVE_POINTS: usize = 16;
/// Maximum control points for BLE watercooler curves (LCT22002 fan & pump).
pub const MAX_WATERCOOLER_CURVE_POINTS: usize = 64;
/// Minimum allowed temperature on curve editors (°C).
pub const CURVE_TEMP_MIN: i32 = 0;
/// Maximum allowed temperature on curve editors (°C).
pub const CURVE_TEMP_MAX: i32 = 115;

/// Returns the maximum allowed point count for the given curve channel:
/// `0`/`1` = CPU/GPU EC fans (`16`), `2`/`3` = BLE watercooler fan/pump (`64`).
pub const fn max_curve_points_for_channel(channel: usize) -> usize {
    if channel >= 2 {
        MAX_WATERCOOLER_CURVE_POINTS
    } else {
        MAX_EC_CURVE_POINTS
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CurvePointOp {
    Add { temp: i32, speed: u8 },
    Delete { index: usize, temp: i32, speed: u8 },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CurvePointPrompt {
    pub op: CurvePointOp,
    pub anchor_x: f32,
    pub anchor_y: f32,
}

impl Vm {
    pub fn points(&self) -> Vec<(i32, u8)> {
        let Some(f) = &self.draft.fans else {
            return vec![];
        };
        match self.channel {
            3 => return f.table_pump.iter().map(|p| (p.temp, p.speed)).collect(),
            0 => &f.table_cpu,
            1 => &f.table_gpu,
            _ => &f.table_water_cooler_fan,
        }
        .iter()
        .map(|p| (p.temp, p.speed))
        .collect()
    }

    pub fn edit_curve(&mut self, index: i32, horizontal: bool, x: f32, y: f32) {
        let Ok(idx) = usize::try_from(index) else {
            return;
        };
        if !self.online || self.route.0 != 2 || !x.is_finite() || !y.is_finite() {
            return;
        }
        self.curve_prompt = None;
        let Some((_, old)) = self.points().get(idx).copied() else {
            return;
        };
        self.curve_selected = Some(idx);
        if horizontal {
            if self.channel != 3 {
                return;
            }
            let Some(mut fan) = self.draft.fans.clone() else {
                return;
            };
            let curve = &mut fan.table_pump;
            let min = idx
                .checked_sub(1)
                .map_or(20, |i| curve[i].temp.saturating_add(1).max(20));
            let max = curve
                .get(idx + 1)
                .map_or(100, |p| p.temp.saturating_sub(1).min(100));
            if min > max {
                return;
            }
            let temp = (20. + 80. * x.clamp(0., 1.)).round() as i32;
            curve[idx].temp = temp.clamp(min, max);
            if ucc_core::PumpPoint::validate_slice(curve).is_ok() {
                self.commit_curve(fan);
            }
        } else {
            let min_s = self.fans_min_speed();
            let off_ok = self.fans_off_available();
            let level = if self.channel == 3 {
                (y.clamp(0., 1.) * 3.).round() as u8
            } else if self.ctrl_held {
                let raw = y.clamp(0., 1.) * 100.0;
                if raw > f32::from(old) + 0.4 {
                    if old == 0 && self.channel < 2 && min_s > 0 {
                        min_s
                    } else {
                        ((raw / 5.0).ceil() as u8).saturating_mul(5).min(100)
                    }
                } else if raw < f32::from(old) - 0.4 {
                    if old <= min_s && self.channel < 2 && min_s > 0 {
                        if off_ok {
                            0
                        } else {
                            min_s
                        }
                    } else {
                        ((raw / 5.0).floor() as u8).saturating_mul(5)
                    }
                } else {
                    return;
                }
            } else {
                (y.clamp(0., 1.) * 100.).round() as u8
            };
            if old != level {
                self.set_point(idx, level);
            }
        }
    }

    pub fn wheel_curve(&mut self, index: i32, dir: i32, ctrl: bool) {
        if !self.online || self.route.0 != 2 || dir == 0 {
            return;
        }
        self.curve_prompt = None;
        let step5 = ctrl || self.ctrl_held;
        let points = self.points();
        if points.is_empty() {
            return;
        }
        let Some(idx) = usize::try_from(index)
            .ok()
            .filter(|&i| i < points.len())
            .or_else(|| self.curve_selected.map(|i| i.min(points.len() - 1)))
        else {
            return;
        };
        let cur = points[idx].1;
        let min_s = self.fans_min_speed();
        let off_ok = self.fans_off_available();
        let next_lvl = if self.channel == 3 {
            if dir > 0 {
                cur.saturating_add(1).min(3)
            } else {
                cur.saturating_sub(1)
            }
        } else if step5 {
            if dir > 0 {
                if cur == 0 && self.channel < 2 && min_s > 0 {
                    min_s
                } else {
                    ((cur / 5) + 1).saturating_mul(5).min(100)
                }
            } else if cur <= min_s && self.channel < 2 && min_s > 0 {
                if off_ok {
                    0
                } else {
                    min_s
                }
            } else if cur.is_multiple_of(5) {
                cur.saturating_sub(5)
            } else {
                (cur / 5) * 5
            }
        } else if dir > 0 {
            if cur == 0 && self.channel < 2 && min_s > 0 {
                min_s
            } else {
                cur.saturating_add(1).min(100)
            }
        } else if cur <= min_s && self.channel < 2 && min_s > 0 {
            if off_ok {
                0
            } else {
                min_s
            }
        } else {
            cur.saturating_sub(1)
        };
        self.curve_selected = Some(idx);
        if next_lvl != cur {
            self.set_point(idx, next_lvl);
        }
    }

    pub fn sync_curves(&mut self) -> Option<()> {
        if self.channel > 1 {
            return None;
        }
        self.linked_fans = !self.linked_fans;
        if self.linked_fans {
            self.commit_curve(self.draft.fans.clone()?);
        }
        Some(())
    }

    pub(super) fn commit_curve(&mut self, mut next: FanProfile) {
        if self.linked_fans {
            match self.channel {
                0 => next.table_gpu.clone_from(&next.table_cpu),
                1 => next.table_cpu.clone_from(&next.table_gpu),
                _ => {}
            }
        }
        if self.draft.fans.as_ref() == Some(&next) {
            return;
        }
        let Some(prev) = self.draft.fans.replace(next) else {
            return;
        };
        // One undo entry per gesture, even when the pointer sends hundreds of moves.
        let origin = self.curve_drag.as_ref().unwrap_or(&prev);
        if self.curve_undo.last() != Some(origin) {
            self.curve_undo.push(origin.clone());
            if self.curve_undo.len() > 40 {
                self.curve_undo.remove(0);
            }
        }
        if self.curve_drag.is_some() && self.draft.fans == self.curve_drag {
            self.curve_undo.pop();
        }
        self.curve_redo.clear();
        self.draft.mark(2);
    }

    pub fn undo_curve(&mut self) -> bool {
        self.curve_drag = None;
        self.curve_prompt = None;
        let Some(prev) = self.curve_undo.pop() else {
            return false;
        };
        if let Some(cur) = self.draft.fans.replace(prev) {
            self.curve_redo.push(cur);
        }
        let len = self.points().len();
        self.curve_selected = self
            .curve_selected
            .filter(|_| len > 0)
            .map(|i| i.min(len - 1));
        self.draft.mark(2);
        true
    }

    pub fn redo_curve(&mut self) -> bool {
        self.curve_drag = None;
        self.curve_prompt = None;
        let Some(next_f) = self.curve_redo.pop() else {
            return false;
        };
        if let Some(cur) = self.draft.fans.replace(next_f) {
            self.curve_undo.push(cur);
        }
        let len = self.points().len();
        self.curve_selected = self
            .curve_selected
            .filter(|_| len > 0)
            .map(|i| i.min(len - 1));
        self.draft.mark(2);
        true
    }
}

pub fn thermal_floor(t: i32, v: u8, water: bool) -> u8 {
    let value = v.min(100);
    if water {
        return value;
    }
    ThermalSafetyPolicy::DEFAULT.apply_emergency_floor(t, t, value.into()) as u8
}

pub fn hw_fan_floor(t: i32, v: u8, water: bool, min_speed: u8, off_available: bool) -> u8 {
    let mut value = v.min(100);
    if water {
        return value;
    }
    if min_speed > 0 && value < min_speed {
        value = if off_available && (value == 0 || value < min_speed / 2) {
            0
        } else {
            min_speed
        };
    }
    thermal_floor(t, value, false)
}

#[cfg(test)]
pub fn fan_floor(t: i32, v: u8, water: bool) -> u8 {
    hw_fan_floor(t, v, water, 20, true)
}
