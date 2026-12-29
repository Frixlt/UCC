// SPDX-License-Identifier: GPL-3.0-or-later
//! dGPU tuning draft state and V/F curve SVG path builder.

use serde_json::Value;

pub const VF_W: f32 = 560.0;
pub const VF_H: f32 = 160.0;
const PAD_L: f32 = 8.0;
const PAD_R: f32 = 8.0;
const PAD_T: f32 = 10.0;
const PAD_B: f32 = 10.0;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VfPoint {
    pub index: u8,
    pub freq_mhz: u32,
    pub voltage_mv: u32,
    pub offset_mhz: i32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DgpuTuningDraft {
    pub loaded: bool,
    pub core_offset_mhz: i32,
    pub mem_offset_mhz: i32,
    pub locked_enabled: bool,
    pub locked_min_mhz: u32,
    pub locked_max_mhz: u32,
    pub uv_target_mv: u32,
    pub uv_boost_mhz: i32,
    pub uv_preview: bool,
}

impl Default for DgpuTuningDraft {
    fn default() -> Self {
        Self {
            loaded: false,
            core_offset_mhz: 0,
            mem_offset_mhz: 0,
            locked_enabled: false,
            locked_min_mhz: 210,
            locked_max_mhz: 2850,
            uv_target_mv: 900,
            uv_boost_mhz: 150,
            uv_preview: false,
        }
    }
}

impl DgpuTuningDraft {
    /// Syncs draft state from `GetDGpuTuningJSON` when not yet initialized.
    pub fn sync_if_needed(&mut self, v: &Value) {
        if self.loaded || !v.is_object() {
            return;
        }
        self.apply_snapshot(v);
    }

    /// Replaces draft values from a fresh `GetDGpuTuningJSON` snapshot.
    pub fn apply_snapshot(&mut self, v: &Value) {
        if !v.is_object() {
            return;
        }
        let range_min = v["clockRangeMinMhz"].as_u64().unwrap_or(210) as u32;
        let range_max = (v["clockRangeMaxMhz"].as_u64().unwrap_or(3100) as u32).max(range_min);
        self.core_offset_mhz = v["coreOffsetMhz"].as_i64().unwrap_or(0) as i32;
        self.mem_offset_mhz = v["memOffsetMhz"].as_i64().unwrap_or(0) as i32;
        self.locked_enabled = v["lockedClocksEnabled"].as_bool().unwrap_or(false);
        self.locked_min_mhz = v["lockedMinMhz"]
            .as_u64()
            .unwrap_or(range_min as u64)
            .clamp(range_min as u64, range_max as u64) as u32;
        self.locked_max_mhz = v["lockedMaxMhz"]
            .as_u64()
            .unwrap_or(range_max as u64)
            .clamp(self.locked_min_mhz as u64, range_max as u64)
            as u32;
        self.uv_preview = false;
        self.loaded = true;
    }
}

#[derive(Clone, Debug, Default)]
pub struct VfGraphPaths {
    pub stock_dashed_path: String,
    pub tuned_path: String,
    pub has_curve: bool,
    pub has_point: bool,
    pub point_x: f32,
    pub point_y: f32,
    pub point_label: String,
    pub target_x: f32,
    pub target_label: String,
    pub x_min_label: String,
    pub x_mid_label: String,
    pub x_max_label: String,
    pub y_min_label: String,
    pub y_mid_label: String,
    pub y_max_label: String,
}

/// Parses `vfCurve` entries sorted by voltage.
pub fn parse_vf_curve(v: &Value) -> Vec<VfPoint> {
    let Some(arr) = v["vfCurve"].as_array() else {
        return Vec::new();
    };
    let mut pts: Vec<VfPoint> = arr
        .iter()
        .filter_map(|item| {
            let index = u8::try_from(item["index"].as_u64()?).ok()?;
            let freq_mhz = u32::try_from(item["freqMhz"].as_u64()?).ok()?;
            let voltage_mv = u32::try_from(item["voltageMv"].as_u64()?).ok()?;
            if freq_mhz == 0 || voltage_mv == 0 {
                return None;
            }
            let offset_mhz = item["offsetMhz"].as_i64().unwrap_or(0) as i32;
            Some(VfPoint {
                index,
                freq_mhz,
                voltage_mv,
                offset_mhz,
            })
        })
        .collect();
    pts.sort_by_key(|p| (p.voltage_mv, p.index));
    pts
}

/// Returns the tuned frequency for a stock point given draft offsets/undervolt preview.
pub fn tuned_freq_for(p: &VfPoint, draft: &DgpuTuningDraft) -> u32 {
    if draft.uv_preview {
        if p.voltage_mv <= draft.uv_target_mv {
            (p.freq_mhz as i64 + draft.uv_boost_mhz as i64).max(0) as u32
        } else {
            // Points past target voltage keep stock frequency in single-point lookup;
            // `build_vf_graph` flattens the plotted curve at the last boosted frequency.
            p.freq_mhz
        }
    } else if p.offset_mhz != 0 {
        (p.freq_mhz as i64 + p.offset_mhz as i64).max(0) as u32
    } else {
        (p.freq_mhz as i64 + draft.core_offset_mhz as i64).max(0) as u32
    }
}

/// Builds SVG polyline paths for the stock curve, tuned/preview curve, and operating dot.
pub fn build_vf_graph(v: &Value, draft: &DgpuTuningDraft) -> VfGraphPaths {
    let pts = parse_vf_curve(v);
    if pts.len() < 2 {
        return VfGraphPaths::default();
    }

    let mut tuned_freqs: Vec<u32> = Vec::with_capacity(pts.len());
    if draft.uv_preview {
        let mut cap_freq: Option<u32> = None;
        for p in &pts {
            if p.voltage_mv <= draft.uv_target_mv {
                let f = (p.freq_mhz as i64 + draft.uv_boost_mhz as i64).max(0) as u32;
                cap_freq = Some(f);
                tuned_freqs.push(f);
            } else {
                let fallback = (p.freq_mhz as i64 + draft.uv_boost_mhz as i64).max(0) as u32;
                tuned_freqs.push(cap_freq.unwrap_or(fallback));
            }
        }
    } else {
        for p in &pts {
            tuned_freqs.push(tuned_freq_for(p, draft));
        }
    }

    let v_min = pts.iter().map(|p| p.voltage_mv).min().unwrap_or(650);
    let v_max = pts
        .iter()
        .map(|p| p.voltage_mv)
        .max()
        .unwrap_or(1150)
        .max(v_min.saturating_add(1));
    let f_min_raw = pts
        .iter()
        .map(|p| p.freq_mhz)
        .chain(tuned_freqs.iter().copied())
        .min()
        .unwrap_or(0);
    let f_max_raw = pts
        .iter()
        .map(|p| p.freq_mhz)
        .chain(tuned_freqs.iter().copied())
        .max()
        .unwrap_or(3000);
    let f_min = f_min_raw.saturating_sub(100);
    let f_max = f_max_raw.saturating_add(150).max(f_min.saturating_add(1));

    let inner_w = VF_W - PAD_L - PAD_R;
    let inner_h = VF_H - PAD_T - PAD_B;
    let map_x = |mv: u32| -> f32 {
        PAD_L + ((mv.clamp(v_min, v_max) - v_min) as f32 / (v_max - v_min) as f32) * inner_w
    };
    let map_y = |mhz: u32| -> f32 {
        PAD_T + inner_h
            - ((mhz.clamp(f_min, f_max) - f_min) as f32 / (f_max - f_min) as f32) * inner_h
    };

    let mut stock_dashed_path = String::new();
    let mut tuned_path = String::new();

    for (i, p) in pts.iter().enumerate() {
        let sx = map_x(p.voltage_mv);
        let sy = map_y(p.freq_mhz);
        let ty = map_y(tuned_freqs[i]);
        let cmd = if i == 0 { 'M' } else { 'L' };
        tuned_path.push_str(&format!("{cmd}{sx:.1},{ty:.1}"));
        if i + 1 < pts.len() && i % 2 == 0 {
            let nx = map_x(pts[i + 1].voltage_mv);
            let ny = map_y(pts[i + 1].freq_mhz);
            stock_dashed_path.push_str(&format!("M{sx:.1},{sy:.1}L{nx:.1},{ny:.1}"));
        }
    }

    let op_v = v["coreVoltageMv"].as_u64().map(|n| n as u32);
    let op_f = v["coreClockMhz"].as_u64().map(|n| n as u32);
    let (has_point, point_x, point_y, point_label) = match (op_v, op_f) {
        (Some(mv), Some(mhz)) if mv > 0 && mhz > 0 => (
            true,
            map_x(mv) / VF_W,
            map_y(mhz) / VF_H,
            format!("{mhz} MHz @ {mv} mV"),
        ),
        _ => (false, 0.0, 0.0, String::new()),
    };

    let target_x = if draft.uv_target_mv >= v_min && draft.uv_target_mv <= v_max {
        map_x(draft.uv_target_mv) / VF_W
    } else {
        -1.0
    };
    let v_mid = v_min.saturating_add(v_max.saturating_sub(v_min) / 2);
    let f_mid = f_min.saturating_add(f_max.saturating_sub(f_min) / 2);

    VfGraphPaths {
        stock_dashed_path,
        tuned_path,
        has_curve: true,
        has_point,
        point_x,
        point_y,
        point_label,
        target_x,
        target_label: format!("{} mV", draft.uv_target_mv),
        x_min_label: format!("{v_min} mV"),
        x_mid_label: format!("{v_mid} mV"),
        x_max_label: format!("{v_max} mV"),
        y_min_label: format!("{f_min} MHz"),
        y_mid_label: format!("{f_mid} MHz"),
        y_max_label: format!("{f_max} MHz"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn vf_graph_builds_stock_tuned_flatten_and_operating_point() {
        let sample = json!({
            "coreVoltageMv": 825,
            "coreClockMhz": 2175,
            "vfCurve": [
                {"index": 0, "freqMhz": 1000, "voltageMv": 700, "offsetMhz": 0},
                {"index": 1, "freqMhz": 2000, "voltageMv": 825, "offsetMhz": 0},
                {"index": 2, "freqMhz": 2500, "voltageMv": 900, "offsetMhz": 0},
                {"index": 3, "freqMhz": 2800, "voltageMv": 1050, "offsetMhz": 0}
            ]
        });
        let draft = DgpuTuningDraft {
            uv_preview: true,
            uv_target_mv: 900,
            uv_boost_mhz: 150,
            ..Default::default()
        };

        let g = build_vf_graph(&sample, &draft);
        assert!(g.has_curve);
        assert!(g.stock_dashed_path.starts_with('M'));
        assert!(g.tuned_path.starts_with('M'));
        assert_ne!(g.stock_dashed_path, g.tuned_path);
        assert!(g.has_point);
        assert!(g.point_x > 0.0 && g.point_x < 1.0);
        assert!(g.point_y > 0.0 && g.point_y < 1.0);
        assert_eq!(g.point_label, "2175 MHz @ 825 mV");
        assert_eq!(g.x_min_label, "700 mV");
        assert_eq!(g.x_max_label, "1050 mV");
    }

    #[test]
    fn vf_graph_empty_when_less_than_two_points() {
        let g = build_vf_graph(&json!({"vfCurve": []}), &DgpuTuningDraft::default());
        assert!(!g.has_curve);
        assert!(g.stock_dashed_path.is_empty());
        assert!(g.tuned_path.is_empty());
        assert!(!g.has_point);
    }
}
