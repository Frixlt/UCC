// SPDX-License-Identifier: GPL-3.0-or-later

//! Architecture guardrails (`arch-check`) and performance/workspace baseline
//! verification (`baseline-check`) for Phase 0a-Clock (`P4`).

use serde::Serialize;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

/// Production source targets scanned by `CLOCK_HYGIENE`.
pub const CLOCK_HYGIENE_TARGETS: &[&str] = &[
    "crates/ucc-core/src",
    "crates/ucc-hardware/src",
    "crates/uccd/src",
    "crates/ucc-dbus/src",
    "crates/ucc-lighting/src",
];

/// Inline/preceding-line marker that explicitly permits a `RealClock` adapter call.
pub const CLOCK_HYGIENE_ALLOW_MARKER: &str = "// CLOCK_HYGIENE: RealClock adapter";

/// Relative path of the `RealClock` trait implementation module.
const REAL_CLOCK_TRAITS_REL_PATH: &str = "crates/ucc-hardware/src/traits.rs";

/// Simulation-only crates forbidden from appearing in the root production `Cargo.lock`.
pub const FORBIDDEN_SIM_CRATES: &[&str] = &[
    "proptest",
    "stateright",
    "loom",
    "libm",
    "ratatui",
    "ucc-sim-runtime",
    "ucc-sim-verify",
    "ucc-cleanroom-sim",
];

/// Relative path of the v1.0 performance baseline specification.
pub const PERF_BASELINE_SPEC_REL_PATH: &str = "specs/perf-baseline-v1.0.json";

