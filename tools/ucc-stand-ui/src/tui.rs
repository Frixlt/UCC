// SPDX-License-Identifier: GPL-3.0-or-later
//! Interactive Terminal UI (TUI) renderer and command dispatcher (`STAND.TUI`).

use std::fmt::Write as _;
use std::io::{self, BufRead, Read, Write};

use crate::session::{
    OperationStatus, PlaybackClock, PlaybackPhase, StandSession, StandUiError, MAX_PLAY_BURST_STEPS,
};

/// Interactive keyboard/command actions supported by the Stand TUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TuiAction {
    StepForward,
    StepBack,
    Play(usize),
    Pause,
    Stop,
    Replay,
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
        "pause" if parts.next().is_none() => Some(TuiAction::Pause),
        "stop" if parts.next().is_none() => Some(TuiAction::Stop),
        "replay" if parts.next().is_none() => Some(TuiAction::Replay),
        "play" | "start" => match parts.next() {
            None => Some(TuiAction::Play(5)),
            Some(arg) => {
                if parts.next().is_some() {
                    return None;
                }
                arg.parse::<usize>()
                    .ok()
                    .filter(|&n| n > 0 && n <= MAX_PLAY_BURST_STEPS)
                    .map(TuiAction::Play)
            }
        },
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
        TuiAction::Play(steps) => {
            if steps == 0 {
                return Err(StandUiError::InvalidActionParameter(
                    "play steps must be >= 1".to_owned(),
                ));
            }
            if steps > MAX_PLAY_BURST_STEPS {
                return Err(StandUiError::InvalidActionParameter(format!(
                    "play steps {steps} exceeds maximum burst ({MAX_PLAY_BURST_STEPS})"
                )));
            }
            session.run_steps(steps)?;
            Ok(true)
        }
        TuiAction::Pause | TuiAction::Stop => Ok(true),
        TuiAction::Replay => {
            session.seek_to_step(0)?;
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

fn consume_csi(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while matches!(chars.peek().copied(), Some(' '..='?')) {
        chars.next();
    }
    if matches!(chars.peek().copied(), Some('@'..='~')) {
        chars.next();
    }
}

fn consume_osc(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(next) = chars.next() {
        if next == '\x07' || next == '\u{009C}' {
            break;
        }
        if next == '\x1b' && chars.peek().copied() == Some('\\') {
            chars.next();
            break;
        }
    }
}

fn consume_control_string(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(next) = chars.next() {
        if next == '\u{009C}' {
            break;
        }
        if next == '\x1b' && chars.peek().copied() == Some('\\') {
            chars.next();
            break;
        }
    }
}

fn sanitize_terminal_text_into(out: &mut String, s: &str) {
    if s.bytes().all(|b| (0x20..=0x7E).contains(&b)) {
        out.push_str(s);
        return;
    }
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.peek().copied() {
                // CSI sequence: ESC [ ... <0x40..=0x7E>
                Some('[') => {
                    chars.next();
                    consume_csi(&mut chars);
                }
                // OSC sequence: ESC ] ... (BEL | ST)
                Some(']') => {
                    chars.next();
                    consume_osc(&mut chars);
                }
                // DCS / SOS / PM / APC control strings: ESC (P|X|^|_) ... ST
                Some('P' | 'X' | '^' | '_') => {
                    chars.next();
                    consume_control_string(&mut chars);
                }
                // ISO-2022 sequences: ESC + intermediate bytes (0x20..=0x2F) + final byte (0x30..=0x7E)
                Some(' '..='/') => {
                    while matches!(chars.peek().copied(), Some(' '..='/')) {
                        chars.next();
                    }
                    if matches!(chars.peek().copied(), Some('0'..='~')) {
                        chars.next();
                    }
                }
                // Leave a subsequent ESC or 8-bit C1 introducer unconsumed so the next iteration parses its sequence.
                Some(
                    '\x1b' | '\u{0090}' | '\u{0098}' | '\u{009B}' | '\u{009D}' | '\u{009E}'
                    | '\u{009F}',
                ) => {}
                // Two-byte escape sequence
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            // 8-bit C1 CSI introducer
            '\u{009B}' => consume_csi(&mut chars),
            // 8-bit C1 OSC introducer
            '\u{009D}' => consume_osc(&mut chars),
            // 8-bit C1 DCS / SOS / PM / APC introducers
            '\u{0090}' | '\u{0098}' | '\u{009E}' | '\u{009F}' => {
                consume_control_string(&mut chars);
            }
            _ if c.is_control() || is_bidi_control(c) || matches!(c, '\u{2028}' | '\u{2029}') => {}
            _ => out.push(c),
        }
    }
}

/// Strips ANSI escape sequences, ASCII/Unicode control characters, and Unicode BiDi overrides
/// so untrusted labels cannot inject terminal control sequences or spoof display order.
pub fn sanitize_terminal_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    sanitize_terminal_text_into(&mut out, s);
    out
}

fn is_zero_width_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00AD}'
                | '\u{0300}'..='\u{036F}'
                | '\u{0483}'..='\u{0489}'
                | '\u{0591}'..='\u{05BD}'
                | '\u{05BF}'
                | '\u{05C1}'..='\u{05C2}'
                | '\u{05C4}'..='\u{05C5}'
                | '\u{05C7}'
                | '\u{0610}'..='\u{061A}'
                | '\u{061C}'
                | '\u{064B}'..='\u{065F}'
                | '\u{0670}'
                | '\u{06D6}'..='\u{06DC}'
                | '\u{06DF}'..='\u{06E4}'
                | '\u{06E7}'..='\u{06E8}'
                | '\u{06EA}'..='\u{06ED}'
                | '\u{0711}'
                | '\u{0730}'..='\u{074A}'
                | '\u{0901}'..='\u{0902}'
                | '\u{093C}'
                | '\u{0941}'..='\u{0948}'
                | '\u{094D}'
                | '\u{0951}'..='\u{0957}'
                | '\u{0962}'..='\u{0963}'
                | '\u{115F}'..='\u{1160}'
                | '\u{17B4}'..='\u{17B5}'
                | '\u{180B}'..='\u{180E}'
                | '\u{1AB0}'..='\u{1AFF}'
                | '\u{1DC0}'..='\u{1DFF}'
                | '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{20D0}'..='\u{20FF}'
                | '\u{FE00}'..='\u{FE0F}'
                | '\u{FE20}'..='\u{FE2F}'
                | '\u{FEFF}'
                | '\u{E0100}'..='\u{E01EF}'
        )
}

