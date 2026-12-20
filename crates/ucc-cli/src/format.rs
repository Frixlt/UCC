// SPDX-License-Identifier: GPL-3.0-or-later
//! Output formatting helpers for UCC CLI matching C++ baseline.

use serde_json::Value;
use std::borrow::Cow;
use std::fmt;
use std::io::{self, Write};

fn handle_stdout_io(res: io::Result<()>) -> Result<(), i32> {
    match res {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Err(0),
        Err(e) => {
            write_stderr_line(&format!("Error writing to stdout: {e}"));
            Err(1)
        }
    }
}

/// Write a single line to an arbitrary writer, treating `BrokenPipe` as a clean stop (`Ok(false)`).
pub fn write_line_to<W: Write>(out: &mut W, line: &str) -> io::Result<bool> {
    match writeln!(out, "{line}") {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(e),
    }
}

/// Write a single line to stderr without panicking on `BrokenPipe` (SIGPIPE).
pub fn write_stderr_line(line: &str) {
    let mut err = io::stderr().lock();
    let _ = write_line_to(&mut err, line);
}

/// Write raw bytes to stdout without panicking on `BrokenPipe` (SIGPIPE).
/// Returns `Err(0)` on `BrokenPipe` so callers can exit cleanly with status 0.
pub fn write_stdout_bytes(bytes: &[u8]) -> Result<(), i32> {
    let mut out = io::stdout().lock();
    handle_stdout_io(out.write_all(bytes).and_then(|()| out.flush()))
}

/// Write a string (without trailing newline) to stdout without panicking on `BrokenPipe`.
pub fn write_stdout_str(s: &str) -> Result<(), i32> {
    write_stdout_bytes(s.as_bytes())
}

/// Write a single line to stdout without panicking on `BrokenPipe`.
pub fn write_stdout_line(line: &str) -> Result<(), i32> {
    let mut out = io::stdout().lock();
    handle_stdout_io(writeln!(out, "{line}"))
}

/// Write formatted arguments followed by a newline to stdout without panicking on `BrokenPipe`.
pub fn write_stdout_fmt(args: fmt::Arguments<'_>) -> Result<(), i32> {
    let mut out = io::stdout().lock();
    handle_stdout_io(writeln!(out, "{args}"))
}

/// SIGPIPE-safe replacement for `println!` that propagates `Err(0)` on `BrokenPipe`.
#[macro_export]
macro_rules! outln {
    () => {
        $crate::format::write_stdout_line("")
    };
    ($($arg:tt)*) => {
        $crate::format::write_stdout_fmt(format_args!($($arg)*))
    };
}

/// Pretty-print or dump a JSON value.
pub fn print_json(val: &Value) -> Result<(), i32> {
    if let Ok(pretty) = serde_json::to_string_pretty(val) {
        write_stdout_line(&pretty)
    } else {
        write_stdout_fmt(format_args!("{val}"))
    }
}

/// Print formatted key-value pair with unit.
pub fn print_val_opt<T: fmt::Display>(label: &str, v: Option<T>, unit: &str) -> Result<(), i32> {
    if let Some(val) = v {
        if unit.is_empty() {
            write_stdout_fmt(format_args!("  {:<24} {}", label, val))
        } else {
            write_stdout_fmt(format_args!("  {:<24} {} {}", label, val, unit))
        }
    } else {
        write_stdout_fmt(format_args!("  {:<24} n/a", label))
    }
}

/// Print formatted key-value pair with float and precision.
pub fn print_val_f64(label: &str, v: Option<f64>, unit: &str) -> Result<(), i32> {
    if let Some(val) = v {
        if unit.is_empty() {
            write_stdout_fmt(format_args!("  {:<24} {:.1}", label, val))
        } else {
            write_stdout_fmt(format_args!("  {:<24} {:.1} {}", label, val, unit))
        }
    } else {
        write_stdout_fmt(format_args!("  {:<24} n/a", label))
    }
}

/// Print formatted boolean yes/no.
pub fn print_val_bool(label: &str, v: Option<bool>) -> Result<(), i32> {
    let text = match v {
        Some(true) => "yes",
        Some(false) => "no",
        None => "n/a",
    };
    write_stdout_fmt(format_args!("  {:<24} {}", label, text))
}

/// Print an error to stderr, and in JSON mode also emit `{"ok":false,"error":"..."}` to stdout.
/// Returns `code` so callers can propagate it as an exit code or `Err(code)`.
pub fn err_json(msg: &str, json_mode: bool, code: i32) -> i32 {
    if json_mode {
        let payload = serde_json::json!({
            "ok": false,
            "error": msg,
        });
        let _ = write_stdout_line(&payload.to_string());
    }
    if msg.starts_with("Error:") || msg.starts_with("error:") {
        write_stderr_line(msg);
    } else {
        write_stderr_line(&format!("Error: {msg}"));
    }
    code
}

