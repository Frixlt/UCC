// SPDX-License-Identifier: GPL-3.0-or-later
pub mod catalog;
mod dashboard;
pub mod lab;
mod lighting;
pub(crate) mod metrics;
use crate::{
    about_docs, color_wheel, device_policy,
    ipc::{sleeping, Route},
    model::*,
    settings::HUBS,
    style, threads, Result,
};
use serde_json::Value;
use slint::{Color, ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::rc::Rc;
use ucc_i18n::Message::{self as M, *};
use ucc_ui::{
    AboutDocBlock, AboutDocItem, AboutPackageRow, BannerItem, ChartCardData, ChartSample, Choice,
    ColorSwatchItem, CoolPresetTileData, CoreClusterData, CoreSingleData, CurveKnot,
    DevicePolicyRow, DiagPair, FanMeterData, LangOptionData, LeaseRowData, MetricFilterItem,
    MetricStat, PolicyTripleRow, ProcessRowData, ProfileListItem, SearchHit, Shell, SleepBand,
    Style, ThreadTileData, TimeSeriesItem, TipRow,
};

fn list<T: Clone + 'static>(rows: Vec<T>) -> ModelRc<T> {
    Rc::new(VecModel::from(rows)).into()
}

fn set_model<T: Clone + PartialEq + 'static>(
    getter: ModelRc<T>,
    setter: impl FnOnce(ModelRc<T>),
    new: Vec<T>,
) {
    if getter.row_count() != new.len() || !getter.iter().eq(new.iter().cloned()) {
        setter(list(new));
    }
}

fn choice(title: impl Into<SharedString>, id: impl Into<SharedString>, active: bool) -> Choice {
    Choice {
        title: title.into(),
        id: id.into(),
        active,
        disabled: false,
        danger: false,
        tip: Default::default(),
        remove_cmd: Default::default(),
    }
}

pub(crate) fn choice_removable(
    title: impl Into<SharedString>,
    id: impl Into<SharedString>,
    active: bool,
    remove_cmd: impl Into<SharedString>,
) -> Choice {
    Choice {
        title: title.into(),
        id: id.into(),
        active,
        disabled: false,
        danger: false,
        tip: Default::default(),
        remove_cmd: remove_cmd.into(),
    }
}

fn choice_tip(
    title: impl Into<SharedString>,
    id: impl Into<SharedString>,
    active: bool,
    tip: impl Into<SharedString>,
) -> Choice {
    Choice {
        title: title.into(),
        id: id.into(),
        active,
        disabled: false,
        danger: false,
        tip: tip.into(),
        remove_cmd: Default::default(),
    }
}

fn choices(values: &[&str], key: &str, selected: usize) -> Vec<Choice> {
    values
        .iter()
        .enumerate()
        .map(|(i, x)| choice(*x, format!("{key}:{i}"), selected == i))
        .collect()
}

fn scaled_unit(v: &Value, unit: &str) -> String {
    v.as_f64()
        .filter(|x| *x >= 0.)
        .map(|x| format!("{x:.0}{unit}"))
        .unwrap_or_else(|| "—".into())
}

fn scaled_num(v: &Value) -> String {
    v.as_f64()
        .filter(|x| *x >= 0.)
        .map(|x| format!("{x:.0}"))
        .unwrap_or_else(|| "—".into())
}

pub fn valid_route(r: Route) -> bool {
    TABS.get(r.0).is_some_and(|tabs| r.1 < tabs.len().max(1)) || r == Route(1, 3)
}

const TABS: [&[M]; HUBS.len()] = [
    &[Summary, Monitor],
    &[ProfilesTab, Cores, AutoProfile],
    &[Fans, Curves, Cooler],
    &[PowerTab, DevicesTab],
    &[Keyboard, Bar, Logo],
    &[Plugins, Input, Automation],
    &[General, Appearance, Experimental],
    &[Health, About],
    &[],
    &[],
];

pub fn results(v: &Vm) -> Vec<(Route, M)> {
    let query = v
        .search
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    let mut out = vec![];
    for (hub, keys) in TABS.iter().enumerate() {
        let mut targets = vec![(0, HUBS[hub])];
        targets.extend(keys.iter().copied().enumerate());
        match hub {
            6 => targets.extend([
                (0, Lang),
                (0, Shortcut),
                (1, Navigation),
                (1, Start),
                (1, Theme),
                (1, Window),
                (1, Sidebar),
                (1, Motion),
            ]),
            1 => targets.extend([
                (0, Screenshot),
                (0, KeysLevel),
                (0, Ranges),
                (0, CompareProfiles),
            ]),
            4 => targets.extend([(0, LightingProfiles), (0, Effect)]),
            2 => targets.push((2, Pump)),
            3 => targets.extend([(0, ChargeFrom), (0, ChargeTo)]),
            9 => targets.extend([(0, NvidiaProcesses), (0, GpuLimits), (0, DisplayMux)]),
            _ => {}
        }
        for (tab, m) in targets {
            let group_ok = match v.search_group {
                1 => matches!(hub, 6 | 3 | 9),
                2 => hub == 1,
                3 => hub == 2,
                4 => hub == 5,
                _ => true,
            };
            if group_ok
                && ((query.is_empty() && m == HUBS[hub])
                    || (!query.is_empty()
                        && [ucc_i18n::Language::En, ucc_i18n::Language::Ru]
                            .iter()
                            .any(|lang| lang.text(m).to_lowercase().contains(&query))))
            {
                out.push((Route(hub, tab), m))
            }
        }
    }
    if matches!(v.search_group, 0 | 2 | 4)
        && "rapl pid".contains(&query)
        && (!query.is_empty() || v.search_group == 4)
    {
        out.push((Route(1, 3), Experimental))
    }
    out
}

pub fn device_order(v: &Value) -> usize {
    let text = format!("{} {}", v["name"], v["type"]).to_lowercase();
    ["nvidia", "wi-fi", "audio", "usb"]
        .iter()
        .position(|k| text.contains(k) || (*k == "wi-fi" && text.contains("wifi")))
        .unwrap_or(4)
}

const MAX_SAMPLE_GAP_MS: i32 = 12_000;

// A missing key belongs to a different sensor batch. An explicit null breaks this series.
fn samples_for(rows: &[&Value], key: &str, start: i64) -> Vec<ChartSample> {
    rows.iter()
        .filter_map(|row| {
            let v = row.get(key)?;
            Some(ChartSample {
                offset_ms: i32::try_from(row["t"].as_i64()?.checked_sub(start)?).ok()?,
                value: v.as_f64().unwrap_or(-1.) as f32,
            })
        })
        .collect()
}

// Binary search on per-metric timestamps keeps pointer motion independent of the IPC poll.
// Snap to a real measurement, never across a sleep marker or a telemetry outage.
pub(crate) fn sample_at(samples: ModelRc<ChartSample>, cursor: i32) -> ChartSample {
    let absent = ChartSample {
        offset_ms: cursor,
        value: -1.,
    };
    let (mut lo, mut hi) = (0, samples.row_count());
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if samples.row_data(mid).is_some_and(|p| p.offset_ms <= cursor) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    let Some(left) = lo.checked_sub(1).and_then(|i| samples.row_data(i)) else {
        return absent;
    };
    if left.value < 0. || cursor == left.offset_ms {
        return left;
    }
    match samples.row_data(lo) {
        Some(right) if right.offset_ms - left.offset_ms > MAX_SAMPLE_GAP_MS => absent,
        Some(right) if right.value >= 0. && right.offset_ms - cursor < cursor - left.offset_ms => {
            right
        }
        _ if cursor - left.offset_ms > MAX_SAMPLE_GAP_MS => absent,
        _ => left,
    }
}

pub(crate) fn tip_rows(
    series: ModelRc<TimeSeriesItem>,
    cursor: i32,
    more_below: SharedString,
) -> ModelRc<TipRow> {
    let mut avg_row: Option<TipRow> = None;
    let mut rest: Vec<(f32, usize, TipRow)> = Vec::new();
    for (idx, s) in series.iter().enumerate() {
        let pt = sample_at(s.samples.clone(), cursor);
        let row = TipRow {
            label: s.label.clone(),
            value: if pt.value < 0.0 {
                "—".into()
            } else {
                format!("{:.0}{}", pt.value, s.unit).into()
            },
            color_kind: s.color_kind,
        };
        if s.id == 10 && avg_row.is_none() {
            avg_row = Some(row);
        } else {
            rest.push((pt.value, idx, row));
        }
    }
    rest.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.cmp(&b.1))
    });
    let total_rest = rest.len();
    let max_threads = 5usize.min(total_rest);
    let mut out = Vec::with_capacity(max_threads + 2);
    if let Some(avg) = avg_row {
        out.push(avg);
    }
    out.extend(rest.into_iter().take(max_threads).map(|(_, _, r)| r));
    if total_rest > max_threads {
        out.push(TipRow {
            label: format!("+{} · {more_below}", total_rest - max_threads).into(),
            value: Default::default(),
            color_kind: -1,
        });
    }
    list(out)
}

fn series_path(samples: &[ChartSample], duration: i64, scale: f64, dashed: bool) -> String {
    use std::fmt::Write;
    let mut path = String::new();
    let mut prev: Option<(i32, f64, f64)> = None;
    let mut phase: f64 = 0.;
    for sample in samples {
        if sample.value < 0. {
            prev = None;
            continue;
        }
        let time = sample.offset_ms;
        let x = 800. * f64::from(time) / duration.max(1) as f64;
        let y = 138. - 134. * (f64::from(sample.value) / scale.max(1.)).clamp(0., 1.);
        if let Some((_, x0, y0)) = prev.filter(|(t, ..)| time - t <= MAX_SAMPLE_GAP_MS) {
            if dashed {
                // Split in plot space so sparsely sampled metrics don't lose entire segments.
                let len = (x - x0).hypot(y - y0);
                let mut pos = 0.;
                while pos < len {
                    let (cmd, end): (char, f64) = if phase < 8. { ('L', 8.) } else { ('M', 12.) };
                    let step = (end - phase).min(len - pos);
                    pos += step;
                    phase = (phase + step) % 12.;
                    let px = x0 + (x - x0) * pos / len;
                    let py = y0 + (y - y0) * pos / len;
                    let _ = write!(path, "{cmd}{px:.1} {py:.1}");
                }
            } else {
                let _ = write!(path, "L{x:.1} {y:.1}");
            }
        } else {
            phase = 0.;
            let _ = write!(path, "M{x:.1} {y:.1}");
        }
        prev = Some((time, x, y));
    }
    path
}

// A knot changes the level. The vertical riser between pump levels moves the threshold.
fn curve_hit(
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
        .any(|k| k.x > 0.0 && (20.0 + 80.0 * k.x).round() as i32 == temp)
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
    }
    best <= 12.0
}