fn is_wide_char(c: char) -> bool {
    matches!(
        c,
        '\u{1100}'..='\u{115E}'
            | '\u{231A}'..='\u{231B}'
            | '\u{2329}'..='\u{232A}'
            | '\u{23E9}'..='\u{23EC}'
            | '\u{23F0}'
            | '\u{23F3}'
            | '\u{25FD}'..='\u{25FE}'
            | '\u{2614}'..='\u{2615}'
            | '\u{2648}'..='\u{2653}'
            | '\u{267F}'
            | '\u{2693}'
            | '\u{26A1}'
            | '\u{26AA}'..='\u{26AB}'
            | '\u{26BD}'..='\u{26BE}'
            | '\u{26C4}'..='\u{26C5}'
            | '\u{26CE}'
            | '\u{26D4}'
            | '\u{26EA}'
            | '\u{26F2}'..='\u{26F3}'
            | '\u{26F5}'
            | '\u{26FA}'
            | '\u{26FD}'
            | '\u{2705}'
            | '\u{270A}'..='\u{270B}'
            | '\u{2728}'
            | '\u{274C}'
            | '\u{274E}'
            | '\u{2753}'..='\u{2755}'
            | '\u{2757}'
            | '\u{2795}'..='\u{2797}'
            | '\u{27B0}'
            | '\u{27BF}'
            | '\u{2B1B}'..='\u{2B1C}'
            | '\u{2B50}'
            | '\u{2B55}'
            | '\u{2E80}'..='\u{303E}'
            | '\u{3040}'..='\u{3247}'
            | '\u{3250}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{A4C6}'
            | '\u{A960}'..='\u{A97C}'
            | '\u{AC00}'..='\u{D7A3}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{FE10}'..='\u{FE19}'
            | '\u{FE30}'..='\u{FE6B}'
            | '\u{FF01}'..='\u{FF60}'
            | '\u{FFE0}'..='\u{FFE6}'
            | '\u{1F004}'
            | '\u{1F0CF}'
            | '\u{1F18E}'
            | '\u{1F191}'..='\u{1F19A}'
            | '\u{1F1E6}'..='\u{1F1FF}'
            | '\u{1F200}'..='\u{1F2FF}'
            | '\u{1F300}'..='\u{1F64F}'
            | '\u{1F680}'..='\u{1F6FF}'
            | '\u{1F900}'..='\u{1FAFF}'
            | '\u{20000}'..='\u{2FFFD}'
            | '\u{30000}'..='\u{3FFFD}'
    )
}

fn char_display_width(c: char) -> usize {
    if is_zero_width_char(c) {
        0
    } else if is_wide_char(c) {
        2
    } else {
        1
    }
}

fn display_width(s: &str) -> usize {
    if s.bytes().all(|b| (0x20..=0x7E).contains(&b)) {
        return s.len();
    }
    s.chars().map(char_display_width).sum()
}

fn push_truncated_line(out: &mut String, line: &str, max_width: usize) {
    if display_width(line) <= max_width {
        out.push_str(line);
    } else if max_width <= 3 {
        let mut used = 0usize;
        let mut cut = 0usize;
        for (idx, ch) in line.char_indices() {
            let cw = char_display_width(ch);
            if used + cw > max_width {
                break;
            }
            used += cw;
            cut = idx + ch.len_utf8();
        }
        out.push_str(&line[..cut]);
    } else {
        let budget = max_width - 3;
        let mut used = 0usize;
        let mut cut = 0usize;
        for (idx, ch) in line.char_indices() {
            let cw = char_display_width(ch);
            if used + cw > budget {
                break;
            }
            used += cw;
            cut = idx + ch.len_utf8();
        }
        out.push_str(&line[..cut]);
        out.push_str("...");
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
    let mut out = String::with_capacity(w * 6 + 512);
    let mut line_buf = String::with_capacity(w.max(128));
    let mut verdict_buf = String::with_capacity(64);
    render_tui_frame_into(&mut out, session, w, &mut line_buf, &mut verdict_buf);
    out
}

fn render_tui_frame_into(
    out: &mut String,
    session: &StandSession,
    width: usize,
    line_buf: &mut String,
    verdict_buf: &mut String,
) {
    let w = width.clamp(60, 512);
    let frame = session.current_frame();
    let short_sha = &frame.snapshot_sha256[..16.min(frame.snapshot_sha256.len())];

    push_rule(out, '=', w);

    line_buf.clear();
    line_buf.push_str(" UCC Simulation Stand TUI | Scenario: ");
    sanitize_terminal_text_into(line_buf, session.scenario_name());
    line_buf.push_str(" | Branch: ");
    sanitize_terminal_text_into(line_buf, session.active_branch_name());
    push_truncated_line(out, line_buf, w);

    line_buf.clear();
    let _ = write!(
        line_buf,
        " Step: {}/{} | Verdict: ",
        session.current_step(),
        session.active_frames().len().saturating_sub(1),
    );
    verdict_buf.clear();
    let _ = write!(verdict_buf, "{:?}", frame.verdict);
    sanitize_terminal_text_into(line_buf, verdict_buf);
    let _ = write!(line_buf, " | Snapshot SHA256: {short_sha}...");
    push_truncated_line(out, line_buf, w);

    push_rule(out, '-', w);

    line_buf.clear();
    let _ = write!(
        line_buf,
        " Clocks:   awake={:.3}s  boot={:.3}s",
        frame.awake_ns as f64 / 1e9,
        frame.boot_ns as f64 / 1e9,
    );
    push_truncated_line(out, line_buf, w);

    line_buf.clear();
    let _ = write!(line_buf, " CPU Temp: {:5.1} C ", frame.cpu_temp_c);
    write_bar(line_buf, frame.cpu_temp_c, 110.0, 24);
    push_truncated_line(out, line_buf, w);

    line_buf.clear();
    let _ = write!(line_buf, " GPU Temp: {:5.1} C ", frame.gpu_temp_c);
    write_bar(line_buf, frame.gpu_temp_c, 100.0, 24);
    push_truncated_line(out, line_buf, w);

    line_buf.clear();
    let _ = write!(line_buf, " Heatsink: {:5.1} C ", frame.heatsink_temp_c);
    write_bar(line_buf, frame.heatsink_temp_c, 90.0, 24);
    push_truncated_line(out, line_buf, w);

    line_buf.clear();
    let _ = write!(line_buf, " Fan Duty: {:5.1} % ", frame.fan_duty_pct);
    write_bar(line_buf, frame.fan_duty_pct, 100.0, 24);
    push_truncated_line(out, line_buf, w);

    push_rule(out, '-', w);

    line_buf.clear();
    line_buf.push_str(" Branches: ");
    for (idx, branch) in session.sorted_branch_names().enumerate() {
        if idx > 0 {
            line_buf.push_str(", ");
        }
        sanitize_terminal_text_into(line_buf, branch);
    }
    let _ = write!(
        line_buf,
        " | Fired Faults: {} | Pending Faults: {} | Profiles: ",
        frame.fired_faults, frame.pending_faults,
    );
    if frame.active_profiles.is_empty() {
        line_buf.push_str("nominal");
    } else {
        for (idx, profile) in frame.active_profiles.iter().enumerate() {
            if idx > 0 {
                line_buf.push_str(", ");
            }
            sanitize_terminal_text_into(line_buf, profile);
        }
    }
    push_truncated_line(out, line_buf, w);

    push_rule(out, '-', w);

    push_truncated_line(out, " Controls: [n] Step  [p] Back  [seek N] Seek", w);
    push_truncated_line(out, "           [play N] [pause] [stop] [replay]", w);
    push_truncated_line(
        out,
        "           [branch NAME] Fork  [switch NAME] Switch",
        w,
    );
    push_truncated_line(
        out,
        "           [fault-clear]  [profile-reset]  [q] Quit",
        w,
    );

    push_rule(out, '=', w);
}

/// Summary returned when [`run_interactive_tui`] terminates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuiRunSummary {
    pub commands_processed: usize,
    pub playing: bool,
    pub operation_status: OperationStatus,
    pub final_step: usize,
    pub terminal_restored: bool,
}

