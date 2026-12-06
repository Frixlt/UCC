// SPDX-License-Identifier: GPL-3.0-or-later
//! Graphical Rust UI state model & CPU-only HTML5/SVG renderer (`STAND.GUI`).
//!
//! Designed for zero dGPU D3cold wakeups (pure CPU SVG/DOM rendering, Linux + Windows).

use std::fmt::Write as _;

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
    let mut cpu_temp_series = Vec::with_capacity(frames.len());
    let mut gpu_temp_series = Vec::with_capacity(frames.len());
    let mut fan_duty_series = Vec::with_capacity(frames.len());
    for f in frames {
        let t = f.awake_ns as f64 / 1e9;
        cpu_temp_series.push((t, f.cpu_temp_c));
        gpu_temp_series.push((t, f.gpu_temp_c));
        fan_duty_series.push((t, f.fan_duty_pct));
    }
    GuiFrameModel {
        inspector: session.inspector_view(),
        cpu_temp_series,
        gpu_temp_series,
        fan_duty_series,
    }
}

const fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

fn escape_html_into(out: &mut String, s: &str) {
    let mut last = 0;
    for (idx, ch) in s.char_indices() {
        let replacement = match ch {
            '&' => Some("&amp;"),
            '<' => Some("&lt;"),
            '>' => Some("&gt;"),
            '"' => Some("&quot;"),
            '\'' => Some("&#x27;"),
            c if is_bidi_control(c) => Some(""),
            _ => None,
        };
        if let Some(rep) = replacement {
            if last < idx {
                out.push_str(&s[last..idx]);
            }
            out.push_str(rep);
            last = idx + ch.len_utf8();
        }
    }
    if last < s.len() {
        out.push_str(&s[last..]);
    }
}

#[cfg(test)]
pub(crate) fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    escape_html_into(&mut out, s);
    out
}

struct HtmlEscaped<'a>(&'a mut String);

impl std::fmt::Write for HtmlEscaped<'_> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        escape_html_into(self.0, s);
        Ok(())
    }
}

fn write_svg_polyline(
    out: &mut String,
    points: impl Iterator<Item = (f64, f64)> + Clone,
    max_y: f64,
    width: f64,
    height: f64,
) {
    if !max_y.is_finite()
        || max_y <= 0.0
        || !width.is_finite()
        || width <= 0.0
        || !height.is_finite()
        || height <= 0.0
    {
        return;
    }
    let max_x = points
        .clone()
        .filter_map(|(x, y)| (x.is_finite() && y.is_finite()).then_some(x))
        .fold(0.0_f64, f64::max)
        .max(1.0);
    let mut first = true;
    for (x, y) in points {
        if !x.is_finite() || !y.is_finite() {
            continue;
        }
        if !first {
            out.push(' ');
        }
        first = false;
        let px = (x / max_x).clamp(0.0, 1.0) * width;
        let py = height - (y / max_y).clamp(0.0, 1.0) * height;
        let _ = write!(out, "{px:.1},{py:.1}");
    }
}

#[cfg(test)]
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
    let mut out = String::with_capacity(points.len().saturating_mul(12));
    write_svg_polyline(&mut out, points.iter().copied(), max_y, width, height);
    out
}