fn curve_readout(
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

fn sleep_bands(data: &[&Value], start: i64, duration: i64, cold_now: bool) -> Vec<SleepBand> {
    if cold_now && data.is_empty() {
        return vec![SleepBand { x: 0.0, w: 1.0 }];
    }
    let denom = duration.max(1) as f32;
    let mut bands = Vec::new();
    let mut band_start: Option<i64> = None;
    let mut last_t = start;
    for r in data {
        let Some(t) = r["t"].as_i64() else { continue };
        last_t = t;
        match r.get("4") {
            Some(v) if v.is_null() => {
                if band_start.is_none() {
                    band_start = Some(t);
                }
            }
            Some(_) => {
                if let Some(s) = band_start.take() {
                    let x = ((s - start) as f32 / denom).clamp(0.0, 1.0);
                    let end = ((t - start) as f32 / denom).clamp(0.0, 1.0);
                    if end > x {
                        bands.push(SleepBand { x, w: end - x });
                    }
                }
            }
            None => {}
        }
    }
    if let Some(s) = band_start {
        let x = ((s - start) as f32 / denom).clamp(0.0, 1.0);
        let end = ((last_t - start) as f32 / denom).clamp(0.0, 1.0);
        if end > x {
            bands.push(SleepBand { x, w: end - x });
        }
    }
    bands
}

fn spark_paths(vals: &[f64], max_val: f64) -> (String, String) {
    if vals.len() < 2 {
        return (String::new(), String::new());
    }
    let max_v = vals.iter().copied().fold(max_val.max(10.0), f64::max);
    let min_v = vals.iter().copied().fold(max_v, f64::min).min(max_v - 10.0);
    let span = (max_v - min_v).max(10.0);
    let n = vals.len() - 1;
    let mut line = String::new();
    for (i, &val) in vals.iter().enumerate() {
        let x = 140.0 * i as f64 / n as f64;
        let y = 44.0 - 38.0 * ((val - min_v) / span).clamp(0.0, 1.0);
        line.push_str(&format!("{}{x:.1} {y:.1}", if i == 0 { 'M' } else { 'L' }));
    }
    let fill = format!("{line}V48H0Z");
    (fill, line)
}

fn fmt_hms(ms: i64) -> String {
    let secs = (ms / 1000).rem_euclid(86400);
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

pub(crate) fn metric_unit(id: usize) -> &'static str {
    match id {
        0 | 4 => " °C",
        1 | 5 | 10 | 11..=256 => "%",
        2 | 6 => " W",
        3 | 7 | 8 => " MHz",
        9 => " mV",
        _ => "",
    }
}

// Unified mode uses a separate reference range for each physical unit.
pub(crate) fn metric_scale(id: usize) -> f64 {
    match id {
        0 => 105.,
        1 | 5 => 100.,
        2 | 6 => 200.,
        3 => 6000.,
        4 => 105.,
        7 => 3200.,
        8 => 12000.,
        9 => 1500.,
        _ => 100.,
    }
}

fn build_chart_card(
    v: &Vm,
    title: impl Into<SharedString>,
    series_ids: &[(usize, String, String, i32, bool)],
    horizon_min: i64,
    scale_max: f64,
) -> ChartCardData {
    let end = v
        .history
        .back()
        .and_then(|r| r["t"].as_i64())
        .unwrap_or(600_000);
    let duration = horizon_min.max(1) * 60_000;
    let start = end.saturating_sub(duration);
    let data: Vec<_> = v
        .history
        .iter()
        .filter(|r| r["t"].as_i64().is_some_and(|t| t >= start))
        .collect();
    let unified = v.route == Route(0, 1) && v.monitor_mode == 1;
    let max_val = if unified {
        100.
    } else {
        data.iter()
            .flat_map(|r| {
                series_ids
                    .iter()
                    .filter_map(|(_, k, ..)| r[k.as_str()].as_f64())
            })
            .fold(scale_max, f64::max)
    };
    let cold = sleeping(&v.data);
    let series: Vec<TimeSeriesItem> = series_ids
        .iter()
        .map(|(id, key, label, color_kind, dashed)| {
            let samples = samples_for(&data, key, start);
            let scale = if unified {
                samples
                    .iter()
                    .map(|p| f64::from(p.value))
                    .fold(metric_scale(*id), f64::max)
            } else {
                max_val
            };
            let cur = samples
                .last()
                .filter(|p| {
                    p.value >= 0.
                        && duration - i64::from(p.offset_ms) <= i64::from(MAX_SAMPLE_GAP_MS)
                })
                .map(|p| format!("{:.0}", p.value))
                .unwrap_or_else(|| "—".into());
            let path = series_path(&samples, duration, scale, *dashed);
            TimeSeriesItem {
                samples: list(samples),
                scale_max: scale as f32,
                id: *id as i32,
                label: label.as_str().into(),
                value: cur.into(),
                unit: metric_unit(*id).into(),
                color_kind: *color_kind,
                path: path.into(),
                dashed: *dashed,
            }
        })
        .collect();
    let bands = if series_ids
        .iter()
        .any(|(_, k, ..)| matches!(k.as_str(), "4" | "5" | "6" | "7" | "8"))
    {
        sleep_bands(&data, start, duration, cold)
    } else {
        vec![]
    };
    ChartCardData {
        start_ms: start.rem_euclid(86_400_000) as i32,
        duration_ms: duration as i32,
        title: title.into(),
        x0: fmt_hms(start).into(),
        x1: fmt_hms(start + duration / 4).into(),
        x2: fmt_hms(start + duration / 2).into(),
        x3: fmt_hms(start + duration * 3 / 4).into(),
        x4: fmt_hms(end).into(),
        y0: "0".into(),
        y1: format!("{:.0}", max_val / 2.0).into(),
        y2: format!("{:.0}", max_val).into(),
        series: list(series),
        bands: list(bands),
    }
}

fn localize_battery_status(v: &Vm, raw: &str) -> SharedString {
    match raw {
        "Charging" => v.t(Charging).into(),
        "Discharging" => v.t(Discharging).into(),
        "Full" => v.t(FullCharge).into(),
        _ if raw.is_empty() || raw == "—" => "—".into(),
        _ => raw.into(),
    }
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

fn mini_curve_path(values: &[u8; 17]) -> String {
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

fn first_str<'a>(v: &'a Value, keys: &[&str]) -> &'a str {
    keys.iter()
        .find_map(|k| v[*k].as_str().map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("")
}

// Sample the surface inside Icons.drop. Its sides are quadratic curves and
// the bottom is a semicircle. The pump step sets both height and period.
fn coolant_path(level: i32, tick: i32) -> SharedString {
    use std::{fmt::Write, sync::OnceLock};
    static FRAMES: OnceLock<[Vec<SharedString>; 3]> = OnceLock::new();
    let frames = FRAMES.get_or_init(|| {
        std::array::from_fn(|i| {
            let period = [26, 21, 14][i];
            (0..period)
                .map(|frame| {
                    let mut path = String::new();
                    for n in 0..=28 {
                        let x = 5. + n as f32 * 0.5;
                        let t = 1. - (1. - (x - 12.).abs() / 7.).sqrt();
                        let top = 2. + 18. * t - 5. * t * t;
                        let bottom = 15. + (49. - (x - 12.).powi(2)).sqrt();
                        let phase =
                            std::f32::consts::TAU * (x / 16. + frame as f32 / period as f32);
                        let y = (15. - i as f32 * 2. + 1.6 * phase.sin()).clamp(top, bottom);
                        let _ = write!(path, "{}{x:.1} {y:.2}", if n == 0 { 'M' } else { 'L' });
                    }
                    path.push_str("A7 7 0 0 1 5 15Z");
                    path.into()
                })
                .collect()
        })
    });
    let Some(sequence) = frames.get(level.wrapping_sub(1) as usize) else {
        return Default::default();
    };
    sequence[tick.rem_euclid(sequence.len() as i32) as usize].clone()
}

fn fan_icon_path(angle_deg: i32) -> SharedString {
    use std::fmt::Write;
    use std::sync::OnceLock;
    static CACHE: OnceLock<[SharedString; 18]> = OnceLock::new();
    let table = CACHE.get_or_init(|| {
        std::array::from_fn(|step| {
            let rad = ((step * 5) as f32).to_radians();
            let mut s = String::from("M14 12a2 2 0 1 1-4 0 2 2 0 0 1 4 0");
            let rot = |dx: f32, dy: f32, th: f32| -> (f32, f32) {
                let (st, ct) = th.sin_cos();
                (12.0 + dx * ct - dy * st, 12.0 + dx * st + dy * ct)
            };
            for k in 0..4 {
                let th = rad + (k as f32) * std::f32::consts::FRAC_PI_2;
                let (x0, y0) = rot(2.0, -0.5, th);
                let (cx1, cy1) = rot(6.5, -8.5, th);
                let (x1, y1) = rot(9.6, -2.0, th);
                let (cx2, cy2) = rot(9.8, 3.8, th);
                let (x2, y2) = rot(2.0, 1.3, th);
                let _ = write!(
                    s,
                    " M{x0:.1} {y0:.1}Q{cx1:.1} {cy1:.1} {x1:.1} {y1:.1}Q{cx2:.1} {cy2:.1} {x2:.1} {y2:.1}"
                );
            }
            SharedString::from(s)
        })
    });
    let idx = (angle_deg.rem_euclid(90) / 5) as usize;
    table[idx].clone()
}

pub struct View {
    tokens: Value,
    pub backend: &'static str,
    wave: threads::Wave,
    frame: Option<crate::effects::Frame>,
    wheel_cache: Option<(u8, slint::Image)>,
    hue_cache: Option<slint::Image>,
    sv_cache: Option<(u16, slint::Image)>,
    english: Option<bool>,
}

impl View {
    pub fn new(backend: &'static str) -> Result<Self> {
        Ok(Self {
            tokens: style::tokens()?,
            backend,
            wave: threads::Wave::default(),
            frame: None,
            wheel_cache: None,
            hue_cache: None,
            sv_cache: None,
            english: None,
        })
    }

    pub fn advance_wave(&mut self, ui: &Shell) {
        ui.set_phase((ui.get_phase() + 1) % threads::PERIOD as i32);
        if let Some(frame) = self.wave.advance() {
            ui.set_threads(frame);
        }
    }

    pub fn update(&mut self, ui: &Shell, v: &Vm) -> Result<()> {
        let t = |m| v.t(m);
        let p = &v.pref;
        let h = v.route.0;
        let tab = v.route.1;
        let eff_theme = p.effective_theme(v.system_dark);
        let opaque = p.opaque || p.blur_mode == 2 || eff_theme >= 2 || self.backend.is_empty();
        let side_eff = p.effective_side();
        let pal = style::palette(
            &self.tokens,
            eff_theme,
            p.window,
            side_eff,
            p.density,
            p.tint,
            opaque,
        )?;
        let wave_colors = [
            pal.accent,
            pal.gpu,
            pal.fan_w,
            pal.info,
            pal.warn,
            pal.light_w,
        ];
        let style = ui.global::<Style>();
        if self.english.is_none() {
            style.on_curve_hit(curve_hit);
            style.on_curve_line_hit(curve_line_hit);
            style.on_curve_readout(curve_readout);
            style.on_sample_at(sample_at);
            style.on_clock_at(|ms| fmt_hms(i64::from(ms)).into());
            style.on_tip_rows(tip_rows);
            style.on_fan_path(fan_icon_path);
            style.on_coolant_path(coolant_path);
        }
        style.set_p(pal);

        if ui.get_t().hubs.row_count() == 0 || self.english != Some(p.english) {
            ui.set_t(style::labels(v.lang()));
            self.english = Some(p.english);
        }

        ui.set_opaque(opaque);
        ui.set_rail(p.rail);
        ui.set_modular(p.modular);
        ui.set_english(p.english);
        ui.set_online(v.online);
        ui.set_dirty(!v.draft.dirty.is_empty());
        ui.set_is_utility(v.is_utility_route());
        ui.set_search(v.search.is_some());
        ui.set_hub(h as i32);
        ui.set_tab(tab as i32);
        ui.set_has_unread(v.has_unread || !v.online);
        ui.set_anim_active(p.animate(v.power, true));
        ui.set_wc_connected(v.get("GetWaterCoolerConnected") == true);
        let pump = v
            .get("GetWaterCoolerPumpLevel")
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .and_then(|n| ucc_core::SafePumpVoltage::from_discrete_code(n).ok());
        ui.set_wc_manual_level(pump.map_or(0, |p| i32::from(p.speed_level())));
        ui.set_theme_idx(eff_theme);
        ui.set_theme_auto(p.theme_auto);

        let full_dev = v
            .get("GetDeviceName")
            .as_str()
            .unwrap_or("MECHREVO YAOSHI / Series-X6AR55xY");
        let (dev_main, dev_sub) = full_dev
            .split_once('/')
            .map(|(a, b)| (a.trim(), b.trim()))
            .unwrap_or((full_dev.trim(), ""));
        ui.set_device_title(dev_main.into());
        ui.set_device_sub(dev_sub.into());

        ui.set_power(metrics::power_source(v).into());
        ui.set_connection(t(if v.online { Connected } else { Offline }).into());

        let active = v.get("GetActiveProfileJSON");
        let active_name = active["name"].as_str().unwrap_or("—");
        ui.set_active_profile_short(active_name.into());
        ui.set_shortcut(p.shortcut.clone().into());
        ui.set_search_label(t(Search).into());

        // Heading & Sub-tabs
        let mut tabs = Vec::new();
        if v.search.is_some() {
            ui.set_heading(t(Search).into());
        } else if v.route == Route(7, 1) {
            ui.set_heading(t(About).into());
        } else if v.route == Route(8, 0) {
            ui.set_heading(t(Messages).into());
        } else {
            ui.set_heading(t(HUBS[h]).into());
        }

        if v.search.is_none() && v.route != Route(7, 1) && v.route != Route(8, 0) && h != 7 {
            for (i, m) in TABS[h].iter().enumerate() {
                tabs.push(choice(t(*m), format!("tab:{i}"), i == tab));
            }
            if h == 1 {
                tabs.push(choice("RAPL PID", "tab:3", tab == 3));
            }
        }
        set_model(ui.get_tabs(), |m| ui.set_tabs(m), tabs);

        v.lab.draw(ui, v.pref.english);
        update_pending(ui, v);
        if let Some(item) = &v.confirm_removal {
            let (prompt, action) = if item.builtin {
                (ConfirmHideProfile, HideProfile)
            } else {
                (ConfirmDeleteProfile, Delete)
            };
            ui.set_remove_prompt(t(prompt).replace("{}", &item.name).into());
            ui.set_remove_action(t(action).into());
            ui.set_remove_cancel(t(CancelRemoval).into());
        } else {
            ui.set_remove_prompt(Default::default());
        }
        ui.set_can_undo_home(v.undo_home.is_some() && v.message == Some(Done));
        ui.set_can_undo_removal(
            v.undo_removal.is_some() && matches!(v.message, Some(Done | Failed | Busy)),
        );
        if v.online && matches!(v.route, Route(2, 0 | 2)) {
            if let Some(prompt) = v.curve_prompt {
                let levels = [t(Off), "7 V", "8 V", "11 V"];
                let val_str = |speed: u8| {
                    if v.channel == 3 {
                        (*levels.get(speed as usize).unwrap_or(&"—")).to_string()
                    } else {
                        format!("{speed}%")
                    }
                };
                ui.set_curve_prompt_x(prompt.anchor_x);
                ui.set_curve_prompt_y(prompt.anchor_y);
                match prompt.op {
                    CurvePointOp::Add { temp, speed } => {
                        let denom = if v.channel == 3 { 3.0 } else { 100.0 };
                        let val = val_str(speed);
                        ui.set_curve_prompt_kind(1);
                        ui.set_curve_pending_kind(1);
                        ui.set_curve_prompt_title(
                            format!("{} · {temp} °C · {val}", t(AddPointTitle)).into(),
                        );
                        ui.set_curve_prompt_ok(t(AddWord).into());
                        ui.set_curve_prompt_cancel(t(CancelRemoval).into());
                        ui.set_curve_pending_x(((temp as f32 - 20.0) / 80.0).clamp(0.0, 1.0));
                        ui.set_curve_pending_y(
                            (138.0 - 134.0 * (f32::from(speed) / denom)).clamp(2.0, 138.0) / 140.0,
                        );
                        ui.set_curve_pending_idx(-1);
                    }
                    CurvePointOp::Delete { index, temp, speed } => {
                        let val = val_str(speed);
                        ui.set_curve_prompt_kind(2);
                        ui.set_curve_pending_kind(2);
                        ui.set_curve_prompt_title(
                            format!("{} · {temp} °C · {val}", t(DeletePointTitle)).into(),
                        );
                        ui.set_curve_prompt_ok(t(Delete).into());
                        ui.set_curve_prompt_cancel(t(CancelRemoval).into());
                        ui.set_curve_pending_x(0.0);
                        ui.set_curve_pending_y(0.0);
                        ui.set_curve_pending_idx(index as i32);
                    }
                }
            } else {
                ui.set_curve_prompt_kind(0);
                ui.set_curve_pending_kind(0);
                ui.set_curve_pending_idx(-1);
            }
        } else {
            ui.set_curve_prompt_kind(0);
            ui.set_curve_pending_kind(0);
            ui.set_curve_pending_idx(-1);
        }
        ui.set_toast_text(
            match v.message {
                Some(Failed) => format!("{} · {}", t(Failed), v.failure),
                Some(m) => t(m).to_string(),
                None => String::new(),
            }
            .into(),
        );

        // Leases (shared on Overview / Power / Diagnostics)
        let leases_vec: Vec<LeaseRowData> = serde_json::from_value::<
            ucc_contracts::GetActiveLeasesResponseDto,
        >(v.get("GetActiveLeasesJSON").clone())
        .map(|dto| {
            dto.leases
                .into_iter()
                .map(|l| LeaseRowData {
                    resource: format!("{:?}", l.resource).into(),
                    priority: format!("{:?}", l.priority).into(),
                    principal: l.principal.into(),
                    scope: format!("{:?}", l.scope).into(),
                })
                .collect()
        })
        .unwrap_or_default();
        set_model(ui.get_leases(), |m| ui.set_leases(m), leases_vec);

        // Page-specific models
        ui.set_hero(
            v.search.is_none()
                && (v.route == Route(1, 0)
                    || v.route == Route(0, 0)
                        && v.online
                        && active["id"].is_string()
                        && v.pref.home_modules.first() == Some(&true)),
        );

        if ui.get_hero() {
            let preview = if v.route == Route(1, 0) {
                catalog::subject(v).and_then(|p| serde_json::to_value(p).ok())
            } else {
                None
            };
            if let Some(frame) = self.wave.update(
                preview.as_ref().unwrap_or(active),
                wave_colors,
                ui.get_anim_active(),
            ) {
                ui.set_threads(frame);
            }
        } else {
            self.wave = threads::Wave::default();
        }
        if v.search.is_some() {
            let hits = results(v);
            ui.set_search_query(v.search.as_deref().unwrap_or_default().into());
            ui.set_search_group(v.search_group as i32);
            ui.set_search_found_label(format!("{} · {}", t(ResultsCount), hits.len()).into());
            let hit_rows: Vec<SearchHit> = hits
                .iter()
                .enumerate()
                .map(|(i, (r, m))| SearchHit {
                    group: t(HUBS[r.0]).into(),
                    title: t(*m).into(),
                    location: t(HUBS[r.0]).into(),
                    cmd: format!("result:{i}").into(),
                    active: i == v.search_index,
                })
                .collect();
            set_model(ui.get_search_hits(), |m| ui.set_search_hits(m), hit_rows);
            return Ok(());
        }

        match h {
            0 => update_overview(ui, v),
            1 => update_profiles(ui, v),
            2 => update_cooling(ui, v),
            3 => update_power(ui, v),
            9 => update_dgpu(ui, v),
            4 => update_peripherals(self, ui, v),
            5 => {
                let f = [Feature::Plugins, Feature::Input, Feature::Automation][tab.min(2)];
                ui.set_policy_dirty(v.draft.dirty.contains(&3));
                ui.set_active_power_col(
                    string(&v.get("GetPowerPolicyJSON")["real_power_source"]).into(),
                );
                set_model(
                    ui.get_cpu_policy_rows(),
                    |m| ui.set_cpu_policy_rows(m),
                    build_cpu_policy_rows(v),
                );

                ui.set_gate_status(
                    t(if f.advertised(v.get("GetCapabilitiesJSON")) {
                        Advertised
                    } else {
                        Unsupported
                    })
                    .into(),
                );
            }
            6 => update_settings(ui, v, self.backend, opaque, side_eff),
            7 => update_diagnostics(ui, v),
            _ => {
                let evs: Vec<SharedString> = v
                    .events
                    .iter()
                    .map(|e| SharedString::from(e.as_str()))
                    .collect();
                set_model(ui.get_events(), |m| ui.set_events(m), evs);
            }
        }
        Ok(())
    }
}

pub(crate) fn update_pending(ui: &Shell, v: &Vm) {
    let t = |m| v.t(m);
    // Priority Banners & Pending changes
    let mut banners = Vec::new();
    if !v.online {
        banners.push(BannerItem {
            level: 1,
            text: format!("uccd · {}", t(Offline)).into(),
            action_label: t(Refresh).into(),
            action_id: "refresh".into(),
            secondary_label: t(Diagnostics).into(),
            secondary_id: "jump:7:0".into(),
        });
    } else if v
        .get("GetDriverHealthJSON")
        .get("healthy")
        .and_then(Value::as_bool)
        .or_else(|| {
            v.get("GetDriverHealthJSON")
                .get("available")
                .and_then(Value::as_bool)
        })
        == Some(false)
    {
        banners.push(BannerItem {
            level: 1,
            text: format!("uwcc-rs · {}", t(Unsupported)).into(),
            action_label: t(Diagnostics).into(),
            action_id: "jump:7:0".into(),
            secondary_label: Default::default(),
            secondary_id: Default::default(),
        });
    }
    if let Some((target, battery_eco)) = v.pending_renderer_restart() {
        let text = if battery_eco {
            t(RenderBatteryRestartBanner).replace("{0}", target)
        } else {
            t(RenderRestartBanner)
                .replace("{0}", v.active_renderer)
                .replace("{1}", target)
        };
        banners.push(BannerItem {
            level: if battery_eco { 1 } else { 2 },
            text: text.into(),
            action_label: t(RestartUi).into(),
            action_id: "restart-ui".into(),
            secondary_label: t(Later).into(),
            secondary_id: "dismiss-renderer-restart".into(),
        });
    }
    let pending_vec = crate::changes::pending(v);
    ui.set_changes_open(v.changes_open && !pending_vec.is_empty());
    set_model(
        ui.get_pending_changes(),
        |m| ui.set_pending_changes(m),
        pending_vec,
    );
    set_model(ui.get_banners(), |m| ui.set_banners(m), banners);
}

fn update_overview(ui: &Shell, v: &Vm) {
    let t = |m| v.t(m);
    let active = v.get("GetActiveProfileJSON");
    let pl1 = metrics::profile_limits(active)[0]
        .as_u64()
        .map(|w| format!("PL1 · {w} W"))
        .unwrap_or_else(|| string(&active["cpu"]["governor"]));
    let fan_name = v.fan_label(active["fan"]["fanProfile"].as_str().unwrap_or(""));
    let disp = active["display"]["brightness"].as_u64().unwrap_or(65);

    ui.set_profile_caption(t(Active).into());
    ui.set_profile_name(active["name"].as_str().unwrap_or("—").into());
    ui.set_profile_detail(format!("{pl1}  ·  {fan_name}  ·  {} {disp}%", t(Screen)).into());

    let mut qps: Vec<Choice> = array(v.get("GetProfilesJSON"))
        .iter()
        .filter(|p| {
            let id = p["id"].as_str().unwrap_or("");
            !v.pref.hidden_builtin_profiles.iter().any(|x| x == id)
                && ((v.pref.pinned_profiles.is_empty() && !v.pref.home_modules[11])
                    || v.pref.pinned_profiles.iter().any(|x| x == id))
        })
        .take(3)
        .map(|p| {
            choice(
                string(&p["name"]),
                format!("activate:{}", string(&p["id"])),
                p["id"] == active["id"],
            )
        })
        .collect();
    let total_profiles = array(v.get("GetProfilesJSON")).len();
    qps.push(choice(
        format!("{} · {}", t(AllProfiles), total_profiles),
        "jump:1:0",
        false,
    ));
    set_model(ui.get_quick_profiles(), |m| ui.set_quick_profiles(m), qps);

    // 3 Metric Tiles
    let end = v
        .history
        .back()
        .and_then(|row| row["t"].as_i64())
        .unwrap_or_default();
    let latest = |key: &str| {
        v.history
            .iter()
            .rev()
            .take_while(|r| {
                r["t"]
                    .as_i64()
                    .is_some_and(|t| end.saturating_sub(t) <= i64::from(MAX_SAMPLE_GAP_MS))
            })
            .find_map(|r| r.get(key))
            .unwrap_or(&Value::Null)
    };
    let series_vals = |key: &str| -> Vec<f64> {
        let mut last = end;
        let mut points = Vec::new();
        for row in v.history.iter().rev() {
            let Some(sample) = row.get(key) else { continue };
            let (Some(t), Some(value)) = (row["t"].as_i64(), sample.as_f64()) else {
                break;
            };
            if last.saturating_sub(t) > i64::from(MAX_SAMPLE_GAP_MS) {
                break;
            }
            points.push(value);
            last = t;
            if points.len() == 40 {
                break;
            }
        }
        points.reverse();
        points
    };

    let cold = sleeping(&v.data);
    let metrics_vec = vec![
        metrics::cpu(v, latest("0"), &series_vals("0")),
        metrics::gpu(v, &series_vals("4")),
        metrics::battery(v),
    ];
    set_model(ui.get_metrics(), |m| ui.set_metrics(m), metrics_vec);

    // Overview Chart & Cooling Card
    if v.route.1 == 0 {
        let ov_chart = build_chart_card(
            v,
            t(Thermals),
            &[
                (0, "0".into(), "CPU °C".into(), 0, false),
                (4, "4".into(), "dGPU °C".into(), 1, true),
            ],
            5,
            105.0,
        );
        ui.set_overview_chart(ov_chart);

        let fan_meter = |name: &str, key: &str, sensor: &str, is_gpu: bool| {
            let asleep = is_gpu && cold;
            let rpm = v
                .fan_sample(key, "realRpm")
                .filter(|_| !asleep)
                .map_or_else(|| "—".into(), |n| format!("{n} RPM"));
            let duty = v
                .fan_sample(key, "speed")
                .or_else(|| latest(sensor).as_f64().map(|n| n.round() as i32))
                .filter(|n| !asleep && (0..=100).contains(n))
                .unwrap_or(-1);
            FanMeterData {
                name: name.into(),
                rpm: rpm.into(),
                duty,
                is_gpu,
            }
        };
        set_model(
            ui.get_fan_meters(),
            |m| ui.set_fan_meters(m),
            vec![
                fan_meter("CPU", "GetFanDataCPU", "1", false),
                fan_meter("dGPU", "GetFanDataGPU1", "5", true),
            ],
        );
        let wc_str = if v.get("GetWaterCoolerConnected") == true {
            let speed = scaled_unit(v.get("GetWaterCoolerFanSpeed"), "%");
            let voltage = match ui.get_wc_manual_level() {
                1 => " · 7 V",
                2 => " · 8 V",
                3 => " · 11 V",
                _ => "",
            };
            format!("{} · {speed}{voltage}", t(Connected))
        } else {
            t(Offline).to_string()
        };
        ui.set_wc_status(wc_str.into());

        // Unified modular overview widgets
        ui.set_home_editing(v.home_editing);
        dashboard::update(ui, v);

        let cur_end = v.get("GetChargeEndThreshold").as_u64();
        let avail_ends: Vec<Choice> = array(v.get("GetChargeEndAvailableThresholds"))
            .iter()
            .filter_map(|n| n.as_u64())
            .filter(|&n| n >= 70)
            .map(|n| {
                choice(
                    format!("{n}%"),
                    format!("charge:to:{n}"),
                    cur_end == Some(n),
                )
            })
            .collect();
        set_model(
            ui.get_charge_limit_choices(),
            |m| ui.set_charge_limit_choices(m),
            avail_ends,
        );

        ui.set_fan_boost_on(v.fan_boost);
        let kb_lvl = array(
            v.get("GetKeyboardBacklightStatesJSON")
                .get("states")
                .unwrap_or(v.get("GetKeyboardBacklightStatesJSON")),
        )
        .first()
        .and_then(|s| s["brightness"].as_u64())
        .unwrap_or(0);
        ui.set_rgb_on(kb_lvl > 0);
        ui.set_rgb_summary(format!("RGB · {kb_lvl}/255").into());
        ui.set_display_brightness(disp.min(100) as i32);
    } else {
        // Tab 1: Monitor
        ui.set_monitor_paused(v.paused);
        ui.set_monitor_fast(v.pref.fast);
        ui.set_monitor_mode(v.monitor_mode as i32);
        set_model(
            ui.get_monitor_mode_choices(),
            |m| ui.set_monitor_mode_choices(m),
            choices(
                &[t(SplitView), t(UnifiedView), t(ThreadsView)],
                "monitor-mode",
                v.monitor_mode,
            ),
        );
        let h_choices: Vec<Choice> = [1, 5, 15, 30]
            .iter()
            .map(|&m| {
                choice(
                    format!("{m}{}", t(MinShort)),
                    format!("history:{m}"),
                    m == v.horizon,
                )
            })
            .collect();
        set_model(
            ui.get_monitor_horizon_choices(),
            |m| ui.set_monitor_horizon_choices(m),
            h_choices,
        );
        let r_choices: Vec<Choice> = ["0.5", "1", "2", "5", "10"]
            .iter()
            .enumerate()
            .map(|(i, s)| {
                choice(
                    format!("{s}{}", t(SecShort)),
                    format!("interval:{i}"),
                    i == v.pref.interval,
                )
            })
            .collect();
        set_model(
            ui.get_monitor_rate_choices(),
            |m| ui.set_monitor_rate_choices(m),
            r_choices,
        );

        let mut series_defs = vec![
            (0usize, "0", "CPU °C", 0, 0, false),
            (1, "1", "CPU Fan %", 0, 0, false),
            (2, "2", "CPU W", 0, 0, false),
            (3, "3", "CPU MHz", 0, 0, false),
            (10, "10", t(CpuLoad), 0, 0, false),
            (4, "4", "dGPU °C", 1, 1, true),
            (5, "5", "dGPU Fan %", 1, 1, true),
            (6, "6", "dGPU W", 1, 1, true),
            (7, "7", "dGPU MHz", 1, 1, true),
            (8, "8", "VRAM MHz", 1, 2, true),
            (9, "9", "dGPU mV", 1, 2, true),
        ];
        if v.monitor_mode == 1 {
            for (id, _, _, _, color, _) in &mut series_defs {
                *color = match *id {
                    0 | 10 => 0,
                    1 => 3,
                    2 => 4,
                    3 => 5,
                    4 => 1,
                    5 => 6,
                    6 => 7,
                    7 | 9 => 8,
                    _ => 2,
                };
            }
        }
        let filter_items: Vec<MetricFilterItem> = series_defs
            .iter()
            .map(
                |&(id, _, label, group, color_kind, dashed)| MetricFilterItem {
                    id: id as i32,
                    label: label.into(),
                    group,
                    color_kind,
                    checked: !v.hidden_series.contains(&id),
                    dashed,
                },
            )
            .collect();
        set_model(
            ui.get_monitor_filters(),
            |m| ui.set_monitor_filters(m),
            filter_items,
        );

        let topo = array(v.get("GetCpuTopologyJSON"));
        let mut all_ids = std::collections::BTreeSet::new();
        let mut p_ids = std::collections::BTreeSet::new();
        let mut e_ids = std::collections::BTreeSet::new();
        for core in topo {
            let Some(i) = core["id"].as_u64().and_then(|i| usize::try_from(i).ok()) else {
                continue;
            };
            match core["type"].as_str() {
                Some("P") => {
                    all_ids.insert(i);
                    p_ids.insert(i);
                }
                Some("E") => {
                    all_ids.insert(i);
                    e_ids.insert(i);
                }
                _ => {}
            }
        }
        let total_cores = all_ids.len();

        let mut charts = Vec::new();
        if v.monitor_mode == 2 {
            let group_idx = if total_cores > 0 && v.selected_threads == all_ids {
                0
            } else if !p_ids.is_empty() && v.selected_threads == p_ids {
                1
            } else if !e_ids.is_empty() && v.selected_threads == e_ids {
                2
            } else if v.selected_threads.is_empty() {
                3
            } else {
                usize::MAX
            };
            set_model(
                ui.get_monitor_thread_group_choices(),
                |m| ui.set_monitor_thread_group_choices(m),
                choices(
                    &[t(All), "P-cores", "E-cores", t(AverageOnly)],
                    "thread-group",
                    group_idx,
                ),
            );
            let avg_str = match v.cpu_avg_load {
                Some(a) => format!("{} {a}%", t(CpuAverage)),
                None => format!("{} —", t(CpuAverage)),
            };
            ui.set_monitor_thread_avg_label(avg_str.into());

            let mut thread_series =
                vec![(10usize, "10".into(), t(CpuAverage).to_string(), 0, false)];
            for &id in &v.selected_threads {
                if total_cores == 0 || all_ids.contains(&id) {
                    thread_series.push((
                        11 + id,
                        format!("t{id}"),
                        format!("C{id:02}"),
                        1 + (id % 8) as i32,
                        false,
                    ));
                }
            }
            let sel_count = thread_series.len().saturating_sub(1);
            charts.push(build_chart_card(
                v,
                format!("{} · {sel_count}/{total_cores}", t(LoadWord)),
                &thread_series,
                v.horizon,
                100.0,
            ));
        } else if v.monitor_mode == 1 {
            let active_defs: Vec<_> = series_defs
                .iter()
                .filter(|(id, ..)| !v.hidden_series.contains(id))
                .map(|&(id, key, label, _, ckind, dashed)| {
                    (id, key.to_string(), label.to_string(), ckind, dashed)
                })
                .collect();
            if !active_defs.is_empty() {
                charts.push(build_chart_card(
                    v,
                    t(RelativeScale),
                    &active_defs,
                    v.horizon,
                    100.0,
                ));
            }
        } else {
            let groups_spec = [
                (t(Thermals).to_string(), vec![0, 4], 105.0),
                (format!("{} · %", t(Fans)), vec![1, 5], 100.0),
                ("Power · W".to_string(), vec![2, 6], 200.0),
                ("Clock · MHz".to_string(), vec![3, 7, 8], 6000.0),
                ("Voltage · mV".to_string(), vec![9], 1500.0),
                (format!("{} · %", t(LoadWord)), vec![10], 100.0),
            ];
            for (gtitle, gids, scale) in groups_spec {
                let sdefs: Vec<_> = series_defs
                    .iter()
                    .filter(|(id, ..)| gids.contains(id) && !v.hidden_series.contains(id))
                    .map(|&(id, key, label, _, ckind, dashed)| {
                        (id, key.to_string(), label.to_string(), ckind, dashed)
                    })
                    .collect();
                if !sdefs.is_empty() {
                    charts.push(build_chart_card(v, gtitle, &sdefs, v.horizon, scale));
                }
            }
        }
        // Preserve the TouchArea under a stationary mouse across live IPC updates.
        let current = ui.get_monitor_charts();
        if let Some(model) = current
            .as_any()
            .downcast_ref::<VecModel<ChartCardData>>()
            .filter(|m| m.row_count() == charts.len())
        {
            for (i, card) in charts.into_iter().enumerate() {
                model.set_row_data(i, card);
            }
        } else {
            ui.set_monitor_charts(list(charts));
        }

        // Threads grid
        let mut p_threads = Vec::new();
        let mut e_threads = Vec::new();
        for core in topo {
            let Some(i) = core["id"].as_u64().and_then(|i| usize::try_from(i).ok()) else {
                continue;
            };
            let is_p = match core["type"].as_str() {
                Some("P") => true,
                Some("E") => false,
                _ => continue,
            };
            let selected = v.monitor_mode == 2 && v.selected_threads.contains(&i);
            let tile = ThreadTileData {
                id: i as i32,
                label: if selected {
                    format!("✓ C{i:02}")
                } else {
                    format!("C{i:02}")
                }
                .into(),
                load: v.cpu_loads.get(&i).copied().unwrap_or(-1),
                selected,
                color_kind: 1 + (i % 8) as i32,
            };
            if is_p {
                p_threads.push(tile);
            } else {
                e_threads.push(tile);
            }
        }
        ui.set_monitor_show_cores(v.monitor_mode == 2 || !v.hidden_series.contains(&10));
        ui.set_monitor_threads_title(format!("{} · {total_cores}", t(LogicalCpus)).into());
        let summary = if !v.cpu_loads.is_empty() {
            let (peak_id, peak_val) = v
                .cpu_loads
                .iter()
                .max_by_key(|(id, load)| (*load, std::cmp::Reverse(*id)))
                .map(|(&id, &load)| (id, load))
                .unwrap_or((0, 0));
            let avg = v.cpu_avg_load.unwrap_or(0);
            format!(
                "{}  ·  {} {avg}%  ·  {} C{peak_id:02} · {peak_val}%",
                fmt_hms(v.cpu_load_time),
                t(AverageWord),
                t(PeakWord)
            )
        } else {
            t(NoThreadData).into()
        };
        ui.set_monitor_threads_summary(summary.into());
        set_model(
            ui.get_monitor_p_threads(),
            |m| ui.set_monitor_p_threads(m),
            p_threads,
        );
        set_model(
            ui.get_monitor_e_threads(),
            |m| ui.set_monitor_e_threads(m),
            e_threads,
        );
    }
}

fn update_profiles(ui: &Shell, v: &Vm) {
    catalog::update(v, ui);
    let t = |m| v.t(m);
    let active = v.get("GetActiveProfileJSON");
    let active_id = active["id"].as_str().unwrap_or("");
    let all_profiles = array(v.get("GetProfilesJSON"));
    let custom_ids: Vec<&str> = array(v.get("GetCustomProfilesJSON"))
        .iter()
        .filter_map(|p| p["id"].as_str())
        .collect();

    let mut visible_profiles: Vec<&Value> = all_profiles
        .iter()
        .filter(|p| {
            let id = p["id"].as_str().unwrap_or("");
            custom_ids.contains(&id) || !v.pref.hidden_builtin_profiles.iter().any(|h| h == id)
        })
        .collect();

    visible_profiles.sort_by_key(|r| custom_ids.contains(&r["id"].as_str().unwrap_or_default()));
    let q = v.profile_search.trim().to_lowercase();
    let list_items: Vec<ProfileListItem> = visible_profiles
        .iter()
        .filter(|p| q.is_empty() || string(&p["name"]).to_lowercase().contains(&q))
        .map(|p| {
            let id = string(&p["id"]);
            let name = string(&p["name"]);
            let is_custom = custom_ids.contains(&id.as_str());
            let is_active = id == active_id;
            let is_selected = v.draft.profile.as_ref().is_some_and(|d| d.id == id);
            let is_pinned = v.pref.pinned_profiles.iter().any(|x| x == &id);
            let sub = format!(
                "{}{}",
                if is_active {
                    format!("● {} · ", t(ActiveWord))
                } else {
                    String::new()
                },
                t(if is_custom { Custom } else { Builtin })
            );
            ProfileListItem {
                id: id.into(),
                name: name.into(),
                sub: sub.into(),
                active: is_active,
                selected: is_selected,
                pinned: is_pinned,
                builtin: !is_custom,
            }
        })
        .collect();

    ui.set_catalog_count(format!("{} / {}", list_items.len(), visible_profiles.len()).into());
    ui.set_profile_search(v.profile_search.clone().into());
    set_model(
        ui.get_profile_items(),
        |m| ui.set_profile_items(m),
        list_items,
    );

    let selected_id = v
        .draft
        .profile
        .as_ref()
        .map(|p| p.id.as_str())
        .unwrap_or(active_id);
    let base_id = if v.new_profile_base.is_empty() {
        selected_id
    } else {
        v.new_profile_base.as_str()
    };
    let mut base_choices: Vec<Choice> = all_profiles
        .iter()
        .filter_map(|p| {
            let id = p["id"].as_str()?;
            let name = string(&p["name"]);
            Some(choice(
                name,
                format!("set-profile-base:{id}"),
                id == base_id,
            ))
        })
        .collect();
    base_choices.extend(
        crate::effects::PRESETS
            .iter()
            .enumerate()
            .map(|(i, (n, _))| {
                choice(
                    format!("{} · {n}", t(Builtin)),
                    format!("set-profile-base:kit:{i}"),
                    base_id == format!("kit:{i}"),
                )
            }),
    );
    let base_name = catalog::source(v, base_id).map_or_else(|| t(Automatic).into(), |p| p.name);
    ui.set_profile_new_open(v.new_profile_open);
    ui.set_profile_new_name(v.draft.value("new-profile-name").into());
    ui.set_profile_base_name(base_name.into());
    set_model(
        ui.get_profile_base_choices(),
        |m| ui.set_profile_base_choices(m),
        base_choices,
    );
    ui.set_profile_can_delete(!visible_profiles.is_empty());
    ui.set_profile_has_hidden_builtins(!v.pref.hidden_builtin_profiles.is_empty());

    if let Some(p) = &v.draft.profile {
        lighting::links(ui, v, p);
        ui.set_edit_id(p.id.clone().into());
        ui.set_edit_name(v.draft.value("name").into());
        ui.set_edit_builtin(false);
        ui.set_edit_pinned(v.pref.pinned_profiles.iter().any(|x| x == &p.id));
        ui.set_edit_active(p.id == active_id);
        ui.set_editor_subtab(v.editor_subtab as i32);
        ui.set_pro_mode(v.pro);
        ui.set_fan_preset_name(v.fan_label(&p.fan.fan_profile).into());

        let mut fan_choices: Vec<Choice> = v
            .visible_builtins()
            .filter_map(|f| {
                let name = f["name"].as_str()?;
                Some(choice(
                    name,
                    format!("set-fan:{name}"),
                    v.fan_same(f, &p.fan.fan_profile),
                ))
            })
            .collect();
        fan_choices.extend(
            array(v.get("GetCustomFanProfilesJSON"))
                .iter()
                .filter_map(|f| {
                    let name = f["name"].as_str()?;
                    Some(choice(
                        name,
                        format!("set-fan:{name}"),
                        v.fan_same(f, &p.fan.fan_profile),
                    ))
                }),
        );
        set_model(
            ui.get_fan_preset_choices(),
            |m| ui.set_fan_preset_choices(m),
            fan_choices,
        );

        ui.set_profile_auto_wc(p.fan.auto_control_wc);
        ui.set_profile_display(
            v.draft
                .value("display")
                .parse::<i32>()
                .unwrap_or(65)
                .clamp(0, 100),
        );
        let kb_str = v.draft.value("keys");
        let kb_max = v.get("GetKeyboardBacklightCapabilitiesJSON")["maxBrightness"]
            .as_i64()
            .unwrap_or(0) as i32;
        ui.set_profile_kb_max(kb_max.max(0));
        ui.set_profile_kb_on(!kb_str.is_empty());
        let kb_val = kb_str.parse::<i32>().unwrap_or(120).clamp(0, kb_max.max(1));
        ui.set_profile_kb_val(kb_val);
        let kb_pct = if kb_max > 0 {
            ((kb_val * 100 + kb_max / 2) / kb_max).clamp(0, 100)
        } else {
            0
        };
        ui.set_profile_kb_pct(kb_pct);

        let (lo, hi) = v
            .boost_range()
            .map_or((0, 0), |(lo, hi)| (i32::from(lo), i32::from(hi)));
        ui.set_profile_boost_min(lo);
        ui.set_profile_boost_max(hi);
        ui.set_profile_boost_val(p.nvidia_dynamic_boost_w.map_or(-1, i32::from));
        let pl_max = v.hw_power_limits();
        ui.set_profile_pl1_max(pl_max[0] as i32);
        ui.set_profile_pl2_max(pl_max[1] as i32);
        ui.set_profile_pl4_max(pl_max[2] as i32);
        let has_pl = !v.draft.value("pl0").is_empty();
        ui.set_profile_has_pl(has_pl);
        ui.set_profile_pl1(
            v.draft
                .value("pl0")
                .parse::<i32>()
                .unwrap_or(45)
                .clamp(5, pl_max[0] as i32),
        );
        ui.set_profile_pl2(
            v.draft
                .value("pl1")
                .parse::<i32>()
                .unwrap_or(75)
                .clamp(5, pl_max[1] as i32),
        );
        ui.set_profile_pl4(
            v.draft
                .value("pl2")
                .parse::<i32>()
                .unwrap_or(115)
                .clamp(5, pl_max[2] as i32),
        );
        if let Some((def_w, min_w, max_w)) = v.gpu_ctgp_range() {
            let ctgp_text = v.draft.value("ctgp");
            let ctgp_active = !ctgp_text.is_empty();
            let offset = ctgp_text.parse::<i32>().unwrap_or(0);
            ui.set_profile_ctgp_supported(true);
            ui.set_profile_ctgp_base(def_w);
            ui.set_profile_ctgp_min(min_w);
            ui.set_profile_ctgp_max(max_w);
            ui.set_profile_ctgp_active(ctgp_active);
            ui.set_profile_ctgp_val((def_w + offset).clamp(min_w, max_w));
        } else {
            ui.set_profile_ctgp_supported(false);
        }
        let cur_gov = v
            .draft
            .fields
            .get("governor")
            .unwrap_or(&p.cpu.governor)
            .as_str();
        let avail_govs = array(v.get("GetAvailableGovernors"));
        let gov_choices: Vec<Choice> = device_policy::VALID_GOVERNORS[1..]
            .iter()
            .copied()
            .filter(|val| avail_govs.is_empty() || avail_govs.iter().any(|a| a == *val))
            .map(|val| choice(val, format!("set-profile-gov:{val}"), val == cur_gov))
            .collect();
        ui.set_profile_gov(cur_gov.into());
        set_model(
            ui.get_profile_gov_choices(),
            |m| ui.set_profile_gov_choices(m),
            gov_choices,
        );

        let cur_epp = v
            .draft
            .fields
            .get("epp")
            .unwrap_or(&p.cpu.energy_performance_preference)
            .as_str();
        let avail_epps = array(v.get("GetAvailableEPPs"));
        let epp_choices: Vec<Choice> = device_policy::VALID_EPP[1..]
            .iter()
            .copied()
            .filter(|val| avail_epps.is_empty() || avail_epps.iter().any(|a| a == *val))
            .map(|val| choice(val, format!("set-profile-epp:{val}"), val == cur_epp))
            .collect();
        ui.set_profile_epp(cur_epp.into());
        set_model(
            ui.get_profile_epp_choices(),
            |m| ui.set_profile_epp_choices(m),
            epp_choices,
        );
        ui.set_json_path(v.draft.value("path").into());

        // CPU Cores (sorted numerically P0..P7, then E L2 #8..#11)
        let topo = v.get("GetCpuTopologyJSON");
        let all_groups = groups(topo);
        let locked: Vec<u32> = array(topo)
            .iter()
            .filter(|c| c["hotpluggable"] == false)
            .filter_map(|c| c["id"].as_u64().and_then(|id| u32::try_from(id).ok()))
            .collect();
        let is_enabled = |id: u32| p.cpu.enabled_cores.as_ref().is_none_or(|a| a.contains(&id));
        let mut p_cores = Vec::new();
        let mut e_clusters = Vec::new();
        let mut total_cores = 0usize;
        let mut on_cores = 0usize;
        for (gname, ids) in all_groups {
            total_cores += ids.len();
            let cluster_on = ids.iter().filter(|&&id| is_enabled(id)).count();
            on_cores += cluster_on;
            if ids.len() == 1 && gname.starts_with('P') {
                let id = ids[0];
                let l2 = gname
                    .split_once("L2 ")
                    .and_then(|(_, n)| n.parse::<i32>().ok())
                    .unwrap_or(-1);
                p_cores.push(CoreSingleData {
                    id: id as i32,
                    l2,
                    enabled: is_enabled(id),
                    locked: locked.contains(&id),
                });
            } else {
                let cores: Vec<CoreSingleData> = ids
                    .iter()
                    .map(|&id| CoreSingleData {
                        id: id as i32,
                        l2: 0,
                        enabled: is_enabled(id),
                        locked: locked.contains(&id),
                    })
                    .collect();
                let all_on = cluster_on == ids.len();
                e_clusters.push(CoreClusterData {
                    title: gname.replace("L2 ", "L2 #").into(),
                    ratio: format!("{cluster_on}/{}", ids.len()).into(),
                    toggle_label: t(if all_on { ClearAll } else { SelectAll }).into(),
                    toggle_cmd: format!("core:group:{gname}").into(),
                    all_on,
                    cores: list(cores),
                });
            }
        }
        ui.set_cores_summary(format!("{on_cores} / {total_cores}").into());
        set_model(ui.get_p_cores(), |m| ui.set_p_cores(m), p_cores);
        set_model(ui.get_e_clusters(), |m| ui.set_e_clusters(m), e_clusters);
    }

    // Auto switching
    let state_map = &v.get("GetSettingsJSON")["stateMap"];
    let name_for_id = |id: &Value| -> SharedString {
        if id.is_null() || id.as_str().is_some_and(str::is_empty) {
            return t(DefaultOpt).into();
        }
        all_profiles
            .iter()
            .find(|p| p["id"] == *id)
            .map(|p| string(&p["name"]).into())
            .unwrap_or_else(|| string(id).into())
    };
    let assign_choices_for = |key: &str| -> Vec<Choice> {
        let cur = state_map[key].as_str().unwrap_or("");
        let mut opts = vec![choice(
            t(DefaultOpt),
            format!("state:{key}:"),
            cur.is_empty(),
        )];
        for p in &visible_profiles {
            if let Some(pid) = p["id"].as_str() {
                opts.push(choice(
                    string(&p["name"]),
                    format!("state:{key}:{pid}"),
                    pid == cur,
                ));
            }
        }
        opts
    };
    ui.set_assign_ac(name_for_id(&state_map["ac"]));
    ui.set_assign_tc(name_for_id(&state_map["type_c"]));
    ui.set_assign_bat(name_for_id(&state_map["bat"]));
    ui.set_assign_wc(name_for_id(&state_map["wc"]));
    set_model(
        ui.get_assign_ac_choices(),
        |m| ui.set_assign_ac_choices(m),
        assign_choices_for("ac"),
    );
    set_model(
        ui.get_assign_tc_choices(),
        |m| ui.set_assign_tc_choices(m),
        assign_choices_for("type_c"),
    );
    set_model(
        ui.get_assign_bat_choices(),
        |m| ui.set_assign_bat_choices(m),
        assign_choices_for("bat"),
    );
    set_model(
        ui.get_assign_wc_choices(),
        |m| ui.set_assign_wc_choices(m),
        assign_choices_for("wc"),
    );
    ui.set_assign_now_source(ui.get_power());
    ui.set_assign_now_profile(active["name"].as_str().unwrap_or("—").into());

    let mut cmp_h = Vec::new();
    let mut cmp_g = Vec::new();
    let mut cmp_e = Vec::new();
    let mut cmp_f = Vec::new();
    let mut cmp_d = Vec::new();
    for (label, key) in [("AC", "ac"), ("Type-C", "type_c"), (t(Battery), "bat")] {
        let target_id = &state_map[key];
        if let Some(prof) = all_profiles
            .iter()
            .find(|p| p["id"] == *target_id)
            .or_else(|| all_profiles.first())
        {
            cmp_h.push(format!("{label}: {}", string(&prof["name"])).into());
            cmp_g.push(string(&prof["cpu"]["governor"]).into());
            cmp_e.push(string(&prof["cpu"]["energyPerformancePreference"]).into());
            cmp_f.push(
                v.fan_label(prof["fan"]["fanProfile"].as_str().unwrap_or(""))
                    .into(),
            );
            cmp_d.push(format!("{}%", prof["display"]["brightness"].as_u64().unwrap_or(65)).into());
        }
    }
    set_model(
        ui.get_compare_headers(),
        |m| ui.set_compare_headers(m),
        cmp_h,
    );
    set_model(ui.get_compare_govs(), |m| ui.set_compare_govs(m), cmp_g);
    set_model(ui.get_compare_epps(), |m| ui.set_compare_epps(m), cmp_e);
    set_model(ui.get_compare_fans(), |m| ui.set_compare_fans(m), cmp_f);
    set_model(
        ui.get_compare_displays(),
        |m| ui.set_compare_displays(m),
        cmp_d,
    );

    ui.set_policy_dirty(v.draft.dirty.contains(&3));
    ui.set_active_power_col(string(&v.get("GetPowerPolicyJSON")["real_power_source"]).into());
    set_model(
        ui.get_cpu_policy_rows(),
        |m| ui.set_cpu_policy_rows(m),
        build_cpu_policy_rows(v),
    );

    ui.set_gate_status(
        t(if Feature::Rapl.advertised(v.get("GetCapabilitiesJSON")) {
            Advertised
        } else {
            Unsupported
        })
        .into(),
    );
}

fn update_cooling(ui: &Shell, v: &Vm) {
    let t = |m| v.t(m);
    let c = v.channel;
    let cur_key = v
        .draft
        .fans
        .as_ref()
        .map(|f| {
            if f.id != "draft" && !f.id.is_empty() {
                f.id.clone()
            } else {
                f.name.clone()
            }
        })
        .unwrap_or_default();
    let fan_name = if cur_key.is_empty() {
        "—"
    } else {
        let lbl = v.fan_label(&cur_key);
        if lbl.is_empty() {
            "—"
        } else {
            lbl
        }
    };
    ui.set_current_fan_name(fan_name.into());
    ui.set_new_fan_name(v.draft.value("fan-name").into());
    ui.set_temp_override_active(v.get("HasTemporaryFanCurves") == true);
    ui.set_cool_channel(c as i32);
    ui.set_can_curve_undo(!v.curve_undo.is_empty());
    ui.set_can_curve_redo(!v.curve_redo.is_empty());
    set_model(
        ui.get_channel_choices(),
        |m| ui.set_channel_choices(m),
        choices(&["CPU", "dGPU", t(CoolerShort)], "channel", c),
    );
    let fan_base = v.fan_base().and_then(|f| f["name"].as_str()).unwrap_or("—");
    let fan_base_choices: Vec<Choice> = v
        .fan_templates()
        .filter_map(|f| {
            let name = f["name"].as_str()?;
            Some(choice(
                name,
                format!("set-fan-base:{name}"),
                name == fan_base,
            ))
        })
        .collect();
    ui.set_fan_base_name(fan_base.into());
    set_model(
        ui.get_fan_base_choices(),
        |m| ui.set_fan_base_choices(m),
        fan_base_choices,
    );
    ui.set_fan_has_hidden_builtins(!v.pref.hidden_builtin_fan_profiles.is_empty());

    let cool_drop_choices: Vec<Choice> = v
        .fan_catalog()
        .filter_map(|f| {
            let name = f["name"].as_str()?;
            let id = f["id"].as_str().unwrap_or(name);
            Some(choice(name, format!("fan:{id}"), v.fan_same(f, &cur_key)))
        })
        .collect();
    set_model(
        ui.get_cool_preset_choices(),
        |m| ui.set_cool_preset_choices(m),
        cool_drop_choices,
    );

    // 3-column preset preview tiles
    let active_fan = v.get("GetActiveProfileJSON")["fan"]["fanProfile"]
        .as_str()
        .unwrap_or("");
    let all_profiles = array(v.get("GetProfilesJSON"));
    let cur_entry = v.fan_entry(&cur_key);
    let owners: Vec<String> = all_profiles
        .iter()
        .filter(|p| {
            p["fan"]["fanProfile"].as_str().is_some_and(|k| {
                k == cur_key || k == fan_name || cur_entry.is_some_and(|e| v.fan_same(e, k))
            })
        })
        .map(|p| string(&p["name"]))
        .collect();
    ui.set_assigned_profiles_text(owners.join(" · ").into());

    let custom_fans = array(v.get("GetCustomFanProfilesJSON"));
    let mut presets = Vec::new();
    for entry in v.visible_builtins() {
        let id = string(&entry["id"]);
        let name = string(&entry["name"]);
        let (cpu, gpu, wc) = builtin_preset_curves(&name);
        presets.push(CoolPresetTileData {
            id: id.into(),
            name: name.clone().into(),
            meta: format!(
                "{}{}",
                t(Builtin),
                if v.fan_same(entry, active_fan) {
                    format!(" · {}", t(Assigned))
                } else {
                    String::new()
                }
            )
            .into(),
            selected: v.fan_same(entry, &cur_key),
            builtin: true,
            path_cpu: mini_curve_path(&cpu).into(),
            path_gpu: mini_curve_path(&gpu).into(),
            path_wc: mini_curve_path(&wc).into(),
        });
    }
    for entry in custom_fans {
        let id = string(&entry["id"]);
        let name = string(&entry["name"]);
        let payload = &entry["json"];
        let decoded = payload
            .as_str()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
        let preview = |key: &str| {
            let points = array(&decoded.as_ref().unwrap_or(payload)[key]);
            points
                .iter()
                .filter_map(|pt| Some((pt["temp"].as_i64()?, pt["speed"].as_i64()?)))
                .enumerate()
                .map(|(i, (t, y))| {
                    format!(
                        "{}{} {}",
                        if i == 0 { 'M' } else { 'L' },
                        (t.clamp(20, 100) - 20) * 2,
                        100 - y.clamp(0, 100)
                    )
                })
                .collect::<String>()
                .into()
        };
        presets.push(CoolPresetTileData {
            id: id.into(),
            name: name.clone().into(),
            meta: format!(
                "{}{}",
                t(Custom),
                if v.fan_same(entry, active_fan) {
                    format!(" · {}", t(Assigned))
                } else {
                    String::new()
                }
            )
            .into(),
            selected: v.fan_same(entry, &cur_key),
            builtin: false,
            path_cpu: preview("tableCPU"),
            path_gpu: preview("tableGPU"),
            path_wc: preview("tableWaterCoolerFan"),
        });
    }
    ui.set_fan_sync(v.linked_fans);
    let at = |id: &str| presets.iter().position(|f| f.id == id);
    let current = at(&v.fan_preview);
    ui.set_fan_preview(current.map_or(-1, |i| i as i32));
    let other = at(&v.fan_other)
        .or_else(|| presets.iter().position(|f| f.selected))
        .unwrap_or_default();
    ui.set_fan_other(other as i32);
    let compare = presets
        .iter()
        .enumerate()
        .map(|(i, f)| choice(f.name.clone(), format!("fan-other:{}", f.id), i == other))
        .collect();
    set_model(ui.get_fan_compare(), |m| ui.set_fan_compare(m), compare);
    set_model(ui.get_cool_presets(), |m| ui.set_cool_presets(m), presets);

    // BLE Status & Controls
    let wc_sup = v.get("GetWaterCoolerSupported") == true;
    let wc_en = v.get("IsWaterCoolerEnabled") == true;
    let wc_auto = v.get("IsWaterCoolerAutoControlEnabled") == true;
    let manual_lvl = ui.get_wc_manual_level() as usize;
    ui.set_wc_supported(wc_sup);
    ui.set_wc_enabled(wc_en);
    ui.set_wc_auto(wc_auto);
    ui.set_wc_fan_val(
        v.queued_water_speed
            .or(v.pending_water_speed)
            .unwrap_or_else(|| {
                v.get("GetWaterCoolerFanSpeed")
                    .as_i64()
                    .unwrap_or(50)
                    .clamp(0, 100) as i32
            }),
    );
    let [wr, wg, wb] = v.wc_led_rgb;
    ui.set_wc_led_color(Color::from_rgb_u8(wr, wg, wb));
    ui.set_wc_led_r(i32::from(wr));
    ui.set_wc_led_g(i32::from(wg));
    ui.set_wc_led_b(i32::from(wb));
    set_model(
        ui.get_wc_led_mode_choices(),
        |m| ui.set_wc_led_mode_choices(m),
        choices(
            &["Static", "Breathe", "Colorful", "BreatheColor"],
            "wc-led-mode",
            v.wc_led_mode,
        ),
    );

    let levels = [t(Off), "7 V", "8 V", "11 V"];
    let points = v.points();
    if points.is_empty() {
        ui.set_curve_has_selected(false);
        set_model(ui.get_knots(), |m| ui.set_knots(m), vec![]);
        return;
    }

    let min_speed = v.fans_min_speed();
    let off_available = v.fans_off_available();
    let sel = v.curve_selected.map(|i| i.min(points.len() - 1));
    let val_label = |duty: u8| {
        if c == 3 {
            levels.get(duty as usize).unwrap_or(&"—").to_string()
        } else {
            format!("{duty}%")
        }
    };

    let curve_path = if c == 3 {
        stepped_pump_path(&points)
    } else {
        let mut p = String::new();
        let mut prev_y: Option<u8> = None;
        let mut prev_ay = 138.0f32;
        for (i, (x, y)) in points.iter().enumerate() {
            let tx = ((*x as f32) - 20.0) / 80.0;
            let ax = (tx * 800.0).clamp(0.0, 800.0);
            let ay = (138.0 - 134.0 * (*y as f32) / 100.0).clamp(2.0, 138.0);
            if i == 0 {
                p.push_str(&format!("M{ax:.1} {ay:.1}"));
            } else {
                if c < 2 && min_speed > 0 && prev_y == Some(0) && *y > 0 {
                    p.push_str(&format!("L{ax:.1} {prev_ay:.1}"));
                }
                p.push_str(&format!("L{ax:.1} {ay:.1}"));
            }
            prev_y = Some(*y);
            prev_ay = ay;
        }
        p
    };
    let sensor = v.curve_temperature();

    let denom = if c == 3 { 3.0 } else { 100.0 };
    let knots: Vec<CurveKnot> = points
        .iter()
        .enumerate()
        .map(|(i, (pt, py))| CurveKnot {
            x: (((*pt as f32) - 20.0) / 80.0).clamp(0.0, 1.0),
            y: (138.0 - 134.0 * (*py as f32) / denom).clamp(2.0, 138.0) / 140.0,
            selected: sel == Some(i),
        })
        .collect();

    let curve_title = if c == 3 { t(Pump) } else { t(Fans) };
    ui.set_curve_left(
        match sel {
            Some(i) => {
                let (temp, duty) = points[i];
                format!("{curve_title}: {temp} °C · {}", val_label(duty))
            }
            None => curve_title.to_string(),
        }
        .into(),
    );
    let sensor_label = match c {
        0 => "CPU",
        1 => "dGPU",
        _ => t(SensorMax),
    };
    ui.set_fans_min_speed(i32::from(min_speed));
    ui.set_fans_off_available(off_available);
    let reading = sensor.map_or_else(|| "—".into(), |temp| format!("{temp} °C"));
    let range = match c {
        0 | 1 => {
            if min_speed == 0 {
                t(AirRangeFull).to_string()
            } else if off_available {
                t(AirRangeOrZero).replace("{}", &min_speed.to_string())
            } else {
                t(AirRangeMin).replace("{}", &min_speed.to_string())
            }
        }
        2 => t(WaterRange).to_string(),
        _ => String::new(),
    };
    ui.set_curve_right(
        if range.is_empty() {
            format!("{sensor_label} {reading}")
        } else {
            format!("{range} · {sensor_label} {reading}")
        }
        .into(),
    );
    ui.set_sensor_temp(sensor.unwrap_or(-1));
    ui.set_curve_path(curve_path.into());

    let actual = v.fan_duty(c);
    let forecast = sensor
        .filter(|t| (20..=100).contains(t))
        .zip(actual)
        .zip(v.fan_history.get(c))
        .map(|((temp, duty), history)| {
            crate::forecast::project(
                &points,
                c == 2,
                min_speed,
                off_available,
                history,
                (temp as f32, duty as f32),
            )
        })
        .unwrap_or_default();
    let end = forecast.last().copied().or_else(|| {
        sensor.filter(|_| c < 3).map(|t| {
            (
                t as f32,
                crate::forecast::target(&points, t as f32, c == 2, min_speed, off_available),
            )
        })
    });
    ui.set_curve_forecast_path(crate::forecast::dashed_path(&forecast).into());
    ui.set_curve_target_temp(end.map_or(-1., |(t, _)| t));
    ui.set_curve_target_pct(end.map_or(-1., |(_, y)| y));
    let pct = |n: Option<i32>| n.map_or_else(|| "—".to_string(), |v| format!("{v}%"));
    ui.set_curve_actual_pct(actual.unwrap_or(-1));
    ui.set_curve_actual_label(if c == 3 {
        Default::default()
    } else {
        format!("EWMA · {} {}", t(ActualWord), pct(actual)).into()
    });
    ui.set_curve_target_label(if c == 3 {
        Default::default()
    } else {
        let label = if forecast.is_empty() {
            t(TargetWord)
        } else {
            t(TargetForecastWord)
        };
        end.map_or_else(
            || "—".into(),
            |(t, y)| format!("{label} {t:.1} °C · {y:.0}%").into(),
        )
    });
    let trail: Vec<_> = v
        .fan_history
        .get(c)
        .into_iter()
        .flatten()
        .map(|&(temp, speed)| CurveKnot {
            x: ((temp as f32 - 20.) / 80.).clamp(0., 1.),
            y: (138. - 1.34 * speed) / 140.,
            selected: false,
        })
        .collect();
    let path: String = trail
        .iter()
        .enumerate()
        .map(|(i, k)| {
            format!(
                "{}{:.1} {:.1}",
                if i == 0 { 'M' } else { 'L' },
                k.x * 800.,
                k.y * 140.
            )
        })
        .collect();
    ui.set_curve_trail_path(path.into());
    set_model(ui.get_curve_trail(), |m| ui.set_curve_trail(m), trail);
    ui.set_curve_has_selected(sel.is_some());
    ui.set_selected_point_label(
        match sel {
            Some(i) => {
                let (temp, duty) = points[i];
                format!("{temp} °C · {}", val_label(duty))
            }
            None => "—".to_string(),
        }
        .into(),
    );
    set_model(ui.get_knots(), |m| ui.set_knots(m), knots);

    if v.route.1 == 2 && wc_auto {
        let active_step = sel.map_or(usize::MAX, |i| points[i].1 as usize);
        set_model(
            ui.get_wc_pump_choices(),
            |m| ui.set_wc_pump_choices(m),
            choices(&levels, "step", active_step),
        );
    } else {
        set_model(
            ui.get_wc_pump_choices(),
            |m| ui.set_wc_pump_choices(m),
            choices(&levels, "pump", manual_lvl),
        );
    }
}

fn update_power(ui: &Shell, v: &Vm) {
    let t = |m| v.t(m);
    let config = v.draft.policy.as_ref().unwrap_or(&Value::Null);

    let cur_mode = &v.get("GetPowerPolicyJSON")["manual_mode"];
    let m_choices: Vec<Choice> = ["auto", "ac", "type_c", "bat"]
        .iter()
        .enumerate()
        .map(|(i, m)| {
            choice(
                [t(Automatic), "AC", "Type-C", t(Battery)][i],
                format!("mode:{m}"),
                cur_mode == *m,
            )
        })
        .collect();
    set_model(
        ui.get_power_mode_choices(),
        |m| ui.set_power_mode_choices(m),
        m_choices,
    );

    let bat = &v.get("session")["batteries"][0];
    let bat_ec = &v.get("GetSystemInfoJSON")["batteryEc"];
    ui.set_power_source_summary(ui.get_power());
    let mut details = vec![];
    if let Some(w) = bat["powerWatts"].as_f64() {
        details.push(format!("{w:.1} W"))
    }
    let pack_mv = bat["voltageMv"]
        .as_u64()
        .filter(|&mv| mv > 0)
        .or_else(|| bat_ec["packVoltageMv"].as_u64().filter(|&mv| mv > 0));
    if let Some(mv) = pack_mv {
        details.push(format!("{:.2} V", mv as f64 / 1000.0))
    }
    if let Some(temp) = bat_ec["tempC"].as_f64() {
        details.push(format!("{temp:.1} °C"))
    }
    if let Some(wear) = bat["wearPercent"].as_f64() {
        details.push(format!("{} {wear:.1}%", t(BatteryWear)))
    }
    if let Some(count) = bat["cycles"]
        .as_u64()
        .filter(|&c| c > 0)
        .or_else(|| bat_ec["cycleCount"].as_u64().filter(|&c| c > 0))
    {
        details.push(format!("{} {count}", t(BatteryCycles)))
    }
    if let Some(m) = bat["remainingMinutes"].as_u64() {
        details.push(format!("{} {}:{:02}", t(BatteryTime), m / 60, m % 60))
    }
    ui.set_battery_details(details.join("  ·  ").into());

    let raw_cells: Vec<u64> = bat_ec["cellVoltagesMv"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_u64)
                .filter(|mv| (2500..=4550).contains(mv))
                .collect()
        })
        .unwrap_or_default();
    let (cells, cells_meta) = if (2..=6).contains(&raw_cells.len()) {
        let min = raw_cells.iter().copied().min().unwrap_or(0);
        let max = raw_cells.iter().copied().max().unwrap_or(0);
        let list_cells: Vec<MetricStat> = raw_cells
            .iter()
            .enumerate()
            .map(|(i, mv)| MetricStat {
                label: format!("C{}", i + 1).into(),
                value: format!("{:.3} V", *mv as f64 / 1000.0).into(),
            })
            .collect();
        (
            list_cells,
            format!("{}S · Δ {} mV", raw_cells.len(), max - min),
        )
    } else if let (Some(mv), Some(design_mv)) =
        (pack_mv, bat["voltageDesignMv"].as_u64().filter(|&d| d > 0))
    {
        let s = ((design_mv as f64) / 3850.0).round() as u64;
        if (2..=6).contains(&s) {
            let avg = (mv as f64 / 1000.0) / (s as f64);
            let unit = if v.pref.english {
                "cell (ACPI avg)"
            } else {
                "яч. (среднее ACPI)"
            };
            (Vec::new(), format!("{s}S · ~{avg:.3} V / {unit}"))
        } else {
            (Vec::new(), String::new())
        }
    } else {
        (Vec::new(), String::new())
    };
    set_model(ui.get_battery_cells(), |m| ui.set_battery_cells(m), cells);
    ui.set_battery_cells_meta(cells_meta.into());

    ui.set_battery_pct(scaled_unit(&bat["capacity"], "%").into());
    ui.set_battery_state(localize_battery_status(
        v,
        bat["status"].as_str().unwrap_or(""),
    ));

    let cur_start = v.get("GetChargeStartThreshold");
    let start_avail: Vec<i32> = array(v.get("GetChargeStartAvailableThresholds"))
        .iter()
        .filter_map(|n| n.as_i64().and_then(|v| i32::try_from(v).ok()))
        .collect();
    if start_avail.len() > 6 {
        let min = start_avail.iter().copied().min().unwrap_or(0);
        let max = start_avail.iter().copied().max().unwrap_or(100);
        let cur = cur_start.as_i64().unwrap_or(i64::from(min)) as i32;
        ui.set_charge_from_slider(true);
        ui.set_charge_from_min(min);
        ui.set_charge_from_max(max);
        ui.set_charge_from_val(cur.clamp(min, max));
        let quick: Vec<Choice> = [40, 60, 70, 80]
            .into_iter()
            .filter(|&p| p >= min && p <= max)
            .map(|p| choice(format!("{p}%"), format!("charge:from:{p}"), p == cur))
            .collect();
        set_model(
            ui.get_charge_from_choices(),
            |m| ui.set_charge_from_choices(m),
            quick,
        );
    } else {
        ui.set_charge_from_slider(false);
        let start_c: Vec<Choice> = start_avail
            .iter()
            .map(|&n| choice(format!("{n}%"), format!("charge:from:{n}"), cur_start == n))
            .collect();
        set_model(
            ui.get_charge_from_choices(),
            |m| ui.set_charge_from_choices(m),
            start_c,
        );
    }

    let cur_end = v.get("GetChargeEndThreshold");
    let end_avail: Vec<i32> = array(v.get("GetChargeEndAvailableThresholds"))
        .iter()
        .filter_map(|n| n.as_i64().and_then(|v| i32::try_from(v).ok()))
        .collect();
    if end_avail.len() > 6 {
        let min = end_avail.iter().copied().min().unwrap_or(50);
        let max = end_avail.iter().copied().max().unwrap_or(100);
        let cur = cur_end.as_i64().unwrap_or(i64::from(max)) as i32;
        ui.set_charge_to_slider(true);
        ui.set_charge_to_min(min);
        ui.set_charge_to_max(max);
        ui.set_charge_to_val(cur.clamp(min, max));
        let quick: Vec<Choice> = [60, 80, 90, 100]
            .into_iter()
            .filter(|&p| p >= min && p <= max)
            .map(|p| choice(format!("{p}%"), format!("charge:to:{p}"), p == cur))
            .collect();
        set_model(
            ui.get_charge_to_choices(),
            |m| ui.set_charge_to_choices(m),
            quick,
        );
    } else {
        ui.set_charge_to_slider(false);
        let end_c: Vec<Choice> = end_avail
            .iter()
            .map(|&n| choice(format!("{n}%"), format!("charge:to:{n}"), cur_end == n))
            .collect();
        set_model(
            ui.get_charge_to_choices(),
            |m| ui.set_charge_to_choices(m),
            end_c,
        );
    }

    let cur_cp = v.get("GetCurrentChargingProfile").as_str().unwrap_or("");
    let cp: Vec<Choice> = array(v.get("GetChargingProfilesAvailable"))
        .iter()
        .filter_map(|n| n.as_str())
        .map(|s| {
            let (lbl, desc) = charging_profile_info(v, s);
            choice_tip(lbl, format!("charging-profile:{s}"), s == cur_cp, desc)
        })
        .collect();
    ui.set_charging_profile_desc(charging_profile_info(v, cur_cp).1.into());
    set_model(
        ui.get_charging_profile_choices(),
        |m| ui.set_charging_profile_choices(m),
        cp,
    );

    let cur_cpr = v.get("GetCurrentChargingPriority").as_str().unwrap_or("");
    let cpr: Vec<Choice> = array(v.get("GetChargingPrioritiesAvailable"))
        .iter()
        .filter_map(|n| n.as_str())
        .map(|s| {
            let (lbl, desc) = charging_priority_info(v, s);
            choice_tip(lbl, format!("priority:{s}"), s == cur_cpr, desc)
        })
        .collect();
    ui.set_charging_priority_desc(charging_priority_info(v, cur_cpr).1.into());
    set_model(
        ui.get_charging_priority_choices(),
        |m| ui.set_charging_priority_choices(m),
        cpr,
    );

    ui.set_policy_enabled(config["enabled"] == true);
    ui.set_wake_only_lid_kb(config["lid"]["wakeOnlyLidAndKeyboard"] == true);

    set_model(
        ui.get_device_rows(),
        |m| ui.set_device_rows(m),
        build_device_rows(v),
    );
}