const MAX_TUI_LINE_BYTES: usize = 4096;
const ANSI_ENTER_ALT_SCREEN: &str = "\x1b[?1049h";
const ANSI_CLEAR_HOME: &str = "\x1b[2J\x1b[H";
const ANSI_RESTORE_TERMINAL: &str = "\x1b[?25h\x1b[?1049l";

struct TerminalGuard<'a, W: Write> {
    writer: &'a mut W,
    use_ansi: bool,
    entered: bool,
}

impl<'a, W: Write> TerminalGuard<'a, W> {
    fn enter(writer: &'a mut W, use_ansi: bool) -> io::Result<Self> {
        // Construct guard BEFORE writing so Drop always attempts restoration on partial write / flush error.
        let guard = Self {
            writer,
            use_ansi,
            entered: use_ansi,
        };
        if use_ansi {
            guard.writer.write_all(ANSI_ENTER_ALT_SCREEN.as_bytes())?;
            guard.writer.flush()?;
        }
        Ok(guard)
    }

    fn restore(mut self) -> bool {
        if !self.use_ansi || !self.entered {
            self.entered = false;
            return true;
        }
        self.entered = false;
        self.writer
            .write_all(ANSI_RESTORE_TERMINAL.as_bytes())
            .and_then(|()| self.writer.flush())
            .is_ok()
    }
}

