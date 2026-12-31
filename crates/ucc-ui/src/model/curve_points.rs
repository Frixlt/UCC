// SPDX-License-Identifier: GPL-3.0-or-later
use super::{
    fresh_id, max_curve_points_for_channel, thermal_floor, CurvePointOp, CurvePointPrompt, Vm,
    CURVE_TEMP_MAX, CURVE_TEMP_MIN,
};
use crate::ipc::{Call, Route};
use serde_json::json;

impl Vm {
    pub fn prompt_add_curve_point(
        &mut self,
        frac_x: f32,
        plot_x: f32,
        plot_y: f32,
        plot_w: f32,
        plot_h: f32,
    ) -> bool {
        if !self.online
            || !matches!(self.route, Route(2, 0 | 2))
            || self.draft.fans.is_none()
            || !frac_x.is_finite()
            || !plot_x.is_finite()
            || !plot_y.is_finite()
            || !plot_w.is_finite()
            || !plot_h.is_finite()
            || plot_w <= 0.0
            || plot_h <= 0.0
        {
            return false;
        }
        let temp = (20.0 + 80.0 * frac_x.clamp(0.0, 1.0)).round() as i32;
        if !(CURVE_TEMP_MIN..=CURVE_TEMP_MAX).contains(&temp) {
            return false;
        }
        let points = self.points();
        let max_points = max_curve_points_for_channel(self.channel);
        if points.is_empty() || points.len() >= max_points || points.iter().any(|(t, _)| *t == temp)
        {
            return false;
        }
        let speed = if self.channel == 3 {
            let left = points
                .iter()
                .rev()
                .find(|(t, _)| *t < temp)
                .map_or(0, |(_, s)| *s);
            let right = points
                .iter()
                .find(|(t, _)| *t > temp)
                .map_or(3, |(_, s)| *s);
            left.min(right).min(3)
        } else {
            let left = points.iter().rev().find(|(t, _)| *t < temp).copied();
            let right = points.iter().find(|(t, _)| *t > temp).copied();
            let raw = match (left, right) {
                (Some((lt, ls)), Some((rt, rs))) => {
                    if self.channel < 2 && self.fans_min_speed() > 0 && ls == 0 && rs > 0 {
                        0
                    } else {
                        let delta = (i32::from(rs) - i32::from(ls)) * (temp - lt);
                        let interp =
                            i32::from(ls) + (delta as f32 / (rt - lt) as f32).round() as i32;
                        interp.clamp(0, 100) as u8
                    }
                }
                (Some((_, ls)), None) => ls,
                (None, Some((_, rs))) => rs,
                (None, None) => 0,
            };
            let water = self.channel == 2;
            let mut s = thermal_floor(temp, raw, water);
            if let Some((_, ls)) = left {
                s = s.max(ls);
            }
            if let Some((_, rs)) = right {
                if s > rs {
                    s = thermal_floor(temp, rs, water);
                }
            }
            s
        };
        let denom = if self.channel == 3 { 3.0 } else { 100.0 };
        let kx = ((temp as f32 - 20.0) / 80.0).clamp(0.0, 1.0);
        let ky = (138.0 - 134.0 * (f32::from(speed) / denom)).clamp(2.0, 138.0) / 140.0;
        self.curve_prompt = Some(CurvePointPrompt {
            op: CurvePointOp::Add { temp, speed },
            anchor_x: plot_x + kx * plot_w,
            anchor_y: plot_y + ky * plot_h,
        });
        true
    }

    pub fn prompt_delete_curve_point(
        &mut self,
        index: usize,
        anchor_x: f32,
        anchor_y: f32,
    ) -> bool {
        if !self.online
            || !matches!(self.route, Route(2, 0 | 2))
            || self.draft.fans.is_none()
            || !anchor_x.is_finite()
            || !anchor_y.is_finite()
        {
            return false;
        }
        let points = self.points();
        let forbidden = if self.channel == 3 {
            points.len() <= 1
        } else {
            points.len() <= 2 || index == 0 || index + 1 >= points.len()
        };
        if forbidden {
            return false;
        }
        let Some(&(temp, speed)) = points.get(index) else {
            return false;
        };
        self.curve_selected = Some(index);
        self.curve_prompt = Some(CurvePointPrompt {
            op: CurvePointOp::Delete { index, temp, speed },
            anchor_x,
            anchor_y,
        });
        true
    }