/// Minimum required workspace crate count invariant.
pub const MIN_WORKSPACE_CRATES: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClockViolation {
    pub file: String,
    pub line: usize,
    pub snippet: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClockHygieneReport {
    pub rule: &'static str,
    pub passed: bool,
    pub files_scanned: usize,
    pub violations: Vec<ClockViolation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SimDepViolation {
    pub crate_name: String,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SimDepsLockReport {
    pub rule: &'static str,
    pub passed: bool,
    pub packages_scanned: usize,
    pub violations: Vec<SimDepViolation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArchCheckReport {
    pub passed: bool,
    pub clock_hygiene: ClockHygieneReport,
    pub no_sim_deps_in_prod_lock: SimDepsLockReport,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BaselineCheckReport {
    pub passed: bool,
    pub spec_path: String,
    pub workspace_crates: usize,
    pub kernel_uwcc_rs_present: bool,
    pub spec_valid: bool,
    pub errors: Vec<String>,
}

/// Runs all `arch-check` rules against `repo_root`.
pub fn run_arch_check(repo_root: &Path) -> ArchCheckReport {
    let clock_hygiene = check_clock_hygiene(repo_root);
    let no_sim_deps_in_prod_lock = check_no_sim_deps_in_prod_lock(repo_root);
    let passed = clock_hygiene.passed && no_sim_deps_in_prod_lock.passed;
    ArchCheckReport {
        passed,
        clock_hygiene,
        no_sim_deps_in_prod_lock,
    }
}

/// Scans production code in [`CLOCK_HYGIENE_TARGETS`] for direct `Instant::now`
/// calls outside `RealClock` and explicit `// CLOCK_HYGIENE: RealClock adapter`
/// annotations.
pub fn check_clock_hygiene(repo_root: &Path) -> ClockHygieneReport {
    let mut rs_files = Vec::new();
    let mut io_errors = Vec::new();
    for rel in CLOCK_HYGIENE_TARGETS {
        let target = repo_root.join(rel);
        if target.is_file() {
            if target.extension().and_then(|e| e.to_str()) == Some("rs") {
                rs_files.push(target);
            }
        } else if target.is_dir() {
            if let Err(err) = collect_prod_rs_files(&target, &mut rs_files) {
                io_errors.push(format!("{rel}: {err}"));
            }
        }
    }
    rs_files.sort();
    rs_files.dedup();

    let mut violations = Vec::new();
    for path in &rs_files {
        let rel_str = path
            .strip_prefix(repo_root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        match fs::read_to_string(path) {
            Ok(content) => scan_rust_source_for_instant_now(&rel_str, &content, &mut violations),
            Err(err) => io_errors.push(format!("{rel_str}: {err}")),
        }
    }

    let error = if !io_errors.is_empty() {
        Some(format!("CLOCK_HYGIENE I/O error: {}", io_errors.join("; ")))
    } else if rs_files.is_empty() {
        Some("CLOCK_HYGIENE scanned 0 Rust files under target paths".to_string())
    } else {
        None
    };

    ClockHygieneReport {
        rule: "CLOCK_HYGIENE",
        passed: error.is_none() && violations.is_empty(),
        files_scanned: rs_files.len(),
        violations,
        error,
    }
}

fn collect_prod_rs_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("read_dir failed: {e}"))?;
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("dir entry error: {e}"))?;
        paths.push(entry.path());
    }
    paths.sort();
    for path in paths {
        if path.is_dir() {
            if path.file_name().and_then(|n| n.to_str()) == Some("tests") {
                continue;
            }
            collect_prod_rs_files(&path, out)?;
        } else if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
    Ok(())
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn has_clock_hygiene_marker(lines: &[&str], line_num: usize) -> bool {
    if line_num == 0 || line_num > lines.len() {
        return false;
    }
    if lines[line_num - 1].contains(CLOCK_HYGIENE_ALLOW_MARKER) {
        return true;
    }
    // Also allow the marker on the immediately preceding non-empty line.
    let mut idx = line_num - 1;
    while idx > 0 {
        idx -= 1;
        let trimmed = lines[idx].trim();
        if trimmed.is_empty() {
            continue;
        }
        return trimmed.contains(CLOCK_HYGIENE_ALLOW_MARKER);
    }
    false
}

fn split_top_level_args(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut in_str = false;
    let mut escape = false;
    let mut start = 0usize;
    for (idx, b) in s.bytes().enumerate() {
        if in_str {
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                parts.push(&s[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start < s.len() {
        parts.push(&s[start..]);
    }
    parts
}

fn is_cfg_pred_test_only(pred: &str) -> bool {
    if pred == "test" {
        return true;
    }
    if let Some(inner) = pred.strip_prefix("all(").and_then(|s| s.strip_suffix(')')) {
        return split_top_level_args(inner)
            .into_iter()
            .any(is_cfg_pred_test_only);
    }
    if let Some(inner) = pred.strip_prefix("any(").and_then(|s| s.strip_suffix(')')) {
        let args = split_top_level_args(inner);
        return !args.is_empty() && args.into_iter().all(is_cfg_pred_test_only);
    }
    // Never treat `not(...)` or unknown predicates as test-only.
    false
}

fn is_cfg_test_attribute(attr_body: &str) -> bool {
    let compact: String = attr_body.chars().filter(|c| !c.is_whitespace()).collect();
    compact
        .strip_prefix("cfg(")
        .and_then(|s| s.strip_suffix(')'))
        .is_some_and(is_cfg_pred_test_only)
}

fn skip_ws_and_comments(bytes: &[u8], mut i: usize) -> usize {
    let len = bytes.len();
    while i < len {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
        } else if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
        } else if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i + 1 < len && depth > 0 {
                if bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
        } else {
            break;
        }
    }
    i
}

fn read_ident(bytes: &[u8], start: usize) -> Option<(&str, usize)> {
    if start >= bytes.len() || !is_ident_start(bytes[start]) {
        return None;
    }
    let mut end = start + 1;
    while end < bytes.len() && is_ident_continue(bytes[end]) {
        end += 1;
    }
    std::str::from_utf8(&bytes[start..end])
        .ok()
        .map(|s| (s, end))
}

/// Scans a single Rust source file for forbidden `Instant::now` calls.
fn scan_rust_source_for_instant_now(
    rel_path: &str,
    content: &str,
    violations: &mut Vec<ClockViolation>,
) {
    let lines: Vec<&str> = content.lines().collect();
    let bytes = content.as_bytes();
    let len = bytes.len();
    let is_traits_rs = rel_path == REAL_CLOCK_TRAITS_REL_PATH;

    let mut i = 0usize;
    let mut line_num = 1usize;
    let mut block_comment_depth = 0usize;
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;

    let mut pending_cfg_test = false;
    let mut in_cfg_test_until_depth: Option<usize> = None;

    let mut pending_real_clock_impl = false;
    let mut in_real_clock_impl_until_depth: Option<usize> = None;

    let mut pending_real_clock_inherent = false;
    let mut in_real_clock_inherent_until_depth: Option<usize> = None;

    let mut pending_monotonic_now = false;
    let mut in_monotonic_now_until_depth: Option<usize> = None;

    while i < len {
        // Inside block comment
        if block_comment_depth > 0 {
            if bytes[i] == b'\n' {
                line_num += 1;
                i += 1;
            } else if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                block_comment_depth += 1;
                i += 2;
            } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                block_comment_depth -= 1;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }

        // Line comment
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Start of block comment
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            block_comment_depth = 1;
            i += 2;
            continue;
        }

        // Raw string literals: r"...", r#"..."#, br#"..."#, cr#"..."#
        if let Some((after_raw, newlines)) = try_skip_raw_string(bytes, i) {
            line_num += newlines;
            i = after_raw;
            continue;
        }

        // Standard / byte / C string literals: "...", b"...", c"..."
        if bytes[i] == b'"' {
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i += 1;
                    if i < len {
                        if bytes[i] == b'\n' {
                            line_num += 1;
                        }
                        i += 1;
                    }
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    if bytes[i] == b'\n' {
                        line_num += 1;
                    }
                    i += 1;
                }
            }
            continue;
        }

        // Character literals (distinguished from lifetimes like 'a or 'static)
        if bytes[i] == b'\'' {
            if i + 1 < len && bytes[i + 1] == b'\\' {
                // Consume opening `'` and the escape sequence (`\`, `'`, `n`, `xNN`, `u{...}`, etc.)
                i += 2;
                if i < len {
                    i += 1; // consume escaped char itself (e.g. `\` in `'\\'` or `'` in `'\''`)
                }
                while i < len && bytes[i] != b'\'' && bytes[i] != b'\n' {
                    i += 1;
                }
                if i < len && bytes[i] == b'\'' {
                    i += 1;
                }
                continue;
            } else if let Some(ch) = content.get(i + 1..).and_then(|s| s.chars().next()) {
                let end_quote = i + 1 + ch.len_utf8();
                if ch != '\'' && ch != '\n' && end_quote < len && bytes[end_quote] == b'\'' {
                    i = end_quote + 1;
                    continue;
                }
                i += 1;
                continue;
            }
            i += 1;
            continue;
        }

        // Outer attributes #[...]
        if bytes[i] == b'#' && i + 1 < len && bytes[i + 1] == b'[' {
            let attr_start = i + 2;
            i += 2;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                // Raw string literals inside attributes: r#"..."#
                if bytes[i] == b'r' {
                    let mut j = i + 1;
                    let mut hashes = 0usize;
                    while j < len && bytes[j] == b'#' {
                        hashes += 1;
                        j += 1;
                    }
                    if j < len && bytes[j] == b'"' {
                        i = j + 1;
                        while i < len {
                            if bytes[i] == b'\n' {
                                line_num += 1;
                            }
                            if bytes[i] == b'"' {
                                let mut k = i + 1;
                                let mut closing = 0usize;
                                while closing < hashes && k < len && bytes[k] == b'#' {
                                    closing += 1;
                                    k += 1;
                                }
                                if closing == hashes {
                                    i = k;
                                    break;
                                }
                            }
                            i += 1;
                        }
                        continue;
                    }
                }
                match bytes[i] {
                    b'\n' => {
                        line_num += 1;
                        i += 1;
                    }
                    b'[' => {
                        depth += 1;
                        i += 1;
                    }
                    b']' => {
                        depth -= 1;
                        i += 1;
                    }
                    b'\'' => {
                        if i + 1 < len && bytes[i + 1] == b'\\' {
                            i += 2;
                            if i < len {
                                if bytes[i] == b'\n' {
                                    line_num += 1;
                                }
                                i += 1;
                            }
                            while i < len && bytes[i] != b'\'' && bytes[i] != b'\n' {
                                i += 1;
                            }
                            if i < len && bytes[i] == b'\'' {
                                i += 1;
                            }
                        } else if let Some(ch) = content.get(i + 1..).and_then(|s| s.chars().next())
                        {
                            let end_quote = i + 1 + ch.len_utf8();
                            if ch != '\''
                                && ch != '\n'
                                && end_quote < len
                                && bytes[end_quote] == b'\''
                            {
                                i = end_quote + 1;
                            } else {
                                i += 1;
                            }
                        } else {
                            i += 1;
                        }
                    }
                    b'"' => {
                        i += 1;
                        while i < len {
                            if bytes[i] == b'\\' {
                                if i + 1 < len && bytes[i + 1] == b'\n' {
                                    line_num += 1;
                                }
                                i = (i + 2).min(len);
                            } else if bytes[i] == b'"' {
                                i += 1;
                                break;
                            } else {
                                if bytes[i] == b'\n' {
                                    line_num += 1;
                                }
                                i += 1;
                            }
                        }
                    }
                    _ => i += 1,
                }
            }
            let attr_end = i.saturating_sub(1);
            if attr_end >= attr_start {
                if let Ok(attr_body) = std::str::from_utf8(&bytes[attr_start..attr_end]) {
                    if in_cfg_test_until_depth.is_none() && is_cfg_test_attribute(attr_body) {
                        pending_cfg_test = true;
                    }
                }
            }
            continue;
        }

        match bytes[i] {
            b'\n' => {
                line_num += 1;
                i += 1;
            }
            b'(' => {
                paren_depth += 1;
                i += 1;
            }
            b')' => {
                paren_depth = paren_depth.saturating_sub(1);
                i += 1;
            }
            b'[' => {
                bracket_depth += 1;
                i += 1;
            }
            b']' => {
                bracket_depth = bracket_depth.saturating_sub(1);
                i += 1;
            }
            b'{' => {
                if pending_cfg_test {
                    in_cfg_test_until_depth = Some(brace_depth);
                    pending_cfg_test = false;
                }
                if pending_real_clock_impl {
                    in_real_clock_impl_until_depth = Some(brace_depth);
                    pending_real_clock_impl = false;
                }
                if pending_real_clock_inherent {
                    in_real_clock_inherent_until_depth = Some(brace_depth);
                    pending_real_clock_inherent = false;
                }
                if pending_monotonic_now {
                    in_monotonic_now_until_depth = Some(brace_depth);
                    pending_monotonic_now = false;
                }
                brace_depth += 1;
                i += 1;
            }
            b'}' => {
                brace_depth = brace_depth.saturating_sub(1);
                if in_cfg_test_until_depth == Some(brace_depth) {
                    in_cfg_test_until_depth = None;
                }
                if in_real_clock_impl_until_depth == Some(brace_depth) {
                    in_real_clock_impl_until_depth = None;
                }
                if in_real_clock_inherent_until_depth == Some(brace_depth) {
                    in_real_clock_inherent_until_depth = None;
                }
                if in_monotonic_now_until_depth == Some(brace_depth) {
                    in_monotonic_now_until_depth = None;
                }
                i += 1;
            }
            b';' => {
                if paren_depth == 0 && bracket_depth == 0 {
                    pending_cfg_test = false;
                    pending_monotonic_now = false;
                    pending_real_clock_impl = false;
                    pending_real_clock_inherent = false;
                }
                i += 1;
            }
            b if is_ident_start(b) => {
                let start = i;
                let Some((ident, end)) = read_ident(bytes, start) else {
                    i += 1;
                    continue;
                };
                i = end;

                if in_cfg_test_until_depth.is_some() {
                    continue;
                }

                if is_traits_rs {
                    if ident == "impl" {
                        let p1 = skip_ws_and_comments(bytes, end);
                        if let Some((first, e1)) = read_ident(bytes, p1) {
                            if first == "Clock" {
                                let p2 = skip_ws_and_comments(bytes, e1);
                                if let Some(("for", e2)) = read_ident(bytes, p2) {
                                    let p3 = skip_ws_and_comments(bytes, e2);
                                    if let Some(("RealClock", _)) = read_ident(bytes, p3) {
                                        pending_real_clock_impl = true;
                                    }
                                }
                            } else if first == "RealClock" {
                                pending_real_clock_inherent = true;
                            }
                        }
                    } else if ident == "fn" && in_real_clock_inherent_until_depth.is_some() {
                        let p1 = skip_ws_and_comments(bytes, end);
                        if let Some(("monotonic_now", _)) = read_ident(bytes, p1) {
                            pending_monotonic_now = true;
                        }
                    }
                }

                if ident == "Instant" {
                    let p1 = skip_ws_and_comments(bytes, end);
                    if p1 + 1 < len && bytes[p1] == b':' && bytes[p1 + 1] == b':' {
                        let p2 = skip_ws_and_comments(bytes, p1 + 2);
                        if let Some(("now", _)) = read_ident(bytes, p2) {
                            let allowed = in_real_clock_impl_until_depth.is_some()
                                || in_monotonic_now_until_depth.is_some()
                                || has_clock_hygiene_marker(&lines, line_num);
                            if !allowed {
                                let snippet = lines
                                    .get(line_num.saturating_sub(1))
                                    .map(|l| l.trim().to_string())
                                    .unwrap_or_default();
                                violations.push(ClockViolation {
                                    file: rel_path.to_string(),
                                    line: line_num,
                                    snippet,
                                });
                            }
                        }
                    }
                } else if ident == "elapsed" {
                    // Check for `.elapsed()` method call (preceded by `.` and followed by `(`)
                    let mut prev = start;
                    while prev > 0 && bytes[prev - 1].is_ascii_whitespace() {
                        prev -= 1;
                    }
                    let preceded_by_dot = prev > 0 && bytes[prev - 1] == b'.';
                    let p_after = skip_ws_and_comments(bytes, end);
                    let followed_by_paren = p_after < len && bytes[p_after] == b'(';
                    if preceded_by_dot && followed_by_paren {
                        let allowed = in_real_clock_impl_until_depth.is_some()
                            || in_monotonic_now_until_depth.is_some()
                            || has_clock_hygiene_marker(&lines, line_num);
                        if !allowed {
                            let snippet = lines
                                .get(line_num.saturating_sub(1))
                                .map(|l| l.trim().to_string())
                                .unwrap_or_default();
                            violations.push(ClockViolation {
                                file: rel_path.to_string(),
                                line: line_num,
                                snippet,
                            });
                        }
                    }
                }
            }
            _ => {
                i += 1;
            }
        }
    }
}

fn try_skip_raw_string(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    let len = bytes.len();
    let mut i = start;
    if i >= len {
        return None;
    }
    if (bytes[i] == b'b' || bytes[i] == b'c') && i + 1 < len && bytes[i + 1] == b'r' {
        i += 2;
    } else if bytes[i] == b'r' {
        i += 1;
    } else {
        return None;
    }
    // Must not be part of a longer identifier before `start`
    if start > 0 && is_ident_continue(bytes[start - 1]) {
        return None;
    }
    let mut hashes = 0usize;
    while i < len && bytes[i] == b'#' {
        hashes += 1;
        i += 1;
    }
    if i >= len || bytes[i] != b'"' {
        return None;
    }
    i += 1; // skip opening quote
    let mut newlines = 0usize;
    while i < len {
        if bytes[i] == b'\n' {
            newlines += 1;
            i += 1;
        } else if bytes[i] == b'"' {
            let mut matched = 0usize;
            while matched < hashes && i + 1 + matched < len && bytes[i + 1 + matched] == b'#' {
                matched += 1;
            }
            if matched == hashes {
                return Some((i + 1 + hashes, newlines));
            }
            i += 1;
        } else {
            i += 1;
        }
    }
    Some((len, newlines))
}

/// Parses root `Cargo.lock` and verifies that zero forbidden simulation crates
/// are present in the production lockfile.
pub fn check_no_sim_deps_in_prod_lock(repo_root: &Path) -> SimDepsLockReport {
    let lock_path = repo_root.join("Cargo.lock");
    let content = match fs::read_to_string(&lock_path) {
        Ok(c) => c,
        Err(err) => {
            return SimDepsLockReport {
                rule: "NO_SIM_DEPS_IN_PROD_LOCK",
                passed: false,
                packages_scanned: 0,
                violations: Vec::new(),
                error: Some(format!("Failed to read {}: {err}", lock_path.display())),
            };
        }
    };
    check_no_sim_deps_in_lock_content(&content)
}

/// Parses raw `Cargo.lock` content for [`FORBIDDEN_SIM_CRATES`].
pub fn check_no_sim_deps_in_lock_content(lock_content: &str) -> SimDepsLockReport {
    let mut packages_scanned = 0usize;
    let mut violations = Vec::new();
    let mut in_package = false;
    let mut current_name: Option<String> = None;
    let mut current_version: Option<String> = None;

    let flush_pkg = |name: &mut Option<String>,
                     version: &mut Option<String>,
                     scanned: &mut usize,
                     violations: &mut Vec<SimDepViolation>| {
        if let Some(pkg_name) = name.take() {
            *scanned += 1;
            let pkg_ver = version.take().unwrap_or_default();
            if FORBIDDEN_SIM_CRATES.contains(&pkg_name.as_str()) {
                violations.push(SimDepViolation {
                    crate_name: pkg_name,
                    version: pkg_ver,
                });
            }
        } else {
            *version = None;
        }
    };

    for raw in lock_content.lines() {
        let line = raw.trim();
        if line == "[[package]]" {
            flush_pkg(
                &mut current_name,
                &mut current_version,
                &mut packages_scanned,
                &mut violations,
            );
            in_package = true;
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            flush_pkg(
                &mut current_name,
                &mut current_version,
                &mut packages_scanned,
                &mut violations,
            );
            in_package = false;
            continue;
        }
        if !in_package {
            continue;
        }
        if let Some(v) = parse_toml_string_field(line, "name") {
            current_name = Some(v);
        } else if let Some(v) = parse_toml_string_field(line, "version") {
            current_version = Some(v);
        }
    }
    flush_pkg(
        &mut current_name,
        &mut current_version,
        &mut packages_scanned,
        &mut violations,
    );

    let error = if packages_scanned == 0 {
        Some("No [[package]] entries found in Cargo.lock".to_string())
    } else {
        None
    };

    SimDepsLockReport {
        rule: "NO_SIM_DEPS_IN_PROD_LOCK",
        passed: error.is_none() && violations.is_empty(),
        packages_scanned,
        violations,
        error,
    }
}

fn parse_toml_string_field(line: &str, key: &str) -> Option<String> {
    let rest = line.strip_prefix(key)?;
    let rest = rest.trim_start().strip_prefix('=')?;
    let val = rest.trim();
    val.strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .map(ToString::to_string)
}

/// Validates `specs/perf-baseline-v1.0.json` schema and core repository invariants.
pub fn run_baseline_check(repo_root: &Path) -> BaselineCheckReport {
    let mut errors = Vec::new();
    let spec_path = repo_root.join(PERF_BASELINE_SPEC_REL_PATH);

    // 1. Workspace crate count invariant (>= 10 workspace crates)
    let workspace_crates = match count_workspace_crates(&repo_root.join("Cargo.toml")) {
        Ok(count) => {
            if count < MIN_WORKSPACE_CRATES {
                errors.push(format!(
                    "Workspace crate count is {count}, expected at least {MIN_WORKSPACE_CRATES}"
                ));
            }
            count
        }
        Err(err) => {
            errors.push(err);
            0
        }
    };

    // 2. kernel/uwcc-rs presence invariant
    let kernel_dir = repo_root.join("kernel/uwcc-rs");
    let kernel_uwcc_rs_present = kernel_dir.is_dir();
    if !kernel_uwcc_rs_present {
        errors.push(format!(
            "Missing required kernel directory: {}",
            kernel_dir.display()
        ));
    }

    // 3. specs/perf-baseline-v1.0.json presence & schema validity
    let spec_valid = match fs::read_to_string(&spec_path) {
        Ok(raw) => match serde_json::from_str::<Value>(&raw) {
            Ok(json) => {
                let mut schema_errors = validate_perf_baseline_schema(&json);
                let ok = schema_errors.is_empty();
                errors.append(&mut schema_errors);
                ok
            }
            Err(err) => {
                errors.push(format!(
                    "Invalid JSON in {}: {err}",
                    PERF_BASELINE_SPEC_REL_PATH
                ));
                false
            }
        },
        Err(err) => {
            errors.push(format!(
                "Missing or unreadable {}: {err}",
                PERF_BASELINE_SPEC_REL_PATH
            ));
            false
        }
    };

    BaselineCheckReport {
        passed: errors.is_empty(),
        spec_path: PERF_BASELINE_SPEC_REL_PATH.to_string(),
        workspace_crates,
        kernel_uwcc_rs_present,
        spec_valid,
        errors,
    }
}

fn count_workspace_crates(cargo_toml_path: &Path) -> Result<usize, String> {
    let raw = fs::read_to_string(cargo_toml_path)
        .map_err(|e| format!("Failed reading {}: {e}", cargo_toml_path.display()))?;
    let mut in_workspace = false;
    let mut in_members = false;
    let mut members = Vec::new();

    for raw_line in raw.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_workspace = line == "[workspace]";
            in_members = false;
            continue;
        }
        if !in_workspace {
            continue;
        }
        if !in_members {
            if let Some(rest) = line.strip_prefix("members") {
                if let Some(after_eq) = rest.trim_start().strip_prefix('=') {
                    let after_eq = after_eq.trim();
                    if let Some(after_bracket) = after_eq.strip_prefix('[') {
                        in_members = true;
                        collect_quoted_strings(after_bracket, &mut members);
                        if after_bracket.contains(']') {
                            in_members = false;
                        }
                    }
                }
            }
        } else {
            collect_quoted_strings(line, &mut members);
            if line.contains(']') {
                in_members = false;
            }
        }
    }

    Ok(members.len())
}