impl<W: Write> Drop for TerminalGuard<'_, W> {
    fn drop(&mut self) {
        if self.use_ansi && self.entered {
            let _ = self.writer.write_all(ANSI_RESTORE_TERMINAL.as_bytes());
            let _ = self.writer.flush();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TuiLineError {
    TooLong,
    InvalidUtf8,
}

fn read_bounded_tui_line<R: BufRead>(
    input: &mut R,
) -> io::Result<Option<Result<String, TuiLineError>>> {
    let mut buf = Vec::new();
    let n = input
        .by_ref()
        .take((MAX_TUI_LINE_BYTES + 1) as u64)
        .read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > MAX_TUI_LINE_BYTES {
        // Drain remainder of overlong line until newline or EOF.
        let mut discard = Vec::new();
        while !buf.ends_with(b"\n") {
            discard.clear();
            let more = input.by_ref().take(4096).read_until(b'\n', &mut discard)?;
            if more == 0 || discard.ends_with(b"\n") {
                break;
            }
        }
        return Ok(Some(Err(TuiLineError::TooLong)));
    }
    match String::from_utf8(buf) {
        Ok(valid) => Ok(Some(Ok(valid))),
        Err(_) => Ok(Some(Err(TuiLineError::InvalidUtf8))),
    }
}

/// Runs an interactive TUI command/render loop over `input` and `output`,
/// sanitizing status messages, bounding line reads, handling `BrokenPipe` cleanly,
/// and guaranteeing terminal restoration on normal exit, I/O error, or panic.
pub fn run_interactive_tui<R: BufRead, W: Write>(
    session: &mut StandSession,
    input: R,
    output: W,
    width: usize,
    use_ansi: bool,
) -> io::Result<TuiRunSummary> {
    let mut clock = PlaybackClock::new();
    run_interactive_tui_with_clock(session, input, output, width, use_ansi, &mut clock)
}

/// Runs an interactive TUI command/render loop driven by an explicit [`PlaybackClock`]
/// so callers and tests can observe live `Playing` transitions and trigger deterministic
/// cooperative pause/stop without wall-clock sleeps.
pub fn run_interactive_tui_with_clock<R: BufRead, W: Write>(
    session: &mut StandSession,
    mut input: R,
    mut output: W,
    width: usize,
    use_ansi: bool,
    clock: &mut PlaybackClock,
) -> io::Result<TuiRunSummary> {
    let mut commands_processed = 0usize;
    let clamped_w = width.clamp(60, 512);

    let guard = match TerminalGuard::enter(&mut output, use_ansi) {
        Ok(g) => g,
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => {
            let mut stopped = clock.status();
            stopped.mark_stopped();
            clock.set_status_synced(stopped.clone());
            return Ok(TuiRunSummary {
                commands_processed: 0,
                playing: stopped.playing,
                operation_status: stopped,
                final_step: session.current_step(),
                terminal_restored: false,
            });
        }
        Err(err) => return Err(err),
    };

    let mut status_msg = String::from("READY (play/pause/stop/replay/n/p/seek/branch/switch/q)");
    let mut frame_buf = String::with_capacity(clamped_w * 8 + 512);
    let mut line_buf = String::with_capacity(clamped_w.max(128));
    let mut verdict_buf = String::with_capacity(64);
    let mut status_raw = String::with_capacity(clamped_w.max(128));
    loop {
        let current_status = clock.status();
        let render_res: io::Result<()> = (|| {
            frame_buf.clear();
            if guard.use_ansi {
                frame_buf.push_str(ANSI_CLEAR_HOME);
            }
            render_tui_frame_into(
                &mut frame_buf,
                session,
                clamped_w,
                &mut line_buf,
                &mut verdict_buf,
            );
            let state_tag = current_status.phase.label();
            status_raw.clear();
            let _ = std::fmt::Write::write_fmt(&mut status_raw, format_args!("[{state_tag}] "));
            sanitize_terminal_text_into(&mut status_raw, &status_msg);
            push_truncated_line(&mut frame_buf, &status_raw, clamped_w);
            frame_buf.push_str("cmd> ");
            guard.writer.write_all(frame_buf.as_bytes())?;
            guard.writer.flush()
        })();
        match render_res {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::BrokenPipe => {
                let mut stopped = clock.status();
                stopped.mark_stopped();
                clock.set_status_synced(stopped);
                break;
            }
            Err(err) => return Err(err),
        }

        let line = match read_bounded_tui_line(&mut input)? {
            None => {
                let mut stopped = clock.status();
                stopped.mark_stopped();
                clock.set_status_synced(stopped);
                break;
            }
            Some(Err(TuiLineError::TooLong)) => {
                commands_processed += 1;
                let mut failed = clock.status();
                failed.mark_failed();
                clock.set_status_synced(failed);
                status_msg = format!("ERR: command exceeds {MAX_TUI_LINE_BYTES} bytes");
                continue;
            }
            Some(Err(TuiLineError::InvalidUtf8)) => {
                commands_processed += 1;
                let mut failed = clock.status();
                failed.mark_failed();
                clock.set_status_synced(failed);
                status_msg = "ERR: invalid UTF-8 input".to_string();
                continue;
            }
            Some(Ok(s)) => s,
        };
        commands_processed += 1;
        let trimmed = line.trim();
        match parse_tui_command(trimmed) {
            Some(TuiAction::Play(steps)) => match session.play_steps(steps, clock) {
                Ok(op_status) => {
                    status_msg = format!(
                        "OK (step={}, completed_steps={})",
                        session.current_step(),
                        op_status.last_completed_steps
                    );
                }
                Err(err) => {
                    status_msg = format!("ERR: {err}");
                }
            },
            Some(TuiAction::Pause) => {
                let mut paused = clock.status();
                paused.mark_paused();
                clock.set_status_synced(paused);
                status_msg = format!("OK (step={})", session.current_step());
            }
            Some(TuiAction::Stop) => {
                let mut stopped = clock.status();
                stopped.mark_stopped();
                clock.set_status_synced(stopped);
                status_msg = format!("OK (step={})", session.current_step());
            }
            Some(TuiAction::Quit) => {
                let mut stopped = clock.status();
                stopped.mark_stopped();
                clock.set_status_synced(stopped);
                break;
            }
            Some(action) => {
                let next_phase = match &action {
                    TuiAction::StepForward => Some(PlaybackPhase::Completed),
                    TuiAction::StepBack | TuiAction::Seek(_) => Some(PlaybackPhase::Paused),
                    TuiAction::Replay => Some(PlaybackPhase::Idle),
                    _ => None,
                };
                match apply_tui_action(session, action) {
                    Ok(true) => {
                        let mut st = clock.status();
                        match next_phase {
                            Some(PlaybackPhase::Completed) => {
                                st.mark_completed(1);
                            }
                            Some(PlaybackPhase::Paused) => {
                                st.mark_paused();
                            }
                            Some(PlaybackPhase::Idle) => {
                                st = OperationStatus::idle();
                            }
                            _ => {
                                if st.phase == PlaybackPhase::Failed {
                                    st.mark_idle();
                                } else {
                                    st.playing = false;
                                }
                            }
                        }
                        clock.set_status_synced(st);
                        status_msg = format!("OK (step={})", session.current_step());
                    }
                    Ok(false) => {
                        let mut stopped = clock.status();
                        stopped.mark_stopped();
                        clock.set_status_synced(stopped);
                        break;
                    }
                    Err(err) => {
                        let mut failed = clock.status();
                        failed.mark_failed();
                        clock.set_status_synced(failed);
                        status_msg = format!("ERR: {err}");
                    }
                }
            }
            None => {
                status_msg = format!("Unknown command: `{trimmed}`");
            }
        }
    }

    let final_status = clock.status();
    let terminal_restored = guard.restore();
    Ok(TuiRunSummary {
        commands_processed,
        playing: final_status.playing,
        operation_status: final_status,
        final_step: session.current_step(),
        terminal_restored,
    })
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
        assert_eq!(sanitize_terminal_text("\x1b\u{009B}31mRED"), "RED");
        assert_eq!(sanitize_terminal_text("\x1b\u{009D}0;title\x07OK"), "OK");
        assert_eq!(sanitize_terminal_text("\x1b\u{0090}dcs\x1b\\OK"), "OK");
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
                "[play N]",
                "[pause]",
                "[replay]",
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

    #[test]
    fn interactive_tui_loop_supports_play_pause_replay_and_restores_terminal() {
        let mut session = StandSession::new(7, "tui-interactive-test");
        let cmds = b"play 3\npause\nreplay\nn\nq\n";
        let mut out = Vec::new();
        let summary = run_interactive_tui(&mut session, &cmds[..], &mut out, 80, true).unwrap();
        assert_eq!(summary.commands_processed, 5);
        assert_eq!(summary.final_step, 1);
        assert!(!summary.playing);
        assert!(summary.terminal_restored);
        let rendered = String::from_utf8(out).unwrap();
        assert!(rendered.starts_with(ANSI_ENTER_ALT_SCREEN));
        assert!(rendered.ends_with(ANSI_RESTORE_TERMINAL));
        assert!(rendered.contains("[IDLE]"));
        assert!(rendered.contains("[COMPLETED]"));
        assert!(rendered.contains("[PAUSED]"));
        assert!(!rendered.contains("[PLAYING]"));
        assert_eq!(summary.operation_status.phase, PlaybackPhase::Stopped);
    }

    #[test]
    fn interactive_tui_sanitizes_and_truncates_status_message() {
        let mut session = StandSession::new(2, "tui-sanitize-test");
        let long_cmd = format!("\x1b[31m\u{202E}{}\x1b[0m\nq\n", "X".repeat(120));
        let mut out = Vec::new();
        let summary =
            run_interactive_tui(&mut session, long_cmd.as_bytes(), &mut out, 60, false).unwrap();
        assert_eq!(summary.commands_processed, 2);
        let rendered = String::from_utf8(out).unwrap();
        assert!(
            !rendered.contains("\x1b[31m"),
            "ANSI color escape leaked into rendered TUI frame"
        );
        assert!(
            !rendered.contains('\u{202E}'),
            "BiDi override character leaked into rendered TUI frame"
        );
        let status_lines: Vec<&str> = rendered
            .lines()
            .filter(|l| l.starts_with("[IDLE] Unknown command:"))
            .collect();
        assert_eq!(status_lines.len(), 1, "expected 1 truncated status line");
        assert!(
            status_lines[0].chars().count() <= 60,
            "status line exceeded width 60: {}",
            status_lines[0]
        );
    }

    #[test]
    fn interactive_tui_drains_oversized_line_without_spurious_command() {
        let mut session = StandSession::new(3, "tui-oversize-test");
        let mut input = vec![b'a'; 5000];
        input.extend_from_slice(b"\nn\nq\n");
        let mut out = Vec::new();
        let summary = run_interactive_tui(&mut session, &input[..], &mut out, 80, false).unwrap();
        assert_eq!(summary.commands_processed, 3);
        assert_eq!(summary.final_step, 1);
        let rendered = String::from_utf8(out).unwrap();
        assert!(rendered.contains("ERR: command exceeds 4096 bytes"));
    }

    #[test]
    fn interactive_tui_play_then_quit_clears_playing_flag() {
        let mut session = StandSession::new(4, "tui-play-quit-test");
        let cmds = b"play 2\nq\n";
        let mut out = Vec::new();
        let summary = run_interactive_tui(&mut session, &cmds[..], &mut out, 80, false).unwrap();
        assert_eq!(summary.commands_processed, 2);
        assert_eq!(summary.final_step, 2);
        assert!(!summary.playing, "quit must clear playing flag");
    }

    struct BrokenPipeWriter {
        fail_after: usize,
        writes: usize,
    }

    impl Write for BrokenPipeWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.writes >= self.fail_after {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"));
            }
            self.writes += 1;
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.writes >= self.fail_after {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"));
            }
            Ok(())
        }
    }

    #[test]
    fn interactive_tui_handles_broken_pipe_and_reports_failed_restore() {
        let mut session = StandSession::new(5, "tui-broken-pipe-test");
        let cmds = b"n\nq\n";
        let mut writer = BrokenPipeWriter {
            fail_after: 2,
            writes: 0,
        };
        let summary = run_interactive_tui(&mut session, &cmds[..], &mut writer, 80, true).unwrap();
        assert!(
            writer.writes >= 2,
            "must pass TerminalGuard::enter and hit loop BrokenPipe"
        );
        assert!(
            !summary.terminal_restored,
            "failed restore write must report terminal_restored = false"
        );
    }

    #[test]
    fn sanitize_terminal_text_strips_c1_8bit_and_iso2022_sequences() {
        // 8-bit C1 CSI
        assert_eq!(sanitize_terminal_text("\u{009B}31mRED\u{009B}0m"), "RED");
        // 8-bit C1 OSC terminated by BEL, 7-bit ST, and 8-bit ST
        assert_eq!(
            sanitize_terminal_text("\u{009D}0;title\x07A\u{009D}2;t\x1b\\B\u{009D}2;t\u{009C}C"),
            "ABC"
        );
        // 8-bit C1 DCS / SOS / PM / APC terminated by 7-bit or 8-bit ST
        assert_eq!(
            sanitize_terminal_text(
                "\u{0090}dcs\x1b\\\u{0098}sos\u{009C}\u{009E}pm\x1b\\\u{009F}apc\u{009C}OK"
            ),
            "OK"
        );
        // 3-byte and multi-intermediate ISO-2022 sequences
        assert_eq!(
            sanitize_terminal_text("\x1b(Bhello\x1b)0\x1b#8\x1b$(Bworld"),
            "helloworld"
        );
        // Truncated ISO-2022 followed by another ESC sequence must not swallow the next ESC
        assert_eq!(sanitize_terminal_text("\x1b(\x1b[31mSAFE\x1b[0m"), "SAFE");
    }

    #[test]
    fn interactive_tui_rejects_invalid_utf8_fail_closed_without_executing() {
        let mut raw_slice: &[u8] = b"branch bad\xffname\n";
        assert_eq!(
            read_bounded_tui_line(&mut raw_slice).unwrap(),
            Some(Err(TuiLineError::InvalidUtf8))
        );

        let mut session = StandSession::new(6, "tui-invalid-utf8-test");
        let cmds = b"branch bad\xffname\nn\nq\n";
        let mut out = Vec::new();
        let summary = run_interactive_tui(&mut session, &cmds[..], &mut out, 80, false).unwrap();
        assert_eq!(summary.commands_processed, 3);
        assert_eq!(summary.final_step, 1);
        assert_eq!(
            session.inspector_view().branch_names,
            vec!["main".to_string()],
            "invalid UTF-8 line must not execute branch creation"
        );
        let rendered = String::from_utf8(out).unwrap();
        assert!(rendered.contains("ERR: invalid UTF-8 input"));
    }

    #[test]
    fn tui_play_is_atomic_when_exceeding_max_frames_per_branch() {
        let mut session = StandSession::new(8, "tui-play-atomic-limit").with_limits(4, 4);
        session.run_steps(2).unwrap();
        assert_eq!(session.current_step(), 2);
        assert_eq!(session.active_frames().len(), 3);

        // Requesting 3 more steps would require 6 frames (> limit 4); must fail without partial mutation.
        let err = apply_tui_action(&mut session, TuiAction::Play(3)).unwrap_err();
        assert_eq!(
            err,
            StandUiError::FrameLimitExceeded {
                branch: "main".to_string(),
                max_frames: 4,
            }
        );
        assert_eq!(session.current_step(), 2);
        assert_eq!(session.active_frames().len(), 3);

        // Also verify via interactive TUI loop: `play 3` fails atomically and resets `playing`.
        let cmds = b"play 3\nq\n";
        let mut out = Vec::new();
        let summary = run_interactive_tui(&mut session, &cmds[..], &mut out, 80, false).unwrap();
        assert_eq!(summary.commands_processed, 2);
        assert_eq!(summary.final_step, 2);
        assert!(!summary.playing);
        assert_eq!(session.active_frames().len(), 3);
        let rendered = String::from_utf8(out).unwrap();
        assert!(rendered.contains("ERR: frame limit reached"));
    }

    #[test]
    fn sanitize_terminal_text_strips_unicode_line_and_paragraph_separators() {
        assert_eq!(
            sanitize_terminal_text("line1\u{2028}line2\u{2029}line3"),
            "line1line2line3"
        );
    }

    #[test]
    fn sanitize_terminal_text_handles_truncated_csi_before_next_escape() {
        assert_eq!(sanitize_terminal_text("\x1b[31\x1b[32mSAFE\x1b[0m"), "SAFE");
        assert_eq!(sanitize_terminal_text("\x1b[\x1b[32mSAFE"), "SAFE");
        assert_eq!(
            sanitize_terminal_text("\u{009B}31\x1b[32mSAFE\x1b[0m"),
            "SAFE"
        );
    }

    #[test]
    fn push_truncated_line_respects_display_column_width_for_cjk_emoji_and_combining() {
        // CJK wide characters (2 columns each): "漢字テスト" has width 10.
        let mut out = String::new();
        push_truncated_line(&mut out, "漢字テスト", 8);
        assert_eq!(out, "漢字...\n");
        assert!(display_width(out.trim_end_matches('\n')) <= 8);

        // Emoji (2 columns each): "🚀🔥✅🎯" has width 8; max_width 7 -> budget 4 -> "🚀🔥..." (width 7).
        out.clear();
        push_truncated_line(&mut out, "🚀🔥✅🎯", 7);
        assert_eq!(out, "🚀🔥...\n");
        assert!(display_width(out.trim_end_matches('\n')) <= 7);

        // Combining marks (0 columns): 4 composed e + acute fit in width 4 without truncation.
        out.clear();
        let combining = "e\u{0301}e\u{0301}e\u{0301}e\u{0301}";
        push_truncated_line(&mut out, combining, 4);
        assert_eq!(out, format!("{combining}\n"));
        assert_eq!(display_width(out.trim_end_matches('\n')), 4);

        // Truncating combining marks preserves trailing combining mark on the last kept base char.
        out.clear();
        let combining_long = "e\u{0301}e\u{0301}e\u{0301}e\u{0301}e\u{0301}";
        push_truncated_line(&mut out, combining_long, 4);
        assert_eq!(out, "e\u{0301}...\n");
        assert_eq!(display_width(out.trim_end_matches('\n')), 4);

        // Narrow max_width <= 3 does not overflow column budget with wide chars.
        out.clear();
        push_truncated_line(&mut out, "漢字", 3);
        assert_eq!(out, "漢\n");
        assert_eq!(display_width(out.trim_end_matches('\n')), 2);

        // End-to-end render_tui_frame with CJK and emoji scenario/branch names never exceeds width.
        let mut session = StandSession::new(9, "シナリオ漢字テスト🚀🔥✅🎯".repeat(4));
        session.create_branch("branch_漢字🚀🔥".repeat(3)).unwrap();
        let frame = render_tui_frame(&session, 60);
        for line in frame.lines() {
            assert!(
                display_width(line) <= 60,
                "rendered line exceeded 60 display columns (width={}): {line}",
                display_width(line)
            );
        }
    }

    #[test]
    fn apply_tui_action_rejects_out_of_range_play_burst_steps() {
        let mut session = StandSession::new(10, "tui-play-burst-bounds");
        let err_zero = apply_tui_action(&mut session, TuiAction::Play(0)).unwrap_err();
        assert!(
            matches!(err_zero, StandUiError::InvalidActionParameter(_)),
            "expected InvalidActionParameter for Play(0), got: {err_zero:?}"
        );
        let err_over =
            apply_tui_action(&mut session, TuiAction::Play(MAX_PLAY_BURST_STEPS + 1)).unwrap_err();
        assert!(
            matches!(err_over, StandUiError::InvalidActionParameter(_)),
            "expected InvalidActionParameter for Play(65), got: {err_over:?}"
        );
        assert_eq!(session.current_step(), 0);
        assert_eq!(session.active_frames().len(), 1);
    }

    #[test]
    fn interactive_tui_unified_operation_status_transitions_before_during_after() {
        use std::sync::{Arc, Mutex};

        // 1. Before (Idle) -> During (Playing via step hook) -> After (Completed, playing=false)
        let mut session = StandSession::new(11, "tui-unified-transitions");
        let observed = Arc::new(Mutex::new(Vec::<OperationStatus>::new()));
        let observed_hook = Arc::clone(&observed);
        let mut clock = PlaybackClock::new().with_step_hook(move |_step, status, _ctrl| {
            observed_hook.lock().unwrap().push(status.clone());
        });
        assert_eq!(clock.status(), OperationStatus::idle());

        let mut out = Vec::new();
        let summary = run_interactive_tui_with_clock(
            &mut session,
            &b"play 3\nq\n"[..],
            &mut out,
            80,
            false,
            &mut clock,
        )
        .unwrap();
        assert_eq!(summary.final_step, 3);
        assert!(!summary.playing);
        assert_eq!(summary.operation_status.phase, PlaybackPhase::Stopped);
        assert_eq!(summary.operation_status.last_completed_steps, 3);

        let during = observed.lock().unwrap();
        assert_eq!(during.len(), 4); // steps 0, 1, 2, 3
        for (idx, st) in during.iter().enumerate() {
            assert_eq!(st.phase, PlaybackPhase::Playing);
            assert!(st.playing);
            assert_eq!(st.last_completed_steps, idx as u64);
        }
        let rendered = String::from_utf8(out).unwrap();
        assert!(rendered.contains("[IDLE]"));
        assert!(rendered.contains("[COMPLETED] OK (step=3, completed_steps=3)"));
        assert!(!rendered.contains("[PLAYING]"));

        // 2. Cooperative pause during playback -> Paused (playing=false, last_completed_steps=2)
        let mut session2 = StandSession::new(11, "tui-cooperative-pause");
        let mut clock_pause = PlaybackClock::new().with_step_hook(|step, status, ctrl| {
            assert_eq!(status.phase, PlaybackPhase::Playing);
            assert!(status.playing);
            if step == 2 {
                ctrl.pause();
            }
        });
        let mut out_pause = Vec::new();
        let summary_pause = run_interactive_tui_with_clock(
            &mut session2,
            &b"play 5\n"[..],
            &mut out_pause,
            80,
            false,
            &mut clock_pause,
        )
        .unwrap();
        assert_eq!(summary_pause.final_step, 2);
        assert!(!summary_pause.playing);
        let rendered_pause = String::from_utf8(out_pause).unwrap();
        assert!(rendered_pause.contains("[PAUSED] OK (step=2, completed_steps=2)"));

        // 3. Cooperative stop during playback -> Stopped (playing=false, last_completed_steps=1)
        let mut session3 = StandSession::new(11, "tui-cooperative-stop");
        let mut clock_stop = PlaybackClock::new().with_step_hook(|step, status, ctrl| {
            assert_eq!(status.phase, PlaybackPhase::Playing);
            assert!(status.playing);
            if step == 1 {
                ctrl.stop();
            }
        });
        let mut out_stop = Vec::new();
        let summary_stop = run_interactive_tui_with_clock(
            &mut session3,
            &b"play 5\n"[..],
            &mut out_stop,
            80,
            false,
            &mut clock_stop,
        )
        .unwrap();
        assert_eq!(summary_stop.final_step, 1);
        assert!(!summary_stop.playing);
        assert_eq!(summary_stop.operation_status.phase, PlaybackPhase::Stopped);
        let rendered_stop = String::from_utf8(out_stop).unwrap();
        assert!(rendered_stop.contains("[STOPPED] OK (step=1, completed_steps=1)"));
    }

    #[test]
    fn interactive_tui_synchronizes_playback_control_signals_on_back_seek_and_replay() {
        struct SignalObserverWriter {
            buf: Vec<u8>,
            ctrl: crate::session::PlaybackControl,
            snapshots: Vec<(bool, bool, OperationStatus)>,
        }

        impl io::Write for SignalObserverWriter {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.buf.extend_from_slice(data);
                Ok(data.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                self.snapshots.push((
                    self.ctrl.is_paused(),
                    self.ctrl.is_stopped(),
                    self.ctrl.status(),
                ));
                Ok(())
            }
        }

        let mut session = StandSession::new(12, "tui-signal-sync");
        let mut clock = PlaybackClock::new();
        let ctrl = clock.control();
        let mut writer = SignalObserverWriter {
            buf: Vec::new(),
            ctrl: ctrl.clone(),
            snapshots: Vec::new(),
        };

        let cmds = b"play 3\nback\nreplay\nseek 2\nstop\nreplay\nq\n";
        let summary = run_interactive_tui_with_clock(
            &mut session,
            &cmds[..],
            &mut writer,
            80,
            false,
            &mut clock,
        )
        .unwrap();
        assert_eq!(summary.commands_processed, 7);
        assert_eq!(summary.final_step, 0);
        assert!(!summary.playing);
        assert_eq!(summary.operation_status.phase, PlaybackPhase::Stopped);
        assert!(!ctrl.is_paused());
        assert!(ctrl.is_stopped());

        // Snapshots captured on each rendered prompt frame:
        // [0] initial, [1] after play 3, [2] after back, [3] after replay,
        // [4] after seek 2, [5] after stop, [6] after replay.
        assert_eq!(writer.snapshots.len(), 7);
        assert_eq!(writer.snapshots[0], (false, false, OperationStatus::idle()));
        assert_eq!(
            writer.snapshots[1],
            (false, false, OperationStatus::completed(3))
        );
        // StepBack (`back`) synchronizes `paused = true` on PlaybackControl.
        assert_eq!(
            writer.snapshots[2],
            (true, false, OperationStatus::paused(3))
        );
        // Replay clears pause/stop signals and resets status to Idle.
        assert_eq!(writer.snapshots[3], (false, false, OperationStatus::idle()));
        // Seek synchronizes `paused = true` on PlaybackControl.
        assert_eq!(
            writer.snapshots[4],
            (true, false, OperationStatus::paused(0))
        );
        // Stop sets `stopped = true`, `paused = false`.
        assert_eq!(
            writer.snapshots[5],
            (false, true, OperationStatus::stopped(0))
        );
        // Replay after Stop clears `stopped = false` and resets status to Idle.
        assert_eq!(writer.snapshots[6], (false, false, OperationStatus::idle()));
    }

    #[test]
    fn interactive_tui_stop_pause_step_synchronizes_playback_signal() {
        use crate::session::PlaybackSignal;

        struct SignalObserverWriter {
            buf: Vec<u8>,
            ctrl: crate::session::PlaybackControl,
            snapshots: Vec<(PlaybackSignal, bool, bool, OperationStatus)>,
        }

        impl io::Write for SignalObserverWriter {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.buf.extend_from_slice(data);
                Ok(data.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                self.snapshots.push((
                    self.ctrl.signal(),
                    self.ctrl.is_paused(),
                    self.ctrl.is_stopped(),
                    self.ctrl.status(),
                ));
                Ok(())
            }
        }

        let mut session = StandSession::new(13, "tui-stop-pause-step-sync");
        let mut clock = PlaybackClock::new();
        let ctrl = clock.control();
        let mut writer = SignalObserverWriter {
            buf: Vec::new(),
            ctrl: ctrl.clone(),
            snapshots: Vec::new(),
        };

        let cmds = b"stop\npause\nstep\nstop\nback\nstop\nseek 0\nstop\nseek 99\nfault-clear\nq\n";
        let summary = run_interactive_tui_with_clock(
            &mut session,
            &cmds[..],
            &mut writer,
            80,
            false,
            &mut clock,
        )
        .unwrap();
        assert_eq!(summary.commands_processed, 11);
        assert_eq!(summary.final_step, 0);
        assert!(!summary.playing);
        assert_eq!(summary.operation_status.phase, PlaybackPhase::Stopped);
        assert_eq!(ctrl.signal(), PlaybackSignal::Stop);

        // Snapshots captured on each rendered prompt frame:
        // [0] initial, [1] after stop, [2] after pause, [3] after step,
        // [4] after stop, [5] after back, [6] after stop, [7] after seek 0,
        // [8] after stop, [9] after seek 99 (failed), [10] after fault-clear (idle).
        assert_eq!(writer.snapshots.len(), 11);
        assert_eq!(
            writer.snapshots[0],
            (
                PlaybackSignal::Continue,
                false,
                false,
                OperationStatus::idle()
            )
        );
        // Stop -> PlaybackSignal::Stop
        assert_eq!(
            writer.snapshots[1],
            (
                PlaybackSignal::Stop,
                false,
                true,
                OperationStatus::stopped(0)
            )
        );
        // Pause after Stop clears Stop flag -> PlaybackSignal::Pause
        assert_eq!(
            writer.snapshots[2],
            (
                PlaybackSignal::Pause,
                true,
                false,
                OperationStatus::paused(0)
            )
        );
        // StepForward after Pause clears Pause flag -> PlaybackSignal::Continue (no stop/pause signal)
        assert_eq!(
            writer.snapshots[3],
            (
                PlaybackSignal::Continue,
                false,
                false,
                OperationStatus::completed(1)
            )
        );
        // Stop -> PlaybackSignal::Stop
        assert_eq!(
            writer.snapshots[4],
            (
                PlaybackSignal::Stop,
                false,
                true,
                OperationStatus::stopped(1)
            )
        );
        // StepBack after Stop clears Stop flag -> PlaybackSignal::Pause
        assert_eq!(
            writer.snapshots[5],
            (
                PlaybackSignal::Pause,
                true,
                false,
                OperationStatus::paused(1)
            )
        );
        // Stop -> PlaybackSignal::Stop
        assert_eq!(
            writer.snapshots[6],
            (
                PlaybackSignal::Stop,
                false,
                true,
                OperationStatus::stopped(1)
            )
        );
        // Seek after Stop clears Stop flag -> PlaybackSignal::Pause
        assert_eq!(
            writer.snapshots[7],
            (
                PlaybackSignal::Pause,
                true,
                false,
                OperationStatus::paused(1)
            )
        );
        // Stop -> seek 99 (Failed) -> fault-clear (Idle) clears stale Stop signal
        assert_eq!(
            writer.snapshots[8],
            (
                PlaybackSignal::Stop,
                false,
                true,
                OperationStatus::stopped(1)
            )
        );
        assert_eq!(writer.snapshots[9].3.phase, PlaybackPhase::Failed);
        assert_eq!(writer.snapshots[9].0, PlaybackSignal::Continue);
        assert!(!writer.snapshots[9].1);
        assert!(!writer.snapshots[9].2);
        assert_eq!(writer.snapshots[10].0, PlaybackSignal::Continue);
        assert!(!writer.snapshots[10].1);
        assert!(!writer.snapshots[10].2);
        assert_eq!(writer.snapshots[10].3.phase, PlaybackPhase::Idle);
        assert!(!writer.snapshots[10].3.playing);
    }

    #[test]
    fn tui_early_broken_pipe_sets_stop_signal_and_line_errors_clear_signals() {
        use crate::session::{PlaybackControl, PlaybackSignal};

        struct ImmediateBrokenPipe;
        impl Write for ImmediateBrokenPipe {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut session = StandSession::new(91, "tui-early-broken-pipe");
        let mut clock = PlaybackClock::new();
        let ctrl = clock.control();
        let summary = run_interactive_tui_with_clock(
            &mut session,
            std::io::Cursor::new(b""),
            ImmediateBrokenPipe,
            80,
            true,
            &mut clock,
        )
        .unwrap();
        assert_eq!(summary.operation_status.phase, PlaybackPhase::Stopped);
        assert_eq!(ctrl.signal(), PlaybackSignal::Stop);
        assert!(ctrl.is_stopped());
        assert!(!ctrl.is_paused());

        // Line errors (TooLong / InvalidUtf8) from Stopped/Paused clear stale control flags.
        let mut bad_input = Vec::new();
        bad_input.extend_from_slice(b"stop\n");
        bad_input.extend_from_slice(&vec![b'x'; MAX_TUI_LINE_BYTES + 16]);
        bad_input.push(b'\n');
        bad_input.extend_from_slice(b"pause\n");
        bad_input.extend_from_slice(&[0xFF, 0xFE, b'\n']);

        struct SignalCaptureWriter {
            ctrl: PlaybackControl,
            captured: Vec<(PlaybackPhase, PlaybackSignal)>,
        }
        impl Write for SignalCaptureWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.captured
                    .push((self.ctrl.status().phase, self.ctrl.signal()));
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut clock2 = PlaybackClock::new();
        let mut writer = SignalCaptureWriter {
            ctrl: clock2.control(),
            captured: Vec::new(),
        };
        let _ = run_interactive_tui_with_clock(
            &mut session,
            std::io::Cursor::new(bad_input),
            &mut writer,
            80,
            false,
            &mut clock2,
        )
        .unwrap();
        // Snapshots: [0]=Idle, [1]=Stopped, [2]=Failed(TooLong), [3]=Paused, [4]=Failed(InvalidUtf8)
        assert_eq!(
            writer.captured[1],
            (PlaybackPhase::Stopped, PlaybackSignal::Stop)
        );
        assert_eq!(
            writer.captured[2],
            (PlaybackPhase::Failed, PlaybackSignal::Continue)
        );
        assert_eq!(
            writer.captured[3],
            (PlaybackPhase::Paused, PlaybackSignal::Pause)
        );
        assert_eq!(
            writer.captured[4],
            (PlaybackPhase::Failed, PlaybackSignal::Continue)
        );
    }
}