/// Renders a self-contained, CPU-only graphical HTML5/SVG dashboard for the Stand session.
pub fn render_gui_html(session: &StandSession) -> String {
    let v = session.inspector_view();
    let frames = session.active_frames();
    let short_sha = &v.snapshot_sha256[..16.min(v.snapshot_sha256.len())];

    let mut out = String::with_capacity(2048_usize.saturating_add(frames.len().saturating_mul(36)));
    out.push_str(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<title>UCC Simulation Stand — ",
    );
    escape_html_into(&mut out, &v.scenario_name);
    out.push_str(
        "</title>\n<style>\n  body { font-family: system-ui, sans-serif; background: #0f172a; color: #e2e8f0; margin: 24px; }\n  .grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(220px, 1fr)); gap: 12px; margin-bottom: 18px; }\n  .card { background: #1e293b; border: 1px solid #334155; border-radius: 10px; padding: 14px; }\n  .label { font-size: 12px; color: #94a3b8; text-transform: uppercase; }\n  .val { font-size: 22px; font-weight: 700; margin-top: 4px; }\n  svg { background: #0b1220; border: 1px solid #334155; border-radius: 8px; width: 100%; max-width: 600px; height: 180px; }\n</style>\n</head>\n<body>\n  <h1>UCC Simulation Stand GUI</h1>\n  <p>Scenario: <strong>",
    );
    escape_html_into(&mut out, &v.scenario_name);
    out.push_str("</strong> | Branch: <strong>");
    escape_html_into(&mut out, &v.active_branch);
    let _ = write!(
        out,
        "</strong> | Step: <strong>{}/{}</strong> | Verdict: <strong>",
        v.current_step,
        v.total_steps.saturating_sub(1),
    );
    let _ = write!(HtmlEscaped(&mut out), "{:?}", v.verdict);
    out.push_str("</strong> | Snapshot: <code>");
    escape_html_into(&mut out, short_sha);
    let _ = write!(
        out,
        "...</code></p>\n  <p>Clocks: awake=<code>{}</code> ns ({:.3} s) | boot=<code>{}</code> ns ({:.3} s)</p>\n  <div class=\"grid\">\n    <div class=\"card\"><div class=\"label\">CPU Temp</div><div class=\"val\">{:.1} °C</div></div>\n    <div class=\"card\"><div class=\"label\">GPU Temp</div><div class=\"val\">{:.1} °C</div></div>\n    <div class=\"card\"><div class=\"label\">Heatsink</div><div class=\"val\">{:.1} °C</div></div>\n    <div class=\"card\"><div class=\"label\">Fan Duty</div><div class=\"val\">{:.1} %</div></div>\n  </div>\n  <h2>Thermal &amp; Fan Timeline</h2>\n  <svg viewBox=\"0 0 580 180\" role=\"img\" aria-label=\"Thermal and fan timeline\">\n    <g transform=\"translate(10,10)\">\n      <polyline fill=\"none\" stroke=\"#f97316\" stroke-width=\"2.5\" points=\"",
        v.awake_ns,
        v.awake_ns as f64 / 1e9,
        v.boot_ns,
        v.boot_ns as f64 / 1e9,
        v.cpu_temp_c,
        v.gpu_temp_c,
        v.heatsink_temp_c,
        v.fan_duty_pct,
    );
    write_svg_polyline(
        &mut out,
        frames
            .iter()
            .map(|f| (f.awake_ns as f64 / 1e9, f.cpu_temp_c)),
        110.0,
        560.0,
        160.0,
    );
    out.push_str(
        "\" />\n      <polyline fill=\"none\" stroke=\"#38bdf8\" stroke-width=\"2.0\" points=\"",
    );
    write_svg_polyline(
        &mut out,
        frames
            .iter()
            .map(|f| (f.awake_ns as f64 / 1e9, f.gpu_temp_c)),
        110.0,
        560.0,
        160.0,
    );
    out.push_str(
        "\" />\n      <polyline fill=\"none\" stroke=\"#22c55e\" stroke-width=\"2.0\" stroke-dasharray=\"5,3\" points=\"",
    );
    write_svg_polyline(
        &mut out,
        frames
            .iter()
            .map(|f| (f.awake_ns as f64 / 1e9, f.fan_duty_pct)),
        100.0,
        560.0,
        160.0,
    );
    out.push_str("\" />\n    </g>\n  </svg>\n  <p>Branches: ");
    for (idx, branch) in v.branch_names.iter().enumerate() {
        if idx > 0 {
            out.push_str(", ");
        }
        escape_html_into(&mut out, branch);
    }
    let _ = write!(
        out,
        " | Fired faults: {} | Pending faults: {} | Profiles: ",
        v.fired_faults, v.pending_faults,
    );
    if v.active_profiles.is_empty() {
        out.push_str("nominal");
    } else {
        for (idx, profile) in v.active_profiles.iter().enumerate() {
            if idx > 0 {
                out.push_str(", ");
            }
            escape_html_into(&mut out, profile);
        }
    }
    out.push_str("</p>\n</body>\n</html>\n");
    out
}
