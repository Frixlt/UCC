//! Output formatting helpers for UCC CLI matching C++ baseline.

use serde_json::Value;
use std::fmt;
use std::io::{self, Write};

/// Write a single line to an arbitrary writer, treating `BrokenPipe` as a clean stop (`Ok(false)`).
pub fn write_line_to<W: Write>(out: &mut W, line: &str) -> io::Result<bool> {
    match writeln!(out, "{line}") {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(e),
    }
}

/// Write raw bytes to stdout without panicking on `BrokenPipe` (SIGPIPE).
/// Returns `Err(0)` on `BrokenPipe` so callers can exit cleanly with status 0.
pub fn write_stdout_bytes(bytes: &[u8]) -> Result<(), i32> {
    let mut out = io::stdout().lock();
    match out.write_all(bytes).and_then(|()| out.flush()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Err(0),
        Err(e) => {
            eprintln!("Error writing to stdout: {e}");
            Err(1)
        }
    }
}

/// Write a string (without trailing newline) to stdout without panicking on `BrokenPipe`.
pub fn write_stdout_str(s: &str) -> Result<(), i32> {
    write_stdout_bytes(s.as_bytes())
}

/// Write a single line to stdout without panicking on `BrokenPipe`.
pub fn write_stdout_line(line: &str) -> Result<(), i32> {
    let mut out = io::stdout().lock();
    match write_line_to(&mut out, line) {
        Ok(true) => Ok(()),
        Ok(false) => Err(0),
        Err(e) => {
            eprintln!("Error writing to stdout: {e}");
            Err(1)
        }
    }
}

/// Write formatted arguments followed by a newline to stdout without panicking on `BrokenPipe`.
pub fn write_stdout_fmt(args: fmt::Arguments<'_>) -> Result<(), i32> {
    let mut out = io::stdout().lock();
    match writeln!(out, "{args}") {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Err(0),
        Err(e) => {
            eprintln!("Error writing to stdout: {e}");
            Err(1)
        }
    }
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

/// Pretty-print or dump a JSON value or string.
pub fn print_json(val: &Value) -> Result<(), i32> {
    if let Ok(pretty) = serde_json::to_string_pretty(val) {
        write_stdout_line(&pretty)
    } else {
        write_stdout_fmt(format_args!("{val}"))
    }
}

/// Print formatted key-value pair with unit.
pub fn print_val_opt<T: std::fmt::Display>(
    label: &str,
    v: Option<T>,
    unit: &str,
) -> Result<(), i32> {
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
    if let Some(val) = v {
        write_stdout_fmt(format_args!(
            "  {:<24} {}",
            label,
            if val { "yes" } else { "no" }
        ))
    } else {
        write_stdout_fmt(format_args!("  {:<24} n/a", label))
    }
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
        eprintln!("{msg}");
    } else {
        eprintln!("Error: {msg}");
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
            let _ = write_stdout_line(r#"{"ok":false}"#);
        }
        eprintln!("FAILED");
        Err(1)
    }
}

/// Print OK on success, or FAILED to stderr on failure.
pub fn ok(success: bool) -> Result<(), i32> {
    ok_json(success, false)
}

/// Parse a JSON string returned by the daemon, returning `Err(1)` on malformed JSON.
pub fn parse_daemon_json(raw: &str, label: &str) -> Result<Value, i32> {
    parse_daemon_json_mode(raw, label, false)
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

/// Validate a JSON payload string locally before invoking D-Bus.
pub fn validate_json_payload(raw: &str) -> Result<(), i32> {
    validate_json_payload_mode(raw, false)
}

/// Validate a JSON payload string locally before invoking D-Bus, optionally emitting a JSON error.
pub fn validate_json_payload_mode(raw: &str, json_mode: bool) -> Result<(), i32> {
    if let Err(err) = serde_json::from_str::<Value>(raw) {
        return Err(err_json(
            &format!("Invalid JSON payload: {err}"),
            json_mode,
            1,
        ));
    }
    Ok(())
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
pub fn power_state_label(raw: &str) -> String {
    match raw {
        "power_type_c" => "Type-C".to_string(),
        "power_ac" => "AC".to_string(),
        "power_bat" => "Battery".to_string(),
        "power_wc" => "AC w/ Water Cooler".to_string(),
        other => other.to_string(),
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
    let labels: Vec<String> = states.iter().map(|s| state_short_label(s)).collect();
    format!(" [{}]", labels.join(", "))
}

/// Extract human-readable name from profile JSON object.
pub fn profile_name(obj: &Value) -> String {
    obj.get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("(unknown)")
        .to_string()
}

/// Extract id from profile JSON object.
pub fn profile_id(obj: &Value) -> String {
    obj.get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

/// Parse boolean string ("on"/"off", "true"/"false", "1"/"0", "enabled"/"disabled").
pub fn parse_bool_arg(s: &str) -> Option<bool> {
    match s.trim().to_lowercase().as_str() {
        "on" | "true" | "1" | "yes" | "enable" | "enabled" => Some(true),
        "off" | "false" | "0" | "no" | "disable" | "disabled" => Some(false),
        _ => None,
    }
}