fn update_dgpu(ui: &Shell, v: &Vm) {
    let session = v.get("session");
    ui.set_session_available(!session.is_null() && session["processesSampled"] != false);
    ui.set_confirm_stop_label(
        v.confirmation
            .as_deref()
            .and_then(|s| s.strip_prefix("stop:"))
            .and_then(|target| {
                array(&session["processes"])
                    .iter()
                    .find(|p| format!("{}:{}", p["pid"], p["startTime"]) == target)
            })
            .map(|p| format!("{} · PID {}", string(&p["name"]), p["pid"]))
            .unwrap_or_default()
            .into(),
    );
    let procs: Vec<ProcessRowData> = array(&session["processes"])
        .iter()
        .take(512)
        .map(|p| ProcessRowData {
            name: string(&p["name"]).into(),
            pid: string(&p["pid"]).into(),
            detail: "".into(),
            cmd: format!("stop:{}:{}", p["pid"], p["startTime"]).into(),
        })
        .collect();
    set_model(ui.get_processes(), |m| ui.set_processes(m), procs);

    let tile = metrics::discrete(v);
    let gpu = v.get("GetDGpuInfoValuesJSON");
    ui.set_dgpu_name(tile.model_name);
    ui.set_dgpu_sleeping(tile.sleeping);
    let state = if tile.sleeping {
        format!("D3cold · {}", v.t(Asleep))
    } else if !v.online {
        v.t(Offline).to_string()
    } else if session["gpuState"] == "active" {
        v.t(GpuActive).to_string()
    } else {
        v.t(NoSensorData).to_string()
    };
    ui.set_dgpu_state(state.into());
    ui.set_dgpu_detail(
        [tile.badge.as_str(), tile.health.as_str()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("  ·  ")
            .into(),
    );
    let visible = !tile.sleeping && gpu.is_object();
    ui.set_dgpu_readings(if visible {
        metrics::gpu_readings(v)
    } else {
        Default::default()
    });
    ui.set_dgpu_limits(if visible {
        metrics::gpu_limits(v)
    } else {
        Default::default()
    });
    ui.set_dgpu_ratio(if visible {
        metrics::power_ratio(gpu)
    } else {
        -1.
    });
    update_mux(ui, v);
}

fn mux_label(mode: &str) -> &str {
    match mode {
        "mshybrid" => "MSHybrid",
        "dynamic" => "Intel DDS",
        "dgpu_only" => "dGPU only",
        "igpu_only" => "iGPU only",
        other => other,
    }
}

fn update_mux(ui: &Shell, v: &Vm) {
    let mux = v.get("GetMuxStateJSON");
    ui.set_mux_writable(mux["writable"] == true);
    let mux_c: Vec<Choice> = array(&mux["supportedModes"])
        .iter()
        .map(|m| {
            choice(
                mux_label(m.as_str().unwrap_or("")),
                format!("mux:{}", string(m)),
                mux["bootMode"] == *m,
            )
        })
        .collect();
    set_model(ui.get_mux_choices(), |m| ui.set_mux_choices(m), mux_c);
    ui.set_mux_confirm_mode(
        v.confirmation
            .as_deref()
            .and_then(|s| s.strip_prefix("mux:"))
            .map(mux_label)
            .unwrap_or("")
            .into(),
    );
}

fn update_peripherals(view: &mut View, ui: &Shell, v: &Vm) {
    let t = |m| v.t(m);
    let settings = v.get("GetLightbarSettingsJSON");
    let caps = v.get("GetKeyboardBacklightCapabilitiesJSON");
    let zones = crate::keyboard::count(v);

    ui.set_kb_supported(zones > 0);
    ui.set_kb_selected_count(v.draft.zones.len() as i32);
    ui.set_kb_total_zones(zones as i32);
    ui.set_bar_supported(settings["power_settings"].is_object());
    ui.set_logo_supported(settings["lid_logo"].is_object());

    if crate::keyboard::is_calibrated(v) {
        ui.set_kb_layout_badge(format!("MECHREVO YAOSHI · 101 · {}", t(Automatic)).into());
        set_model(
            ui.get_kb_layout_choices(),
            |m| ui.set_kb_layout_choices(m),
            vec![],
        );
    } else {
        ui.set_kb_layout_badge(Default::default());
        set_model(
            ui.get_kb_layout_choices(),
            |m| ui.set_kb_layout_choices(m),
            choices(&["ANSI · 104", "ISO · 105"], "layout", v.pref.iso as usize),
        );
    }
    set_model(
        ui.get_light_source_choices(),
        |m| ui.set_light_source_choices(m),
        choices(&["AC", "Type-C", t(Battery)], "bar", v.selected.min(2)),
    );

    if v.route.1 == 0 && zones > 0 {
        set_model(
            ui.get_tiles(),
            |m| ui.set_tiles(m),
            crate::keyboard::tiles(v),
        );
    }

    lighting::update(view, ui, v);
    let (hex, level_str) = crate::keyboard::current(v);
    let rgb = crate::keyboard::parse_rgb(&hex).unwrap_or([102, 238, 209]);
    let level = level_str.parse::<i32>().unwrap_or(100);
    ui.set_light_hex(hex.into());
    ui.set_light_color(Color::from_rgb_u8(rgb[0], rgb[1], rgb[2]));
    ui.set_light_r(i32::from(rgb[0]));
    ui.set_light_g(i32::from(rgb[1]));
    ui.set_light_b(i32::from(rgb[2]));
    ui.set_light_max(if v.route.1 == 0 {
        caps["maxBrightness"].as_i64().unwrap_or(255).clamp(1, 255) as i32
    } else {
        255
    });
    ui.set_light_level(level.clamp(0, ui.get_light_max()));

    let custom_swatches: Vec<ColorSwatchItem> = v
        .pref
        .custom_colors
        .iter()
        .filter_map(|hex| {
            let [r, g, b] = crate::keyboard::parse_rgb(hex)?;
            Some(ColorSwatchItem {
                hex: hex.as_str().into(),
                c: Color::from_rgb_u8(r, g, b),
                custom: true,
            })
        })
        .collect();
    set_model(
        ui.get_custom_swatches(),
        |m| ui.set_custom_swatches(m),
        custom_swatches,
    );
    ui.set_color_wheel_open(v.color_wheel_open);
    let (h, s, val) = color_wheel::rgb_to_hsv(rgb[0], rgb[1], rgb[2]);
    let wheel_val = if val < 0.15 { 1.0 } else { val };
    let (wx, wy) = color_wheel::marker_pos(rgb[0], rgb[1], rgb[2]);
    ui.set_color_wheel_x(wx);
    ui.set_color_wheel_y(wy);
    if v.color_wheel_open {
        let q = (wheel_val * 20.0).round().clamp(3.0, 20.0) as u8;
        let img = match &view.wheel_cache {
            Some((cached_q, cached_img)) if *cached_q == q => cached_img.clone(),
            _ => {
                let img = color_wheel::wheel_image(f32::from(q) / 20.0);
                view.wheel_cache = Some((q, img.clone()));
                img
            }
        };
        ui.set_color_wheel_image(img);
    }

    let display_hue = if s > 0.01 && val > 0.01 {
        h
    } else {
        v.picker_hue
    };
    ui.set_sv_x(s.clamp(0.0, 1.0));
    ui.set_sv_y((1.0 - val).clamp(0.0, 1.0));
    ui.set_hue_x((display_hue / 360.0).clamp(0.0, 1.0));
    let hue_img = match &view.hue_cache {
        Some(cached) => cached.clone(),
        None => {
            let img = color_wheel::hue_bar_image();
            view.hue_cache = Some(img.clone());
            img
        }
    };
    ui.set_hue_image(hue_img);
    let hq = (display_hue * 2.0).round().clamp(0.0, 720.0) as u16;
    let sv_img = match &view.sv_cache {
        Some((cached_h, cached_img)) if *cached_h == hq => cached_img.clone(),
        _ => {
            let img = color_wheel::sv_square_image(f32::from(hq) * 0.5);
            view.sv_cache = Some((hq, img.clone()));
            img
        }
    };
    ui.set_sv_image(sv_img);
}

fn charging_profile_info(v: &Vm, id: &str) -> (String, &'static str) {
    match id {
        "high_capacity" | "standard" | "full" => {
            (v.t(ChargeHighCap).into(), v.t(ChargeHighCapDesc))
        }
        "balanced" => (v.t(ChargeBalanced).into(), v.t(ChargeBalancedDesc)),
        "stationary" => (v.t(ChargeStationary).into(), v.t(ChargeStationaryDesc)),
        _ => (
            if id.is_empty() {
                "—".into()
            } else {
                id.into()
            },
            "",
        ),
    }
}

fn charging_priority_info(v: &Vm, id: &str) -> (String, &'static str) {
    match id {
        "performance" => (v.t(PriorityPerf).into(), v.t(PriorityPerfDesc)),
        "charge_battery" | "charging" | "battery" => {
            (v.t(PriorityCharge).into(), v.t(PriorityChargeDesc))
        }
        _ => (
            if id.is_empty() {
                "—".into()
            } else {
                id.into()
            },
            "",
        ),
    }
}

fn build_cpu_policy_rows(v: &Vm) -> Vec<PolicyTripleRow> {
    let config = v.draft.policy.as_ref().unwrap_or(&Value::Null);
    let avail_gov = array(v.get("GetAvailableGovernors"));
    let avail_epp = array(v.get("GetAvailableEPPs"));
    [
        (
            "governor",
            "Governor",
            device_policy::VALID_GOVERNORS,
            avail_gov,
        ),
        ("epp", "EPP", device_policy::VALID_EPP, avail_epp),
        ("aspm", "PCIe ASPM", device_policy::VALID_ASPM, &[][..]),
    ]
    .into_iter()
    .map(|(k, lbl, allowed, advertised)| {
        let opts_for = |mode: &str, current: &str| -> ModelRc<Choice> {
            let vec: Vec<Choice> = allowed
                .iter()
                .copied()
                .filter(|val| {
                    !val.is_empty()
                        && (k == "aspm"
                            || advertised.is_empty()
                            || advertised.iter().any(|a| a == *val))
                })
                .map(|val| choice(val, format!("set-policy:{mode}:{k}:{val}"), val == current))
                .collect();
            list(vec)
        };
        let ac = string(&config["cpu"]["ac"][k]);
        let tc = string(&config["cpu"]["type_c"][k]);
        let bat = string(&config["cpu"]["bat"][k]);
        PolicyTripleRow {
            label: lbl.into(),
            opts_ac: opts_for("ac", &ac),
            val_ac: ac.into(),
            cmd_ac: format!("policy:ac:{k}").into(),
            opts_tc: opts_for("type_c", &tc),
            val_tc: tc.into(),
            cmd_tc: format!("policy:type_c:{k}").into(),
            opts_bat: opts_for("bat", &bat),
            val_bat: bat.into(),
            cmd_bat: format!("policy:bat:{k}").into(),
        }
    })
    .collect()
}

fn build_device_rows(v: &Vm) -> Vec<DevicePolicyRow> {
    let config = v.draft.policy.as_ref().unwrap_or(&Value::Null);
    let mut devs: Vec<_> = array(&config["devices"]).iter().enumerate().collect();
    devs.sort_by_key(|(_, d)| device_order(d));
    devs.into_iter()
        .map(|(i, d)| {
            let ty = d["type"].as_str().unwrap_or("");
            let path = d["path"].as_str().unwrap_or("");
            let allowed: Vec<&str> = ["on", "auto", "off", "active", "inactive", "0", "1"]
                .into_iter()
                .filter(|val| device_policy::is_valid_value(ty, path, val))
                .collect();
            let opts_for = |mode: &str, current: &str| -> ModelRc<Choice> {
                list(
                    allowed
                        .iter()
                        .copied()
                        .map(|val| {
                            choice(val, format!("set-device:{i}:{mode}:{val}"), val == current)
                        })
                        .collect(),
                )
            };
            let ac = string(&d["ac_val"]);
            let tc = string(&d["type_c_val"]);
            let bat = string(&d["bat_val"]);
            DevicePolicyRow {
                name: string(&d["name"]).into(),
                sub: ty.into(),
                opts_ac: opts_for("ac", &ac),
                ac_val: ac.into(),
                cmd_ac: format!("device:{i}:ac").into(),
                opts_tc: opts_for("type_c", &tc),
                tc_val: tc.into(),
                cmd_tc: format!("device:{i}:type_c").into(),
                opts_bat: opts_for("bat", &bat),
                bat_val: bat.into(),
                cmd_bat: format!("device:{i}:bat").into(),
            }
        })
        .collect()
}

fn update_settings(ui: &Shell, v: &Vm, backend: &str, opaque: bool, side_eff: i32) {
    let p = &v.pref;

    ui.set_highlight_lang(v.highlight);
    ui.set_lang_filter(v.lang_filter.clone().into());
    let q = v.lang_filter.trim().to_lowercase();
    let langs = [
        (
            "RU",
            "Русский",
            "Russian",
            !p.english,
            "lang:0",
            "ru russian русский",
        ),
        (
            "EN",
            "English",
            "Английский",
            p.english,
            "lang:1",
            "en english английский",
        ),
    ];
    let lang_rows: Vec<LangOptionData> = langs
        .into_iter()
        .filter(|(_, nat, oth, _, _, hay)| {
            q.is_empty()
                || nat.to_lowercase().contains(&q)
                || oth.to_lowercase().contains(&q)
                || hay.contains(&q)
        })
        .map(|(tag, nat, oth, active, cmd, _)| LangOptionData {
            tag: tag.into(),
            native: nat.into(),
            other: oth.into(),
            active,
            cmd: cmd.into(),
        })
        .collect();
    set_model(ui.get_languages(), |m| ui.set_languages(m), lang_rows);

    ui.set_theme_idx(p.effective_theme(v.system_dark));
    ui.set_theme_auto(p.theme_auto);
    ui.set_renderer_mode(p.renderer_mode);
    ui.set_renderer_battery_eco(p.renderer_battery_eco);
    let r_lbl = v.t(RenderRestartHint).replace("{0}", v.active_renderer);
    ui.set_active_renderer_label(r_lbl.split('.').next().unwrap_or("").into());
    ui.set_motion_mode(p.motion);
    ui.set_motion_battery_save(p.motion_battery_save);
    ui.set_recorder(v.recorder);
    ui.set_qt_path(v.draft.value("qt").into());

    ui.set_window_level(p.window);
    ui.set_side_level(side_eff);
    ui.set_linked_side(p.linked_side);
    ui.set_density_idx(p.density);
    ui.set_tint_idx(p.tint);
    ui.set_blur_idx(if backend.is_empty() { 2 } else { p.blur_mode });
    ui.set_compositor_name(backend.into());
    let c_eff = if opaque || p.theme >= 2 {
        100
    } else {
        (p.window + [5, 10, 15, 100][p.density.clamp(0, 3) as usize]).min(100)
    };
    let w_eff = if opaque || p.theme >= 2 {
        100
    } else {
        p.window
    };
    let s_eff = if opaque || p.theme >= 2 {
        100
    } else {
        side_eff
    };
    ui.set_effective_alpha(format!("{w_eff}% / {s_eff}% / {c_eff}%").into());

    update_mux(ui, v);
    let hk_rows: Vec<PolicyTripleRow> = ucc_core::VALID_HOTKEY_IDS
        .iter()
        .filter_map(|&key| {
            let val = v.get("GetHotkeyActionsJSON").get(key)?;
            let cur = string(val);
            let opts: Vec<Choice> = ucc_core::VALID_HOTKEY_ACTIONS
                .iter()
                .copied()
                .map(|act| choice(act, format!("set-hotkey:{key}:{act}"), act == cur))
                .collect();
            Some(PolicyTripleRow {
                label: key.into(),
                opts_ac: list(opts),
                val_ac: cur.into(),
                cmd_ac: format!("hotkey:{key}").into(),
                opts_tc: Default::default(),
                val_tc: Default::default(),
                cmd_tc: Default::default(),
                opts_bat: Default::default(),
                val_bat: Default::default(),
                cmd_bat: Default::default(),
            })
        })
        .collect();
    set_model(ui.get_hotkey_rows(), |m| ui.set_hotkey_rows(m), hk_rows);
}

fn update_diagnostics(ui: &Shell, v: &Vm) {
    let t = |m| v.t(m);
    let sys = v.get("GetSystemInfoJSON");
    let health = v.get("GetDriverHealthJSON");
    let diag = v.get("GetDiagnosticsJSON");
    let active = v.get("GetActiveProfileJSON");
    let limits: Vec<String> = array(metrics::profile_limits(active))
        .iter()
        .filter_map(|n| n.as_u64().map(|w| w.to_string()))
        .collect();
    let limits_str = if limits.is_empty() {
        t(Defaults).to_string()
    } else {
        format!("{} W", limits.join(" / "))
    };
    let dgpu_cold = sleeping(&v.data);
    let gpu_name = first_str(sys, &["dGpuModel", "dGPU"]);
    let igpu_name = first_str(sys, &["iGpuModel", "iGPU"]);
    let model = first_str(sys, &["boardName", "laptopModel", "deviceName"]);
    let cpu_name = first_str(sys, &["cpuModel", "CPU"]);

    let hw_left = vec![
        DiagPair {
            label: t(ModelWord).into(),
            value: if model.is_empty() { "—" } else { model }.into(),
            tone: 0,
        },
        DiagPair {
            label: "CPU".into(),
            value: if cpu_name.is_empty() { "—" } else { cpu_name }.into(),
            tone: 0,
        },
        DiagPair {
            label: "PL1 / PL2 / PL4".into(),
            value: limits_str.into(),
            tone: 0,
        },
    ];
    let hw_right = vec![
        DiagPair {
            label: "dGPU".into(),
            value: if dgpu_cold {
                if gpu_name.is_empty() {
                    "D3cold".to_string()
                } else {
                    format!("{gpu_name} · D3cold")
                }
            } else if gpu_name.is_empty() {
                "—".to_string()
            } else {
                gpu_name.to_string()
            }
            .into(),
            tone: if dgpu_cold { 2 } else { 0 },
        },
        DiagPair {
            label: t(Source).into(),
            value: ui.get_power(),
            tone: 0,
        },
        DiagPair {
            label: t(Active).into(),
            value: active["name"].as_str().unwrap_or("—").into(),
            tone: 1,
        },
    ];
    set_model(ui.get_hw_left(), |m| ui.set_hw_left(m), hw_left);
    set_model(ui.get_hw_right(), |m| ui.set_hw_right(m), hw_right);

    let drv_ok = health
        .get("healthy")
        .and_then(Value::as_bool)
        .or_else(|| health.get("available").and_then(Value::as_bool))
        .unwrap_or(false);
    let drv_raw = first_str(health, &["platformBackend", "driver"]);
    let drv_name = if drv_raw.is_empty() {
        if drv_ok {
            "uwcc_rs"
        } else {
            "—"
        }
    } else {
        drv_raw
    };
    let kernel = first_str(health, &["kernel"]);
    let drv_display = if kernel.is_empty() {
        format!(
            "{drv_name} · {}",
            t(if drv_ok { AvailableWord } else { Unsupported })
        )
    } else {
        format!(
            "{drv_name} ({kernel}) · {}",
            t(if drv_ok { AvailableWord } else { Unsupported })
        )
    };
    let contract_ver = if diag["contract_version"].is_object() {
        let c = &diag["contract_version"];
        format!(
            "v{}.{}.{}",
            c["major"].as_u64().unwrap_or(1),
            c["minor"].as_u64().unwrap_or(0),
            c["patch"].as_u64().unwrap_or(0)
        )
    } else {
        let s = first_str(diag, &["contract_version", "contract"]);
        if s.is_empty() {
            "—".into()
        } else {
            s.into()
        }
    };
    let lifecycle_val = first_str(diag, &["lifecycle"]);
    let mut svc_rows = vec![
        DiagPair {
            label: t(ServiceVersion).into(),
            value: string(v.get("UccdVersion")).into(),
            tone: if v.online { 1 } else { 3 },
        },
        DiagPair {
            label: t(DriverWord).into(),
            value: drv_display.into(),
            tone: if drv_ok { 1 } else { 3 },
        },
        DiagPair {
            label: t(LifecycleWord).into(),
            value: if lifecycle_val.is_empty() {
                "—"
            } else {
                lifecycle_val
            }
            .into(),
            tone: 0,
        },
        DiagPair {
            label: t(ContractWord).into(),
            value: contract_ver.into(),
            tone: 0,
        },
    ];
    let safety = first_str(diag, &["thermal_safety"]);
    if !safety.is_empty() {
        svc_rows.push(DiagPair {
            label: t(Safety).into(),
            value: safety.into(),
            tone: if safety.eq_ignore_ascii_case("normal") {
                1
            } else {
                2
            },
        });
    }
    if !v.failure.is_empty() {
        svc_rows.push(DiagPair {
            label: t(Failed).into(),
            value: v.failure.clone().into(),
            tone: 2,
        });
    }
    set_model(ui.get_service_rows(), |m| ui.set_service_rows(m), svc_rows);

    ui.set_about_tab(v.about_tab as i32);
    ui.set_about_build_commit(build_commit_label().into());
    ui.set_diag_model(model.into());
    ui.set_diag_cpu(cpu_name.into());
    ui.set_diag_igpu(igpu_name.into());
    ui.set_diag_gpu(gpu_name.into());
    ui.set_diag_driver(if drv_ok { drv_name } else { "missing" }.into());

    let lic_docs: Vec<AboutDocItem> = about_docs::license_docs()
        .into_iter()
        .map(|d| AboutDocItem {
            id: d.id.into(),
            title: d.title.into(),
            summary: d.summary.into(),
            body: d.body.into(),
            expanded: v.about_doc_open == d.id,
        })
        .collect();
    set_model(
        ui.get_about_license_docs(),
        |m| ui.set_about_license_docs(m),
        lic_docs,
    );
    let cr_docs: Vec<AboutDocItem> = about_docs::credit_docs()
        .into_iter()
        .map(|d| AboutDocItem {
            id: d.id.into(),
            title: d.title.into(),
            summary: d.summary.into(),
            body: d.body.into(),
            expanded: v.about_doc_open == d.id,
        })
        .collect();
    set_model(
        ui.get_about_credit_docs(),
        |m| ui.set_about_credit_docs(m),
        cr_docs,
    );
    let (pkg_total, pkgs) = about_docs::packages(&v.about_pkg_query);
    ui.set_about_pkg_query(v.about_pkg_query.clone().into());
    ui.set_about_pkg_total(pkg_total as i32);
    let pkg_rows: Vec<AboutPackageRow> = pkgs
        .into_iter()
        .map(|p| AboutPackageRow {
            name: p.name.into(),
            version: p.version.into(),
            license: p.license.into(),
        })
        .collect();
    set_model(
        ui.get_about_packages(),
        |m| ui.set_about_packages(m),
        pkg_rows,
    );
    let open_blocks: Vec<AboutDocBlock> = about_docs::open_doc_blocks(&v.about_doc_open)
        .into_iter()
        .map(|b| AboutDocBlock {
            kind: b.kind,
            text: b.text.into(),
            col2: b.col2.into(),
            col3: b.col3.into(),
        })
        .collect();
    set_model(
        ui.get_about_open_doc_blocks(),
        |m| ui.set_about_open_doc_blocks(m),
        open_blocks,
    );
}

pub(crate) fn format_build_commit(
    official_release: bool,
    branch: &str,
    exact_tag: Option<&str>,
    short_hash: &str,
    dirty: bool,
) -> String {
    if official_release || short_hash.is_empty() {
        return String::new();
    }
    if branch == "main" && exact_tag.is_some_and(|tag| tag.starts_with('v')) && !dirty {
        return String::new();
    }
    if dirty {
        format!("{short_hash}-dirty")
    } else {
        short_hash.to_string()
    }
}

fn build_commit_label() -> String {
    let official = option_env!("UCC_BUILD_OFFICIAL") == Some("1");
    let branch = option_env!("UCC_BUILD_BRANCH").unwrap_or("");
    let tag = option_env!("UCC_BUILD_TAG").filter(|s| !s.is_empty());
    let hash = option_env!("UCC_BUILD_HASH").unwrap_or("");
    let dirty = option_env!("UCC_BUILD_DIRTY") == Some("1");
    format_build_commit(official, branch, tag, hash, dirty)
}

#[cfg(test)]
mod chart_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hover_respects_each_stream_sleep_and_empty_history() {
        let samples = [
            json!({"t":1000,"0":48,"4":42}),
            json!({"t":1500,"1":30}),
            json!({"t":2000,"0":56,"4":null}),
            json!({"t":3000,"0":60}),
            json!({"t":4000,"0":72,"4":53}),
            json!({"t":20000,"0":91,"4":66}),
        ];
        let rows = samples.iter().collect::<Vec<_>>();
        let read = |key, cursor| sample_at(list(samples_for(&rows, key, 0)), cursor).value;
        assert_eq!(read("4", 500), -1.);
        assert_eq!(read("0", 1800), 56.);
        assert_eq!(read("4", 1800), 42.);
        assert_eq!(read("4", 3000), -1.);
        assert_eq!(read("0", 3000), 60.);
        assert_eq!(read("4", 4000), 53.);
        assert_eq!(read("0", 12000), -1.);
        assert_eq!(read("4", 20000), 66.);
        assert_eq!(read("8", 20000), -1.);
    }

    #[test]
    fn interleaved_history_keeps_each_sensor_connected() -> crate::Result<()> {
        let mut bytes = Vec::new();
        for (id, times) in [
            (0, vec![0_i64, 2000, 4000]),
            (1, vec![500, 2500, 4500]),
            (4, vec![0, 4000]),
            (5, vec![500, 2500, 4500]),
        ] {
            bytes.push(id);
            bytes.extend((times.len() as u32).to_ne_bytes());
            for time in times {
                bytes.extend(time.to_ne_bytes());
                bytes.extend((60.0 + f64::from(id)).to_ne_bytes());
            }
        }
        let history = crate::ipc::decode(&bytes)?;
        let rows = array(&history).iter().collect::<Vec<_>>();
        for (sensor, count) in [("0", 3), ("1", 3), ("4", 2), ("5", 3)] {
            let path = series_path(&samples_for(&rows, sensor, 0), 5000, 100., false);
            assert_eq!(path.matches('M').count(), 1, "{sensor}: {path}");
            assert_eq!(path.matches('L').count(), count - 1);
        }
        Ok(())
    }

    #[test]
    fn explicit_sleep_and_long_gaps_break_only_the_affected_line() {
        let samples = [
            json!({"t":0,"0":67,"4":44}),
            json!({"t":1000,"0":65,"4":null}),
            json!({"t":2000,"0":64,"4":47}),
            json!({"t":3000,"0":68,"4":48}),
            json!({"t":11000,"0":68}),
            json!({"t":18000,"0":68,"4":49}),
        ];
        let rows = samples.iter().collect::<Vec<_>>();
        let gpu = series_path(&samples_for(&rows, "4", 0), 20000, 100., false);
        assert_eq!(gpu.matches('M').count(), 3);
        let cpu = series_path(&samples_for(&rows, "0", 0), 20000, 100., false);
        assert_eq!(cpu.matches('M').count(), 1);
        assert_eq!(cpu.matches('L').count(), 5);
    }
}