/// Print `{"ok":true}` in JSON mode or `OK` in text mode on success, or report failure.
pub fn ok_json(success: bool, json_mode: bool) -> Result<(), i32> {
    if success {
        if json_mode {
            write_stdout_line(r#"{"ok":true}"#)
        } else {
            write_stdout_line("OK")
        }
    } else {
        if json_mode {
            let _ = write_stdout_line(r#"{"ok":false,"error":"Command rejected by daemon"}"#);
        }
        write_stderr_line("FAILED");
        Err(1)
    }
}

/// Parse a JSON string returned by the daemon, optionally emitting a JSON error payload on stdout.
pub fn parse_daemon_json_mode(raw: &str, label: &str, json_mode: bool) -> Result<Value, i32> {
    serde_json::from_str::<Value>(raw).map_err(|err| {
        err_json(
            &format!("Invalid {label} JSON from daemon: {err}"),
            json_mode,
            1,
        )
    })
}

/// Validate a JSON payload string locally before invoking D-Bus, optionally emitting a JSON error.
pub fn validate_json_payload_mode(raw: &str, json_mode: bool) -> Result<(), i32> {
    if raw.len() > ucc_dbus::MAX_JSON_PAYLOAD_BYTES {
        return Err(err_json(
            &format!(
                "JSON payload exceeds maximum size of {} bytes",
                ucc_dbus::MAX_JSON_PAYLOAD_BYTES
            ),
            json_mode,
            1,
        ));
    }
    if let Err(err) = serde_json::from_str::<serde::de::IgnoredAny>(raw) {
        return Err(err_json(
            &format!("Invalid JSON payload: {err}"),
            json_mode,
            1,
        ));
    }
    Ok(())
}

/// Extract a JSON field as a string, borrowing string values directly or serializing objects/arrays.
pub fn json_field_to_string(v: &Value) -> Option<Cow<'_, str>> {
    match v {
        Value::String(s) => Some(Cow::Borrowed(s.as_str())),
        Value::Object(_) | Value::Array(_) => serde_json::to_string(v).ok().map(Cow::Owned),
        _ => None,
    }
}

/// Join string elements of a JSON array with `", "` (returns empty string for non-arrays).
pub fn join_json_str_array(val: &Value) -> String {
    let Some(arr) = val.as_array() else {
        return String::new();
    };
    let mut out = String::new();
    let mut first = true;
    for s in arr.iter().filter_map(Value::as_str) {
        if !first {
            out.push_str(", ");
        }
        first = false;
        out.push_str(s);
    }
    out
}

/// Human-readable TDP label for index.
pub fn tdp_label(idx: usize) -> &'static str {
    match idx {
        0 => "PL1 (Sustained):",
        1 => "PL2 (Boost):",
        2 => "PL4 (Peak):",
        _ => "Unknown:",
    }
}

/// Human-readable power state label.
pub fn power_state_label(raw: &str) -> &str {
    match raw {
        "power_type_c" => "Type-C",
        "power_ac" => "AC",
        "power_bat" => "Battery",
        "power_wc" => "AC w/ Water Cooler",
        other => other,
    }
}

/// Convert power state to short uppercase label (e.g. "power_ac" -> "AC").
pub fn state_short_label(state: &str) -> String {
    let s = state.strip_prefix("power_").unwrap_or(state);
    s.to_uppercase()
}

/// Build an annotation string like " [AC, WC]" from a list of power state keys.
pub fn assignment_tag(states: &[String]) -> String {
    if states.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(3 + states.len() * 6);
    out.push_str(" [");
    for (i, state) in states.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        let short = state.strip_prefix("power_").unwrap_or(state);
        for ch in short.chars() {
            for up in ch.to_uppercase() {
                out.push(up);
            }
        }
    }
    out.push(']');
    out
}

/// Extract human-readable name from profile JSON object.
pub fn profile_name(obj: &Value) -> &str {
    obj.get("name")
        .and_then(Value::as_str)
        .unwrap_or("(unknown)")
}

/// Extract id from profile JSON object.
pub fn profile_id(obj: &Value) -> &str {
    obj.get("id").and_then(Value::as_str).unwrap_or("")
}

/// Parse boolean string ("on"/"off", "true"/"false", "1"/"0", "enabled"/"disabled").
pub fn parse_bool_arg(s: &str) -> Option<bool> {
    let trimmed = s.trim();
    if trimmed.eq_ignore_ascii_case("on")
        || trimmed.eq_ignore_ascii_case("true")
        || trimmed == "1"
        || trimmed.eq_ignore_ascii_case("yes")
        || trimmed.eq_ignore_ascii_case("enable")
        || trimmed.eq_ignore_ascii_case("enabled")
    {
        Some(true)
    } else if trimmed.eq_ignore_ascii_case("off")
        || trimmed.eq_ignore_ascii_case("false")
        || trimmed == "0"
        || trimmed.eq_ignore_ascii_case("no")
        || trimmed.eq_ignore_ascii_case("disable")
        || trimmed.eq_ignore_ascii_case("disabled")
    {
        Some(false)
    } else {
        None
    }
}
