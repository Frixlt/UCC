// SPDX-License-Identifier: GPL-3.0-or-later
use super::helpers::list;
use crate::{
    ipc::{sleeping, Route},
    model::*,
};
use serde_json::Value;
use slint::{Model, ModelRc, SharedString};
use ucc_ui::{ChartCardData, ChartSample, SleepBand, TimeSeriesItem, TipRow};

pub(super) const MAX_SAMPLE_GAP_MS: i32 = 12_000;

// A missing key belongs to a different sensor batch. An explicit null breaks this series.
pub(super) fn samples_for(rows: &[&Value], key: &str, start: i64) -> Vec<ChartSample> {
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
    if !left.value.is_finite() {
        return if cursor == left.offset_ms {
            left
        } else {
            absent
        };
    }
    if left.value < 0. || cursor == left.offset_ms {
        return left;
    }
    match samples.row_data(lo) {
        Some(right) if right.offset_ms.saturating_sub(left.offset_ms) > MAX_SAMPLE_GAP_MS => absent,
        Some(right)
            if right.value.is_finite()
                && right.value >= 0.
                && i64::from(right.offset_ms) - i64::from(cursor)
                    < i64::from(cursor) - i64::from(left.offset_ms) =>
        {
            right
        }
        _ if cursor.saturating_sub(left.offset_ms) > MAX_SAMPLE_GAP_MS => absent,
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
            value: if !pt.value.is_finite() || pt.value < 0.0 {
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
        if !sample.value.is_finite() || sample.value < 0. {
            prev = None;
            continue;
        }
        let time = sample.offset_ms;
        let x = 800. * f64::from(time) / duration.max(1) as f64;
        let y = 138. - 134. * (f64::from(sample.value) / scale.max(1.)).clamp(0., 1.);
        if let Some((_, x0, y0)) = prev.filter(|(t, ..)| time.saturating_sub(*t) <= MAX_SAMPLE_GAP_MS) {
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

pub(super) fn spark_paths(vals: &[f64], max_val: f64) -> (String, String) {
    let finite: Vec<f64> = vals.iter().copied().filter(|v| v.is_finite()).collect();
    if finite.len() < 2 {
        return (String::new(), String::new());
    }
    let base_max = if max_val.is_finite() { max_val } else { 10.0 };
    let max_v = finite.iter().copied().fold(base_max.max(10.0), f64::max);
    let min_v = finite.iter().copied().fold(max_v, f64::min).min(max_v - 10.0);
    let span = (max_v - min_v).max(10.0);
    let n = finite.len() - 1;
    let mut line = String::new();
    for (i, &val) in finite.iter().enumerate() {
        let x = 140.0 * i as f64 / n as f64;
        let y = 44.0 - 38.0 * ((val - min_v) / span).clamp(0.0, 1.0);
        line.push_str(&format!("{}{x:.1} {y:.1}", if i == 0 { 'M' } else { 'L' }));
    }
    let fill = format!("{line}V48H0Z");
    (fill, line)
}

pub(super) fn fmt_hms(ms: i64) -> String {
    let secs = ms.div_euclid(1000).rem_euclid(86400);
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

#[derive(Hash, PartialEq, Eq)]
struct ChartCacheKey {
    title: String,
    series_ids: Vec<(usize, String, String, i32, bool)>,
    horizon_min: i64,
    scale_max_bits: u64,
    unified: bool,
    cold: bool,
    history_len: usize,
    history_front_t: Option<i64>,
    history_back_t: Option<i64>,
    history_back_hash: u64,
}

const CHART_CACHE_MAX_ENTRIES: usize = 16;

thread_local! {
    static CHART_CACHE: std::cell::RefCell<std::collections::HashMap<ChartCacheKey, ChartCardData>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

fn hash_back_row(row: Option<&Value>) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    if let Some(v) = row {
        v.to_string().hash(&mut hasher);
    }
    hasher.finish()
}

pub(super) fn build_chart_card(
    v: &Vm,
    title: impl Into<SharedString>,
    series_ids: &[(usize, String, String, i32, bool)],
    horizon_min: i64,
    scale_max: f64,
) -> ChartCardData {
    let title: SharedString = title.into();
    let unified = v.route == Route(0, 1) && v.monitor_mode == 1;
    let cold = sleeping(&v.data);
    let back = v.history.back();
    let key = ChartCacheKey {
        title: title.to_string(),
        series_ids: series_ids.to_vec(),
        horizon_min,
        scale_max_bits: scale_max.to_bits(),
        unified,
        cold,
        history_len: v.history.len(),
        history_front_t: v.history.front().and_then(|r| r["t"].as_i64()),
        history_back_t: back.and_then(|r| r["t"].as_i64()),
        history_back_hash: hash_back_row(back),
    };
    if let Some(cached) = CHART_CACHE.with(|c| c.borrow().get(&key).cloned()) {
        return cached;
    }

    let end = back.and_then(|r| r["t"].as_i64()).unwrap_or(600_000);
    let duration = horizon_min.max(1) * 60_000;
    let start = end.saturating_sub(duration);
    let data: Vec<_> = v
        .history
        .iter()
        .filter(|r| r["t"].as_i64().is_some_and(|t| t >= start))
        .collect();
    let max_val = if unified {
        100.
    } else {
        data.iter()
            .flat_map(|r| {
                series_ids
                    .iter()
                    .filter_map(|(_, k, ..)| r[k.as_str()].as_f64())
                    .filter(|val| val.is_finite())
            })
            .fold(scale_max, f64::max)
    };
    let series: Vec<TimeSeriesItem> = series_ids
        .iter()
        .map(|(id, key, label, color_kind, dashed)| {
            let samples = samples_for(&data, key, start);
            let scale = if unified {
                samples
                    .iter()
                    .map(|p| f64::from(p.value))
                    .filter(|val| val.is_finite())
                    .fold(metric_scale(*id), f64::max)
            } else {
                max_val
            };
            let cur = samples
                .last()
                .filter(|p| {
                    p.value.is_finite()
                        && p.value >= 0.
                        && duration.saturating_sub(i64::from(p.offset_ms))
                            <= i64::from(MAX_SAMPLE_GAP_MS)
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
        .any(|(_, k, ..)| matches!(k.as_str(), "4" | "5" | "6" | "7" | "8" | "9"))
    {
        sleep_bands(&data, start, duration, cold)
    } else {
        vec![]
    };
    let card = ChartCardData {
        start_ms: start.rem_euclid(86_400_000) as i32,
        duration_ms: duration as i32,
        title,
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
    };
    CHART_CACHE.with(|c| {
        let mut cache = c.borrow_mut();
        if cache.len() >= CHART_CACHE_MAX_ENTRIES {
            cache.clear();
        }
        cache.insert(key, card.clone());
    });
    card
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

    #[test]
    fn non_finite_values_and_extreme_timestamps_are_safe() {
        let samples = list(vec![
            ChartSample {
                offset_ms: i32::MIN + 10,
                value: 50.0,
            },
            ChartSample {
                offset_ms: 0,
                value: f32::NAN,
            },
            ChartSample {
                offset_ms: 1000,
                value: f32::INFINITY,
            },
            ChartSample {
                offset_ms: i32::MAX - 10,
                value: 75.0,
            },
        ]);
        let pt_nan = sample_at(samples.clone(), 0);
        assert!(pt_nan.value.is_nan());
        let pt_gap = sample_at(samples.clone(), i32::MAX - 20_000);
        assert_eq!(pt_gap.value, -1.0);
        let pt_min = sample_at(samples.clone(), i32::MIN + 20);
        // Next sample is at 0 (gap > MAX_SAMPLE_GAP_MS), so gap guard returns absent without overflow.
        assert_eq!(pt_min.value, -1.0);
        let pt_min_exact = sample_at(samples.clone(), i32::MIN + 10);
        assert_eq!(pt_min_exact.value, 50.0);

        let raw = [
            ChartSample {
                offset_ms: i32::MIN + 10,
                value: 50.0,
            },
            ChartSample {
                offset_ms: 0,
                value: f32::NAN,
            },
            ChartSample {
                offset_ms: 1000,
                value: f32::INFINITY,
            },
            ChartSample {
                offset_ms: i32::MAX - 10,
                value: 75.0,
            },
        ];
        let path = series_path(&raw, 20_000, 100.0, false);
        assert!(!path.contains("NaN"), "path contained NaN: {path}");
        assert!(!path.contains("inf"), "path contained inf: {path}");

        let (fill, line) = spark_paths(&[f64::NAN, 40.0, f64::INFINITY, 60.0], f64::NAN);
        assert!(!fill.contains("NaN") && !line.contains("NaN"));
        assert!(!fill.contains("inf") && !line.contains("inf"));
        assert!(!line.is_empty());

        let (empty_fill, empty_line) = spark_paths(&[f64::NAN, f64::INFINITY], 100.0);
        assert!(empty_fill.is_empty() && empty_line.is_empty());
    }
}
