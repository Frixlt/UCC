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
    ClearFaults,
    ResetProfiles,
    Quit,
}

/// Parses a single-line interactive command
/// (e.g. `n`, `p`, `seek 3`, `branch exp1`, `switch main`, `fault-clear`, `profile-reset`, `q`).
pub fn parse_tui_command(line: &str) -> Option<TuiAction> {
    let mut parts = line.split_whitespace();
    let Some(cmd) = parts.next() else {
        return Some(TuiAction::StepForward);
    };
    match cmd {
        "n" | "step" if parts.next().is_none() => Some(TuiAction::StepForward),
        "p" | "back" if parts.next().is_none() => Some(TuiAction::StepBack),
        "q" | "quit" if parts.next().is_none() => Some(TuiAction::Quit),
        "fault-clear" if parts.next().is_none() => Some(TuiAction::ClearFaults),
        "profile-reset" if parts.next().is_none() => Some(TuiAction::ResetProfiles),
        "seek" => {
            let arg = parts.next()?;
            if parts.next().is_some() {
                return None;
            }
            arg.parse::<usize>().ok().map(TuiAction::Seek)
        }
        "branch" => {
            let name = parts.next()?;
            if parts.next().is_some() {
                return None;
            }
            Some(TuiAction::CreateBranch(name.to_string()))
        }
        "switch" => {
            let name = parts.next()?;
            if parts.next().is_some() {
                return None;
            }
            Some(TuiAction::SwitchBranch(name.to_string()))
        }
        _ => None,
    }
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
        TuiAction::ClearFaults => {
            session.clear_faults();
            Ok(true)
        }
        TuiAction::ResetProfiles => {
            session.reset_profiles();
            Ok(true)
        }
        TuiAction::Quit => Ok(false),
    }
}

fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

/// Strips ANSI escape sequences, ASCII/Unicode control characters, and Unicode BiDi overrides
/// so untrusted labels cannot inject terminal control sequences or spoof display order.
pub fn sanitize_terminal_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                // CSI sequence: ESC [ ... <0x40..=0x7E>
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                // OSC sequence: ESC ] ... (BEL | ESC \)
                Some(']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' && chars.peek().copied() == Some('\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // Leave a subsequent ESC unconsumed so the next iteration parses its sequence.
                Some('\x1b') => {}
                // Two-byte escape sequence
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        if c.is_control() || is_bidi_control(c) {
            continue;
        }
        out.push(c);
    }
    out
}

fn truncate_line(line: &str, max_chars: usize) -> String {
    let char_count = line.chars().count();
    if char_count <= max_chars {
        return line.to_string();
    }
    if max_chars <= 3 {
        return line.chars().take(max_chars).collect();
    }
    let mut truncated: String = line.chars().take(max_chars - 3).collect();
    truncated.push_str("...");
    truncated
}

fn push_truncated_line(out: &mut String, line: &str, max_width: usize) {
    out.push_str(&truncate_line(line, max_width));
    out.push('\n');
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
    let w = width.clamp(60, 512);
    let view = session.inspector_view();
    let sep = "=".repeat(w);
    let sub = "-".repeat(w);
    let short_sha = &view.snapshot_sha256[..16.min(view.snapshot_sha256.len())];
    let scenario = sanitize_terminal_text(&view.scenario_name);
    let active_branch = sanitize_terminal_text(&view.active_branch);
    let verdict = sanitize_terminal_text(&format!("{:?}", view.verdict));
    let branches = view
        .branch_names
        .iter()
        .map(|b| sanitize_terminal_text(b))
        .collect::<Vec<_>>()
        .join(", ");
    let profiles = if view.active_profiles.is_empty() {
        "nominal".to_string()
    } else {
        view.active_profiles
            .iter()
            .map(|p| sanitize_terminal_text(p))
            .collect::<Vec<_>>()
            .join(", ")
    };

    let mut out = String::with_capacity(1024);
    out.push_str(&sep);
    out.push('\n');
    push_truncated_line(
        &mut out,
        &format!(" UCC Simulation Stand TUI | Scenario: {scenario} | Branch: {active_branch}"),
        w,
    );
    push_truncated_line(
        &mut out,
        &format!(
            " Step: {}/{} | Verdict: {} | Snapshot SHA256: {}...",
            view.current_step,
            view.total_steps.saturating_sub(1),
            verdict,
            short_sha
        ),
        w,
    );
    out.push_str(&sub);
    out.push('\n');
    push_truncated_line(
        &mut out,
        &format!(
            " Clocks:   awake={:.3}s  boot={:.3}s",
            view.awake_ns as f64 / 1e9,
            view.boot_ns as f64 / 1e9
        ),
        w,
    );
    push_truncated_line(
        &mut out,
        &format!(
            " CPU Temp: {:5.1} C {}",
            view.cpu_temp_c,
            bar(view.cpu_temp_c, 110.0, 24)
        ),
        w,
    );
    push_truncated_line(
        &mut out,
        &format!(
            " GPU Temp: {:5.1} C {}",
            view.gpu_temp_c,
            bar(view.gpu_temp_c, 100.0, 24)
        ),
        w,
    );
    push_truncated_line(
        &mut out,
        &format!(
            " Heatsink: {:5.1} C {}",
            view.heatsink_temp_c,
            bar(view.heatsink_temp_c, 90.0, 24)
        ),
        w,
    );
    push_truncated_line(
        &mut out,
        &format!(
            " Fan Duty: {:5.1} % {}",
            view.fan_duty_pct,
            bar(view.fan_duty_pct, 100.0, 24)
        ),
        w,
    );
    out.push_str(&sub);
    out.push('\n');
    push_truncated_line(
        &mut out,
        &format!(
            " Branches: {} | Fired Faults: {} | Pending Faults: {} | Profiles: {}",
            branches, view.fired_faults, view.pending_faults, profiles
        ),
        w,
    );
    out.push_str(&sub);
    out.push('\n');
    push_truncated_line(&mut out, " Controls: [n] Step  [p] Back  [seek N] Seek", w);
    push_truncated_line(
        &mut out,
        "           [branch NAME] Fork  [switch NAME] Switch",
        w,
    );
    push_truncated_line(
        &mut out,
        "           [fault-clear]  [profile-reset]  [q] Quit",
        w,
    );
    out.push_str(&sep);
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_terminal_text_handles_repeated_escape_before_csi() {
        assert_eq!(sanitize_terminal_text("\x1b\x1b[31mRED\x1b[0m"), "RED");
        assert_eq!(sanitize_terminal_text("\x1b\x1b\x1b[31mRED\x1b[0m"), "RED");
        assert_eq!(sanitize_terminal_text("\x1b\x1b]0;title\x07OK"), "OK");
        assert_eq!(sanitize_terminal_text("\x1b\x1b"), "");
    }

    #[test]
    fn controls_footer_fits_without_truncation_at_widths_60_and_80() {
        let session = StandSession::new(1, "footer-check");
        for width in [60, 80] {
            let frame = render_tui_frame(&session, width);
            for line in frame.lines() {
                assert!(
                    line.chars().count() <= width,
                    "line exceeded width {width}: {line}"
                );
            }
            for token in [
                "[n] Step",
                "[p] Back",
                "[seek N] Seek",
                "[branch NAME] Fork",
                "[switch NAME] Switch",
                "[fault-clear]",
                "[profile-reset]",
                "[q] Quit",
            ] {
                assert!(
                    frame.contains(token),
                    "missing control token `{token}` at width {width}:\n{frame}"
                );
            }
        }
    }
}
