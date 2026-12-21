// SPDX-License-Identifier: GPL-3.0-or-later
//! One-shot QSettings INI importer for `~/.config/uniwill/ucc-gui.conf`.
//!
//! Reads legacy Qt6 GUI settings once on first launch (when `appearance.json`
//! does not exist yet), leaving `ucc-gui.conf` untouched as a read-only backup.

use super::{Preferences, INTERVALS};
use std::{fs, path::PathBuf};

/// Returns the default path to the legacy Qt6 `ucc-gui.conf` file.
pub fn qsettings_path() -> Option<PathBuf> {
    let root = std::env::var_os(if cfg!(windows) {
        "APPDATA"
    } else {
        "XDG_CONFIG_HOME"
    })
    .map(PathBuf::from)
    .filter(|p| p.is_absolute())
    .or_else(|| std::env::var_os("HOME").map(|v| PathBuf::from(v).join(".config")))?;
    Some(root.join("uniwill").join("ucc-gui.conf"))
}

/// Unescapes a QSettings INI value (outer quotes, `\\`, `\"`, `\n`, `\r`, `\t`, `\xXXXX`).
pub fn unescape_qsettings_value(raw: &str) -> String {
    let s = raw.trim();
    let s = if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        &s[1..s.len() - 1]
    } else {
        s
    };
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('\\') => out.push('\\'),
            Some('"') => out.push('"'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('x') => {
                let mut hex = String::with_capacity(4);
                for _ in 0..4 {
                    let Some(c) = chars.clone().next() else {
                        break;
                    };
                    if c.is_ascii_hexdigit() {
                        hex.push(c);
                        chars.next();
                    } else {
                        break;
                    }
                }
                if let Some(decoded) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                    out.push(decoded);
                } else {
                    out.push_str("\\x");
                    out.push_str(&hex);
                }
            }
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Parses a Qt `@Size(w h)` value into `[w, h]`.
fn parse_qt_size(val: &str) -> Option<[i32; 2]> {
    let inner = val
        .trim()
        .strip_prefix("@Size(")
        .and_then(|s| s.strip_suffix(')'))?;
    let mut parts = inner.split_whitespace();
    let w = parts.next()?.parse::<i32>().ok()?;
    let h = parts.next()?.parse::<i32>().ok()?;
    if parts.next().is_some() || w <= 0 || h <= 0 {
        return None;
    }
    Some([w.clamp(640, 7680), h.clamp(480, 4320)])
}

/// Parses a Qt `@Point(x y)` value into `[x, y]`.
fn parse_qt_point(val: &str) -> Option<[i32; 2]> {
    let inner = val
        .trim()
        .strip_prefix("@Point(")
        .and_then(|s| s.strip_suffix(')'))?;
    let mut parts = inner.split_whitespace();
    let x = parts.next()?.parse::<i32>().ok()?;
    let y = parts.next()?.parse::<i32>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some([x.clamp(-16384, 16384), y.clamp(-16384, 16384)])
}