    pub fn confirm_curve_point(&mut self) -> bool {
        let Some(prompt) = self.curve_prompt.take() else {
            return false;
        };
        let Some(mut f) = self.draft.fans.clone() else {
            return false;
        };
        self.curve_drag = None;
        match prompt.op {
            CurvePointOp::Add { temp, speed } => {
                if !(CURVE_TEMP_MIN..=CURVE_TEMP_MAX).contains(&temp) {
                    return false;
                }
                let max_points = max_curve_points_for_channel(self.channel);
                if self.channel == 3 {
                    if f.table_pump.len() >= max_points
                        || f.table_pump.iter().any(|p| p.temp == temp)
                    {
                        return false;
                    }
                    let pos = f.table_pump.partition_point(|p| p.temp < temp);
                    let s = speed.min(3);
                    f.table_pump.insert(pos, ucc_core::PumpPoint::new(temp, s));
                    for (i, p) in f.table_pump.iter_mut().enumerate() {
                        p.speed = if i < pos {
                            p.speed.min(s)
                        } else if i > pos {
                            p.speed.max(s)
                        } else {
                            s
                        };
                    }
                    if ucc_core::PumpPoint::validate_slice(&f.table_pump).is_err() {
                        return false;
                    }
                    self.curve_selected = Some(pos);
                    self.commit_curve(f);
                    true
                } else {
                    let water = self.channel == 2;
                    let table = match self.channel {
                        0 => &mut f.table_cpu,
                        1 => &mut f.table_gpu,
                        _ => &mut f.table_water_cooler_fan,
                    };
                    if table.len() >= max_points || table.iter().any(|p| p.temp == temp) {
                        return false;
                    }
                    let pos = table.partition_point(|p| p.temp < temp);
                    let s = thermal_floor(temp, speed, water);
                    table.insert(pos, ucc_core::FanPoint::new(temp, s));
                    for (i, p) in table.iter_mut().enumerate() {
                        let target = match i.cmp(&pos) {
                            std::cmp::Ordering::Less => p.speed.min(s),
                            std::cmp::Ordering::Equal => s,
                            std::cmp::Ordering::Greater => p.speed.max(s),
                        };
                        if p.speed != target {
                            p.speed = thermal_floor(p.temp, target, water);
                        }
                    }
                    if ucc_core::FanCurve::validate_slice(table).is_err() {
                        return false;
                    }
                    self.curve_selected = Some(pos);
                    self.commit_curve(f);
                    true
                }
            }
            CurvePointOp::Delete { index, temp, .. } => {
                if self.channel == 3 {
                    if f.table_pump.len() <= 1
                        || f.table_pump.get(index).is_none_or(|p| p.temp != temp)
                    {
                        return false;
                    }
                    f.table_pump.remove(index);
                    if ucc_core::PumpPoint::validate_slice(&f.table_pump).is_err() {
                        return false;
                    }
                    self.curve_selected =
                        self.curve_selected.map(|i| i.min(f.table_pump.len() - 1));
                    self.commit_curve(f);
                    true
                } else {
                    let table = match self.channel {
                        0 => &mut f.table_cpu,
                        1 => &mut f.table_gpu,
                        _ => &mut f.table_water_cooler_fan,
                    };
                    if table.len() <= 2
                        || index == 0
                        || index + 1 >= table.len()
                        || table.get(index).is_none_or(|p| p.temp != temp)
                    {
                        return false;
                    }
                    table.remove(index);
                    if ucc_core::FanCurve::validate_slice(table).is_err() {
                        return false;
                    }
                    self.curve_selected = self.curve_selected.map(|i| i.min(table.len() - 1));
                    self.commit_curve(f);
                    true
                }
            }
        }
    }

