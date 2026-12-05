// SPDX-License-Identifier: GPL-3.0-or-later
//! Interactive Terminal UI (TUI) renderer and command dispatcher (`STAND.TUI`).

use std::fmt::Write as _;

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

fn sanitize_terminal_text_into(out: &mut String, s: &str) {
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
}

/// Strips ANSI escape sequences, ASCII/Unicode control characters, and Unicode BiDi overrides
/// so untrusted labels cannot inject terminal control sequences or spoof display order.
pub fn sanitize_terminal_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    sanitize_terminal_text_into(&mut out, s);
    out
}

fn push_truncated_line(out: &mut String, line: &str, max_width: usize) {
    if let Some((end_idx, _)) = line.char_indices().nth(max_width) {
        if max_width <= 3 {
            out.push_str(&line[..end_idx]);
        } else {
            let cut = line
                .char_indices()
                .nth(max_width - 3)
                .map_or(line.len(), |(idx, _)| idx);
            out.push_str(&line[..cut]);
            out.push_str("...");
        }
    } else {
        out.push_str(line);
    }
    out.push('\n');
}

fn push_rule(out: &mut String, ch: char, width: usize) {
    for _ in 0..width {
        out.push(ch);
    }
    out.push('\n');
}

fn write_bar(out: &mut String, value: f64, max_value: f64, width: usize) {
    let ratio = if max_value > 0.0 && value.is_finite() {
        (value / max_value).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let filled = (ratio * width as f64).round() as usize;
    let empty = width.saturating_sub(filled);
    out.push('[');
    for _ in 0..filled {
        out.push('#');
    }
    for _ in 0..empty {
        out.push('-');
    }
    out.push(']');
}

/// Renders a deterministic plain-text / box-framed TUI viewport for `session`.
pub fn render_tui_frame(session: &StandSession, width: usize) -> String {
    let w = width.clamp(60, 512);
    let view = session.inspector_view();
    let short_sha = &view.snapshot_sha256[..16.min(view.snapshot_sha256.len())];

    let mut out = String::with_capacity(w * 6 + 512);
    let mut line_buf = String::with_capacity(w.max(128));

    push_rule(&mut out, '=', w);

    line_buf.clear();
    line_buf.push_str(" UCC Simulation Stand TUI | Scenario: ");
    sanitize_terminal_text_into(&mut line_buf, &view.scenario_name);
    line_buf.push_str(" | Branch: ");
    sanitize_terminal_text_into(&mut line_buf, &view.active_branch);
    push_truncated_line(&mut out, &line_buf, w);

    line_buf.clear();
    let _ = write!(
        line_buf,
        " Step: {}/{} | Verdict: ",
        view.current_step,
        view.total_steps.saturating_sub(1),
    );
    let verdict_raw = format!("{:?}", view.verdict);
    sanitize_terminal_text_into(&mut line_buf, &verdict_raw);
    let _ = write!(line_buf, " | Snapshot SHA256: {short_sha}...");
    push_truncated_line(&mut out, &line_buf, w);

    push_rule(&mut out, '-', w);

    line_buf.clear();
    let _ = write!(
        line_buf,
        " Clocks:   awake={:.3}s  boot={:.3}s",
        view.awake_ns as f64 / 1e9,
        view.boot_ns as f64 / 1e9,
    );
    push_truncated_line(&mut out, &line_buf, w);

    line_buf.clear();
    let _ = write!(line_buf, " CPU Temp: {:5.1} C ", view.cpu_temp_c);
    write_bar(&mut line_buf, view.cpu_temp_c, 110.0, 24);
    push_truncated_line(&mut out, &line_buf, w);

    line_buf.clear();
    let _ = write!(line_buf, " GPU Temp: {:5.1} C ", view.gpu_temp_c);
    write_bar(&mut line_buf, view.gpu_temp_c, 100.0, 24);
    push_truncated_line(&mut out, &line_buf, w);

    line_buf.clear();
    let _ = write!(line_buf, " Heatsink: {:5.1} C ", view.heatsink_temp_c);
    write_bar(&mut line_buf, view.heatsink_temp_c, 90.0, 24);
    push_truncated_line(&mut out, &line_buf, w);

    line_buf.clear();
    let _ = write!(line_buf, " Fan Duty: {:5.1} % ", view.fan_duty_pct);
    write_bar(&mut line_buf, view.fan_duty_pct, 100.0, 24);
    push_truncated_line(&mut out, &line_buf, w);

    push_rule(&mut out, '-', w);

    line_buf.clear();
    line_buf.push_str(" Branches: ");
    for (idx, branch) in view.branch_names.iter().enumerate() {
        if idx > 0 {
            line_buf.push_str(", ");
        }
        sanitize_terminal_text_into(&mut line_buf, branch);
    }
    let _ = write!(
        line_buf,
        " | Fired Faults: {} | Pending Faults: {} | Profiles: ",
        view.fired_faults, view.pending_faults,
    );
    if view.active_profiles.is_empty() {
        line_buf.push_str("nominal");
    } else {
        for (idx, profile) in view.active_profiles.iter().enumerate() {
            if idx > 0 {
                line_buf.push_str(", ");
            }
            sanitize_terminal_text_into(&mut line_buf, profile);
        }
    }
    push_truncated_line(&mut out, &line_buf, w);

    push_rule(&mut out, '-', w);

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

    push_rule(&mut out, '=', w);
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