/// Parses a boolean string used by QSettings.
fn parse_bool(val: &str) -> Option<bool> {
    match val.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Maps a polling interval in milliseconds to the closest index in `INTERVALS`.
fn interval_index_for_ms(ms: u64) -> usize {
    INTERVALS
        .iter()
        .enumerate()
        .min_by_key(|(_, &candidate)| candidate.abs_diff(ms))
        .map_or(2, |(idx, _)| idx)
}

/// Parses `QSettings` INI contents and applies recognized fields onto `prefs`.
///
/// Idempotent: applying the same contents repeatedly leaves `prefs` unchanged.
/// Returns `true` if any recognized key was matched and applied.
pub fn apply_qsettings(prefs: &mut Preferences, contents: &str) -> bool {
    let mut changed = false;
    let mut section = String::new();
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(sec) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            section = sec.trim().to_ascii_lowercase();
            continue;
        }
        let Some((raw_key, raw_val)) = line.split_once('=') else {
            continue;
        };
        let key_tail = raw_key
            .trim()
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let val = unescape_qsettings_value(raw_val);
        let val_lower = val.to_ascii_lowercase();

        // Normalize keys that Qt may save with camelCase or snake_case.
        let key = key_tail.replace('_', "");
        let matched = match key.as_str() {
            "language" | "locale" => match val_lower.as_str() {
                "ru" | "ru_ru" | "en" | "en_us" | "en_gb" => {
                    prefs.english = val_lower.starts_with("en");
                    true
                }
                _ => false,
            },
            "theme" => match val_lower.as_str() {
                "dark" | "light" | "hcdark" | "hclight" => {
                    prefs.theme = ["dark", "light", "hcdark", "hclight"]
                        .iter()
                        .position(|v| *v == val_lower)
                        .unwrap_or_default() as i32;
                    true
                }
                _ => false,
            },
            "themeauto" | "autotheme" => parse_bool(&val).is_some_and(|b| {
                prefs.theme_auto = b;
                true
            }),
            "animations" | "animationsenabled" => parse_bool(&val).is_some_and(|b| {
                prefs.motion = if b { 2 } else { 0 };
                true
            }),
            "pollinginterval" | "pollinterval" | "intervalms" | "refreshinterval" => val
                .parse::<u64>()
                .ok()
                .filter(|ms| (100..=60_000).contains(ms))
                .is_some_and(|ms| {
                    prefs.interval = interval_index_for_ms(ms);
                    true
                }),
            "interval" => {
                if let Ok(n) = val.parse::<u64>() {
                    if n < INTERVALS.len() as u64 {
                        prefs.interval = n as usize;
                        true
                    } else if (100..=60_000).contains(&n) {
                        prefs.interval = interval_index_for_ms(n);
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
            "trayenabled" | "showtray" | "systemtray" => parse_bool(&val).is_some_and(|b| {
                prefs.tray_enabled = b;
                true
            }),
            "startminimized" | "startintray" => parse_bool(&val).is_some_and(|b| {
                prefs.start_minimized = b;
                true
            }),
            "temperatureunit" | "tempunit" => match val_lower.as_str() {
                "c" | "celsius" | "°c" => {
                    prefs.fahrenheit = false;
                    true
                }
                "f" | "fahrenheit" | "°f" => {
                    prefs.fahrenheit = true;
                    true
                }
                _ => false,
            },
            "size" if section == "window" || section == "geometry" => parse_qt_size(&val)
                .is_some_and(|sz| {
                    prefs.window_size = Some(sz);
                    true
                }),
            "windowsize" => parse_qt_size(&val).is_some_and(|sz| {
                prefs.window_size = Some(sz);
                true
            }),
            "pos" if section == "window" || section == "geometry" => parse_qt_point(&val)
                .is_some_and(|pt| {
                    prefs.window_pos = Some(pt);
                    true
                }),
            "windowpos" => parse_qt_point(&val).is_some_and(|pt| {
                prefs.window_pos = Some(pt);
                true
            }),
            _ => false,
        };
        if matched {
            changed = true;
        }
    }
    changed
}

/// Opens a regular file without following symlinks or blocking on FIFOs,
/// verifying `is_file()` and bounding the read to `max_bytes`.
#[allow(clippy::disallowed_methods)]
fn read_qsettings_bounded(path: &std::path::Path, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    if meta.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "qsettings file exceeds size cap",
        ));
    }
    let mut buf = Vec::with_capacity(meta.len().min(max_bytes) as usize);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "qsettings file exceeds size cap",
        ));
    }
    Ok(buf)
}

/// Runs one-shot QSettings migration if `appearance_exists` is false and `ucc-gui.conf` exists.
///
/// Marks `prefs.qsettings_imported = true` and returns `true` if a migration was attempted.
pub fn import_qsettings_if_needed(prefs: &mut Preferences, appearance_exists: bool) -> bool {
    if appearance_exists || prefs.qsettings_imported {
        return false;
    }
    let Some(path) = qsettings_path() else {
        return false;
    };
    let Ok(bytes) = read_qsettings_bounded(&path, 512 * 1024) else {
        return false;
    };
    let Ok(contents) = String::from_utf8(bytes) else {
        return false;
    };
    apply_qsettings(prefs, &contents);
    prefs.qsettings_imported = true;
    true
}