fn collect_quoted_strings(segment: &str, out: &mut Vec<String>) {
    let mut chars = segment.chars();
    while let Some(c) = chars.next() {
        if c == ']' {
            break;
        }
        if c == '"' {
            let mut val = String::new();
            for ch in chars.by_ref() {
                if ch == '"' {
                    break;
                }
                val.push(ch);
            }
            if !val.is_empty() {
                out.push(val);
            }
        }
    }
}

/// Validates all required fields of `specs/perf-baseline-v1.0.json`.
pub fn validate_perf_baseline_schema(json: &Value) -> Vec<String> {
    let mut errors = Vec::new();
    let Some(root) = json.as_object() else {
        errors.push("Root of perf baseline JSON must be an object".to_string());
        return errors;
    };

    for field in ["schema_version", "baseline_commit"] {
        match root.get(field).and_then(Value::as_str) {
            Some(s) if !s.trim().is_empty() => {}
            _ => errors.push(format!("Missing or invalid string field `{field}`")),
        }
    }

    match root.get("metrics").and_then(Value::as_object) {
        Some(metrics) => {
            let required_metrics = [
                "idle_cpu_pct",
                "rss_kib",
                "pss_kib",
                "wakeups_per_sec",
                "dbus_read_p50_us",
                "dbus_read_p99_us",
                "dbus_write_p50_us",
                "dbus_write_p99_us",
            ];
            for key in required_metrics {
                match metrics.get(key).and_then(Value::as_f64) {
                    Some(v) if v.is_finite() && v >= 0.0 => {}
                    _ => errors.push(format!(
                        "Missing or invalid non-negative numeric field `metrics.{key}`"
                    )),
                }
            }
            if let (Some(p50), Some(p99)) = (
                metrics.get("dbus_read_p50_us").and_then(Value::as_f64),
                metrics.get("dbus_read_p99_us").and_then(Value::as_f64),
            ) {
                if p99 < p50 {
                    errors.push(
                        "Invalid latency metrics: `metrics.dbus_read_p99_us` < `metrics.dbus_read_p50_us`"
                            .to_string(),
                    );
                }
            }
            if let (Some(p50), Some(p99)) = (
                metrics.get("dbus_write_p50_us").and_then(Value::as_f64),
                metrics.get("dbus_write_p99_us").and_then(Value::as_f64),
            ) {
                if p99 < p50 {
                    errors.push(
                        "Invalid latency metrics: `metrics.dbus_write_p99_us` < `metrics.dbus_write_p50_us`"
                            .to_string(),
                    );
                }
            }
        }
        None => errors.push("Missing or invalid object field `metrics`".to_string()),
    }

    match root.get("status").and_then(|v| v.as_str()) {
        Some(
            "provisional_budget_pending_hil" | "measured_reference_v1_0" | "hil_verified_v1_0",
        ) => {}
        Some(other) => errors.push(format!("Invalid perf baseline status: {other}")),
        None => errors.push("Missing required string field: status".to_string()),
    }
    if let Some(metrics) = root.get("metrics").and_then(Value::as_object) {
        if let (Some(pss), Some(rss)) = (
            metrics.get("pss_kib").and_then(Value::as_f64),
            metrics.get("rss_kib").and_then(Value::as_f64),
        ) {
            if pss > rss {
                errors.push(
                    "Invalid memory metrics: `metrics.pss_kib` > `metrics.rss_kib`".to_string(),
                );
            }
        }
    }

    match root.get("budgets").and_then(|v| v.as_object()) {
        Some(budgets) if !budgets.is_empty() => {
            const REQUIRED_BUDGET_PAIRS: &[(&str, &str)] = &[
                ("idle_cpu_pct", "max_idle_cpu_pct"),
                ("rss_kib", "max_rss_kib"),
                ("pss_kib", "max_pss_kib"),
                ("wakeups_per_sec", "max_wakeups_per_sec"),
                ("dbus_read_p50_us", "max_dbus_read_p50_us"),
                ("dbus_read_p99_us", "max_dbus_read_p99_us"),
                ("dbus_write_p50_us", "max_dbus_write_p50_us"),
                ("dbus_write_p99_us", "max_dbus_write_p99_us"),
            ];
            let metrics_obj = root.get("metrics").and_then(Value::as_object);
            for &(metric_key, budget_key) in REQUIRED_BUDGET_PAIRS {
                match budgets.get(budget_key).and_then(Value::as_f64) {
                    Some(max_val) if max_val.is_finite() && max_val >= 0.0 => {
                        if let Some(mval) = metrics_obj
                            .and_then(|m| m.get(metric_key))
                            .and_then(Value::as_f64)
                        {
                            if mval > max_val {
                                errors.push(format!(
                                    "Metric `metrics.{metric_key}` ({mval}) exceeds `budgets.{budget_key}` ({max_val})"
                                ));
                            }
                        }
                    }
                    _ => errors.push(format!(
                        "Missing or invalid non-negative numeric field `budgets.{budget_key}`"
                    )),
                }
            }
        }
        _ => errors.push("Missing or empty required object field: budgets".to_string()),
    }
    match root.get("workspace_counts").and_then(Value::as_object) {
        Some(counts) if !counts.is_empty() => {
            match counts.get("workspace_crates").and_then(Value::as_u64) {
                Some(n) if (n as usize) >= MIN_WORKSPACE_CRATES => {}
                Some(n) => errors.push(format!(
                    "Invalid `workspace_counts.workspace_crates`: {n} < {MIN_WORKSPACE_CRATES}"
                )),
                None => errors
                    .push("Missing numeric field `workspace_counts.workspace_crates`".to_string()),
            }
        }
        _ => errors.push("Missing or empty object field `workspace_counts`".to_string()),
    }

    errors
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write_file(root: &Path, rel: &str, content: &str) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(path, content).expect("write test fixture");
    }

    fn valid_baseline_json() -> &'static str {
        r#"{
  "schema_version": "1.0.0",
  "status": "provisional_budget_pending_hil",
  "budgets": {
    "max_idle_cpu_pct": 1.0,
    "max_rss_kib": 20480,
    "max_pss_kib": 14336,
    "max_wakeups_per_sec": 2.0,
    "max_dbus_read_p50_us": 300,
    "max_dbus_read_p99_us": 1500,
    "max_dbus_write_p50_us": 750,
    "max_dbus_write_p99_us": 4000
  },
  "baseline_commit": "61c550f",
  "reference_master_plan_baseline": "9164703",
  "metrics": {
    "idle_cpu_pct": 0.25,
    "rss_kib": 14336,
    "pss_kib": 9216,
    "wakeups_per_sec": 1.0,
    "dbus_read_p50_us": 180,
    "dbus_read_p99_us": 950,
    "dbus_write_p50_us": 420,
    "dbus_write_p99_us": 2500
  },
  "workspace_counts": {
    "workspace_crates": 10,
    "rust_source_files": 274
  }
}"#
    }

    fn minimal_workspace_toml(count: usize) -> String {
        let members: Vec<String> = (0..count)
            .map(|i| format!("    \"crates/c{i}\","))
            .collect();
        format!("[workspace]\nmembers = [\n{}\n]\n", members.join("\n"))
    }

    #[test]
    fn clock_hygiene_positive_allows_real_clock_tests_and_explicit_marker() {
        let dir = TempDir::new().expect("tempdir");

        // Allowed: inside impl Clock for RealClock and RealClock::monotonic_now
        write_file(
            dir.path(),
            "crates/ucc-hardware/src/traits.rs",
            r#"
use std::time::Instant;
pub struct RealClock;
impl Clock for RealClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}
impl RealClock {
    pub fn monotonic_now(&self) -> Instant {
        std::time::Instant::now()
    }
}
#[cfg(test)]
mod tests {
    use std::time::Instant;
    #[test]
    fn uses_instant_in_test() {
        let _t = Instant::now();
    }
}
"#,
        );

        // Allowed: explicitly annotated RealClock adapter + comments/strings + cfg(test)
        write_file(
            dir.path(),
            "crates/uccd/src/orchestrator.rs",
            r#"
// Instant::now() in a comment is ignored
const DOC: &str = "Instant::now() in a string is ignored";
pub fn adapter() {
    let _t = std::time::Instant::now(); // CLOCK_HYGIENE: RealClock adapter
    // CLOCK_HYGIENE: RealClock adapter
    let _t2 = tokio::time::Instant::now();
}
#[cfg(test)]
#[allow(dead_code)]
fn test_helper() {
    let _t = Instant::now();
}
"#,
        );

        // Allowed: files inside a tests/ subdirectory are excluded
        write_file(
            dir.path(),
            "crates/ucc-core/src/tests/clock_helper.rs",
            "pub fn helper() { let _ = std::time::Instant::now(); }\n",
        );

        let report = check_clock_hygiene(dir.path());
        assert!(report.passed, "expected pass, got: {:?}", report.violations);
        assert_eq!(report.files_scanned, 2);
        assert!(report.violations.is_empty());
    }

    #[test]
    fn clock_hygiene_negative_detects_forbidden_instant_now() {
        let dir = TempDir::new().expect("tempdir");

        write_file(
            dir.path(),
            "crates/uccd/src/backend/cooling.rs",
            r#"
use std::time::Instant;
pub fn tick() -> Instant {
    Instant::now()
}
"#,
        );
        write_file(
            dir.path(),
            "crates/ucc-lighting/src/lightbar.rs",
            r#"
pub fn start() {
    let _ = tokio::time::Instant::now();
}
"#,
        );
        write_file(
            dir.path(),
            "crates/ucc-hardware/src/traits.rs",
            r#"
pub struct MockClock;
impl MockClock {
    pub fn new() {
        let _ = std::time::Instant::now();
    }
}
"#,
        );

        let report = check_clock_hygiene(dir.path());
        assert!(!report.passed);
        assert_eq!(report.violations.len(), 3);
        assert_eq!(
            report.violations[0].file,
            "crates/ucc-hardware/src/traits.rs"
        );
        assert_eq!(report.violations[0].line, 5);
        assert_eq!(
            report.violations[1].file,
            "crates/ucc-lighting/src/lightbar.rs"
        );
        assert_eq!(report.violations[1].line, 3);
        assert_eq!(
            report.violations[2].file,
            "crates/uccd/src/backend/cooling.rs"
        );
        assert_eq!(report.violations[2].line, 4);
    }

    #[test]
    fn no_sim_deps_in_prod_lock_positive() {
        let lock = r#"
version = 4

[[package]]
name = "serde"
version = "1.0.219"

[[package]]
name = "tokio"
version = "1.43.0"
"#;
        let report = check_no_sim_deps_in_lock_content(lock);
        assert!(report.passed);
        assert_eq!(report.packages_scanned, 2);
        assert!(report.violations.is_empty());
    }

    #[test]
    fn no_sim_deps_in_prod_lock_negative() {
        let lock = r#"
version = 4

[[package]]
name = "serde"
version = "1.0.219"

[[package]]
name = "proptest"
version = "1.6.0"

[[package]]
name = "ucc-sim-runtime"
version = "0.1.0"
"#;
        let report = check_no_sim_deps_in_lock_content(lock);
        assert!(!report.passed);
        assert_eq!(report.packages_scanned, 3);
        assert_eq!(report.violations.len(), 2);
        assert_eq!(report.violations[0].crate_name, "proptest");
        assert_eq!(report.violations[1].crate_name, "ucc-sim-runtime");
    }

    #[test]
    fn baseline_check_positive_and_negative_fixtures() {
        let dir = TempDir::new().expect("tempdir");
        write_file(dir.path(), "Cargo.toml", &minimal_workspace_toml(10));
        fs::create_dir_all(dir.path().join("kernel/uwcc-rs")).expect("create kernel dir");
        write_file(
            dir.path(),
            PERF_BASELINE_SPEC_REL_PATH,
            valid_baseline_json(),
        );

        let ok_report = run_baseline_check(dir.path());
        assert!(ok_report.passed, "errors: {:?}", ok_report.errors);
        assert_eq!(ok_report.workspace_crates, 10);
        assert!(ok_report.kernel_uwcc_rs_present);
        assert!(ok_report.spec_valid);

        // Negative: missing required metric + fewer than 10 crates + missing kernel dir
        let bad_dir = TempDir::new().expect("tempdir");
        write_file(bad_dir.path(), "Cargo.toml", &minimal_workspace_toml(5));
        write_file(
            bad_dir.path(),
            PERF_BASELINE_SPEC_REL_PATH,
            r#"{"schema_version": "1.0.0", "metrics": {"idle_cpu_pct": 0.2}}"#,
        );
        let bad_report = run_baseline_check(bad_dir.path());
        assert!(!bad_report.passed);
        assert_eq!(bad_report.workspace_crates, 5);
        assert!(!bad_report.kernel_uwcc_rs_present);
        assert!(!bad_report.spec_valid);
        assert!(
            bad_report.errors.len() >= 4,
            "expected multiple errors, got: {:?}",
            bad_report.errors
        );
    }

    #[test]
    fn repo_baseline_and_prod_lock_are_valid() {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let repo_root = manifest_dir
            .parent()
            .and_then(Path::parent)
            .expect("repo root");

        let baseline = run_baseline_check(repo_root);
        assert!(
            baseline.passed,
            "repo baseline-check failed: {:?}",
            baseline.errors
        );
        assert!(baseline.workspace_crates >= MIN_WORKSPACE_CRATES);
        assert!(baseline.kernel_uwcc_rs_present);
        assert!(baseline.spec_valid);

        let lock_report = check_no_sim_deps_in_prod_lock(repo_root);
        assert!(
            lock_report.passed,
            "repo Cargo.lock has forbidden sim deps: {:?}",
            lock_report.violations
        );
    }

    #[test]
    fn clock_hygiene_detects_elapsed_and_cfg_any_and_char_escapes() {
        let dir = TempDir::new().expect("tempdir");
        write_file(
            dir.path(),
            "crates/ucc-hardware/src/sample.rs",
            r#"
pub fn bad_elapsed(start: std::time::Instant) -> u64 {
    let has_bs = "a\\b".contains('\\') && "a'b".contains('\'');
    let _ = has_bs;
    start.elapsed().as_secs()
}

#[cfg(any(test, feature = "debug-timing"))]
pub fn bad_cfg_any() {
    let _ = std::time::Instant::now();
}

#[cfg(all(unix, test))]
pub fn allowed_cfg_all_test() {
    let _ = std::time::Instant::now();
}
"#,
        );
        let report = check_clock_hygiene(dir.path());
        assert!(!report.passed);
        assert_eq!(
            report.violations.len(),
            2,
            "expected .elapsed() + cfg(any(test,...)) violations, got: {:?}",
            report.violations
        );
    }

    #[test]
    fn sim_deps_lock_fails_closed_on_empty_lockfile() {
        let dir = TempDir::new().expect("tempdir");
        write_file(dir.path(), "Cargo.lock", "# empty\n");
        let report = check_no_sim_deps_in_prod_lock(dir.path());
        assert!(!report.passed);
        assert_eq!(report.packages_scanned, 0);
        assert!(report
            .error
            .as_deref()
            .unwrap_or("")
            .contains("No [[package]]"));
    }

    #[test]
    fn baseline_check_rejects_budget_exceeded_and_pss_gt_rss() {
        let bad = valid_baseline_json()
            .replace("\"pss_kib\": 9216", "\"pss_kib\": 18000")
            .replace("\"idle_cpu_pct\": 0.25", "\"idle_cpu_pct\": 2.5");
        let val: Value = serde_json::from_str(&bad).unwrap();
        let errs = validate_perf_baseline_schema(&val);
        assert!(errs.iter().any(|e| e.contains("pss_kib")));
        assert!(errs.iter().any(|e| e.contains("max_idle_cpu_pct")));
    }

    #[test]
    fn clock_hygiene_handles_nested_cfg_and_utf8_char_literals() {
        assert!(is_cfg_test_attribute("cfg(test)"));
        assert!(is_cfg_test_attribute("cfg(all(test, any(unix, windows)))"));
        assert!(is_cfg_test_attribute("cfg(any(test, all(unix, test)))"));
        assert!(!is_cfg_test_attribute(
            "cfg(all(not(all(unix, test)), unix))"
        ));
        assert!(!is_cfg_test_attribute(
            "cfg(all(unix, feature = \"a,test,b\"))"
        ));

        let dir = TempDir::new().expect("tempdir");
        write_file(
            dir.path(),
            "crates/ucc-hardware/src/utf8_sample.rs",
            r#"
pub fn f(c: char) {
    let _ = matches!(c, 'é' | '"' | '—' | '🦀');
    let _ = std::time::Instant::now();
}
"#,
        );
        let report = check_clock_hygiene(dir.path());
        assert!(!report.passed);
        assert_eq!(
            report.violations.len(),
            1,
            "UTF-8 char literal must not hide Instant::now()"
        );
    }
}
