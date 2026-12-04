// SPDX-License-Identifier: GPL-3.0-or-later
//! Graphical Rust UI state model & CPU-only HTML5/SVG renderer (`STAND.GUI`).
//!
//! Designed for zero dGPU D3cold wakeups (pure CPU SVG/DOM rendering, Linux + Windows).

use serde::{Deserialize, Serialize};

use crate::session::{InspectorView, StandSession};

/// Serializable graphical UI frame DTO consumed by desktop/web shells.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuiFrameModel {
    pub inspector: InspectorView,
    pub cpu_temp_series: Vec<(f64, f64)>,
    pub gpu_temp_series: Vec<(f64, f64)>,
    pub fan_duty_series: Vec<(f64, f64)>,
}

/// Builds a [`GuiFrameModel`] from the current [`StandSession`] timeline.
pub fn build_gui_frame_model(session: &StandSession) -> GuiFrameModel {
    let frames = session.active_frames();
    let cpu_temp_series = frames
        .iter()
        .map(|f| (f.awake_ns as f64 / 1e9, f.cpu_temp_c))
        .collect();
    let gpu_temp_series = frames
        .iter()
        .map(|f| (f.awake_ns as f64 / 1e9, f.gpu_temp_c))
        .collect();
    let fan_duty_series = frames
        .iter()
        .map(|f| (f.awake_ns as f64 / 1e9, f.fan_duty_pct))
        .collect();
    GuiFrameModel {
        inspector: session.inspector_view(),
        cpu_temp_series,
        gpu_temp_series,
        fan_duty_series,
    }
}

pub(crate) fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

pub(crate) fn svg_polyline(points: &[(f64, f64)], max_y: f64, width: f64, height: f64) -> String {
    if points.is_empty()
        || !max_y.is_finite()
        || max_y <= 0.0
        || !width.is_finite()
        || width <= 0.0
        || !height.is_finite()
        || height <= 0.0
    {
        return String::new();
    }
    let max_x = points
        .iter()
        .filter_map(|&(x, y)| (x.is_finite() && y.is_finite()).then_some(x))
        .fold(0.0_f64, f64::max)
        .max(1.0);
    let mut coords = Vec::with_capacity(points.len());
    for &(x, y) in points {
        if !x.is_finite() || !y.is_finite() {
            continue;
        }
        let px = (x / max_x).clamp(0.0, 1.0) * width;
        let py = height - (y / max_y).clamp(0.0, 1.0) * height;
        coords.push(format!("{px:.1},{py:.1}"));
    }
    coords.join(" ")
}

/// Renders a self-contained, CPU-only graphical HTML5/SVG dashboard for the Stand session.
pub fn render_gui_html(session: &StandSession) -> String {
    let model = build_gui_frame_model(session);
    let v = &model.inspector;
    let cpu_poly = svg_polyline(&model.cpu_temp_series, 110.0, 560.0, 160.0);
    let gpu_poly = svg_polyline(&model.gpu_temp_series, 110.0, 560.0, 160.0);
    let fan_poly = svg_polyline(&model.fan_duty_series, 100.0, 560.0, 160.0);
    let short_sha = &v.snapshot_sha256[..16.min(v.snapshot_sha256.len())];
    let verdict_escaped = escape_html(&format!("{:?}", v.verdict));
    let profiles_escaped = if v.active_profiles.is_empty() {
        "nominal".to_owned()
    } else {
        escape_html(&v.active_profiles.join(", "))
    };

    format!(
        r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>UCC Simulation Stand — {scenario}</title>
<style>
  body {{ font-family: system-ui, sans-serif; background: #0f172a; color: #e2e8f0; margin: 24px; }}
  .grid {{ display: grid; grid-template-columns: repeat(auto-fit, minmax(220px, 1fr)); gap: 12px; margin-bottom: 18px; }}
  .card {{ background: #1e293b; border: 1px solid #334155; border-radius: 10px; padding: 14px; }}
  .label {{ font-size: 12px; color: #94a3b8; text-transform: uppercase; }}
  .val {{ font-size: 22px; font-weight: 700; margin-top: 4px; }}
  svg {{ background: #0b1220; border: 1px solid #334155; border-radius: 8px; width: 100%; max-width: 600px; height: 180px; }}
</style>
</head>
<body>
  <h1>UCC Simulation Stand GUI</h1>
  <p>Scenario: <strong>{scenario}</strong> | Branch: <strong>{branch}</strong> | Step: <strong>{step}/{max_step}</strong> | Verdict: <strong>{verdict}</strong> | Snapshot: <code>{sha}...</code></p>
  <p>Clocks: awake=<code>{awake_ns}</code> ns ({awake_s:.3} s) | boot=<code>{boot_ns}</code> ns ({boot_s:.3} s)</p>
  <div class="grid">
    <div class="card"><div class="label">CPU Temp</div><div class="val">{cpu:.1} °C</div></div>
    <div class="card"><div class="label">GPU Temp</div><div class="val">{gpu:.1} °C</div></div>
    <div class="card"><div class="label">Heatsink</div><div class="val">{sink:.1} °C</div></div>
    <div class="card"><div class="label">Fan Duty</div><div class="val">{fan:.1} %</div></div>
  </div>
  <h2>Thermal &amp; Fan Timeline</h2>
  <svg viewBox="0 0 580 180" role="img" aria-label="Thermal and fan timeline">
    <g transform="translate(10,10)">
      <polyline fill="none" stroke="#f97316" stroke-width="2.5" points="{cpu_poly}" />
      <polyline fill="none" stroke="#38bdf8" stroke-width="2.0" points="{gpu_poly}" />
      <polyline fill="none" stroke="#22c55e" stroke-width="2.0" stroke-dasharray="5,3" points="{fan_poly}" />
    </g>
  </svg>
  <p>Branches: {branches} | Fired faults: {faults} | Pending faults: {pending_faults} | Profiles: {profiles}</p>
</body>
</html>
"##,
        scenario = escape_html(&v.scenario_name),
        branch = escape_html(&v.active_branch),
        step = v.current_step,
        max_step = v.total_steps.saturating_sub(1),
        verdict = verdict_escaped,
        sha = escape_html(short_sha),
        awake_ns = v.awake_ns,
        awake_s = v.awake_ns as f64 / 1e9,
        boot_ns = v.boot_ns,
        boot_s = v.boot_ns as f64 / 1e9,
        cpu = v.cpu_temp_c,
        gpu = v.gpu_temp_c,
        sink = v.heatsink_temp_c,
        fan = v.fan_duty_pct,
        cpu_poly = cpu_poly,
        gpu_poly = gpu_poly,
        fan_poly = fan_poly,
        branches = escape_html(&v.branch_names.join(", ")),
        faults = v.fired_faults,
        pending_faults = v.pending_faults,
        profiles = profiles_escaped,
    )
}