    pub fn cancel_curve_point(&mut self) -> bool {
        self.curve_prompt.take().is_some()
    }

    pub fn set_point(&mut self, idx: usize, speed: u8) {
        let Some(mut f) = self
            .curve_drag
            .as_ref()
            .or(self.draft.fans.as_ref())
            .cloned()
        else {
            return;
        };
        if self.channel == 3 {
            let Some(p) = f.table_pump.get_mut(idx) else {
                return;
            };
            self.curve_selected = Some(idx);
            let speed = speed.min(3);
            p.speed = speed;
            for (i, p) in f.table_pump.iter_mut().enumerate() {
                p.speed = if i < idx {
                    p.speed.min(speed)
                } else {
                    p.speed.max(speed)
                };
            }
        } else {
            let min_s = self.fans_min_speed();
            let off_ok = self.fans_off_available();
            let table = match self.channel {
                0 => &mut f.table_cpu,
                1 => &mut f.table_gpu,
                _ => &mut f.table_water_cooler_fan,
            };
            let Some(point) = table.get(idx) else { return };
            self.curve_selected = Some(idx);
            // Apply the selected knot's hardware minimum deadzone and safety limit BEFORE enforcing monotonicity.
            let water = self.channel == 2;
            let snapped = if !water && min_s > 0 && speed < min_s {
                if !off_ok || (speed > 0 && !(speed < point.speed && speed < min_s / 2)) {
                    min_s
                } else {
                    0
                }
            } else {
                speed
            };
            let speed = thermal_floor(point.temp, snapped, water);
            if point.speed == speed {
                self.commit_curve(f);
                return;
            }
            for (i, p) in table.iter_mut().enumerate() {
                let target = match i.cmp(&idx) {
                    std::cmp::Ordering::Less => p.speed.min(speed),
                    std::cmp::Ordering::Equal => speed,
                    std::cmp::Ordering::Greater => p.speed.max(speed),
                };
                if p.speed != target {
                    p.speed = thermal_floor(p.temp, target, water);
                }
            }
        }
        self.commit_curve(f);
    }

    pub fn cooling_call(&self, save: bool) -> Option<Call> {
        let f = self.draft.fans.as_ref()?;
        let c = ucc_core::TemporaryFanCurves {
            cpu: f.table_cpu.clone(),
            gpu: f.table_gpu.clone(),
            water_cooler_fan: f.table_water_cooler_fan.clone(),
            pump: f.table_pump.clone(),
        };
        c.validate().ok()?;
        if self.points().is_empty()
            || c.cpu
                .iter()
                .chain(&c.gpu)
                .any(|p| p.speed != thermal_floor(p.temp, p.speed, false))
        {
            return None;
        }
        let json = json!({"tableCPU":c.cpu,"tableGPU":c.gpu,"tableWaterCoolerFan":c.water_cooler_fan,"tablePump":c.pump}).to_string();
        if save {
            let typed = self.draft.value("save-fan-name").trim();
            if !typed.is_empty() {
                return Some(Call::SaveFan(fresh_id(), typed.into(), json));
            }
            let cur_key = if f.id != "draft" && !f.id.is_empty() {
                f.id.as_str()
            } else {
                f.name.as_str()
            };
            if let Some(existing) = super::array(self.get("GetCustomFanProfilesJSON"))
                .iter()
                .find(|e| self.fan_same(e, cur_key))
            {
                let id = existing["id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(cur_key)
                    .to_string();
                let name = existing["name"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&f.name)
                    .to_string();
                return Some(Call::SaveFan(id, name, json));
            }
            let base = f.name.trim();
            let auto_name = if base.is_empty() {
                "Custom".to_string()
            } else {
                format!("{base} Custom")
            };
            Some(Call::SaveFan(fresh_id(), auto_name, json))
        } else {
            Some(Call::Text("ApplyFanProfiles", "fanProfilesJson", json))
        }
    }
}
