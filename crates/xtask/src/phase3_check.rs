// SPDX-License-Identifier: GPL-3.0-or-later
//! Phase 3 (`v1.2.0`) architectural and release hygiene gates (`cargo xtask phase3-check`).
//!
//! Enforces:
//! 1. `PROD_LOCK_NO_SIM_OR_UI_DEPS` (`STAND.GRAPH`): root `Cargo.lock` contains 0 sim/stand-only crates.
//! 2. `DAEMON_CORE_FILE_LOC_LIMIT` (`M16.3`): every `.rs` file in `crates/ucc-daemon-core/src` has `<= 800` non-test LOC.
//! 3. `UCCD_FACADE_COMPLEXITY` (`M16.5`): `struct UccdFacade` has `<= 12` fields and `0` business mutexes.
//! 4. `TOOLS_WORKSPACE_HYGIENE`: every `tools/*` crate target has `#![forbid(unsafe_code)]`, `[lints] workspace = true`,
//!    workspace `disallowed_types = "deny"` + `tools/clippy.toml` `HashMap`/`HashSet`, 0 `HashMap`/`HashSet` or
//!    `allow(clippy::disallowed_types)` in `tools/**/*.rs`, and SPDX headers on all `.rs` files under `tools/`.
//! 5. `REQUIREMENTS_TRACEABILITY_PRESENT`: `docs/architecture/REQUIREMENTS_TRACEABILITY.toml` has `>= 47` valid
//!    `release = "1.2.0"` requirements with unique non-empty `id`, `component`, `acceptance_tests`, and `evidence`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::arch_check::{
    self, collect_all_rs_files, decode_toml_statements, parse_toml_string_field,
    preprocess_rust_source,
};

const MAX_DAEMON_CORE_NON_TEST_LOC: usize = 800;
const MAX_UCCD_FACADE_FIELDS: usize = 12;

/// Unified list of forbidden production `Cargo.lock` packages (shared with `arch_check`).
pub const FORBIDDEN_PROD_LOCK_PACKAGES: &[&str] = arch_check::FORBIDDEN_SIM_CRATES;

