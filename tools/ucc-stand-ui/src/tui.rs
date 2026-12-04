// SPDX-License-Identifier: GPL-3.0-or-later
//! Interactive Terminal UI (TUI) renderer and command dispatcher (`STAND.TUI`).

use crate::session::{StandSession, StandUiError};

/// Interactive keyboard/command actions supported by the Stand TUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TuiAction {
    StepForward,
    StepBack,
    Seek(usize),
    CreateBranch(String),
    SwitchBranch(String),
    Quit,
}

/// Parses a single-line interactive command (e.g. `n`, `p`, `seek 3`, `branch exp1`, `switch main`, `q`).
pub fn parse_tui_command(line: &str) -> Option<TuiAction> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed == "n" || trimmed == "step" {
        return Some(TuiAction::StepForward);
    }
    if trimmed == "p" || trimmed == "back" {
        return Some(TuiAction::StepBack);
    }
    if trimmed == "q" || trimmed == "quit" {
        return Some(TuiAction::Quit);
    }
    if let Some(rest) = trimmed.strip_prefix("seek ") {
        return rest.trim().parse::<usize>().ok().map(TuiAction::Seek);
    }
    if let Some(rest) = trimmed.strip_prefix("branch ") {
        let name = rest.trim();
        if !name.is_empty() {
            return Some(TuiAction::CreateBranch(name.to_string()));
        }
    }
    if let Some(rest) = trimmed.strip_prefix("switch ") {
        let name = rest.trim();
        if !name.is_empty() {
            return Some(TuiAction::SwitchBranch(name.to_string()));
        }
    }
    None
}

/// Applies a [`TuiAction`] to `session`. Returns `Ok(false)` when `TuiAction::Quit` is requested.
pub fn apply_tui_action(
    session: &mut StandSession,
    action: TuiAction,
) -> Result<bool, StandUiError> {
    match action {
        TuiAction::StepForward => {
            session.step_forward()?;
            Ok(true)
        }
        TuiAction::StepBack => {
            session.step_back()?;
            Ok(true)
        }
        TuiAction::Seek(idx) => {
            session.seek_to_step(idx)?;
            Ok(true)
        }
        TuiAction::CreateBranch(name) => {
            session.create_branch(name)?;
            Ok(true)
        }
        TuiAction::SwitchBranch(name) => {
            session.switch_branch(&name)?;
            Ok(true)
        }
        TuiAction::Quit => Ok(false),
    }
}

fn bar(value: f64, max_value: f64, width: usize) -> String {
    let ratio = if max_value > 0.0 && value.is_finite() {
        (value / max_value).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let filled = (ratio * width as f64).round() as usize;
    let empty = width.saturating_sub(filled);
    format!("[{}{}]", "#".repeat(filled), "-".repeat(empty))
}

/// Renders a deterministic plain-text / box-framed TUI viewport for `session`.
pub fn render_tui_frame(session: &StandSession, width: usize) -> String {
    let w = width.max(60);
    let view = session.inspector_view();
    let sep = "=".repeat(w);
    let sub = "-".repeat(w);
    let short_sha = &view.snapshot_sha256[..16.min(view.snapshot_sha256.len())];
    let mut out = String::with_capacity(1024);
    out.push_str(&sep);
    out.push('\n');
    out.push_str(&format!(
        " UCC Simulation Stand TUI | Scenario: {} | Branch: {}\n",
        view.scenario_name, view.active_branch
    ));
    out.push_str(&format!(
        " Step: {}/{} | Verdict: {:?} | Snapshot SHA256: {}...\n",
        view.current_step,
        view.total_steps.saturating_sub(1),
        view.verdict,
        short_sha
    ));
    out.push_str(&sub);
    out.push('\n');
    out.push_str(&format!(
        " Clocks:   awake={:.3}s  boot={:.3}s\n",
        view.awake_ns as f64 / 1e9,
        view.boot_ns as f64 / 1e9
    ));
    out.push_str(&format!(
        " CPU Temp: {:5.1} C {}\n",
        view.cpu_temp_c,
        bar(view.cpu_temp_c, 110.0, 24)
    ));
    out.push_str(&format!(
        " GPU Temp: {:5.1} C {}\n",
        view.gpu_temp_c,
        bar(view.gpu_temp_c, 100.0, 24)
    ));
    out.push_str(&format!(
        " Heatsink: {:5.1} C {}\n",
        view.heatsink_temp_c,
        bar(view.heatsink_temp_c, 90.0, 24)
    ));
    out.push_str(&format!(
        " Fan Duty: {:5.1} % {}\n",
        view.fan_duty_pct,
        bar(view.fan_duty_pct, 100.0, 24)
    ));
    out.push_str(&sub);
    out.push('\n');
    out.push_str(&format!(
        " Branches: {} | Fired Faults: {} | Profiles: {}\n",
        view.branch_names.join(", "),
        view.fired_faults,
        if view.active_profiles.is_empty() {
            "nominal".to_string()
        } else {
            view.active_profiles.join(", ")
        }
    ));
    out.push_str(&sub);
    out.push('\n');
    out.push_str(" Controls: [n] Step  [p] Back  [seek N] Seek  [branch NAME] Fork  [switch NAME] Switch  [q] Quit\n");
    out.push_str(&sep);
    out.push('\n');
    out
}