#[derive(Debug, Clone, Serialize)]
pub struct Phase3GateReport {
    pub rule: &'static str,
    pub passed: bool,
    pub items_checked: usize,
    pub violations: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Phase3CheckReport {
    pub passed: bool,
    pub prod_lock_no_sim_or_ui_deps: Phase3GateReport,
    pub daemon_core_file_loc_limit: Phase3GateReport,
    pub uccd_facade_complexity: Phase3GateReport,
    pub tools_workspace_hygiene: Phase3GateReport,
    pub requirements_traceability_present: Phase3GateReport,
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    collect_all_rs_files(dir, None, out)
}

/// Counts non-test, non-empty, non-comment lines of Rust code by reusing
/// `arch_check::preprocess_rust_source(source, true, false)`.
pub fn count_non_test_loc(source: &str) -> usize {
    let cleaned = preprocess_rust_source(source, true, false);
    cleaned
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count()
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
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

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// Extracts all local `type Alias<...> = Rhs;` definitions from preprocessed Rust source.
fn extract_local_type_aliases(cleaned: &str) -> BTreeMap<String, String> {
    let bytes = cleaned.as_bytes();
    let len = bytes.len();
    let mut aliases = BTreeMap::new();
    let mut i = 0usize;

    while i < len {
        if is_ident_start(bytes[i]) {
            let start = i;
            let Some((ident, end)) = read_ident(bytes, start) else {
                i += 1;
                continue;
            };
            let prev_is_ident = start > 0 && is_ident_continue(bytes[start - 1]);
            i = end;
            if ident != "type" || prev_is_ident {
                continue;
            }
            let p_name = skip_ws(bytes, end);
            let Some((alias_name, after_name)) = read_ident(bytes, p_name) else {
                continue;
            };
            // Scan forward to `=` at balanced `<>`/`()`/`[]` depth, aborting on `;` or `{`
            let mut j = after_name;
            let mut angle = 0usize;
            let mut paren = 0usize;
            let mut bracket = 0usize;
            let mut eq_pos = None;
            while j < len {
                let b = bytes[j];
                if b == b'-' && j + 1 < len && bytes[j + 1] == b'>' {
                    j += 2;
                    continue;
                }
                match b {
                    b'<' => angle += 1,
                    b'>' => angle = angle.saturating_sub(1),
                    b'(' => paren += 1,
                    b')' => paren = paren.saturating_sub(1),
                    b'[' => bracket += 1,
                    b']' => bracket = bracket.saturating_sub(1),
                    b'=' if angle == 0 && paren == 0 && bracket == 0 => {
                        eq_pos = Some(j);
                        break;
                    }
                    b';' | b'{' if angle == 0 && paren == 0 && bracket == 0 => break,
                    _ => {}
                }
                j += 1;
            }
            let Some(eq_idx) = eq_pos else {
                continue;
            };
            // Capture RHS up to top-level `;`
            let rhs_start = eq_idx + 1;
            let mut k = rhs_start;
            let mut r_angle = 0usize;
            let mut r_paren = 0usize;
            let mut r_bracket = 0usize;
            let mut r_brace = 0usize;
            let mut semi_pos = None;
            while k < len {
                let b = bytes[k];
                if b == b'-' && k + 1 < len && bytes[k + 1] == b'>' {
                    k += 2;
                    continue;
                }
                match b {
                    b'<' => r_angle += 1,
                    b'>' => r_angle = r_angle.saturating_sub(1),
                    b'(' => r_paren += 1,
                    b')' => r_paren = r_paren.saturating_sub(1),
                    b'[' => r_bracket += 1,
                    b']' => r_bracket = r_bracket.saturating_sub(1),
                    b'{' => r_brace += 1,
                    b'}' => r_brace = r_brace.saturating_sub(1),
                    b';' if r_angle == 0 && r_paren == 0 && r_bracket == 0 && r_brace == 0 => {
                        semi_pos = Some(k);
                        break;
                    }
                    _ => {}
                }
                k += 1;
            }
            if let Some(semi) = semi_pos {
                let rhs = cleaned[rhs_start..semi].trim().to_string();
                aliases.insert(alias_name.to_string(), rhs);
                i = semi + 1;
            }
        } else {
            i += 1;
        }
    }

    aliases
}

/// Returns true if `ty` contains `Mutex` or `RwLock` directly or via local `type` aliases.
fn type_contains_lock(
    ty: &str,
    aliases: &BTreeMap<String, String>,
    visited: &mut BTreeSet<String>,
) -> bool {
    let bytes = ty.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        if is_ident_start(bytes[i]) {
            if let Some((ident, end)) = read_ident(bytes, i) {
                if ident == "Mutex" || ident == "RwLock" {
                    return true;
                }
                if let Some(rhs) = aliases.get(ident) {
                    if visited.insert(ident.to_string())
                        && type_contains_lock(rhs, aliases, visited)
                    {
                        return true;
                    }
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }
    false
}

/// Strips leading outer attributes (`#[...]`) from a field declaration slice.
fn strip_leading_attributes(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        let bytes = s.as_bytes();
        if bytes.len() >= 2 && bytes[0] == b'#' && bytes[1] == b'[' {
            let mut depth = 1usize;
            let mut j = 2usize;
            while j < bytes.len() && depth > 0 {
                match bytes[j] {
                    b'[' => depth += 1,
                    b']' => depth -= 1,
                    _ => {}
                }
                j += 1;
            }
            s = &s[j..];
        } else {
            break;
        }
    }
    s.trim()
}

/// Splits a struct body into comma-separated top-level items at balanced `<>`/`()`/`[]`/`{}` depth.
fn split_top_level_fields(body: &str) -> Vec<&str> {
    let bytes = body.as_bytes();
    let len = bytes.len();
    let mut fields = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut angle = 0usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;

    while i < len {
        let b = bytes[i];
        if b == b'-' && i + 1 < len && bytes[i + 1] == b'>' {
            i += 2;
            continue;
        }
        match b {
            b'<' => angle += 1,
            b'>' => angle = angle.saturating_sub(1),
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b',' if angle == 0 && paren == 0 && bracket == 0 && brace == 0 => {
                fields.push(&body[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if start < len {
        fields.push(&body[start..]);
    }
    fields
}

/// Finds the first single `:` (not `::`) at balanced `<>`/`()`/`[]`/`{}` depth.
fn find_field_colon(field: &str) -> Option<usize> {
    let bytes = field.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut angle = 0usize;
    let mut brace = 0usize;

    while i < len {
        let b = bytes[i];
        if b == b'-' && i + 1 < len && bytes[i + 1] == b'>' {
            i += 2;
            continue;
        }
        match b {
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'<' => angle += 1,
            b'>' => angle = angle.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b':' if paren == 0 && bracket == 0 && angle == 0 && brace == 0 => {
                if i + 1 < len && bytes[i + 1] == b':' {
                    i += 2;
                    continue;
                }
                return Some(i);
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Parses `struct UccdFacade { ... }` fields on comment/string/`#[cfg(test)]`-stripped source
/// and flags `> 12` fields or `Mutex`/`RwLock` anywhere in field types or local `type` aliases.
pub fn check_uccd_facade_struct(rel_path: &str, source: &str) -> Option<Vec<String>> {
    let cleaned = preprocess_rust_source(source, true, true);
    let bytes = cleaned.as_bytes();
    let len = bytes.len();

    // Locate exact `struct UccdFacade` token sequence.
    let mut i = 0usize;
    let mut body_span: Option<(usize, usize)> = None;
    while i < len {
        if is_ident_start(bytes[i]) {
            let start = i;
            let Some((ident, end)) = read_ident(bytes, start) else {
                i += 1;
                continue;
            };
            let prev_is_ident = start > 0 && is_ident_continue(bytes[start - 1]);
            i = end;
            if ident != "struct" || prev_is_ident {
                continue;
            }
            let p_name = skip_ws(bytes, end);
            let Some((name, after_name)) = read_ident(bytes, p_name) else {
                continue;
            };
            if name != "UccdFacade" {
                continue;
            }
            // Advance past optional generics `<...>` and `where ...` clause to `{` at depth 0.
            let mut j = after_name;
            let mut angle = 0usize;
            let mut paren = 0usize;
            let mut bracket = 0usize;
            let mut open_brace = None;
            while j < len {
                let b = bytes[j];
                if b == b'-' && j + 1 < len && bytes[j + 1] == b'>' {
                    j += 2;
                    continue;
                }
                match b {
                    b'<' => angle += 1,
                    b'>' => angle = angle.saturating_sub(1),
                    b'(' => {
                        if angle == 0 && paren == 0 && bracket == 0 {
                            // Tuple struct `struct UccdFacade(...)`
                            break;
                        }
                        paren += 1;
                    }
                    b')' => paren = paren.saturating_sub(1),
                    b'[' => bracket += 1,
                    b']' => bracket = bracket.saturating_sub(1),
                    b'{' if angle == 0 && paren == 0 && bracket == 0 => {
                        open_brace = Some(j);
                        break;
                    }
                    b';' if angle == 0 && paren == 0 && bracket == 0 => break,
                    _ => {}
                }
                j += 1;
            }
            if let Some(open) = open_brace {
                let mut k = open + 1;
                let mut depth = 1usize;
                let mut close_brace = None;
                while k < len {
                    match bytes[k] {
                        b'{' => depth += 1,
                        b'}' => {
                            depth -= 1;
                            if depth == 0 {
                                close_brace = Some(k);
                                break;
                            }
                        }
                        _ => {}
                    }
                    k += 1;
                }
                if let Some(close) = close_brace {
                    body_span = Some((open + 1, close));
                    break;
                }
            }
        } else {
            i += 1;
        }
    }

    let (body_start, body_end) = body_span?;
    let body = &cleaned[body_start..body_end];
    let aliases = extract_local_type_aliases(&cleaned);

    let mut violations = Vec::new();
    let mut field_count = 0usize;

    for raw_field in split_top_level_fields(body) {
        let stripped = strip_leading_attributes(raw_field);
        if stripped.is_empty() {
            continue;
        }
        let Some(colon_idx) = find_field_colon(stripped) else {
            continue;
        };
        field_count += 1;
        let field_type = stripped[colon_idx + 1..].trim();
        let mut visited = BTreeSet::new();
        if type_contains_lock(field_type, &aliases, &mut visited) {
            let compact: String = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
            violations.push(format!(
                "{rel_path}: `UccdFacade` contains forbidden business lock field `{compact}`"
            ));
        }
    }

    if field_count > MAX_UCCD_FACADE_FIELDS {
        violations.push(format!(
            "{rel_path}: `UccdFacade` has {field_count} fields (max {MAX_UCCD_FACADE_FIELDS})"
        ));
    }
    Some(violations)
}

fn check_prod_lock_no_sim_or_ui_deps(repo_root: &Path) -> Phase3GateReport {
    let report = arch_check::check_no_sim_deps_in_prod_lock(repo_root);
    let mut violations = Vec::new();
    if let Some(err) = report.error {
        violations.push(err);
    }
    for v in report.violations {
        violations.push(format!(
            "Cargo.lock: forbidden sim/stand-only dependency `{}` ({}) in production graph",
            v.crate_name, v.version
        ));
    }
    Phase3GateReport {
        rule: "PROD_LOCK_NO_SIM_OR_UI_DEPS",
        passed: violations.is_empty(),
        items_checked: report.packages_scanned,
        violations,
    }
}

fn check_daemon_core_loc(repo_root: &Path) -> Phase3GateReport {
    let core_src = repo_root.join("crates/ucc-daemon-core/src");
    let mut files = Vec::new();
    let mut violations = Vec::new();
    if !core_src.is_dir() {
        violations.push("crates/ucc-daemon-core/src: directory missing".to_string());
    } else if let Err(err) = collect_rs_files(&core_src, &mut files) {
        violations.push(format!("crates/ucc-daemon-core/src: {err}"));
    } else if files.is_empty() {
        violations.push("crates/ucc-daemon-core/src: no .rs files found".to_string());
    }

    for file in &files {
        let rel = file
            .strip_prefix(repo_root)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/");
        match fs::read_to_string(file) {
            Ok(content) => {
                let loc = count_non_test_loc(&content);
                if loc > MAX_DAEMON_CORE_NON_TEST_LOC {
                    violations.push(format!(
                        "{rel}: {loc} non-test LOC exceeds M16 limit ({MAX_DAEMON_CORE_NON_TEST_LOC})"
                    ));
                }
            }
            Err(err) => violations.push(format!("{rel}: failed reading file: {err}")),
        }
    }
    Phase3GateReport {
        rule: "DAEMON_CORE_FILE_LOC_LIMIT",
        passed: violations.is_empty(),
        items_checked: files.len(),
        violations,
    }
}

fn check_uccd_facade_complexity(repo_root: &Path) -> Phase3GateReport {
    let uccd_src = repo_root.join("crates/uccd/src");
    let mut files = Vec::new();
    let mut violations = Vec::new();
    let mut checked = 0usize;

    if !uccd_src.is_dir() {
        violations.push("crates/uccd/src: directory missing".to_string());
    } else if let Err(err) = collect_rs_files(&uccd_src, &mut files) {
        violations.push(format!("crates/uccd/src: {err}"));
    }

    for file in &files {
        let rel = file
            .strip_prefix(repo_root)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/");
        match fs::read_to_string(file) {
            Ok(content) => {
                if let Some(found_violations) = check_uccd_facade_struct(&rel, &content) {
                    checked += 1;
                    violations.extend(found_violations);
                }
            }
            Err(err) => violations.push(format!("{rel}: failed reading file: {err}")),
        }
    }

    if checked == 0 && violations.is_empty() {
        violations.push(
            "crates/uccd/src: `struct UccdFacade` not found (checked 0 definitions)".to_string(),
        );
    }

    Phase3GateReport {
        rule: "UCCD_FACADE_COMPLEXITY",
        passed: violations.is_empty(),
        items_checked: checked,
        violations,
    }
}

fn has_ident_token(cleaned: &str, target: &str) -> bool {
    let bytes = cleaned.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        if is_ident_start(bytes[i]) {
            if let Some((ident, end)) = read_ident(bytes, i) {
                if ident == target {
                    return true;
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }
    false
}

/// Checks whether preprocessed (comment/string-stripped) Rust source contains
/// `#![forbid(unsafe_code)]` (tolerating internal whitespace).
fn has_forbid_unsafe_code(cleaned: &str) -> bool {
    let compact: String = cleaned.chars().filter(|c| !c.is_whitespace()).collect();
    compact.contains("#![forbid(unsafe_code)]")
}

/// Checks whether preprocessed Rust source contains `allow(... clippy::disallowed_types ...)`
/// in any attribute (`#[...]` or `#![...]`).
fn has_allow_disallowed_types(cleaned: &str) -> bool {
    let compact: String = cleaned.chars().filter(|c| !c.is_whitespace()).collect();
    let mut rest = compact.as_str();
    while let Some(idx) = rest.find("allow(") {
        let after = &rest[idx + "allow(".len()..];
        let mut depth = 1usize;
        let mut end = after.len();
        for (pos, ch) in after.char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = pos;
                        break;
                    }
                }
                _ => {}
            }
        }
        let args = &after[..end];
        if args.contains("clippy::disallowed_types") {
            return true;
        }
        rest = &after[end..];
    }
    false
}

fn check_tools_workspace_cargo_toml(tools_dir: &Path, violations: &mut Vec<String>) {
    let path = tools_dir.join("Cargo.toml");
    let content = match fs::read_to_string(&path) {
        Ok(c) => c,
        Err(err) => {
            violations.push(format!("tools/Cargo.toml: failed reading file: {err}"));
            return;
        }
    };
    let mut section = String::new();
    let mut has_deny = false;
    for (_, stmt) in decode_toml_statements(&content) {
        if stmt.starts_with('[') && stmt.ends_with(']') {
            section = stmt
                .trim_start_matches('[')
                .trim_end_matches(']')
                .trim()
                .to_string();
            continue;
        }
        if section == "workspace.lints.clippy" {
            if let Some(val) = parse_toml_string_field(&stmt, "disallowed_types") {
                if val == "deny" {
                    has_deny = true;
                }
            } else if stmt.starts_with("disallowed_types") && stmt.contains("level") {
                let compact: String = stmt.chars().filter(|c| !c.is_whitespace()).collect();
                if compact.contains("level=\"deny\"") || compact.contains("level='deny'") {
                    has_deny = true;
                }
            }
        } else if section == "workspace.lints.clippy.disallowed_types" {
            if let Some(val) = parse_toml_string_field(&stmt, "level") {
                if val == "deny" {
                    has_deny = true;
                }
            }
        }
    }
    if !has_deny {
        violations.push(
            "tools/Cargo.toml: missing `[workspace.lints.clippy]` `disallowed_types = \"deny\"`"
                .to_string(),
        );
    }
}

fn check_tools_clippy_toml(tools_dir: &Path, violations: &mut Vec<String>) {
    let path = tools_dir.join("clippy.toml");
    let content = match fs::read_to_string(&path) {
        Ok(c) => c,
        Err(err) => {
            violations.push(format!("tools/clippy.toml: failed reading file: {err}"));
            return;
        }
    };
    let joined = decode_toml_statements(&content)
        .into_iter()
        .map(|(_, s)| s)
        .collect::<Vec<_>>()
        .join(" ");
    let mut has_hashmap = false;
    let mut has_hashset = false;
    if let Some(pos) = joined.find("disallowed-types") {
        let rest = &joined[pos + "disallowed-types".len()..];
        if let Some(eq) = rest.find('=') {
            let after_eq = rest[eq + 1..].trim_start();
            if let Some(arr_body) = after_eq.strip_prefix('[') {
                if let Some(close) = arr_body.find(']') {
                    let items = parse_toml_string_array(&format!("[{}]", &arr_body[..close]));
                    for item in items {
                        if item == "std::collections::HashMap" || item == "HashMap" {
                            has_hashmap = true;
                        }
                        if item == "std::collections::HashSet" || item == "HashSet" {
                            has_hashset = true;
                        }
                    }
                }
            }
        }
    }
    if !has_hashmap || !has_hashset {
        violations.push(
            "tools/clippy.toml: `disallowed-types` must include both `std::collections::HashMap` and `std::collections::HashSet`"
                .to_string(),
        );
    }
}

fn crate_inherits_workspace_lints(manifest_content: &str) -> bool {
    let mut section = String::new();
    for (_, stmt) in decode_toml_statements(manifest_content) {
        if stmt.starts_with('[') && stmt.ends_with(']') {
            section = stmt
                .trim_start_matches('[')
                .trim_end_matches(']')
                .trim()
                .to_string();
            continue;
        }
        let compact: String = stmt.chars().filter(|c| !c.is_whitespace()).collect();
        if section == "lints" && compact == "workspace=true" {
            return true;
        }
        if section.is_empty() && compact == "lints.workspace=true" {
            return true;
        }
    }
    false
}

fn collect_crate_root_targets(cdir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    for rel in ["src/lib.rs", "src/main.rs", "build.rs"] {
        let candidate = cdir.join(rel);
        if candidate.is_file() {
            out.push(candidate);
        }
    }
    let bin_dir = cdir.join("src/bin");
    if bin_dir.is_dir() {
        let entries = fs::read_dir(&bin_dir)
            .map_err(|e| format!("read_dir {} failed: {e}", bin_dir.display()))?;
        let mut bins = Vec::new();
        for entry in entries {
            let entry =
                entry.map_err(|e| format!("dir entry error in {}: {e}", bin_dir.display()))?;
            let path = entry.path();
            if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("rs") {
                bins.push(path);
            }
        }
        bins.sort();
        out.extend(bins);
    }
    Ok(())
}

fn check_tools_workspace_hygiene(repo_root: &Path) -> Phase3GateReport {
    let tools_dir = repo_root.join("tools");
    let mut violations = Vec::new();
    let mut checked = 0usize;

    if !tools_dir.is_dir() {
        return Phase3GateReport {
            rule: "TOOLS_WORKSPACE_HYGIENE",
            passed: false,
            items_checked: 0,
            violations: vec!["tools/: directory missing".to_string()],
        };
    }

    check_tools_workspace_cargo_toml(&tools_dir, &mut violations);
    check_tools_clippy_toml(&tools_dir, &mut violations);

    let entries = match fs::read_dir(&tools_dir) {
        Ok(e) => e,
        Err(err) => {
            violations.push(format!("tools/: read_dir failed: {err}"));
            return Phase3GateReport {
                rule: "TOOLS_WORKSPACE_HYGIENE",
                passed: false,
                items_checked: 0,
                violations,
            };
        }
    };

    let mut crate_dirs: Vec<PathBuf> = Vec::new();
    for entry in entries {
        match entry {
            Ok(e) => {
                let p = e.path();
                if p.file_name().and_then(|n| n.to_str()) == Some("target") {
                    continue;
                }
                if p.is_dir() && p.join("Cargo.toml").is_file() {
                    crate_dirs.push(p);
                }
            }
            Err(err) => violations.push(format!("tools/: dir entry error: {err}")),
        }
    }
    crate_dirs.sort();
    if crate_dirs.is_empty() {
        violations.push("tools/: no workspace crates found".to_string());
    }

    for cdir in &crate_dirs {
        let manifest_path = cdir.join("Cargo.toml");
        let manifest_rel = manifest_path
            .strip_prefix(repo_root)
            .unwrap_or(&manifest_path)
            .to_string_lossy()
            .replace('\\', "/");
        match fs::read_to_string(&manifest_path) {
            Ok(cargo_toml) => {
                if !crate_inherits_workspace_lints(&cargo_toml) {
                    violations.push(format!(
                        "{manifest_rel}: missing `[lints]` `workspace = true`"
                    ));
                }
            }
            Err(err) => violations.push(format!("{manifest_rel}: failed reading file: {err}")),
        }

        let mut root_targets = Vec::new();
        if let Err(err) = collect_crate_root_targets(cdir, &mut root_targets) {
            violations.push(err);
        }
        if root_targets.is_empty() {
            let cdir_rel = cdir
                .strip_prefix(repo_root)
                .unwrap_or(cdir)
                .to_string_lossy()
                .replace('\\', "/");
            violations.push(format!(
                "{cdir_rel}: no crate root targets (`src/lib.rs`, `src/main.rs`, `src/bin/*.rs`, `build.rs`) found"
            ));
        }
        for target in root_targets {
            let rel = target
                .strip_prefix(repo_root)
                .unwrap_or(&target)
                .to_string_lossy()
                .replace('\\', "/");
            match fs::read_to_string(&target) {
                Ok(content) => {
                    let cleaned = preprocess_rust_source(&content, false, true);
                    if !has_forbid_unsafe_code(&cleaned) {
                        violations.push(format!("{rel}: missing `#![forbid(unsafe_code)]`"));
                    }
                }
                Err(err) => violations.push(format!("{rel}: failed reading file: {err}")),
            }
        }
    }

    // Scan all `.rs` files in `tools/` (excluding `target/` directories) for SPDX headers,
    // `HashMap`/`HashSet`, and `allow(clippy::disallowed_types)`.
    let mut all_tools_rs = Vec::new();
    let skip_target = tools_dir.join("target");
    if let Err(err) = collect_all_rs_files(&tools_dir, Some(&skip_target), &mut all_tools_rs) {
        violations.push(format!("tools/: {err}"));
    }
    all_tools_rs.retain(|p| {
        !p.strip_prefix(&tools_dir)
            .unwrap_or(p)
            .components()
            .any(|c| c.as_os_str() == "target")
    });
    all_tools_rs.sort();
    all_tools_rs.dedup();

    for file in all_tools_rs {
        checked += 1;
        let rel = file
            .strip_prefix(repo_root)
            .unwrap_or(&file)
            .to_string_lossy()
            .replace('\\', "/");
        match fs::read_to_string(&file) {
            Ok(content) => {
                let first = content.lines().next().unwrap_or("");
                if first != "// SPDX-License-Identifier: GPL-3.0-or-later" {
                    violations.push(format!(
                        "{rel}: line 1 must be `// SPDX-License-Identifier: GPL-3.0-or-later`"
                    ));
                }
                let cleaned = preprocess_rust_source(&content, false, true);
                if has_ident_token(&cleaned, "HashMap") || has_ident_token(&cleaned, "HashSet") {
                    violations.push(format!(
                        "{rel}: forbidden non-deterministic `HashMap`/`HashSet` usage in tools workspace"
                    ));
                }
                if has_allow_disallowed_types(&cleaned) {
                    violations.push(format!(
                        "{rel}: forbidden `allow(clippy::disallowed_types)` override in tools workspace"
                    ));
                }
            }
            Err(err) => violations.push(format!("{rel}: failed reading file: {err}")),
        }
    }

    Phase3GateReport {
        rule: "TOOLS_WORKSPACE_HYGIENE",
        passed: violations.is_empty(),
        items_checked: checked,
        violations,
    }
}

/// Extracts quoted strings from a TOML string array literal `[ "a", 'b', ... ]`.
fn parse_toml_string_array(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
        return Vec::new();
    };
    let bytes = inner.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut items = Vec::new();
    while i < len {
        match bytes[i] {
            b'"' => {
                i += 1;
                let mut val = String::new();
                while i < len {
                    if bytes[i] == b'\\' && i + 1 < len {
                        match bytes[i + 1] {
                            b'"' => val.push('"'),
                            b'\\' => val.push('\\'),
                            other => val.push(other as char),
                        }
                        i += 2;
                    } else if bytes[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        let ch = inner[i..].chars().next().unwrap_or(' ');
                        val.push(ch);
                        i += ch.len_utf8();
                    }
                }
                items.push(val);
            }
            b'\'' => {
                i += 1;
                let start = i;
                while i < len && bytes[i] != b'\'' {
                    i += 1;
                }
                items.push(inner[start..i].to_string());
                if i < len {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    items
}

/// Counts net bracket depth `[` minus `]` outside quoted strings.
fn bracket_delta_outside_strings(s: &str) -> isize {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut delta = 0isize;
    while i < len {
        match bytes[i] {
            b'"' => {
                i += 1;
                while i < len {
                    if bytes[i] == b'\\' && i + 1 < len {
                        i += 2;
                    } else if bytes[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            b'\'' => {
                i += 1;
                while i < len && bytes[i] != b'\'' {
                    i += 1;
                }
                if i < len {
                    i += 1;
                }
            }
            b'[' => {
                delta += 1;
                i += 1;
            }
            b']' => {
                delta -= 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    delta
}

#[derive(Default)]
struct TraceabilityEntry {
    line: usize,
    id: Option<String>,
    component: Option<String>,
    release: Option<String>,
    acceptance_tests: Option<Vec<String>>,
    evidence: Option<Vec<String>>,
}

fn check_requirements_traceability_content(content: &str) -> Phase3GateReport {
    let mut violations = Vec::new();
    let mut count_v12 = 0usize;
    let mut seen_ids = BTreeSet::new();

    // Combine multi-line array statements from `decode_toml_statements`.
    let raw_stmts = decode_toml_statements(content);
    let mut stmts: Vec<(usize, String)> = Vec::new();
    let mut pending_line = 0usize;
    let mut pending_buf = String::new();
    let mut open_brackets = 0isize;

    for (line_no, stmt) in raw_stmts {
        if open_brackets > 0 {
            pending_buf.push(' ');
            pending_buf.push_str(&stmt);
            open_brackets += bracket_delta_outside_strings(&stmt);
            if open_brackets <= 0 {
                stmts.push((pending_line, std::mem::take(&mut pending_buf)));
                open_brackets = 0;
            }
        } else {
            let delta = bracket_delta_outside_strings(&stmt);
            if delta > 0 && !(stmt.starts_with('[') && stmt.ends_with(']')) {
                pending_line = line_no;
                pending_buf = stmt;
                open_brackets = delta;
            } else {
                stmts.push((line_no, stmt));
            }
        }
    }
    if !pending_buf.is_empty() {
        stmts.push((pending_line, pending_buf));
    }

    let mut current: Option<TraceabilityEntry> = None;

    let mut flush_entry = |entry_opt: &mut Option<TraceabilityEntry>| {
        let Some(entry) = entry_opt.take() else {
            return;
        };
        if entry.release.as_deref() != Some("1.2.0") {
            return;
        }
        count_v12 += 1;
        let label = entry
            .id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|s| format!("requirement `{s}` (line {})", entry.line))
            .unwrap_or_else(|| format!("requirement at line {}", entry.line));

        match &entry.id {
            Some(id) if !id.trim().is_empty() => {
                if !seen_ids.insert(id.clone()) {
                    violations.push(format!(
                        "docs/architecture/REQUIREMENTS_TRACEABILITY.toml: duplicate v1.2.0 requirement id `{id}` at line {}",
                        entry.line
                    ));
                }
            }
            _ => violations.push(format!(
                "docs/architecture/REQUIREMENTS_TRACEABILITY.toml: {label} missing non-empty `id`"
            )),
        }

        match &entry.component {
            Some(c) if !c.trim().is_empty() => {}
            _ => violations.push(format!(
                "docs/architecture/REQUIREMENTS_TRACEABILITY.toml: {label} missing non-empty `component`"
            )),
        }

        match &entry.acceptance_tests {
            Some(tests)
                if !tests.is_empty() && tests.iter().all(|t| !t.trim().is_empty()) => {}
            _ => violations.push(format!(
                "docs/architecture/REQUIREMENTS_TRACEABILITY.toml: {label} missing non-empty `acceptance_tests`"
            )),
        }

        match &entry.evidence {
            Some(ev) if !ev.is_empty() && ev.iter().all(|e| !e.trim().is_empty()) => {}
            _ => violations.push(format!(
                "docs/architecture/REQUIREMENTS_TRACEABILITY.toml: {label} missing non-empty `evidence`"
            )),
        }
    };

    for (line_no, stmt) in stmts {
        if stmt == "[[requirement]]" {
            flush_entry(&mut current);
            current = Some(TraceabilityEntry {
                line: line_no,
                ..TraceabilityEntry::default()
            });
            continue;
        }
        if stmt.starts_with('[') && stmt.ends_with(']') {
            flush_entry(&mut current);
            continue;
        }
        let Some(entry) = current.as_mut() else {
            continue;
        };
        if let Some(v) = parse_toml_string_field(&stmt, "id") {
            entry.id = Some(v);
        } else if let Some(v) = parse_toml_string_field(&stmt, "component") {
            entry.component = Some(v);
        } else if let Some(v) = parse_toml_string_field(&stmt, "release") {
            entry.release = Some(v);
        } else if let Some(rest) = stmt.strip_prefix("acceptance_tests") {
            if let Some(val) = rest.trim_start().strip_prefix('=') {
                entry.acceptance_tests = Some(parse_toml_string_array(val));
            }
        } else if let Some(rest) = stmt.strip_prefix("evidence") {
            if let Some(val) = rest.trim_start().strip_prefix('=') {
                entry.evidence = Some(parse_toml_string_array(val));
            }
        }
    }
    flush_entry(&mut current);

    if count_v12 < 47 {
        violations.push(format!(
            "docs/architecture/REQUIREMENTS_TRACEABILITY.toml: expected >= 47 v1.2.0 requirements, found {count_v12}"
        ));
    }

    Phase3GateReport {
        rule: "REQUIREMENTS_TRACEABILITY_PRESENT",
        passed: violations.is_empty(),
        items_checked: count_v12,
        violations,
    }
}

fn check_requirements_traceability_present(repo_root: &Path) -> Phase3GateReport {
    let path = repo_root.join("docs/architecture/REQUIREMENTS_TRACEABILITY.toml");
    match fs::read_to_string(&path) {
        Ok(content) => check_requirements_traceability_content(&content),
        Err(err) => Phase3GateReport {
            rule: "REQUIREMENTS_TRACEABILITY_PRESENT",
            passed: false,
            items_checked: 0,
            violations: vec![format!(
                "docs/architecture/REQUIREMENTS_TRACEABILITY.toml: failed reading file: {err}"
            )],
        },
    }
}

/// Runs all 5 Phase 3 (`v1.2.0`) architectural gates.
pub fn run_phase3_check(repo_root: &Path) -> Phase3CheckReport {
    let prod_lock_no_sim_or_ui_deps = check_prod_lock_no_sim_or_ui_deps(repo_root);
    let daemon_core_file_loc_limit = check_daemon_core_loc(repo_root);
    let uccd_facade_complexity = check_uccd_facade_complexity(repo_root);
    let tools_workspace_hygiene = check_tools_workspace_hygiene(repo_root);
    let requirements_traceability_present = check_requirements_traceability_present(repo_root);
    let passed = prod_lock_no_sim_or_ui_deps.passed
        && daemon_core_file_loc_limit.passed
        && uccd_facade_complexity.passed
        && tools_workspace_hygiene.passed
        && requirements_traceability_present.passed;
    Phase3CheckReport {
        passed,
        prod_lock_no_sim_or_ui_deps,
        daemon_core_file_loc_limit,
        uccd_facade_complexity,
        tools_workspace_hygiene,
        requirements_traceability_present,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn phase3_check_passes_on_live_repo() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .expect("repo root");
        let report = run_phase3_check(root);
        assert!(
            report.passed,
            "live repo must pass phase3-check: {report:#?}"
        );
        assert!(report.tools_workspace_hygiene.items_checked >= 20);
        assert_eq!(report.uccd_facade_complexity.items_checked, 1);
    }

    #[test]
    fn uccd_facade_checker_rejects_business_mutex_aliases_and_excess_fields() {
        let bad = r#"
// struct UccdFacade { fake: u8 }
pub struct UccdFacadeHelper {
    x: std::sync::Mutex<u8>,
}

type StateLock<T> = std::sync::Arc<std::sync::Mutex<T>>;
type AliasedLock = StateLock<u32>;

pub struct UccdFacade {
    a: u8,
    b: (u8, u16),
    lock: std::sync::Mutex<u8>,
    aliased: AliasedLock,
}
"#;
        let v = check_uccd_facade_struct("facade.rs", bad).unwrap();
        assert_eq!(v.len(), 2, "expected 2 lock violations, got: {v:?}");
        assert!(v[0].contains("forbidden business lock"));
        assert!(v[1].contains("forbidden business lock"));

        let mut too_many = String::from("pub struct UccdFacade {\n");
        for i in 0..13 {
            too_many.push_str(&format!("    f{i}: u8,\n"));
        }
        too_many.push_str("}\n");
        let v2 = check_uccd_facade_struct("facade.rs", &too_many).unwrap();
        assert_eq!(v2.len(), 1);
        assert!(v2[0].contains("13 fields"));
    }

    #[test]
    fn uccd_facade_checker_handles_multiline_and_single_line_fields() {
        let ok = r#"
pub struct UccdFacade { a: u8, b: std::collections::BTreeMap<String, (u32, u64)>, c: fn(u8) -> u16 }
"#;
        let v = check_uccd_facade_struct("facade.rs", ok).unwrap();
        assert!(v.is_empty(), "expected 0 violations, got: {v:?}");
    }

    #[test]
    fn non_test_loc_strips_cfg_test_without_stopping_on_early_import() {
        let src = r##"
#[cfg(test)]
use std::collections::BTreeMap;

/* block comment */
fn a() {
    let x = 1; // inline comment
    let s = r#"
        #[cfg(test)]
        not a real cfg
    "#;
}

#[cfg(all(test, unix))]
mod extra_tests {
    fn hidden() {}
}

#[cfg(test)]
mod tests {
    fn t() {}
}
"##;
        // Lines counted: `fn a() {`, `let x = 1;`, `let s = r#"`, `#[cfg(test)]`, `not a real cfg`, `"#;`, `}`
        assert_eq!(count_non_test_loc(src), 7);

        let simple = "fn a() {\n    let x = 1;\n}\n#[cfg(test)]\nmod tests {\n    fn t() {}\n}\n";
        assert_eq!(count_non_test_loc(simple), 3);
    }

    #[test]
    fn traceability_rejects_duplicate_ids_and_missing_fields() {
        let mut toml = String::new();
        for i in 0..47 {
            let id = if i == 46 {
                "REQ-0".to_string()
            } else {
                format!("REQ-{i}")
            };
            let ev = if i == 1 { "[]" } else { "[\"doc.md\"]" };
            toml.push_str(&format!(
                "[[requirement]]\nid = \"{id}\"\ncomponent = \"core\"\nrelease = \"1.2.0\"\nacceptance_tests = [\"AC-{i}\"]\nevidence = {ev}\n\n"
            ));
        }
        let report = check_requirements_traceability_content(&toml);
        assert!(!report.passed);
        assert!(report.violations.iter().any(|v| v.contains("duplicate")));
        assert!(report.violations.iter().any(|v| v.contains("evidence")));
    }

    #[test]
    fn daemon_core_loc_and_facade_fail_closed_on_empty_or_missing_dirs() {
        let tmp = TempDir::new().unwrap();
        let loc_rep = check_daemon_core_loc(tmp.path());
        assert!(!loc_rep.passed);
        let facade_rep = check_uccd_facade_complexity(tmp.path());
        assert!(!facade_rep.passed);
    }
}
