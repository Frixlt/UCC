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

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::arch_check::{
    self, check_dir_not_symlink, check_file_not_symlink, check_path_no_symlinks,
    collect_all_rs_files, combine_multiline_toml_statements, load_workspace_inventory,
    preprocess_rust_source, run_semantic_clippy_check,
    run_semantic_clippy_check_with_preloaded_inventory, split_once_outside_quotes,
    split_toml_key_segments, WorkspaceInventory,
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
    collect_all_rs_files(dir, None, out)?;
    out.sort();
    Ok(())
}

const MAX_TOOLS_DIR_DEPTH: usize = 64;

fn collect_tools_rs_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    collect_tools_rs_files_inner(dir, dir, 0, out)
}

fn collect_tools_rs_files_inner(
    tools_root: &Path,
    dir: &Path,
    depth: usize,
    out: &mut Vec<PathBuf>,
) -> Result<(), String> {
    if depth > MAX_TOOLS_DIR_DEPTH {
        return Err(format!(
            "directory nesting exceeds maximum depth ({MAX_TOOLS_DIR_DEPTH}): {}",
            dir.display()
        ));
    }
    if !check_dir_not_symlink(dir)? {
        return Err(format!("not a directory: {}", dir.display()));
    }
    let entries = fs::read_dir(dir).map_err(|e| format!("read_dir failed: {e}"))?;
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("dir entry error: {e}"))?;
        paths.push(entry.path());
    }
    paths.sort();
    for path in paths {
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("symlink_metadata failed for {}: {e}", path.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!("symlink is forbidden: {}", path.display()));
        }
        if meta.is_dir() {
            let name = path.file_name().and_then(|n| n.to_str());
            if name == Some(".git")
                || (name == Some("target")
                    && (dir == tools_root
                        || fs::symlink_metadata(dir.join("Cargo.toml")).is_ok_and(|m| m.is_file())))
            {
                continue;
            }
            collect_tools_rs_files_inner(tools_root, &path, depth + 1, out)?;
        } else if meta.is_file() {
            if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                out.push(path);
            }
        } else {
            return Err(format!("non-regular file is forbidden: {}", path.display()));
        }
    }
    Ok(())
}

fn collect_tools_manifest_dirs(
    tools_root: &Path,
    dir: &Path,
    out: &mut Vec<PathBuf>,
) -> Result<(), String> {
    collect_tools_manifest_dirs_inner(tools_root, dir, 0, out)
}

fn collect_tools_manifest_dirs_inner(
    tools_root: &Path,
    dir: &Path,
    depth: usize,
    out: &mut Vec<PathBuf>,
) -> Result<(), String> {
    if depth > MAX_TOOLS_DIR_DEPTH {
        return Err(format!(
            "directory nesting exceeds maximum depth ({MAX_TOOLS_DIR_DEPTH}): {}",
            dir.display()
        ));
    }
    if !check_dir_not_symlink(dir)? {
        return Err(format!("not a directory: {}", dir.display()));
    }
    let entries = fs::read_dir(dir).map_err(|e| format!("read_dir failed: {e}"))?;
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("dir entry error: {e}"))?;
        paths.push(entry.path());
    }
    paths.sort();
    for path in paths {
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("symlink_metadata failed for {}: {e}", path.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!("symlink is forbidden: {}", path.display()));
        }
        if meta.is_dir() {
            let name = path.file_name().and_then(|n| n.to_str());
            if name == Some(".git")
                || (name == Some("target")
                    && (dir == tools_root
                        || fs::symlink_metadata(dir.join("Cargo.toml")).is_ok_and(|m| m.is_file())))
            {
                continue;
            }
            collect_tools_manifest_dirs_inner(tools_root, &path, depth + 1, out)?;
        } else if meta.is_file() {
            if path.file_name().and_then(|n| n.to_str()) == Some("Cargo.toml") && dir != tools_root
            {
                out.push(dir.to_path_buf());
            }
        } else {
            return Err(format!("non-regular file is forbidden: {}", path.display()));
        }
    }
    Ok(())
}

/// Counts non-test, non-empty, non-comment lines of Rust code by reusing
/// `arch_check::preprocess_rust_source(source, true, false)` (fail-closed on
/// invalid Rust syntax).
pub fn count_non_test_loc(source: &str) -> Result<usize, String> {
    let cleaned = preprocess_rust_source(source, true, false)?;
    Ok(cleaned
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count())
}

fn is_ident_start_char(c: char) -> bool {
    crate::arch_check::is_rust_ident_char(c) && !c.is_ascii_digit()
}

fn is_ident_continue_char(c: char) -> bool {
    crate::arch_check::is_rust_ident_char(c)
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}

fn is_ident_boundary_left(code: &str, pos: usize) -> bool {
    code[..pos]
        .chars()
        .next_back()
        .is_none_or(|c| !is_ident_continue_char(c))
}

fn is_ident_boundary_right(code: &str, end: usize) -> bool {
    code[end..]
        .chars()
        .next()
        .is_none_or(|c| !is_ident_continue_char(c))
}

fn read_ident(bytes: &[u8], start: usize) -> Option<(&str, usize)> {
    if start >= bytes.len() || !is_ident_start(bytes[start]) {
        return None;
    }
    let rest = std::str::from_utf8(bytes.get(start..)?).ok()?;
    let first = rest.chars().next()?;
    if !is_ident_start_char(first) {
        return None;
    }
    let mut len = first.len_utf8();
    for ch in rest[len..].chars() {
        if is_ident_continue_char(ch) {
            len += ch.len_utf8();
        } else {
            break;
        }
    }
    Some((&rest[..len], start + len))
}

fn read_rust_ident(bytes: &[u8], start: usize) -> Option<(&str, usize)> {
    let s = if start + 2 < bytes.len()
        && bytes[start] == b'r'
        && bytes[start + 1] == b'#'
        && is_ident_start(bytes[start + 2])
    {
        start + 2
    } else {
        start
    };
    read_ident(bytes, s)
}

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// Extracts `<Ident> as <Alias>` pairs from the body of a `use ...;` tree.
fn extract_use_tree_aliases(tree: &str, aliases: &mut BTreeMap<String, Vec<String>>) {
    let bytes = tree.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut prev_ident: Option<&str> = None;

    while i < len {
        if is_ident_start(bytes[i]) {
            let is_raw = i + 2 < len
                && bytes[i] == b'r'
                && bytes[i + 1] == b'#'
                && is_ident_start(bytes[i + 2]);
            if let Some((ident, end)) = read_rust_ident(bytes, i) {
                if !is_raw && ident == "as" {
                    let p_alias = skip_ws(bytes, end);
                    if let Some((alias, after_alias)) = read_rust_ident(bytes, p_alias) {
                        if let Some(orig) = prev_ident {
                            if orig != "self" && alias != "_" {
                                aliases
                                    .entry(alias.to_string())
                                    .or_default()
                                    .push(orig.to_string());
                            }
                        }
                        prev_ident = None;
                        i = after_alias;
                        continue;
                    }
                } else {
                    prev_ident = Some(ident);
                }
                i = end;
                continue;
            }
        } else if matches!(bytes[i], b',' | b'{' | b'}' | b'*') {
            prev_ident = None;
        }
        i += 1;
    }
}

/// Extracts `(param_name, default_ty)` pairs for defaulted type parameters (`T = DefaultTy`)
/// from a generic parameter list header `<...>` (ignoring lifetimes and `const` parameters).
fn extract_default_type_params(header: &str) -> Vec<(String, String)> {
    let trimmed = header.trim();
    if !trimmed.starts_with('<') {
        return Vec::new();
    }
    let open = 0usize;
    let bytes = trimmed.as_bytes();
    let mut i = open + 1;
    let mut angle = 1usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut close = None;
    while i < bytes.len() {
        if let Some(next) = skip_rust_string_or_char(bytes, i) {
            i = next;
            continue;
        }
        if bytes[i] == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'>' {
            i += 2;
            continue;
        }
        match bytes[i] {
            b'<' if paren == 0 && bracket == 0 && brace == 0 => angle += 1,
            b'>' if paren == 0 && bracket == 0 && brace == 0 => {
                angle -= 1;
                if angle == 0 {
                    close = Some(i);
                    break;
                }
            }
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }
    let Some(close_idx) = close else {
        return Vec::new();
    };

    let inner = &trimmed[open + 1..close_idx];
    let ibytes = inner.as_bytes();
    let mut raw_params = Vec::new();
    let mut start = 0usize;
    let mut j = 0usize;
    let mut p_angle = 0usize;
    let mut p_paren = 0usize;
    let mut p_bracket = 0usize;
    let mut p_brace = 0usize;
    while j < ibytes.len() {
        if let Some(next) = skip_rust_string_or_char(ibytes, j) {
            j = next;
            continue;
        }
        if ibytes[j] == b'-' && j + 1 < ibytes.len() && ibytes[j + 1] == b'>' {
            j += 2;
            continue;
        }
        match ibytes[j] {
            b'<' if p_paren == 0 && p_bracket == 0 && p_brace == 0 => p_angle += 1,
            b'>' if p_paren == 0 && p_bracket == 0 && p_brace == 0 => {
                p_angle = p_angle.saturating_sub(1);
            }
            b'(' => p_paren += 1,
            b')' => p_paren = p_paren.saturating_sub(1),
            b'[' => p_bracket += 1,
            b']' => p_bracket = p_bracket.saturating_sub(1),
            b'{' => p_brace += 1,
            b'}' => p_brace = p_brace.saturating_sub(1),
            b',' if p_angle == 0 && p_paren == 0 && p_bracket == 0 && p_brace == 0 => {
                let part = inner[start..j].trim();
                if !part.is_empty() {
                    raw_params.push(part);
                }
                start = j + 1;
            }
            _ => {}
        }
        j += 1;
    }
    let tail = inner[start..].trim();
    if !tail.is_empty() {
        raw_params.push(tail);
    }

    let mut out = Vec::new();
    for raw_param in raw_params {
        let p = strip_leading_attributes(raw_param);
        if p.starts_with('\'') {
            continue;
        }
        let Some((param_name, after_param)) = read_rust_ident(p.as_bytes(), 0) else {
            continue;
        };
        if !p.starts_with("r#") && param_name == "const" {
            continue;
        }
        let pbytes = p.as_bytes();
        let mut k = after_param;
        let mut d_angle = 0usize;
        let mut d_paren = 0usize;
        let mut d_bracket = 0usize;
        let mut d_brace = 0usize;
        while k < pbytes.len() {
            if let Some(next) = skip_rust_string_or_char(pbytes, k) {
                k = next;
                continue;
            }
            if pbytes[k] == b'-' && k + 1 < pbytes.len() && pbytes[k + 1] == b'>' {
                k += 2;
                continue;
            }
            match pbytes[k] {
                b'<' if d_paren == 0 && d_bracket == 0 && d_brace == 0 => d_angle += 1,
                b'>' if d_paren == 0 && d_bracket == 0 && d_brace == 0 => {
                    d_angle = d_angle.saturating_sub(1);
                }
                b'(' => d_paren += 1,
                b')' => d_paren = d_paren.saturating_sub(1),
                b'[' => d_bracket += 1,
                b']' => d_bracket = d_bracket.saturating_sub(1),
                b'{' => d_brace += 1,
                b'}' => d_brace = d_brace.saturating_sub(1),
                b'=' if d_angle == 0 && d_paren == 0 && d_bracket == 0 && d_brace == 0 => {
                    let default_ty = p[k + 1..].trim();
                    if !default_ty.is_empty() {
                        out.push((param_name.to_string(), default_ty.to_string()));
                    }
                    break;
                }
                _ => {}
            }
            k += 1;
        }
    }
    out
}

/// Extracts all `type Alias<...> = Rhs;` and `use ...::<Ident> as <Alias>;` definitions
/// from preprocessed Rust source into `aliases` without overwriting earlier definitions.
fn collect_type_and_use_aliases(cleaned: &str, aliases: &mut BTreeMap<String, Vec<String>>) {
    let bytes = cleaned.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        if let Some(next) = skip_rust_string_or_char(bytes, i) {
            i = next;
            continue;
        }
        if is_ident_start(bytes[i]) {
            let start = i;
            let Some((ident, end)) = read_ident(bytes, start) else {
                i += 1;
                continue;
            };
            let prev_is_ident = !is_ident_boundary_left(cleaned, start);
            i = end;
            if prev_is_ident {
                continue;
            }
            if ident == "type" {
                let p_name = skip_ws(bytes, end);
                let Some((alias_name, after_name)) = read_rust_ident(bytes, p_name) else {
                    continue;
                };
                // Scan forward to `=` at balanced `<>`/`()`/`[]`/`{}` depth, aborting on top-level `;` or `{`
                let mut j = after_name;
                let mut angle = 0usize;
                let mut paren = 0usize;
                let mut bracket = 0usize;
                let mut brace = 0usize;
                let mut eq_pos = None;
                while j < len {
                    if let Some(next) = skip_rust_string_or_char(bytes, j) {
                        j = next;
                        continue;
                    }
                    let b = bytes[j];
                    if b == b'-' && j + 1 < len && bytes[j + 1] == b'>' {
                        j += 2;
                        continue;
                    }
                    match b {
                        b'<' if paren == 0 && bracket == 0 && brace == 0 => angle += 1,
                        b'>' if paren == 0 && bracket == 0 && brace == 0 => {
                            angle = angle.saturating_sub(1);
                        }
                        b'(' => paren += 1,
                        b')' => paren = paren.saturating_sub(1),
                        b'[' => bracket += 1,
                        b']' => bracket = bracket.saturating_sub(1),
                        b'{' if angle == 0 && paren == 0 && bracket == 0 && brace == 0 => break,
                        b'{' => brace += 1,
                        b'}' => brace = brace.saturating_sub(1),
                        b'=' if angle == 0 && paren == 0 && bracket == 0 && brace == 0 => {
                            eq_pos = Some(j);
                            break;
                        }
                        b';' if angle == 0 && paren == 0 && bracket == 0 && brace == 0 => break,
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
                    if let Some(next) = skip_rust_string_or_char(bytes, k) {
                        k = next;
                        continue;
                    }
                    let b = bytes[k];
                    if b == b'-' && k + 1 < len && bytes[k + 1] == b'>' {
                        k += 2;
                        continue;
                    }
                    match b {
                        b'<' if r_paren == 0 && r_bracket == 0 && r_brace == 0 => r_angle += 1,
                        b'>' if r_paren == 0 && r_bracket == 0 && r_brace == 0 => {
                            r_angle = r_angle.saturating_sub(1);
                        }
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
                    let entry = aliases.entry(alias_name.to_string()).or_default();
                    entry.push(rhs);
                    for (_, default_ty) in extract_default_type_params(&cleaned[after_name..eq_idx])
                    {
                        entry.push(default_ty);
                    }
                    i = semi + 1;
                }
            } else if ident == "struct" {
                let p_name = skip_ws(bytes, end);
                let Some((struct_name, after_name)) = read_rust_ident(bytes, p_name) else {
                    continue;
                };
                if struct_name == "UccdFacade" {
                    continue;
                }
                let mut j = skip_ws(bytes, after_name);
                let generics_start = j;
                let mut generics_end = j;
                if j < len && bytes[j] == b'<' {
                    let mut angle = 0usize;
                    let mut g_paren = 0usize;
                    let mut g_bracket = 0usize;
                    let mut g_brace = 0usize;
                    while j < len {
                        if let Some(next) = skip_rust_string_or_char(bytes, j) {
                            j = next;
                            continue;
                        }
                        let b = bytes[j];
                        if b == b'-' && j + 1 < len && bytes[j + 1] == b'>' {
                            j += 2;
                            continue;
                        }
                        match b {
                            b'<' if g_paren == 0 && g_bracket == 0 && g_brace == 0 => angle += 1,
                            b'>' if g_paren == 0 && g_bracket == 0 && g_brace == 0 => {
                                angle = angle.saturating_sub(1);
                                if angle == 0 {
                                    j += 1;
                                    generics_end = j;
                                    break;
                                }
                            }
                            b'(' => g_paren += 1,
                            b')' => g_paren = g_paren.saturating_sub(1),
                            b'[' => g_bracket += 1,
                            b']' => g_bracket = g_bracket.saturating_sub(1),
                            b'{' => g_brace += 1,
                            b'}' => g_brace = g_brace.saturating_sub(1),
                            b';' if angle == 0
                                && g_paren == 0
                                && g_bracket == 0
                                && g_brace == 0 =>
                            {
                                break;
                            }
                            _ => {}
                        }
                        j += 1;
                    }
                    j = skip_ws(bytes, j);
                }
                if j < len && bytes[j] == b'(' {
                    let open_p = j;
                    let mut pd = 0usize;
                    let mut close_p = None;
                    let mut k = open_p;
                    while k < len {
                        if let Some(next) = skip_rust_string_or_char(bytes, k) {
                            k = next;
                            continue;
                        }
                        match bytes[k] {
                            b'(' => pd += 1,
                            b')' => {
                                pd = pd.saturating_sub(1);
                                if pd == 0 {
                                    close_p = Some(k);
                                    break;
                                }
                            }
                            _ => {}
                        }
                        k += 1;
                    }
                    if let Some(cp) = close_p {
                        let inner = cleaned[open_p + 1..cp].trim();
                        let fields: Vec<&str> = split_top_level_fields(inner)
                            .into_iter()
                            .map(|f| strip_leading_visibility(strip_leading_attributes(f)))
                            .filter(|f| !f.is_empty())
                            .collect();
                        if fields.len() == 1 {
                            let entry = aliases.entry(struct_name.to_string()).or_default();
                            entry.push(fields[0].to_string());
                            if generics_end > generics_start {
                                for (_, default_ty) in extract_default_type_params(
                                    &cleaned[generics_start..generics_end],
                                ) {
                                    entry.push(default_ty);
                                }
                            }
                        }
                        i = cp + 1;
                    }
                }
            } else if ident == "use" {
                let p_tree = skip_ws(bytes, end);
                if p_tree >= len || bytes[p_tree] == b'<' {
                    continue;
                }
                let mut j = p_tree;
                let mut brace = 0usize;
                let mut semi_pos = None;
                while j < len {
                    if let Some(next) = skip_rust_string_or_char(bytes, j) {
                        j = next;
                        continue;
                    }
                    match bytes[j] {
                        b'{' => brace += 1,
                        b'}' => {
                            if brace == 0 {
                                break;
                            }
                            brace -= 1;
                        }
                        b';' if brace == 0 => {
                            semi_pos = Some(j);
                            break;
                        }
                        b'(' | b'=' if brace == 0 => break,
                        _ => {}
                    }
                    j += 1;
                }
                if let Some(semi) = semi_pos {
                    extract_use_tree_aliases(&cleaned[p_tree..semi], aliases);
                    i = semi + 1;
                }
            }
        } else {
            i += 1;
        }
    }
}

/// Returns true if `ty` contains `Mutex` or `RwLock` directly or via any recorded
/// `type` or `use ... as` alias (checking all definitions so later same-named aliases
/// cannot shadow earlier lock definitions).
fn type_contains_lock(
    ty: &str,
    aliases: &BTreeMap<String, Vec<String>>,
    visited: &mut BTreeSet<String>,
) -> bool {
    let bytes = ty.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        if is_ident_start(bytes[i]) {
            if let Some((ident, end)) = read_rust_ident(bytes, i) {
                if ident == "Mutex" || ident == "RwLock" {
                    return true;
                }
                if let Some(defs) = aliases.get(ident) {
                    if visited.insert(ident.to_string()) {
                        for rhs in defs {
                            if type_contains_lock(rhs, aliases, visited) {
                                return true;
                            }
                        }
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

/// Strips leading outer attributes (`#[...]` / `# [...]`) from a field declaration slice.
fn strip_leading_attributes(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        let bytes = s.as_bytes();
        if bytes.first() == Some(&b'#') {
            let mut j = 1usize;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'[' {
                let mut depth = 1usize;
                j += 1;
                while j < bytes.len() && depth > 0 {
                    if let Some(next) = skip_rust_string_or_char(bytes, j) {
                        j = next;
                        continue;
                    }
                    match bytes[j] {
                        b'[' => depth += 1,
                        b']' => depth -= 1,
                        _ => {}
                    }
                    j += 1;
                }
                s = &s[j..];
                continue;
            }
        }
        break;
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
    let mut angle_stack: Vec<usize> = Vec::new();
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;

    while i < len {
        if let Some(next) = skip_rust_string_or_char(bytes, i) {
            i = next;
            continue;
        }
        let b = bytes[i];
        if b == b'-' && i + 1 < len && bytes[i + 1] == b'>' {
            i += 2;
            continue;
        }
        match b {
            b'<' if brace == 0 => angle += 1,
            b'>' if brace == 0 => angle = angle.saturating_sub(1),
            b'(' => {
                angle_stack.push(angle);
                angle = 0;
                paren += 1;
            }
            b')' => {
                angle = angle_stack.pop().unwrap_or(0);
                paren = paren.saturating_sub(1);
            }
            b'[' => {
                angle_stack.push(angle);
                angle = 0;
                bracket += 1;
            }
            b']' => {
                angle = angle_stack.pop().unwrap_or(0);
                bracket = bracket.saturating_sub(1);
            }
            b'{' => {
                angle_stack.push(angle);
                angle = 0;
                brace += 1;
            }
            b'}' => {
                angle = angle_stack.pop().unwrap_or(0);
                brace = brace.saturating_sub(1);
            }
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
    let mut angle_stack: Vec<usize> = Vec::new();
    let mut brace = 0usize;

    while i < len {
        if let Some(next) = skip_rust_string_or_char(bytes, i) {
            i = next;
            continue;
        }
        let b = bytes[i];
        if b == b'-' && i + 1 < len && bytes[i + 1] == b'>' {
            i += 2;
            continue;
        }
        match b {
            b'(' => {
                angle_stack.push(angle);
                angle = 0;
                paren += 1;
            }
            b')' => {
                angle = angle_stack.pop().unwrap_or(0);
                paren = paren.saturating_sub(1);
            }
            b'[' => {
                angle_stack.push(angle);
                angle = 0;
                bracket += 1;
            }
            b']' => {
                angle = angle_stack.pop().unwrap_or(0);
                bracket = bracket.saturating_sub(1);
            }
            b'<' if brace == 0 => angle += 1,
            b'>' if brace == 0 => angle = angle.saturating_sub(1),
            b'{' => {
                angle_stack.push(angle);
                angle = 0;
                brace += 1;
            }
            b'}' => {
                angle = angle_stack.pop().unwrap_or(0);
                brace = brace.saturating_sub(1);
            }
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

/// Strips a leading `pub` or `pub(...)` visibility modifier from a tuple-struct field slice.
fn strip_leading_visibility(s: &str) -> &str {
    let s = s.trim_start();
    let Some(after_pub) = s.strip_prefix("pub") else {
        return s;
    };
    if after_pub.chars().next().is_some_and(is_ident_continue_char) {
        return s;
    }
    let rest = after_pub.trim_start();
    if let Some(after_open) = rest.strip_prefix('(') {
        let mut depth = 1usize;
        for (idx, b) in after_open.bytes().enumerate() {
            match b {
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return after_open[idx + 1..].trim_start();
                    }
                }
                _ => {}
            }
        }
    }
    rest
}

fn check_uccd_facade_struct_with_aliases(
    rel_path: &str,
    cleaned: &str,
    aliases: &BTreeMap<String, Vec<String>>,
) -> Option<(usize, Vec<String>)> {
    let bytes = cleaned.as_bytes();
    let len = bytes.len();

    // Locate ALL `struct UccdFacade { ... }` and `struct UccdFacade(...)` definitions (no early break).
    let mut i = 0usize;
    let mut body_spans: Vec<(usize, usize, usize, bool)> = Vec::new();
    while i < len {
        if let Some(next) = skip_rust_string_or_char(bytes, i) {
            i = next;
            continue;
        }
        if is_ident_start(bytes[i]) {
            let start = i;
            let Some((ident, end)) = read_ident(bytes, start) else {
                i += 1;
                continue;
            };
            let prev_is_ident = !is_ident_boundary_left(cleaned, start);
            i = end;
            if ident != "struct" || prev_is_ident {
                continue;
            }
            let p_name = skip_ws(bytes, end);
            let Some((name, after_name)) = read_rust_ident(bytes, p_name) else {
                continue;
            };
            if name != "UccdFacade" {
                continue;
            }
            // Advance past optional generics `<...>` and `where ...` clause to `{` or tuple `(` at depth 0.
            let mut j = after_name;
            let mut angle = 0usize;
            let mut paren = 0usize;
            let mut bracket = 0usize;
            let mut brace = 0usize;
            let mut in_where = false;
            let mut open_brace = None;
            let mut open_tuple_paren = None;
            while j < len {
                if let Some(next) = skip_rust_string_or_char(bytes, j) {
                    j = next;
                    continue;
                }
                let b = bytes[j];
                if b == b'-' && j + 1 < len && bytes[j + 1] == b'>' {
                    j += 2;
                    continue;
                }
                if angle == 0 && paren == 0 && bracket == 0 && brace == 0 && is_ident_start(b) {
                    if let Some((kw, kw_end)) = read_ident(bytes, j) {
                        let kw_prev_is_ident = !is_ident_boundary_left(cleaned, j);
                        if !kw_prev_is_ident && kw == "where" {
                            in_where = true;
                        }
                        j = kw_end;
                        continue;
                    }
                }
                match b {
                    b'<' if paren == 0 && bracket == 0 && brace == 0 => angle += 1,
                    b'>' if paren == 0 && bracket == 0 && brace == 0 => {
                        angle = angle.saturating_sub(1);
                    }
                    b'(' => {
                        if !in_where && angle == 0 && paren == 0 && bracket == 0 && brace == 0 {
                            // Tuple struct `struct UccdFacade(...)`
                            open_tuple_paren = Some(j);
                            break;
                        }
                        paren += 1;
                    }
                    b')' => paren = paren.saturating_sub(1),
                    b'[' => bracket += 1,
                    b']' => bracket = bracket.saturating_sub(1),
                    b'{' => {
                        if angle == 0 && paren == 0 && bracket == 0 && brace == 0 {
                            open_brace = Some(j);
                            break;
                        }
                        brace += 1;
                    }
                    b'}' => brace = brace.saturating_sub(1),
                    b';' if angle == 0 && paren == 0 && bracket == 0 && brace == 0 => break,
                    _ => {}
                }
                j += 1;
            }
            if let Some(open) = open_brace {
                let mut k = open + 1;
                let mut depth = 1usize;
                let mut close_brace = None;
                while k < len {
                    if let Some(next) = skip_rust_string_or_char(bytes, k) {
                        k = next;
                        continue;
                    }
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
                    body_spans.push((after_name, open + 1, close, false));
                    i = close + 1;
                }
            } else if let Some(open) = open_tuple_paren {
                let mut k = open + 1;
                let mut depth = 1usize;
                let mut close_paren = None;
                while k < len {
                    if let Some(next) = skip_rust_string_or_char(bytes, k) {
                        k = next;
                        continue;
                    }
                    match bytes[k] {
                        b'(' => depth += 1,
                        b')' => {
                            depth -= 1;
                            if depth == 0 {
                                close_paren = Some(k);
                                break;
                            }
                        }
                        _ => {}
                    }
                    k += 1;
                }
                if let Some(close) = close_paren {
                    body_spans.push((after_name, open + 1, close, true));
                    i = close + 1;
                }
            }
        } else {
            i += 1;
        }
    }

    if body_spans.is_empty() {
        return None;
    }

    let mut violations = Vec::new();
    for (header_start, body_start, body_end, is_tuple) in &body_spans {
        let header = &cleaned[*header_start..(*body_start - 1)];
        let default_params = extract_default_type_params(header);
        let mut local_aliases_owned: Option<BTreeMap<String, Vec<String>>> = None;
        if !default_params.is_empty() {
            let mut merged = aliases.clone();
            for (param_name, default_ty) in default_params {
                merged.entry(param_name).or_default().push(default_ty);
            }
            local_aliases_owned = Some(merged);
        }
        let effective_aliases = local_aliases_owned.as_ref().unwrap_or(aliases);

        let body = &cleaned[*body_start..*body_end];
        let mut field_count = 0usize;

        for raw_field in split_top_level_fields(body) {
            let stripped = strip_leading_attributes(raw_field);
            if stripped.is_empty() {
                continue;
            }
            let field_type = if *is_tuple {
                strip_leading_visibility(stripped)
            } else {
                let Some(colon_idx) = find_field_colon(stripped) else {
                    continue;
                };
                stripped[colon_idx + 1..].trim()
            };
            if field_type.is_empty() {
                continue;
            }
            field_count += 1;
            let mut visited = BTreeSet::new();
            if type_contains_lock(field_type, effective_aliases, &mut visited) {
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
    }

    Some((body_spans.len(), violations))
}

/// Parses all `struct UccdFacade { ... }` definitions on comment/string/`#[cfg(test)]`-stripped
/// source and flags `> 12` fields or `Mutex`/`RwLock` anywhere in field types or local
/// `type`/`use ... as` aliases.
pub fn check_uccd_facade_struct(rel_path: &str, source: &str) -> Option<Vec<String>> {
    let cleaned = match preprocess_rust_source(source, true, true) {
        Ok(cleaned) => cleaned,
        Err(err) => {
            return Some(vec![format!(
                "{rel_path}: failed parsing Rust source: {err}"
            )]);
        }
    };
    let mut aliases = BTreeMap::new();
    collect_type_and_use_aliases(&cleaned, &mut aliases);
    check_uccd_facade_struct_with_aliases(rel_path, &cleaned, &aliases).map(|(_, v)| v)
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
    match check_path_no_symlinks(repo_root, "crates/ucc-daemon-core/src") {
        Ok(Some(meta)) if meta.is_dir() => {
            if let Err(err) = collect_rs_files(&core_src, &mut files) {
                violations.push(format!("crates/ucc-daemon-core/src: {err}"));
            } else if files.is_empty() {
                violations.push("crates/ucc-daemon-core/src: no .rs files found".to_string());
            }
        }
        Ok(_) => {
            violations.push("crates/ucc-daemon-core/src: directory missing".to_string());
        }
        Err(err) => {
            violations.push(format!("crates/ucc-daemon-core/src: {err}"));
        }
    }

    for file in &files {
        let rel = file
            .strip_prefix(repo_root)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/");
        match crate::read_regular_to_string_nofollow(file) {
            Ok(content) => match count_non_test_loc(&content) {
                Ok(loc) => {
                    if loc > MAX_DAEMON_CORE_NON_TEST_LOC {
                        violations.push(format!(
                            "{rel}: {loc} non-test LOC exceeds M16 limit ({MAX_DAEMON_CORE_NON_TEST_LOC})"
                        ));
                    }
                }
                Err(err) => violations.push(format!("{rel}: failed parsing Rust source: {err}")),
            },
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

    match check_path_no_symlinks(repo_root, "crates/uccd/src") {
        Ok(Some(meta)) if meta.is_dir() => {
            if let Err(err) = collect_rs_files(&uccd_src, &mut files) {
                violations.push(format!("crates/uccd/src: {err}"));
            }
        }
        Ok(_) => {
            violations.push("crates/uccd/src: directory missing".to_string());
        }
        Err(err) => {
            violations.push(format!("crates/uccd/src: {err}"));
        }
    }

    let mut cleaned_files: Vec<(String, String)> = Vec::new();
    let mut uccd_aliases: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut uccd_sources: Vec<String> = Vec::new();

    for file in &files {
        let rel = file
            .strip_prefix(repo_root)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/");
        match crate::read_regular_to_string_nofollow(file) {
            Ok(content) => match preprocess_rust_source(&content, true, true) {
                Ok(cleaned) => {
                    collect_type_and_use_aliases(&cleaned, &mut uccd_aliases);
                    if cleaned.contains("UccdFacade") {
                        cleaned_files.push((rel, cleaned.clone()));
                    }
                    uccd_sources.push(cleaned);
                }
                Err(err) => violations.push(format!("{rel}: failed parsing Rust source: {err}")),
            },
            Err(err) => violations.push(format!("{rel}: failed reading file: {err}")),
        }
    }

    // Collect cross-crate `type`/`use` aliases per sibling workspace crate
    // (`crates/*/src` excluding `uccd` and `xtask`), and only merge aliases from
    // sibling crates actually referenced by `crates/uccd/src` to avoid false
    // positives on common type names in unrelated crates.
    let mut dep_aliases_by_crate: BTreeMap<String, BTreeMap<String, Vec<String>>> = BTreeMap::new();
    let mut dep_sources_by_crate: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut sibling_crate_names: Vec<String> = Vec::new();
    let crates_dir = repo_root.join("crates");
    match check_path_no_symlinks(repo_root, "crates") {
        Ok(Some(meta)) if meta.is_dir() => match fs::read_dir(&crates_dir) {
            Ok(entries) => {
                for entry in entries {
                    match entry {
                        Ok(entry) => match entry.file_name().into_string() {
                            Ok(name) => {
                                if name != "uccd" && name != "xtask" {
                                    sibling_crate_names.push(name);
                                }
                            }
                            Err(raw) => violations.push(format!(
                                "crates: non-UTF-8 directory entry is forbidden: {}",
                                raw.to_string_lossy()
                            )),
                        },
                        Err(err) => violations.push(format!("crates: dir entry error: {err}")),
                    }
                }
                sibling_crate_names.sort();
                for name in &sibling_crate_names {
                    let dep_rel = format!("crates/{name}/src");
                    let dep_src = repo_root.join(&dep_rel);
                    match check_path_no_symlinks(repo_root, &dep_rel) {
                        Ok(Some(m)) if m.is_dir() => {
                            let mut dep_files = Vec::new();
                            match collect_rs_files(&dep_src, &mut dep_files) {
                                Ok(()) => {
                                    let crate_ident = name.replace('-', "_");
                                    let entry = dep_aliases_by_crate
                                        .entry(crate_ident.clone())
                                        .or_default();
                                    let src_entry =
                                        dep_sources_by_crate.entry(crate_ident).or_default();
                                    for file in &dep_files {
                                        let rel = file
                                            .strip_prefix(repo_root)
                                            .unwrap_or(file)
                                            .to_string_lossy()
                                            .replace('\\', "/");
                                        match crate::read_regular_to_string_nofollow(file) {
                                            Ok(content) => {
                                                match preprocess_rust_source(&content, true, true) {
                                                    Ok(cleaned) => {
                                                        collect_type_and_use_aliases(
                                                            &cleaned, entry,
                                                        );
                                                        src_entry.push(cleaned);
                                                    }
                                                    Err(err) => violations.push(format!(
                                                        "{rel}: failed parsing Rust source: {err}"
                                                    )),
                                                }
                                            }
                                            Err(err) => violations
                                                .push(format!("{rel}: failed reading file: {err}")),
                                        }
                                    }
                                }
                                Err(err) => violations.push(format!("{dep_rel}: {err}")),
                            }
                        }
                        Ok(_) => {}
                        Err(err) => violations.push(format!("{dep_rel}: {err}")),
                    }
                }
            }
            Err(err) => violations.push(format!("crates: read_dir failed: {err}")),
        },
        Ok(_) => {}
        Err(err) => violations.push(format!("crates: {err}")),
    }

    // Build all valid Rust crate identifiers per sibling crate directory:
    // directory name, `[package] name`, `[lib] name`, and renamed dependency aliases
    // (`alias = { package = "...", ... }`, `[dependencies.alias]`, `[target.<cfg>.dependencies.alias]`,
    // dotted keys `alias.package = "..."`, multiline tables, and `[workspace.dependencies]` inheritance)
    // declared in root `Cargo.toml`, `crates/uccd/Cargo.toml`, or sibling manifests.
    let mut crate_ident_aliases: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut pkg_to_dir_ident: BTreeMap<String, String> = BTreeMap::new();
    let mut manifest_contents: Vec<String> = Vec::new();
    let mut root_manifest_content: Option<String> = None;

    match check_path_no_symlinks(repo_root, "Cargo.toml") {
        Ok(Some(m)) if m.is_file() => {
            match crate::read_regular_to_string_nofollow(&repo_root.join("Cargo.toml")) {
                Ok(c) => root_manifest_content = Some(c),
                Err(err) => violations.push(format!("Cargo.toml: {err}")),
            }
        }
        Ok(_) => {}
        Err(err) => violations.push(format!("Cargo.toml: {err}")),
    }

    match check_path_no_symlinks(repo_root, "crates/uccd/Cargo.toml") {
        Ok(Some(m)) if m.is_file() => {
            match crate::read_regular_to_string_nofollow(&repo_root.join("crates/uccd/Cargo.toml"))
            {
                Ok(c) => manifest_contents.push(c),
                Err(err) => violations.push(format!("crates/uccd/Cargo.toml: {err}")),
            }
        }
        Ok(_) => {}
        Err(err) => violations.push(format!("crates/uccd/Cargo.toml: {err}")),
    }

    for crate_ident in dep_aliases_by_crate.keys() {
        let set = crate_ident_aliases.entry(crate_ident.clone()).or_default();
        set.insert(crate_ident.clone());
        pkg_to_dir_ident.insert(crate_ident.clone(), crate_ident.clone());
    }
    for name in &sibling_crate_names {
        let dir_ident = name.replace('-', "_");
        if !dep_aliases_by_crate.contains_key(&dir_ident) {
            continue;
        }
        let manifest_rel = format!("crates/{name}/Cargo.toml");
        match check_path_no_symlinks(repo_root, &manifest_rel) {
            Ok(Some(m)) if m.is_file() => {
                match crate::read_regular_to_string_nofollow(&repo_root.join(&manifest_rel)) {
                    Ok(content) => {
                        for (path, val) in parse_toml_leaf_entries(&content) {
                            if path.len() == 2
                                && matches!(path[0].as_str(), "package" | "lib")
                                && path[1] == "name"
                            {
                                if let Some(s) = parse_toml_string_literal(val.trim()) {
                                    let norm = s.replace('-', "_");
                                    if !norm.is_empty() {
                                        crate_ident_aliases
                                            .entry(dir_ident.clone())
                                            .or_default()
                                            .insert(norm.clone());
                                        if path[0] == "package" {
                                            pkg_to_dir_ident.insert(norm, dir_ident.clone());
                                        }
                                    }
                                }
                            }
                        }
                        manifest_contents.push(content);
                    }
                    Err(err) => violations.push(format!("{manifest_rel}: {err}")),
                }
            }
            Ok(_) => {}
            Err(err) => violations.push(format!("{manifest_rel}: {err}")),
        }
    }

    // Collect `[workspace.dependencies]` package renames from root `Cargo.toml`.
    let mut ws_dep_pkg_map: BTreeMap<String, String> = BTreeMap::new();
    if let Some(root_toml) = &root_manifest_content {
        for (path, val) in parse_toml_leaf_entries(root_toml) {
            if path.len() == 4
                && path[0] == "workspace"
                && path[1] == "dependencies"
                && path[3] == "package"
            {
                if let Some(pkg) = parse_toml_string_literal(val.trim()) {
                    let ws_alias = path[2].replace('-', "_");
                    let pkg_ident = pkg.replace('-', "_");
                    if !ws_alias.is_empty() && !pkg_ident.is_empty() {
                        ws_dep_pkg_map.insert(ws_alias.clone(), pkg_ident.clone());
                        if let Some(dir_ident) = pkg_to_dir_ident.get(&pkg_ident) {
                            crate_ident_aliases
                                .entry(dir_ident.clone())
                                .or_default()
                                .insert(ws_alias);
                        }
                    }
                }
            }
        }
    }

    let is_dep_section = |s: &str| {
        matches!(
            s,
            "dependencies" | "dev-dependencies" | "build-dependencies"
        )
    };
    for content in &manifest_contents {
        for (path, val) in parse_toml_leaf_entries(content) {
            // Match `[<dep-section>, <alias>, <field>]` or `["target", <cfg>, <dep-section>, <alias>, <field>]`.
            let dep_triplet: Option<(&str, &str)> = if path.len() == 3 && is_dep_section(&path[0]) {
                Some((path[1].as_str(), path[2].as_str()))
            } else if path.len() == 5 && path[0] == "target" && is_dep_section(&path[2]) {
                Some((path[3].as_str(), path[4].as_str()))
            } else {
                None
            };
            let Some((raw_alias, field)) = dep_triplet else {
                continue;
            };
            let alias = raw_alias.replace('-', "_");
            if alias.is_empty() {
                continue;
            }
            if field == "package" {
                if let Some(pkg) = parse_toml_string_literal(val.trim()) {
                    let pkg_ident = pkg.replace('-', "_");
                    if let Some(dir_ident) = pkg_to_dir_ident.get(&pkg_ident) {
                        crate_ident_aliases
                            .entry(dir_ident.clone())
                            .or_default()
                            .insert(alias);
                    }
                }
            } else if field == "workspace" && val.trim() == "true" {
                if let Some(pkg_ident) = ws_dep_pkg_map.get(&alias) {
                    if let Some(dir_ident) = pkg_to_dir_ident.get(pkg_ident) {
                        crate_ident_aliases
                            .entry(dir_ident.clone())
                            .or_default()
                            .insert(alias);
                    }
                }
            }
        }
    }

    let crate_mentioned_in_src = |src: &str, crate_ident: &str| -> bool {
        crate_ident_aliases
            .get(crate_ident)
            .map(|aliases| {
                aliases
                    .iter()
                    .any(|id| count_ident_occurrences(src, id.as_str()) > 0)
            })
            .unwrap_or_else(|| count_ident_occurrences(src, crate_ident) > 0)
    };

    let mut initial_referenced_crates: BTreeSet<String> = dep_aliases_by_crate
        .keys()
        .filter(|crate_ident| {
            uccd_sources
                .iter()
                .any(|src| crate_mentioned_in_src(src, crate_ident.as_str()))
        })
        .cloned()
        .collect();
    // Propagate transitive sibling-crate references (e.g. `uccd -> crate_a -> crate_b`).
    loop {
        let mut added = false;
        let snapshot: Vec<String> = initial_referenced_crates.iter().cloned().collect();
        for ref_crate in &snapshot {
            if let Some(ref_srcs) = dep_sources_by_crate.get(ref_crate) {
                for candidate in dep_aliases_by_crate.keys() {
                    if !initial_referenced_crates.contains(candidate)
                        && ref_srcs
                            .iter()
                            .any(|src| crate_mentioned_in_src(src, candidate.as_str()))
                    {
                        initial_referenced_crates.insert(candidate.clone());
                        added = true;
                    }
                }
            }
        }
        if !added {
            break;
        }
    }

    for (rel, cleaned) in &cleaned_files {
        let mut effective_aliases = uccd_aliases.clone();
        let mut referenced_crates = initial_referenced_crates.clone();
        let mut merged_keys: BTreeSet<(String, String)> = BTreeSet::new();
        loop {
            let mut changed = false;
            for (crate_ident, dep_map) in &dep_aliases_by_crate {
                let is_ref = referenced_crates.contains(crate_ident.as_str())
                    || effective_aliases
                        .values()
                        .flatten()
                        .any(|rhs| crate_mentioned_in_src(rhs, crate_ident.as_str()));
                if !is_ref {
                    continue;
                }
                if referenced_crates.insert(crate_ident.clone()) {
                    changed = true;
                }
                for (k, vals) in dep_map {
                    let key_pair = (crate_ident.clone(), k.clone());
                    if merged_keys.contains(&key_pair) {
                        continue;
                    }
                    // Merge cross-crate alias if imported/mentioned in the facade file
                    // or referenced by any already-merged alias (multi-hop transitive re-export).
                    let mentioned = count_ident_occurrences(cleaned, k.as_str()) > 0
                        || effective_aliases
                            .values()
                            .flatten()
                            .any(|rhs| count_ident_occurrences(rhs, k.as_str()) > 0);
                    if mentioned {
                        merged_keys.insert(key_pair);
                        let entry = effective_aliases.entry(k.clone()).or_default();
                        for v in vals {
                            if !entry.contains(v) {
                                entry.push(v.clone());
                            }
                        }
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }
        if let Some((defs_checked, found_violations)) =
            check_uccd_facade_struct_with_aliases(rel, cleaned, &effective_aliases)
        {
            checked += defs_checked;
            violations.extend(found_violations);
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

/// Checks whether preprocessed (comment/string/`#[cfg(test)]`-stripped) Rust source
/// contains a crate-level `#![forbid(unsafe_code)]` inner attribute at top-level
/// brace depth `0` before any `{` or item token.
fn has_forbid_unsafe_code(cleaned: &str) -> bool {
    let bytes = cleaned.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    loop {
        i = skip_ws(bytes, i);
        if i >= len || bytes[i] != b'#' {
            return false;
        }
        let after_hash = skip_ws(bytes, i + 1);
        if after_hash >= len || bytes[after_hash] != b'!' {
            return false;
        }
        let after_bang = skip_ws(bytes, after_hash + 1);
        if after_bang >= len || bytes[after_bang] != b'[' {
            return false;
        }
        let mut depth = 1usize;
        let mut j = after_bang + 1;
        let mut close = None;
        while j < len {
            if let Some(next) = skip_rust_string_or_char(bytes, j) {
                j = next;
                continue;
            }
            match bytes[j] {
                b'[' => depth += 1,
                b']' => {
                    depth -= 1;
                    if depth == 0 {
                        close = Some(j);
                        break;
                    }
                }
                _ => {}
            }
            j += 1;
        }
        let Some(close_idx) = close else {
            return false;
        };
        let attr_body = &cleaned[after_bang + 1..close_idx];
        let compact: String = attr_body.chars().filter(|c| !c.is_whitespace()).collect();
        if let Some(args) = compact
            .strip_prefix("forbid(")
            .and_then(|s| s.strip_suffix(')'))
        {
            if args.split(',').any(|item| item == "unsafe_code") {
                return true;
            }
        }
        i = close_idx + 1;
    }
}

fn contains_lint_item(args: &str, target: &str) -> bool {
    let bytes = args.as_bytes();
    let mut offset = 0usize;
    while let Some(rel) = args[offset..].find(target) {
        let start = offset + rel;
        let end = start + target.len();
        let before_ok =
            is_ident_boundary_left(args, start) && (start == 0 || bytes[start - 1] != b':');
        let after_ok =
            is_ident_boundary_right(args, end) && (end == bytes.len() || bytes[end] != b':');
        if before_ok && after_ok {
            return true;
        }
        offset = start + 1;
    }
    false
}

/// Single-pass zero-full-file-allocation scan over preprocessed Rust source returning
/// `(has_hash_collection, has_allow_disallowed_types)`:
/// - `has_hash_collection`: whether `HashMap` or `HashSet` identifier token appears.
/// - `has_allow_disallowed_types`: whether `allow(...)`, `expect(...)`, or `warn(...)`
///   overrides `clippy::disallowed_types` directly or via `clippy::style`, `clippy::all`,
///   `clippy`, or `warnings`.
fn scan_tools_hygiene_tokens(cleaned: &str) -> (bool, bool) {
    const ALLOW_OR_EXPECT_TARGETS: &[&str] = &[
        "clippy::disallowed_types",
        "clippy::style",
        "clippy::all",
        "clippy",
        "warnings",
    ];
    const WARN_TARGETS: &[&str] = &[
        "clippy::disallowed_types",
        "clippy::style",
        "clippy::all",
        "clippy",
        "warnings",
    ];

    let bytes = cleaned.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut has_hash_collection = false;
    let mut has_allow_override = false;
    let mut attr_bracket_depth = 0usize;

    while i < len {
        if let Some(next) = skip_rust_string_or_char(bytes, i) {
            i = next;
            continue;
        }
        if attr_bracket_depth == 0 && bytes[i] == b'#' {
            let mut k = skip_ws(bytes, i + 1);
            if k < len && bytes[k] == b'!' {
                k = skip_ws(bytes, k + 1);
            }
            if k < len && bytes[k] == b'[' {
                attr_bracket_depth = 1;
                i = k + 1;
                continue;
            }
        } else if attr_bracket_depth > 0 {
            if bytes[i] == b'[' {
                attr_bracket_depth += 1;
                i += 1;
                continue;
            } else if bytes[i] == b']' {
                attr_bracket_depth -= 1;
                i += 1;
                continue;
            }
        }
        if is_ident_start(bytes[i]) {
            let start = i;
            if let Some((ident, end)) = read_rust_ident(bytes, start) {
                match ident {
                    "HashMap" | "HashSet" => {
                        has_hash_collection = true;
                    }
                    "allow" | "expect" | "warn"
                        if !has_allow_override && attr_bracket_depth > 0 =>
                    {
                        let mut prev = start;
                        while prev > 0 && bytes[prev - 1].is_ascii_whitespace() {
                            prev -= 1;
                        }
                        let prev_ok = is_ident_boundary_left(cleaned, prev)
                            && (prev == 0 || bytes[prev - 1] != b'.');
                        if prev_ok {
                            let p_open = skip_ws(bytes, end);
                            if p_open < len && bytes[p_open] == b'(' {
                                let mut depth = 1usize;
                                let mut k = p_open + 1;
                                let mut close = len;
                                while k < len {
                                    if let Some(next) = skip_rust_string_or_char(bytes, k) {
                                        k = next;
                                        continue;
                                    }
                                    match bytes[k] {
                                        b'(' => depth += 1,
                                        b')' => {
                                            depth -= 1;
                                            if depth == 0 {
                                                close = k;
                                                break;
                                            }
                                        }
                                        _ => {}
                                    }
                                    k += 1;
                                }
                                let args_raw = &cleaned[p_open + 1..close];
                                let args: Cow<'_, str> =
                                    if args_raw.bytes().any(|b| b.is_ascii_whitespace())
                                        || args_raw.contains("r#")
                                    {
                                        Cow::Owned(
                                            args_raw
                                                .chars()
                                                .filter(|c| !c.is_whitespace())
                                                .collect::<String>()
                                                .replace("r#", ""),
                                        )
                                    } else {
                                        Cow::Borrowed(args_raw)
                                    };
                                let targets = if ident == "warn" {
                                    WARN_TARGETS
                                } else {
                                    ALLOW_OR_EXPECT_TARGETS
                                };
                                if targets.iter().any(|t| contains_lint_item(&args, t)) {
                                    has_allow_override = true;
                                }
                            }
                        }
                    }
                    _ => {}
                }
                if has_hash_collection && has_allow_override {
                    break;
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }
    (has_hash_collection, has_allow_override)
}

// ============================================================================
// F-30: Production Wiring & v1.2.0 Traceability Gate (`xtask wiring-check`)
// ============================================================================

pub const REQUIREMENTS_TRACEABILITY_REL_PATH: &str =
    "docs/architecture/REQUIREMENTS_TRACEABILITY.toml";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WiringTargetStatus {
    pub symbol: &'static str,
    pub scope: &'static str,
    pub production_callers: usize,
    pub caller_files: Vec<String>,
    pub wired: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TraceabilityReleaseSummary {
    pub release: &'static str,
    pub total: usize,
    pub verified: usize,
    pub open: usize,
    pub other: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WiringCheckReport {
    pub status: &'static str,
    pub passed: bool,
    pub targets: Vec<WiringTargetStatus>,
    pub traceability_v1_2_0: TraceabilityReleaseSummary,
    pub blockers: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn tokenize_rust_wiring(src: &str) -> Vec<&str> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if is_ident_start(b) {
            if let Some((ident, end)) = read_rust_ident(bytes, i) {
                tokens.push(ident);
                i = end;
                continue;
            }
        }
        if i + 1 < len && b == b':' && bytes[i + 1] == b':' {
            tokens.push(&src[i..i + 2]);
            i += 2;
            continue;
        }
        let Some(ch) = src[i..].chars().next() else {
            break;
        };
        let end = i + ch.len_utf8();
        tokens.push(&src[i..end]);
        i = end;
    }
    tokens
}

#[cfg(test)]
fn count_pattern_occurrences(haystack: &str, patterns: &[&str]) -> usize {
    let hay_tokens = tokenize_rust_wiring(haystack);
    let tokenized: Vec<Vec<&str>> = patterns.iter().map(|p| tokenize_rust_wiring(p)).collect();
    let slices: Vec<&[&str]> = tokenized.iter().map(Vec::as_slice).collect();
    count_tokenized_patterns(&hay_tokens, &slices)
}

fn count_tokenized_patterns(hay_tokens: &[&str], patterns: &[&[&str]]) -> usize {
    let mut total = 0usize;
    for pat_tokens in patterns {
        let pat_len = pat_tokens.len();
        if pat_len == 0 || pat_len > hay_tokens.len() {
            continue;
        }
        let mut i = 0usize;
        while i + pat_len <= hay_tokens.len() {
            if &hay_tokens[i..i + pat_len] == *pat_tokens {
                total += 1;
                i += pat_len;
            } else {
                i += 1;
            }
        }
    }
    total
}

fn count_ident_occurrences(code: &str, ident: &str) -> usize {
    let mut count = 0usize;
    let mut pos = 0usize;
    while let Some(rel) = code[pos..].find(ident) {
        let abs = pos + rel;
        let end = abs + ident.len();
        pos = end;
        let left_ok = is_ident_boundary_left(code, abs);
        let right_ok = is_ident_boundary_right(code, end);
        if left_ok && right_ok {
            count += 1;
        }
    }
    count
}

fn parse_traceability_v1_2_0(content: &str) -> TraceabilityReleaseSummary {
    let mut summary = TraceabilityReleaseSummary {
        release: "1.2.0",
        total: 0,
        verified: 0,
        open: 0,
        other: 0,
    };

    let stmts = combine_multiline_toml_statements(content);
    let mut in_req = false;
    let mut in_requirement_subtable = false;
    let mut cur_release: Option<String> = None;
    let mut cur_status: Option<String> = None;

    let flush = |summary: &mut TraceabilityReleaseSummary,
                 rel: &mut Option<String>,
                 st: &mut Option<String>| {
        if rel.as_deref() == Some("1.2.0") {
            summary.total += 1;
            match st.as_deref() {
                Some("verified") => summary.verified += 1,
                Some("open") => summary.open += 1,
                _ => summary.other += 1,
            }
        }
        *rel = None;
        *st = None;
    };

    for (_, stmt) in stmts {
        if let Some(inner) = stmt.strip_prefix("[[").and_then(|s| s.strip_suffix("]]")) {
            let segs = split_toml_key_segments(inner);
            if segs.len() > 1 && segs[0] == "requirement" && in_req {
                in_requirement_subtable = true;
                continue;
            }
            if in_req {
                flush(&mut summary, &mut cur_release, &mut cur_status);
                in_req = false;
            }
            in_requirement_subtable = false;
            if segs.len() == 1 && segs[0] == "requirement" {
                in_req = true;
            }
            continue;
        }
        if stmt.starts_with('[') && stmt.ends_with(']') {
            let segs = split_toml_key_segments(&stmt[1..stmt.len() - 1]);
            if segs.len() > 1 && segs[0] == "requirement" && in_req {
                in_requirement_subtable = true;
                continue;
            }
            if in_req {
                flush(&mut summary, &mut cur_release, &mut cur_status);
                in_req = false;
            }
            in_requirement_subtable = false;
            continue;
        }
        if !in_req || in_requirement_subtable {
            continue;
        }
        if let Some(v) = parse_toml_string_field_full(&stmt, "release") {
            cur_release = Some(v);
        } else if let Some(v) = parse_toml_string_field_full(&stmt, "status") {
            cur_status = Some(v);
        }
    }
    if in_req {
        flush(&mut summary, &mut cur_release, &mut cur_status);
    }

    summary
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir) => {}
                _ => out.push(comp.as_os_str()),
            },
            Component::Normal(c) => out.push(c),
        }
    }
    out
}

fn is_excluded_test_mod_path(
    norm_path: &Path,
    excluded_files: &BTreeSet<PathBuf>,
    excluded_dirs: &BTreeSet<PathBuf>,
) -> bool {
    excluded_files.contains(norm_path) || excluded_dirs.iter().any(|dir| norm_path.starts_with(dir))
}

fn skip_rust_string_or_char(bytes: &[u8], i: usize) -> Option<usize> {
    let len = bytes.len();
    if i >= len {
        return None;
    }
    // Raw strings: r"...", r#"..."#, br#"..."#, cr#"..."#
    let raw_start = if bytes[i] == b'r' {
        Some(i + 1)
    } else if matches!(bytes[i], b'b' | b'c') && i + 1 < len && bytes[i + 1] == b'r' {
        Some(i + 2)
    } else {
        None
    };
    if let Some(mut j) = raw_start {
        let mut hashes = 0usize;
        while j < len && bytes[j] == b'#' {
            hashes += 1;
            j += 1;
        }
        if j < len && bytes[j] == b'"' {
            j += 1;
            while j < len {
                if bytes[j] == b'"' {
                    let mut k = j + 1;
                    let mut h = 0usize;
                    while h < hashes && k < len && bytes[k] == b'#' {
                        h += 1;
                        k += 1;
                    }
                    if h == hashes {
                        return Some(k);
                    }
                }
                j += 1;
            }
            return Some(len);
        }
    }
    // Standard / byte / C string literals: "...", b"...", c"..."
    let str_start = if bytes[i] == b'"' {
        Some(i + 1)
    } else if matches!(bytes[i], b'b' | b'c') && i + 1 < len && bytes[i + 1] == b'"' {
        Some(i + 2)
    } else {
        None
    };
    if let Some(mut j) = str_start {
        while j < len {
            if bytes[j] == b'\\' {
                j = (j + 2).min(len);
                continue;
            }
            if bytes[j] == b'"' {
                return Some(j + 1);
            }
            j += 1;
        }
        return Some(len);
    }
    // Char / byte char literals (distinguishing lifetimes like `'a`)
    let char_start = if bytes[i] == b'\'' {
        Some(i + 1)
    } else if bytes[i] == b'b' && i + 1 < len && bytes[i + 1] == b'\'' {
        Some(i + 2)
    } else {
        None
    };
    if let Some(j) = char_start {
        if j < len && bytes[j] == b'\\' {
            let mut k = j + 2;
            while k < len && bytes[k] != b'\'' && bytes[k] != b'\n' {
                k += 1;
            }
            if k < len && bytes[k] == b'\'' {
                return Some(k + 1);
            }
        } else if j < len && bytes[j] != b'\'' && bytes[j] != b'\n' {
            let mut k = j + 1;
            while k < len && (bytes[k] & 0b1100_0000) == 0b1000_0000 {
                k += 1;
            }
            if k < len && bytes[k] == b'\'' {
                return Some(k + 1);
            }
        }
    }
    None
}

fn find_matching_bracket(bytes: &[u8], open_bracket: usize) -> Option<usize> {
    let len = bytes.len();
    let mut i = open_bracket + 1;
    let mut depth = 1usize;
    while i < len {
        if let Some(next) = skip_rust_string_or_char(bytes, i) {
            i = next;
            continue;
        }
        match bytes[i] {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn find_matching_paren(bytes: &[u8], open_paren: usize) -> Option<usize> {
    let len = bytes.len();
    let mut i = open_paren + 1;
    let mut depth = 1usize;
    while i < len {
        if let Some(next) = skip_rust_string_or_char(bytes, i) {
            i = next;
            continue;
        }
        match bytes[i] {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn parse_path_attr_value(attr_body: &str) -> Option<String> {
    let trimmed = attr_body.trim();
    let rest = trimmed.strip_prefix("path")?;
    if rest.chars().next().is_some_and(is_ident_continue_char) {
        return None;
    }
    let val = rest.trim_start().strip_prefix('=')?.trim();
    if let Some(inner) = val.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('\\') => out.push('\\'),
                    Some('"') => out.push('"'),
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(ch);
            }
        }
        return Some(out);
    }
    if let Some(raw_rest) = val.strip_prefix('r') {
        let hashes = raw_rest.bytes().take_while(|&b| b == b'#').count();
        let after_hashes = &raw_rest[hashes..];
        if let Some(after_open) = after_hashes.strip_prefix('"') {
            let suffix = format!("\"{}", "#".repeat(hashes));
            if let Some(inner) = after_open.strip_suffix(&suffix) {
                return Some(inner.to_string());
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn collect_cfg_test_out_of_line_mod_targets(
    uccd_src: &Path,
    parent_file: &Path,
    comment_stripped: &str,
    force_all_mods_test: bool,
    loaded_via_path_attr: bool,
    excluded_files: &mut BTreeSet<PathBuf>,
    excluded_dirs: &mut BTreeSet<PathBuf>,
    path_loaded_files: &mut BTreeSet<PathBuf>,
) -> bool {
    let mut changed = false;
    let parent_dir = parent_file.parent().unwrap_or_else(|| Path::new(""));
    let bin_dir = normalize_lexical_path(&uccd_src.join("bin"));
    let is_bin_crate_root = normalize_lexical_path(parent_dir) == bin_dir;
    let file_base_dir = if loaded_via_path_attr || is_bin_crate_root {
        parent_dir.to_path_buf()
    } else {
        match parent_file.file_name().and_then(|s| s.to_str()) {
            Some("lib.rs" | "main.rs" | "mod.rs") => parent_dir.to_path_buf(),
            _ => parent_dir.join(parent_file.file_stem().unwrap_or_default()),
        }
    };

    let bytes = comment_stripped.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut inline_mod_stack: Vec<(usize, String, bool, bool)> = Vec::new();
    let mut cfg_test_block_depths: Vec<usize> = Vec::new();
    let mut file_is_cfg_test = force_all_mods_test;
    let mut pending_cfg_test = false;
    let mut pending_path: Option<String> = None;

    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'#' {
            let after_hash = skip_ws(bytes, i + 1);
            if after_hash < len && bytes[after_hash] == b'!' {
                let open = skip_ws(bytes, after_hash + 1);
                if open < len && bytes[open] == b'[' {
                    if let Some(close) = find_matching_bracket(bytes, open) {
                        if paren_depth == 0 && bracket_depth == 0 {
                            let attr_body = &comment_stripped[open + 1..close];
                            if arch_check::is_cfg_test_attribute(attr_body.trim()) {
                                if brace_depth == 0 {
                                    file_is_cfg_test = true;
                                } else if let Some(top) = inline_mod_stack.last_mut() {
                                    if brace_depth == top.0 + 1 {
                                        top.2 = true;
                                    }
                                }
                            }
                        }
                        i = close + 1;
                        continue;
                    }
                }
            } else if after_hash < len && bytes[after_hash] == b'[' {
                if let Some(close) = find_matching_bracket(bytes, after_hash) {
                    let in_mod_item_scope = paren_depth == 0
                        && bracket_depth == 0
                        && (brace_depth == 0
                            || inline_mod_stack
                                .last()
                                .is_some_and(|&(d, _, _, _)| brace_depth == d + 1));
                    if in_mod_item_scope {
                        let attr_body = &comment_stripped[after_hash + 1..close];
                        if arch_check::is_cfg_test_attribute(attr_body.trim()) {
                            pending_cfg_test = true;
                        } else if let Some(p) = parse_path_attr_value(attr_body) {
                            pending_path = Some(p);
                        }
                    }
                    i = close + 1;
                    continue;
                }
            }
            if paren_depth == 0 && bracket_depth == 0 {
                pending_cfg_test = false;
                pending_path = None;
            }
            i += 1;
            continue;
        }
        if let Some(next) = skip_rust_string_or_char(bytes, i) {
            i = next;
            continue;
        }
        if b == b'(' {
            paren_depth += 1;
            i += 1;
            continue;
        }
        if b == b')' {
            paren_depth = paren_depth.saturating_sub(1);
            i += 1;
            continue;
        }
        if b == b'[' {
            bracket_depth += 1;
            i += 1;
            continue;
        }
        if b == b']' {
            bracket_depth = bracket_depth.saturating_sub(1);
            i += 1;
            continue;
        }
        if b == b'{' {
            if paren_depth == 0 && bracket_depth == 0 {
                if pending_cfg_test {
                    cfg_test_block_depths.push(brace_depth);
                }
                pending_cfg_test = false;
                pending_path = None;
            }
            brace_depth += 1;
            i += 1;
            continue;
        }
        if b == b'}' {
            brace_depth = brace_depth.saturating_sub(1);
            if paren_depth == 0 && bracket_depth == 0 {
                while inline_mod_stack
                    .last()
                    .is_some_and(|(d, _, _, _)| *d >= brace_depth)
                {
                    inline_mod_stack.pop();
                }
                while cfg_test_block_depths
                    .last()
                    .is_some_and(|d| *d >= brace_depth)
                {
                    cfg_test_block_depths.pop();
                }
                pending_cfg_test = false;
                pending_path = None;
            }
            i += 1;
            continue;
        }
        if b == b';' {
            if paren_depth == 0 && bracket_depth == 0 {
                pending_cfg_test = false;
                pending_path = None;
            }
            i += 1;
            continue;
        }
        if is_ident_start(b) {
            let is_raw =
                i + 2 < len && b == b'r' && bytes[i + 1] == b'#' && is_ident_start(bytes[i + 2]);
            if let Some((ident, end)) = read_rust_ident(bytes, i) {
                if !is_raw && ident == "pub" {
                    let p = skip_ws(bytes, end);
                    if p < len && bytes[p] == b'(' {
                        if let Some(close) = find_matching_paren(bytes, p) {
                            i = close + 1;
                            continue;
                        }
                    }
                    i = end;
                    continue;
                }
                let in_mod_item_scope = paren_depth == 0
                    && bracket_depth == 0
                    && (brace_depth == 0
                        || inline_mod_stack
                            .last()
                            .is_some_and(|&(d, _, _, _)| brace_depth == d + 1));
                if in_mod_item_scope && !is_raw && ident == "mod" {
                    let p_name = skip_ws(bytes, end);
                    if let Some((mod_name, after_name)) = read_rust_ident(bytes, p_name) {
                        let p_after = skip_ws(bytes, after_name);
                        if p_after < len && bytes[p_after] == b';' {
                            let is_test = pending_cfg_test
                                || file_is_cfg_test
                                || !cfg_test_block_depths.is_empty()
                                || inline_mod_stack.iter().any(|(_, _, t, _)| *t);
                            let first_is_path_override = inline_mod_stack
                                .first()
                                .is_some_and(|(_, _, _, is_po)| *is_po);
                            if let Some(path_attr) = pending_path.take() {
                                let mut dir =
                                    if inline_mod_stack.is_empty() || first_is_path_override {
                                        parent_dir.to_path_buf()
                                    } else {
                                        file_base_dir.clone()
                                    };
                                for (_, seg, _, _) in &inline_mod_stack {
                                    dir.push(seg);
                                }
                                let target = normalize_lexical_path(&dir.join(path_attr));
                                changed |= path_loaded_files.insert(target.clone());
                                if is_test {
                                    changed |= excluded_files.insert(target);
                                }
                            } else if is_test {
                                let mut dir = if first_is_path_override {
                                    parent_dir.to_path_buf()
                                } else {
                                    file_base_dir.clone()
                                };
                                for (_, seg, _, _) in &inline_mod_stack {
                                    dir.push(seg);
                                }
                                changed |= excluded_files.insert(normalize_lexical_path(
                                    &dir.join(format!("{mod_name}.rs")),
                                ));
                                changed |= excluded_dirs
                                    .insert(normalize_lexical_path(&dir.join(mod_name)));
                            }
                            pending_cfg_test = false;
                            pending_path = None;
                            i = p_after + 1;
                            continue;
                        } else if p_after < len && bytes[p_after] == b'{' {
                            let is_path_override = pending_path.is_some();
                            let seg = pending_path.take().unwrap_or_else(|| mod_name.to_string());
                            inline_mod_stack.push((
                                brace_depth,
                                seg,
                                pending_cfg_test || !cfg_test_block_depths.is_empty(),
                                is_path_override,
                            ));
                            brace_depth += 1;
                            pending_cfg_test = false;
                            pending_path = None;
                            i = p_after + 1;
                            continue;
                        }
                    }
                }
                if paren_depth == 0 && bracket_depth == 0 {
                    pending_path = None;
                }
                i = end;
                continue;
            }
        }
        if paren_depth == 0 && bracket_depth == 0 {
            pending_path = None;
        }
        i += 1;
    }

    changed
}

/// Checks production wiring of M16/Windows subsystems in `crates/uccd/src/` and
/// `v1.2.0` requirement closure in `docs/architecture/REQUIREMENTS_TRACEABILITY.toml` (F-30).
pub fn run_wiring_check(repo_root: &Path) -> WiringCheckReport {
    let mut errors: Vec<String> = Vec::new();
    let uccd_src = repo_root.join("crates/uccd/src");
    let mut files = Vec::new();

    match check_path_no_symlinks(repo_root, "crates/uccd/src") {
        Ok(Some(meta)) if meta.is_dir() => {
            if let Err(err) = collect_rs_files(&uccd_src, &mut files) {
                errors.push(format!("crates/uccd/src: {err}"));
            }
        }
        Ok(_) => errors.push("crates/uccd/src: directory missing".to_string()),
        Err(err) => errors.push(format!("crates/uccd/src: {err}")),
    }

    files.sort();
    let mut raw_files: Vec<(PathBuf, String, String)> = Vec::new();
    for file in &files {
        let rel = file
            .strip_prefix(repo_root)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/");
        match crate::read_regular_to_string_nofollow(file) {
            Ok(content) => raw_files.push((normalize_lexical_path(file), rel, content)),
            Err(err) => errors.push(format!("{rel}: failed reading file: {err}")),
        }
    }

    // Detect out-of-line `#[cfg(test)]` / `#[cfg(all(test, ...))]` `mod <name>;` declarations
    // (including optional `#[path = "..."]`) and exclude their child files and directory trees.
    let mut excluded_files: BTreeSet<PathBuf> = BTreeSet::new();
    let mut excluded_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    let mut path_loaded_files: BTreeSet<PathBuf> = BTreeSet::new();
    let mut comment_stripped_files: Vec<Option<String>> = Vec::with_capacity(raw_files.len());
    for (_, rel, content) in &raw_files {
        match preprocess_rust_source(content, false, false) {
            Ok(stripped) => comment_stripped_files.push(Some(stripped)),
            Err(err) => {
                errors.push(format!("{rel}: failed parsing Rust source: {err}"));
                comment_stripped_files.push(None);
            }
        }
    }
    loop {
        let mut changed = false;
        for ((norm_path, _, _), stripped_opt) in raw_files.iter().zip(comment_stripped_files.iter())
        {
            let Some(stripped) = stripped_opt.as_deref() else {
                continue;
            };
            let already_excluded =
                is_excluded_test_mod_path(norm_path, &excluded_files, &excluded_dirs);
            let via_path_attr = path_loaded_files.contains(norm_path);
            changed |= collect_cfg_test_out_of_line_mod_targets(
                &uccd_src,
                norm_path,
                stripped,
                already_excluded,
                via_path_attr,
                &mut excluded_files,
                &mut excluded_dirs,
                &mut path_loaded_files,
            );
        }
        if !changed {
            break;
        }
    }

    let mut cleaned_files: Vec<(String, String)> = Vec::new();
    for ((norm_path, rel, content), stripped_opt) in
        raw_files.iter().zip(comment_stripped_files.iter())
    {
        if is_excluded_test_mod_path(norm_path, &excluded_files, &excluded_dirs) {
            continue;
        }
        if stripped_opt.is_none() {
            continue;
        }
        // Strip comments, strings, and `#[cfg(test)]` blocks so only production callers count.
        match preprocess_rust_source(content, true, true) {
            Ok(cleaned) => cleaned_files.push((rel.clone(), cleaned)),
            Err(err) => errors.push(format!("{rel}: failed parsing Rust source: {err}")),
        }
    }

    const TX_PATTERNS: &[&[&str]] = &[
        &["ProfileTxEngine", "::", "execute"],
        &["tx_engine", ".", "execute"],
        &["tx_engine", "(", ")", ".", "execute"],
    ];
    const CTRL_PATTERNS: &[&[&str]] = &[&["controllers", "::"]];
    const ARB_PATTERNS: &[&[&str]] = &[
        &["HardwareArbiter", "::", "execute_sync"],
        &["arbiter", ".", "execute_sync"],
        &["arbiter", "(", ")", ".", "execute_sync"],
    ];

    // 1-3. Single-pass tokenized wiring scan across crates/uccd/src/
    let mut tx_callers = 0usize;
    let mut tx_files = Vec::new();
    let mut ctrl_callers = 0usize;
    let mut ctrl_files = Vec::new();
    let mut arb_callers = 0usize;
    let mut arb_files = Vec::new();
    for (rel, cleaned) in &cleaned_files {
        if !cleaned.contains("execute") && !cleaned.contains("controllers") {
            continue;
        }
        let hay_tokens = tokenize_rust_wiring(cleaned);
        let c_tx = count_tokenized_patterns(&hay_tokens, TX_PATTERNS);
        if c_tx > 0 {
            tx_callers += c_tx;
            tx_files.push(rel.clone());
        }
        let c_ctrl = count_tokenized_patterns(&hay_tokens, CTRL_PATTERNS);
        if c_ctrl > 0 {
            ctrl_callers += c_ctrl;
            ctrl_files.push(rel.clone());
        }
        let c_arb = count_tokenized_patterns(&hay_tokens, ARB_PATTERNS);
        if c_arb > 0 {
            arb_callers += c_arb;
            arb_files.push(rel.clone());
        }
    }

    // 4. NamedPipeServer / run_windows_service in crates/uccd/src/main.rs
    let mut win_callers = 0usize;
    let mut win_files = Vec::new();
    for (rel, cleaned) in &cleaned_files {
        if rel == "crates/uccd/src/main.rs" {
            let c = count_ident_occurrences(cleaned, "NamedPipeServer")
                + count_ident_occurrences(cleaned, "run_windows_service")
                + count_ident_occurrences(cleaned, "run_windows_service_with_readiness");
            if c > 0 {
                win_callers += c;
                win_files.push(rel.clone());
            }
        }
    }

    let targets = vec![
        WiringTargetStatus {
            symbol: "ProfileTxEngine::execute",
            scope: "crates/uccd/src/**",
            production_callers: tx_callers,
            caller_files: tx_files,
            wired: tx_callers > 0,
        },
        WiringTargetStatus {
            symbol: "controllers::*",
            scope: "crates/uccd/src/**",
            production_callers: ctrl_callers,
            caller_files: ctrl_files,
            wired: ctrl_callers > 0,
        },
        WiringTargetStatus {
            symbol: "HardwareArbiter::execute_sync",
            scope: "crates/uccd/src/**",
            production_callers: arb_callers,
            caller_files: arb_files,
            wired: arb_callers > 0,
        },
        WiringTargetStatus {
            symbol: "NamedPipeServer / run_windows_service",
            scope: "crates/uccd/src/main.rs",
            production_callers: win_callers,
            caller_files: win_files,
            wired: win_callers > 0,
        },
    ];

    // 5. REQUIREMENTS_TRACEABILITY.toml v1.2.0 open vs verified counts
    let traceability_path = repo_root.join(REQUIREMENTS_TRACEABILITY_REL_PATH);
    let traceability_v1_2_0 =
        match check_path_no_symlinks(repo_root, REQUIREMENTS_TRACEABILITY_REL_PATH) {
            Ok(Some(meta)) if meta.is_file() => {
                match crate::read_regular_to_string_nofollow(&traceability_path) {
                    Ok(content) => parse_traceability_v1_2_0(&content),
                    Err(err) => {
                        errors.push(format!("{REQUIREMENTS_TRACEABILITY_REL_PATH}: {err}"));
                        TraceabilityReleaseSummary {
                            release: "1.2.0",
                            total: 0,
                            verified: 0,
                            open: 0,
                            other: 0,
                        }
                    }
                }
            }
            Ok(_) => {
                errors.push(format!(
                    "{REQUIREMENTS_TRACEABILITY_REL_PATH}: file missing"
                ));
                TraceabilityReleaseSummary {
                    release: "1.2.0",
                    total: 0,
                    verified: 0,
                    open: 0,
                    other: 0,
                }
            }
            Err(err) => {
                errors.push(format!("{REQUIREMENTS_TRACEABILITY_REL_PATH}: {err}"));
                TraceabilityReleaseSummary {
                    release: "1.2.0",
                    total: 0,
                    verified: 0,
                    open: 0,
                    other: 0,
                }
            }
        };

    let mut blockers = Vec::new();
    for t in &targets {
        if !t.wired {
            blockers.push(format!(
                "0 production callers for `{}` in {}",
                t.symbol, t.scope
            ));
        }
    }
    if traceability_v1_2_0.open > 0 || traceability_v1_2_0.other > 0 {
        blockers.push(format!(
            "REQUIREMENTS_TRACEABILITY.toml release 1.2.0 has {}/{} open requirements ({} verified)",
            traceability_v1_2_0.open + traceability_v1_2_0.other,
            traceability_v1_2_0.total,
            traceability_v1_2_0.verified
        ));
    } else if traceability_v1_2_0.total == 0 {
        blockers
            .push("REQUIREMENTS_TRACEABILITY.toml has 0 release 1.2.0 requirements".to_string());
    }

    let error = if errors.is_empty() {
        None
    } else {
        Some(errors.join("; "))
    };
    let passed = blockers.is_empty() && error.is_none();
    let status = if passed {
        "WIRED"
    } else {
        "INTEGRATION_BLOCKED"
    };

    WiringCheckReport {
        status,
        passed,
        targets,
        traceability_v1_2_0,
        blockers,
        error,
    }
}

#[cfg(test)]
fn has_allow_disallowed_types(cleaned: &str) -> bool {
    scan_tools_hygiene_tokens(cleaned).1
}

fn strip_toml_int_underscores(digits: &str, radix: u32) -> Option<String> {
    if digits.is_empty()
        || digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
    {
        return None;
    }
    if !digits.chars().all(|c| c == '_' || c.is_digit(radix)) {
        return None;
    }
    Some(digits.replace('_', ""))
}

fn parse_toml_i64(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        let clean = strip_toml_int_underscores(hex, 16)?;
        return i64::from_str_radix(&clean, 16).ok();
    }
    if let Some(oct) = trimmed
        .strip_prefix("0o")
        .or_else(|| trimmed.strip_prefix("0O"))
    {
        let clean = strip_toml_int_underscores(oct, 8)?;
        return i64::from_str_radix(&clean, 8).ok();
    }
    if let Some(bin) = trimmed
        .strip_prefix("0b")
        .or_else(|| trimmed.strip_prefix("0B"))
    {
        let clean = strip_toml_int_underscores(bin, 2)?;
        return i64::from_str_radix(&clean, 2).ok();
    }
    let (neg, digits) = if let Some(rest) = trimmed.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = trimmed.strip_prefix('+') {
        (false, rest)
    } else {
        (false, trimmed)
    };
    let clean = strip_toml_int_underscores(digits, 10)?;
    if neg {
        format!("-{clean}").parse::<i64>().ok()
    } else {
        clean.parse::<i64>().ok()
    }
}

fn toml_lint_value_is_deny(rhs: &str) -> bool {
    let rhs = rhs.trim();
    if parse_toml_string_literal(rhs).is_some_and(|val| matches!(val.as_str(), "deny" | "forbid")) {
        return true;
    }
    if let Some(inline_body) = rhs.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
        return split_toml_top_level_commas(inline_body)
            .into_iter()
            .any(|field| {
                parse_toml_string_field_full(field.trim(), "level")
                    .is_some_and(|val| matches!(val.as_str(), "deny" | "forbid"))
            });
    }
    false
}

fn toml_lint_priority(rhs: &str) -> Result<i64, String> {
    let rhs = rhs.trim();
    let Some(inline_body) = rhs.strip_prefix('{').and_then(|s| s.strip_suffix('}')) else {
        return Ok(0);
    };
    for field in split_toml_top_level_commas(inline_body) {
        let Some((k, v)) = split_once_outside_quotes(field.trim(), '=') else {
            continue;
        };
        let segs = split_toml_key_segments(k);
        if segs.len() == 1 && segs[0] == "priority" {
            return parse_toml_i64(v)
                .ok_or_else(|| format!("invalid integer `priority` value `{}`", v.trim()));
        }
    }
    Ok(0)
}

/// Checks `tools/Cargo.toml` for `[workspace.lints.clippy]` `disallowed_types = "deny"`
/// and returns parsed `[workspace] members` entries.
fn check_tools_workspace_cargo_toml(
    tools_dir: &Path,
    violations: &mut Vec<String>,
) -> (Vec<String>, bool) {
    let path = tools_dir.join("Cargo.toml");
    if let Err(err) = check_file_not_symlink(&path) {
        violations.push(format!("tools/Cargo.toml: {err}"));
        return (Vec::new(), false);
    }
    let content = match crate::read_regular_to_string_nofollow(&path) {
        Ok(c) => c,
        Err(err) => {
            violations.push(format!("tools/Cargo.toml: failed reading file: {err}"));
            return (Vec::new(), false);
        }
    };
    let mut section_segs: Vec<String> = Vec::new();
    let mut has_deny = false;
    let mut disallowed_types_prio: i64 = 0;
    let mut clippy_all_non_deny = false;
    let mut clippy_all_prio: i64 = 0;
    let mut clippy_style_non_deny = false;
    let mut clippy_style_prio: i64 = 0;
    let mut members = Vec::new();
    let mut has_root_package = false;
    for (line_no, stmt) in combine_multiline_toml_statements(&content) {
        if stmt.starts_with('[') && stmt.ends_with(']') {
            if stmt.starts_with("[[") && stmt.ends_with("]]") {
                section_segs = vec!["[[".to_string()];
            } else {
                let parsed = split_toml_key_segments(&stmt[1..stmt.len() - 1]);
                section_segs = if parsed.is_empty() {
                    vec!["[invalid]".to_string()]
                } else {
                    parsed
                };
                if section_segs.first().map(String::as_str) == Some("package") {
                    has_root_package = true;
                }
            }
            continue;
        }
        let Some((lhs, rhs)) = split_once_outside_quotes(&stmt, '=') else {
            continue;
        };
        let lhs_segs = split_toml_key_segments(lhs);
        if lhs_segs.is_empty() {
            continue;
        }
        let mut full_segs = section_segs.clone();
        full_segs.extend(lhs_segs);
        if full_segs.first().map(String::as_str) == Some("package") {
            has_root_package = true;
        }
        // Expand inline tables under `[workspace]` and `[workspace.lints]` into flattened
        // `(full_segs, rhs)` entries so `lints = { clippy = { ... } }` and `workspace = { ... }`
        // go through the exact same validation arms as dotted/table forms (R4-56-P3-1).
        let mut expanded_entries: Vec<(Vec<String>, String)> = Vec::new();
        let mut queue: Vec<(Vec<String>, String)> = vec![(full_segs, rhs.trim().to_string())];
        while let Some((segs, val)) = queue.pop() {
            let refs: Vec<&str> = segs.iter().map(String::as_str).collect();
            if matches!(refs.as_slice(), ["workspace"] | ["workspace", "lints"]) {
                if let Some(body) = val.strip_prefix('{').and_then(|b| b.strip_suffix('}')) {
                    for entry in split_toml_top_level_commas(body) {
                        if let Some((ek, ev)) = split_once_outside_quotes(entry.trim(), '=') {
                            let ek_segs = split_toml_key_segments(ek);
                            if ek_segs.is_empty() {
                                continue;
                            }
                            let mut child = segs.clone();
                            child.extend(ek_segs);
                            queue.push((child, ev.trim().to_string()));
                        }
                    }
                    continue;
                }
            }
            expanded_entries.push((segs, val));
        }
        for (full_segs, rhs_owned) in expanded_entries {
            let seg_refs: Vec<&str> = full_segs.iter().map(String::as_str).collect();
            let rhs = rhs_owned.as_str();
            match seg_refs.as_slice() {
                ["workspace", "members"] => match parse_toml_string_array(rhs) {
                    Some(parsed) => members = parsed,
                    None => {
                        members.clear();
                        violations.push(format!(
                            "tools/Cargo.toml:{line_no}: [workspace] members must be a valid array of strings"
                        ));
                    }
                },
                ["workspace", "lints", "clippy"] => {
                    if let Some(inline_body) =
                        rhs.strip_prefix('{').and_then(|s| s.strip_suffix('}'))
                    {
                        for entry in split_toml_top_level_commas(inline_body) {
                            if let Some((ek, ev)) = split_once_outside_quotes(entry.trim(), '=') {
                                let ev = ev.trim();
                                let e_segs = split_toml_key_segments(ek);
                                let e_refs: Vec<&str> = e_segs.iter().map(String::as_str).collect();
                                match e_refs.as_slice() {
                                    ["disallowed_types" | "disallowed-types"] => {
                                        match toml_lint_priority(ev) {
                                            Ok(prio) => {
                                                disallowed_types_prio = prio;
                                                if prio < 0 {
                                                    violations.push(
                                                    "tools/Cargo.toml: `[workspace.lints.clippy]` `disallowed_types` must not set a negative `priority`"
                                                        .to_string(),
                                                );
                                                }
                                            }
                                            Err(err) => {
                                                violations.push(format!(
                                                "tools/Cargo.toml: `[workspace.lints.clippy]` `disallowed_types` has {err}"
                                            ));
                                            }
                                        }
                                        if toml_lint_value_is_deny(ev) {
                                            has_deny = true;
                                        } else {
                                            violations.push(
                                            "tools/Cargo.toml: `[workspace.lints.clippy]` `disallowed_types` must be set to `deny` or `forbid` (non-deny level is forbidden)"
                                                .to_string(),
                                        );
                                        }
                                    }
                                    ["disallowed_types" | "disallowed-types", "level"] => {
                                        if parse_toml_string_literal(ev).is_some_and(|val| {
                                            matches!(val.as_str(), "deny" | "forbid")
                                        }) {
                                            has_deny = true;
                                        } else {
                                            violations.push(
                                            "tools/Cargo.toml: `[workspace.lints.clippy]` `disallowed_types` must be set to `deny` or `forbid` (non-deny level is forbidden)"
                                                .to_string(),
                                        );
                                        }
                                    }
                                    ["disallowed_types" | "disallowed-types", "priority"] => {
                                        if let Some(p) = parse_toml_i64(ev) {
                                            disallowed_types_prio = p;
                                            if p < 0 {
                                                violations.push(
                                                "tools/Cargo.toml: `[workspace.lints.clippy]` `disallowed_types` must not set a negative `priority`"
                                                    .to_string(),
                                            );
                                            }
                                        } else {
                                            violations.push(format!(
                                            "tools/Cargo.toml: `[workspace.lints.clippy]` `disallowed_types` has invalid integer `priority` value `{}`",
                                            ev.trim()
                                        ));
                                        }
                                    }
                                    [group @ ("all" | "style")] => {
                                        let is_non_deny = !toml_lint_value_is_deny(ev);
                                        if is_non_deny {
                                            if *group == "all" {
                                                clippy_all_non_deny = true;
                                            } else {
                                                clippy_style_non_deny = true;
                                            }
                                        }
                                        match toml_lint_priority(ev) {
                                            Ok(prio) => {
                                                if *group == "all" {
                                                    clippy_all_prio = prio;
                                                } else {
                                                    clippy_style_prio = prio;
                                                }
                                            }
                                            Err(err) => {
                                                violations.push(format!(
                                                "tools/Cargo.toml: `[workspace.lints.clippy]` `{group}` has {err}"
                                            ));
                                            }
                                        }
                                    }
                                    [group @ ("all" | "style"), "level"] => {
                                        let is_non_deny = !parse_toml_string_literal(ev)
                                            .is_some_and(|val| {
                                                matches!(val.as_str(), "deny" | "forbid")
                                            });
                                        if is_non_deny {
                                            if *group == "all" {
                                                clippy_all_non_deny = true;
                                            } else {
                                                clippy_style_non_deny = true;
                                            }
                                        }
                                    }
                                    [group @ ("all" | "style"), "priority"] => {
                                        if let Some(p) = parse_toml_i64(ev) {
                                            if *group == "all" {
                                                clippy_all_prio = p;
                                            } else {
                                                clippy_style_prio = p;
                                            }
                                        } else {
                                            violations.push(format!(
                                            "tools/Cargo.toml: `[workspace.lints.clippy]` `{group}` has invalid integer `priority` value `{}`",
                                            ev.trim()
                                        ));
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                ["workspace", "lints", "rust"] => {
                    if let Some(inline_body) =
                        rhs.strip_prefix('{').and_then(|s| s.strip_suffix('}'))
                    {
                        for entry in split_toml_top_level_commas(inline_body) {
                            if let Some((ek, ev)) = split_once_outside_quotes(entry.trim(), '=') {
                                let ev = ev.trim();
                                let e_segs = split_toml_key_segments(ek);
                                let e_refs: Vec<&str> = e_segs.iter().map(String::as_str).collect();
                                match e_refs.as_slice() {
                                    ["warnings"] if !toml_lint_value_is_deny(ev) => {
                                        violations.push(
                                        "tools/Cargo.toml: `[workspace.lints.rust]` `warnings` must not override `disallowed_types` with a non-deny level"
                                            .to_string(),
                                    );
                                    }
                                    ["warnings", "level"]
                                        if !parse_toml_string_literal(ev).is_some_and(|val| {
                                            matches!(val.as_str(), "deny" | "forbid")
                                        }) =>
                                    {
                                        violations.push(
                                        "tools/Cargo.toml: `[workspace.lints.rust]` `warnings` must not override `disallowed_types` with a non-deny level"
                                            .to_string(),
                                    );
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                ["workspace", "lints", "clippy", "disallowed_types" | "disallowed-types"] => {
                    match toml_lint_priority(rhs) {
                        Ok(prio) => {
                            disallowed_types_prio = prio;
                            if prio < 0 {
                                violations.push(
                                "tools/Cargo.toml: `[workspace.lints.clippy]` `disallowed_types` must not set a negative `priority`"
                                    .to_string(),
                            );
                            }
                        }
                        Err(err) => {
                            violations.push(format!(
                            "tools/Cargo.toml: `[workspace.lints.clippy]` `disallowed_types` has {err}"
                        ));
                        }
                    }
                    if toml_lint_value_is_deny(rhs) {
                        has_deny = true;
                    } else {
                        violations.push(
                        "tools/Cargo.toml: `[workspace.lints.clippy]` `disallowed_types` must be set to `deny` or `forbid` (non-deny level is forbidden)"
                            .to_string(),
                    );
                    }
                }
                ["workspace", "lints", "clippy", "disallowed_types" | "disallowed-types", "level"] => {
                    if parse_toml_string_literal(rhs)
                        .is_some_and(|val| matches!(val.as_str(), "deny" | "forbid"))
                    {
                        has_deny = true;
                    } else {
                        violations.push(
                        "tools/Cargo.toml: `[workspace.lints.clippy]` `disallowed_types` must be set to `deny` or `forbid` (non-deny level is forbidden)"
                            .to_string(),
                    );
                    }
                }
                ["workspace", "lints", "clippy", "disallowed_types" | "disallowed-types", "priority"] => {
                    if let Some(p) = parse_toml_i64(rhs) {
                        disallowed_types_prio = p;
                        if p < 0 {
                            violations.push(
                            "tools/Cargo.toml: `[workspace.lints.clippy]` `disallowed_types` must not set a negative `priority`"
                                .to_string(),
                        );
                        }
                    } else {
                        violations.push(format!(
                        "tools/Cargo.toml: `[workspace.lints.clippy]` `disallowed_types` has invalid integer `priority` value `{}`",
                        rhs.trim()
                    ));
                    }
                }
                ["workspace", "lints", "clippy", group @ ("all" | "style")] => {
                    let is_non_deny = !toml_lint_value_is_deny(rhs);
                    if is_non_deny {
                        if *group == "all" {
                            clippy_all_non_deny = true;
                        } else {
                            clippy_style_non_deny = true;
                        }
                    }
                    match toml_lint_priority(rhs) {
                        Ok(prio) => {
                            if *group == "all" {
                                clippy_all_prio = prio;
                            } else {
                                clippy_style_prio = prio;
                            }
                        }
                        Err(err) => {
                            violations.push(format!(
                                "tools/Cargo.toml: `[workspace.lints.clippy]` `{group}` has {err}"
                            ));
                        }
                    }
                }
                ["workspace", "lints", "clippy", group @ ("all" | "style"), "level"] => {
                    let is_non_deny = !parse_toml_string_literal(rhs)
                        .is_some_and(|val| matches!(val.as_str(), "deny" | "forbid"));
                    if is_non_deny {
                        if *group == "all" {
                            clippy_all_non_deny = true;
                        } else {
                            clippy_style_non_deny = true;
                        }
                    }
                }
                ["workspace", "lints", "clippy", group @ ("all" | "style"), "priority"] => {
                    if let Some(p) = parse_toml_i64(rhs) {
                        if *group == "all" {
                            clippy_all_prio = p;
                        } else {
                            clippy_style_prio = p;
                        }
                    } else {
                        violations.push(format!(
                        "tools/Cargo.toml: `[workspace.lints.clippy]` `{group}` has invalid integer `priority` value `{}`",
                        rhs.trim()
                    ));
                    }
                }
                ["workspace", "lints", "rust", "warnings"] => {
                    if !toml_lint_value_is_deny(rhs) {
                        violations.push(
                        "tools/Cargo.toml: `[workspace.lints.rust]` `warnings` must not override `disallowed_types` with a non-deny level"
                            .to_string(),
                    );
                    }
                }
                ["workspace", "lints", "rust", "warnings", "level"]
                    if !parse_toml_string_literal(rhs)
                        .is_some_and(|val| matches!(val.as_str(), "deny" | "forbid")) =>
                {
                    violations.push(
                    "tools/Cargo.toml: `[workspace.lints.rust]` `warnings` must not override `disallowed_types` with a non-deny level"
                        .to_string(),
                );
                }
                _ => {}
            }
        }
    }
    if clippy_all_non_deny && clippy_all_prio >= disallowed_types_prio {
        violations.push(
            "tools/Cargo.toml: `[workspace.lints.clippy]` `all` must not override `disallowed_types` with a non-deny level"
                .to_string(),
        );
    }
    if clippy_style_non_deny && clippy_style_prio >= disallowed_types_prio {
        violations.push(
            "tools/Cargo.toml: `[workspace.lints.clippy]` `style` must not override `disallowed_types` with a non-deny level"
                .to_string(),
        );
    }
    if !has_deny {
        violations.push(
            "tools/Cargo.toml: missing `[workspace.lints.clippy]` `disallowed_types = \"deny\"`"
                .to_string(),
        );
    }
    (members, has_root_package)
}

/// Returns the byte length of a TOML 1.0 multiline closing quote run (`3..=5` consecutive
/// quotes, where `run - 3` leading quotes are literal content and the last 3 close the string).
fn toml_ml_closing_quote_run(bytes: &[u8], i: usize, q: u8) -> Option<usize> {
    if i >= bytes.len() || bytes[i] != q {
        return None;
    }
    let mut run = 0usize;
    while i + run < bytes.len() && bytes[i + run] == q {
        run += 1;
    }
    if run >= 3 {
        Some(run.min(5))
    } else {
        None
    }
}

/// Skips a TOML string literal (`"""..."""`, `'''...'''`, `"..."`, or `'...'`) starting at `start`,
/// returning the byte index immediately after its closing delimiter (or `None` if unterminated).
fn skip_toml_string(bytes: &[u8], start: usize) -> Option<usize> {
    let len = bytes.len();
    if start >= len {
        return None;
    }
    let q = bytes[start];
    if q != b'"' && q != b'\'' {
        return None;
    }
    if start + 2 < len && bytes[start + 1] == q && bytes[start + 2] == q {
        let mut i = start + 3;
        while i < len {
            if q == b'"' && bytes[i] == b'\\' && i + 1 < len {
                i += 2;
                continue;
            }
            if bytes[i] == q {
                let mut run = 0usize;
                while i + run < len && bytes[i + run] == q {
                    run += 1;
                }
                if run >= 3 {
                    return Some(i + run.min(5));
                }
                i += run;
                continue;
            }
            i += 1;
        }
        return None;
    }
    let mut i = start + 1;
    while i < len {
        if q == b'"' && bytes[i] == b'\\' && i + 1 < len {
            i += 2;
            continue;
        }
        if bytes[i] == q {
            return Some(i + 1);
        }
        i += 1;
    }
    None
}

/// Decodes TOML 1.0 basic string escape sequences (`\"`, `\\`, `\b`, `\f`, `\n`, `\r`, `\t`,
/// `\uXXXX`, `\UXXXXXXXX`, and multiline line-ending backslashes).
fn decode_toml_basic_escapes(inner: &str, multiline: bool) -> String {
    let mut out = String::with_capacity(inner.len());
    let bytes = inner.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            if multiline {
                let mut ws = i + 1;
                while ws < bytes.len() && matches!(bytes[ws], b' ' | b'\t') {
                    ws += 1;
                }
                if ws < bytes.len() && matches!(bytes[ws], b'\n' | b'\r') {
                    while ws < bytes.len() && matches!(bytes[ws], b' ' | b'\t' | b'\n' | b'\r') {
                        ws += 1;
                    }
                    i = ws;
                    continue;
                }
            }
            match bytes[i + 1] {
                b'"' => {
                    out.push('"');
                    i += 2;
                }
                b'\\' => {
                    out.push('\\');
                    i += 2;
                }
                b'b' => {
                    out.push('\u{0008}');
                    i += 2;
                }
                b'f' => {
                    out.push('\u{000C}');
                    i += 2;
                }
                b'n' => {
                    out.push('\n');
                    i += 2;
                }
                b'r' => {
                    out.push('\r');
                    i += 2;
                }
                b't' => {
                    out.push('\t');
                    i += 2;
                }
                b'u' if i + 6 <= bytes.len() => {
                    if let Some(ch) = inner
                        .get(i + 2..i + 6)
                        .filter(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
                        .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                        .and_then(char::from_u32)
                    {
                        out.push(ch);
                        i += 6;
                    } else {
                        out.push('u');
                        i += 2;
                    }
                }
                b'U' if i + 10 <= bytes.len() => {
                    if let Some(ch) = inner
                        .get(i + 2..i + 10)
                        .filter(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
                        .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                        .and_then(char::from_u32)
                    {
                        out.push(ch);
                        i += 10;
                    } else {
                        out.push('U');
                        i += 2;
                    }
                }
                _ => {
                    let ch = inner[i + 1..].chars().next().unwrap_or(' ');
                    out.push(ch);
                    i += 1 + ch.len_utf8();
                }
            }
        } else {
            let ch = inner[i..].chars().next().unwrap_or(' ');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Splits a TOML array or inline-table body on top-level commas outside strings,
/// brackets, and braces.
fn split_toml_top_level_commas(s: &str) -> Vec<&str> {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut brace = 0usize;
    let mut bracket = 0usize;

    while i < len {
        match bytes[i] {
            b'"' | b'\'' => {
                i = skip_toml_string(bytes, i).unwrap_or(len);
            }
            b'{' => {
                brace += 1;
                i += 1;
            }
            b'}' => {
                brace = brace.saturating_sub(1);
                i += 1;
            }
            b'[' => {
                bracket += 1;
                i += 1;
            }
            b']' => {
                bracket = bracket.saturating_sub(1);
                i += 1;
            }
            b',' if brace == 0 && bracket == 0 => {
                parts.push(&s[start..i]);
                start = i + 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    if start < len {
        parts.push(&s[start..]);
    }
    parts
}

fn split_toml_key_path(raw: &str) -> Vec<String> {
    crate::arch_check::split_toml_key_segments(raw)
}

fn split_toml_top_level_eq(s: &str) -> Option<(&str, &str)> {
    let bytes = s.as_bytes();
    let mut in_sq = false;
    let mut in_dq = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_sq {
            if b == b'\'' {
                in_sq = false;
            }
        } else if in_dq {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_dq = false;
            }
        } else if b == b'\'' {
            in_sq = true;
        } else if b == b'"' {
            in_dq = true;
        } else if b == b'=' {
            return Some((&s[..i], &s[i + 1..]));
        }
        i += 1;
    }
    None
}

fn expand_toml_value(
    prefix: &[String],
    raw_val: &str,
    out: &mut Vec<(Vec<String>, String)>,
    depth: usize,
) {
    let val = raw_val.trim();
    if depth < 8 && val.starts_with('{') && val.ends_with('}') {
        let inner = &val[1..val.len() - 1];
        let bytes = inner.as_bytes();
        let mut start = 0usize;
        let mut brace_d = 0usize;
        let mut bracket_d = 0usize;
        let mut in_sq = false;
        let mut in_dq = false;
        let mut in_ml_sq = false;
        let mut in_ml_dq = false;
        let mut i = 0usize;
        while i <= bytes.len() {
            let at_end = i == bytes.len();
            let b = if at_end { b',' } else { bytes[i] };
            if !at_end && in_ml_sq {
                if let Some(take) = toml_ml_closing_quote_run(bytes, i, b'\'') {
                    in_ml_sq = false;
                    i += take;
                    continue;
                }
                i += 1;
                continue;
            }
            if !at_end && in_ml_dq {
                if b == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if let Some(take) = toml_ml_closing_quote_run(bytes, i, b'"') {
                    in_ml_dq = false;
                    i += take;
                    continue;
                }
                i += 1;
                continue;
            }
            if !at_end && in_sq {
                if b == b'\'' {
                    in_sq = false;
                }
                i += 1;
                continue;
            }
            if !at_end && in_dq {
                if b == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if b == b'"' {
                    in_dq = false;
                }
                i += 1;
                continue;
            }
            if !at_end {
                if i + 2 < bytes.len() && &bytes[i..i + 3] == b"'''" {
                    in_ml_sq = true;
                    i += 3;
                    continue;
                }
                if i + 2 < bytes.len() && &bytes[i..i + 3] == b"\"\"\"" {
                    in_ml_dq = true;
                    i += 3;
                    continue;
                }
                match b {
                    b'\'' => {
                        in_sq = true;
                        i += 1;
                        continue;
                    }
                    b'"' => {
                        in_dq = true;
                        i += 1;
                        continue;
                    }
                    b'{' => {
                        brace_d += 1;
                        i += 1;
                        continue;
                    }
                    b'}' => {
                        brace_d = brace_d.saturating_sub(1);
                        i += 1;
                        continue;
                    }
                    b'[' => {
                        bracket_d += 1;
                        i += 1;
                        continue;
                    }
                    b']' => {
                        bracket_d = bracket_d.saturating_sub(1);
                        i += 1;
                        continue;
                    }
                    _ => {}
                }
            }
            if (at_end || b == b',')
                && brace_d == 0
                && bracket_d == 0
                && !in_sq
                && !in_dq
                && !in_ml_sq
                && !in_ml_dq
            {
                let entry = inner[start..i].trim();
                if !entry.is_empty() {
                    if let Some((k, v)) = split_toml_top_level_eq(entry) {
                        let k_segs = split_toml_key_path(k.trim());
                        if !k_segs.is_empty() {
                            let mut full = prefix.to_vec();
                            full.extend(k_segs);
                            expand_toml_value(&full, v, out, depth + 1);
                        }
                    }
                }
                start = i + 1;
            }
            i += 1;
        }
    } else {
        out.push((prefix.to_vec(), val.to_string()));
    }
}

/// Parses a TOML manifest into flattened `(key_path, raw_value)` leaf entries,
/// handling dotted/quoted table headers, dotted keys, inline tables, and multiline statements.
fn parse_toml_leaf_entries(content: &str) -> Vec<(Vec<String>, String)> {
    let mut out = Vec::new();
    let mut section: Option<Vec<String>> = Some(Vec::new());
    let mut stmt = String::new();
    let mut brace_d = 0usize;
    let mut bracket_d = 0usize;
    let mut in_ml_dq = false;
    let mut in_ml_sq = false;

    let flush_stmt = |stmt_text: &str,
                      section: &mut Option<Vec<String>>,
                      out: &mut Vec<(Vec<String>, String)>| {
        let trimmed = stmt_text.trim();
        if trimmed.is_empty() {
            return;
        }
        if trimmed.starts_with("[[") && trimmed.ends_with("]]") && trimmed.len() >= 4 {
            let segs = split_toml_key_path(trimmed[2..trimmed.len() - 2].trim());
            *section = (!segs.is_empty()).then_some(segs);
            return;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() >= 2 {
            let segs = split_toml_key_path(trimmed[1..trimmed.len() - 1].trim());
            *section = (!segs.is_empty()).then_some(segs);
            return;
        }
        let Some(active_section) = section.as_ref() else {
            return;
        };
        if let Some((k, v)) = split_toml_top_level_eq(trimmed) {
            let k_segs = split_toml_key_path(k.trim());
            if !k_segs.is_empty() {
                let mut full = active_section.clone();
                full.extend(k_segs);
                expand_toml_value(&full, v, out, 0);
            }
        }
    };

    for raw_line in content.lines() {
        let started_in_ml = in_ml_dq || in_ml_sq;
        let mut line_clean = String::new();
        let bytes = raw_line.as_bytes();
        let mut in_sq = false;
        let mut in_dq = false;
        let mut i = 0usize;
        while i < bytes.len() {
            if in_ml_dq {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    let ch = raw_line[i + 1..].chars().next().unwrap_or(' ');
                    line_clean.push('\\');
                    line_clean.push(ch);
                    i += 1 + ch.len_utf8();
                    continue;
                }
                if let Some(take) = toml_ml_closing_quote_run(bytes, i, b'"') {
                    line_clean.push_str(&raw_line[i..i + take]);
                    in_ml_dq = false;
                    i += take;
                    continue;
                }
                let ch = raw_line[i..].chars().next().unwrap_or(' ');
                line_clean.push(ch);
                i += ch.len_utf8();
                continue;
            }
            if in_ml_sq {
                if let Some(take) = toml_ml_closing_quote_run(bytes, i, b'\'') {
                    line_clean.push_str(&raw_line[i..i + take]);
                    in_ml_sq = false;
                    i += take;
                    continue;
                }
                let ch = raw_line[i..].chars().next().unwrap_or(' ');
                line_clean.push(ch);
                i += ch.len_utf8();
                continue;
            }
            let b = bytes[i];
            if in_sq {
                if b == b'\'' {
                    in_sq = false;
                }
                let ch = raw_line[i..].chars().next().unwrap_or(' ');
                line_clean.push(ch);
                i += ch.len_utf8();
                continue;
            }
            if in_dq {
                if b == b'\\' && i + 1 < bytes.len() {
                    let ch = raw_line[i + 1..].chars().next().unwrap_or(' ');
                    line_clean.push('\\');
                    line_clean.push(ch);
                    i += 1 + ch.len_utf8();
                    continue;
                }
                if b == b'"' {
                    in_dq = false;
                }
                let ch = raw_line[i..].chars().next().unwrap_or(' ');
                line_clean.push(ch);
                i += ch.len_utf8();
                continue;
            }
            if b == b'#' {
                break;
            }
            if i + 2 < bytes.len() && &bytes[i..i + 3] == b"\"\"\"" {
                in_ml_dq = true;
                line_clean.push_str("\"\"\"");
                i += 3;
                continue;
            }
            if i + 2 < bytes.len() && &bytes[i..i + 3] == b"'''" {
                in_ml_sq = true;
                line_clean.push_str("'''");
                i += 3;
                continue;
            }
            match b {
                b'\'' => in_sq = true,
                b'"' => in_dq = true,
                b'{' => brace_d += 1,
                b'}' => brace_d = brace_d.saturating_sub(1),
                b'[' => bracket_d += 1,
                b']' => bracket_d = bracket_d.saturating_sub(1),
                _ => {}
            }
            let ch = raw_line[i..].chars().next().unwrap_or(' ');
            line_clean.push(ch);
            i += ch.len_utf8();
        }
        if !stmt.is_empty() {
            stmt.push('\n');
        }
        if started_in_ml {
            stmt.push_str(&line_clean);
        } else if in_ml_dq || in_ml_sq {
            stmt.push_str(line_clean.trim_start());
        } else {
            stmt.push_str(line_clean.trim());
        }
        if brace_d == 0 && bracket_d == 0 && !in_ml_dq && !in_ml_sq {
            flush_stmt(&stmt, &mut section, &mut out);
            stmt.clear();
        }
    }
    if !stmt.is_empty() {
        flush_stmt(&stmt, &mut section, &mut out);
    }
    out
}

pub(crate) fn parse_toml_string_literal(raw: &str) -> Option<String> {
    let val = raw.trim();
    if val.is_empty() || skip_toml_string(val.as_bytes(), 0) != Some(val.len()) {
        return None;
    }
    if val.starts_with("\"\"\"") {
        let mut inner = val
            .strip_prefix("\"\"\"")
            .and_then(|s| s.strip_suffix("\"\"\""))?;
        if let Some(rest) = inner.strip_prefix("\r\n") {
            inner = rest;
        } else if let Some(rest) = inner.strip_prefix('\n') {
            inner = rest;
        }
        return Some(decode_toml_basic_escapes(inner, true));
    }
    if val.starts_with("'''") {
        let mut inner = val
            .strip_prefix("'''")
            .and_then(|s| s.strip_suffix("'''"))?;
        if let Some(rest) = inner.strip_prefix("\r\n") {
            inner = rest;
        } else if let Some(rest) = inner.strip_prefix('\n') {
            inner = rest;
        }
        return Some(inner.to_string());
    }
    if let Some(inner) = val.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        Some(decode_toml_basic_escapes(inner, false))
    } else {
        val.strip_prefix('\'')
            .and_then(|s| s.strip_suffix('\''))
            .map(ToString::to_string)
    }
}

fn parse_toml_string_field_full(stmt: &str, key: &str) -> Option<String> {
    let (lhs, val) = split_once_outside_quotes(stmt, '=')?;
    let segs = split_toml_key_segments(lhs);
    if segs.len() == 1 && segs[0] == key {
        parse_toml_string_literal(val)
    } else {
        None
    }
}

fn extract_toml_array_body(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let after_open = trimmed.strip_prefix('[')?;
    let bytes = after_open.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut depth = 1usize;
    while i < len {
        match bytes[i] {
            b'"' | b'\'' => {
                i = skip_toml_string(bytes, i).unwrap_or(len);
            }
            b'[' => {
                depth += 1;
                i += 1;
            }
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&after_open[..i]);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

fn parse_disallowed_type_paths(raw: &str) -> Vec<String> {
    let Some(body) = extract_toml_array_body(raw) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for raw_item in split_toml_top_level_commas(body) {
        let item = raw_item.trim();
        if item.is_empty() {
            continue;
        }
        if let Some(s) = parse_toml_string_literal(item) {
            paths.push(s);
        } else if let Some(table_body) = item.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
            for kv in split_toml_top_level_commas(table_body) {
                if let Some(path_val) = parse_toml_string_field_full(kv.trim(), "path") {
                    paths.push(path_val);
                }
            }
        }
    }
    paths
}

fn check_tools_clippy_toml(tools_dir: &Path, violations: &mut Vec<String>) {
    let path = tools_dir.join("clippy.toml");
    match check_file_not_symlink(&path) {
        Ok(true) => {}
        Ok(false) => {
            violations.push("tools/clippy.toml: failed reading file: file missing".to_string());
            return;
        }
        Err(err) => {
            violations.push(format!("tools/clippy.toml: {err}"));
            return;
        }
    }
    let content = match crate::read_regular_to_string_nofollow(&path) {
        Ok(c) => c,
        Err(err) => {
            violations.push(format!("tools/clippy.toml: failed reading file: {err}"));
            return;
        }
    };
    let mut in_root = true;
    let mut in_disallowed_types_array = false;
    let mut has_hashmap = false;
    let mut has_hashset = false;
    for (_, stmt) in combine_multiline_toml_statements(&content) {
        if stmt.starts_with('[') && stmt.ends_with(']') {
            in_root = false;
            if stmt.starts_with("[[") && stmt.ends_with("]]") && stmt.len() >= 4 {
                let segs = split_toml_key_segments(&stmt[2..stmt.len() - 2]);
                in_disallowed_types_array = segs.len() == 1 && segs[0] == "disallowed-types";
            } else {
                in_disallowed_types_array = false;
            }
            continue;
        }
        if in_disallowed_types_array {
            if let Some(item) = parse_toml_string_field_full(&stmt, "path") {
                if item == "std::collections::HashMap" {
                    has_hashmap = true;
                }
                if item == "std::collections::HashSet" {
                    has_hashset = true;
                }
            }
            continue;
        }
        if !in_root {
            continue;
        }
        let Some((lhs, val)) = split_once_outside_quotes(&stmt, '=') else {
            continue;
        };
        let lhs_segs = split_toml_key_segments(lhs);
        if lhs_segs.len() != 1 || lhs_segs[0] != "disallowed-types" {
            continue;
        }
        for item in parse_disallowed_type_paths(val) {
            if item == "std::collections::HashMap" {
                has_hashmap = true;
            }
            if item == "std::collections::HashSet" {
                has_hashset = true;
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

fn check_no_shadowing_clippy_configs(
    repo_root: &Path,
    tools_dir: &Path,
    dir: &Path,
    violations: &mut Vec<String>,
) {
    check_no_shadowing_clippy_configs_inner(repo_root, tools_dir, dir, 0, violations);
}

fn check_no_shadowing_clippy_configs_inner(
    repo_root: &Path,
    tools_dir: &Path,
    dir: &Path,
    depth: usize,
    violations: &mut Vec<String>,
) {
    if depth > MAX_TOOLS_DIR_DEPTH {
        let rel = dir
            .strip_prefix(repo_root)
            .unwrap_or(dir)
            .to_string_lossy()
            .replace('\\', "/");
        violations.push(format!(
            "{rel}: directory nesting exceeds maximum depth ({MAX_TOOLS_DIR_DEPTH}) during clippy config check"
        ));
        return;
    }
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(err) => {
            let rel = dir
                .strip_prefix(repo_root)
                .unwrap_or(dir)
                .to_string_lossy()
                .replace('\\', "/");
            violations.push(format!(
                "{rel}: failed reading directory for clippy config check: {err}"
            ));
            return;
        }
    };
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in entries {
        match entry {
            Ok(e) => paths.push(e.path()),
            Err(err) => violations.push(format!(
                "tools/: dir entry error during clippy config check: {err}"
            )),
        }
    }
    paths.sort();
    let allowed_root_clippy = tools_dir.join("clippy.toml");
    for path in paths {
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(err) => {
                violations.push(format!(
                    "tools/: symlink_metadata failed for {}: {err}",
                    path.display()
                ));
                continue;
            }
        };
        let name = path.file_name().and_then(|n| n.to_str());
        if matches!(name, Some("clippy.toml" | ".clippy.toml")) {
            let rel = path
                .strip_prefix(repo_root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            if path != allowed_root_clippy {
                violations.push(format!(
                    "{rel}: shadowing clippy config is forbidden (only `tools/clippy.toml` is permitted)"
                ));
            } else if meta.file_type().is_symlink() {
                violations.push(format!("{rel}: symlinked clippy config is forbidden"));
            }
            continue;
        }
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            if name == Some(".git")
                || (name == Some("target")
                    && (dir == tools_dir
                        || fs::symlink_metadata(dir.join("Cargo.toml")).is_ok_and(|m| m.is_file())))
            {
                continue;
            }
            check_no_shadowing_clippy_configs_inner(
                repo_root,
                tools_dir,
                &path,
                depth + 1,
                violations,
            );
        }
    }
}

fn crate_inherits_workspace_lints(stmts: &[(usize, String)]) -> bool {
    let mut section_segs: Vec<String> = Vec::new();
    for (_, stmt) in stmts {
        if stmt.starts_with('[') && stmt.ends_with(']') {
            if stmt.starts_with("[[") && stmt.ends_with("]]") {
                section_segs = vec!["[[".to_string()];
            } else {
                let parsed = split_toml_key_segments(&stmt[1..stmt.len() - 1]);
                section_segs = if parsed.is_empty() {
                    vec!["[invalid]".to_string()]
                } else {
                    parsed
                };
            }
            continue;
        }
        let Some((lhs, rhs)) = split_once_outside_quotes(stmt, '=') else {
            continue;
        };
        let lhs_segs = split_toml_key_segments(lhs);
        if lhs_segs.is_empty() {
            continue;
        }
        let mut full_segs = section_segs.clone();
        full_segs.extend(lhs_segs);
        let seg_refs: Vec<&str> = full_segs.iter().map(String::as_str).collect();
        let rhs = rhs.trim();
        if seg_refs.as_slice() == ["lints", "workspace"] && rhs == "true" {
            return true;
        }
        if seg_refs.as_slice() == ["lints"] {
            if let Some(body) = rhs.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                for entry in split_toml_top_level_commas(body) {
                    if let Some((ek, ev)) = split_once_outside_quotes(entry.trim(), '=') {
                        let e_segs = split_toml_key_segments(ek);
                        if e_segs.len() == 1 && e_segs[0] == "workspace" && ev.trim() == "true" {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

fn extract_inline_table_string_field(inline_table: &str, key: &str) -> Option<String> {
    let body = inline_table.trim().strip_prefix('{')?.strip_suffix('}')?;
    for entry in split_toml_top_level_commas(body) {
        if let Some((ek, ev)) = split_once_outside_quotes(entry.trim(), '=') {
            let segs = split_toml_key_segments(ek);
            if segs.len() == 1 && segs[0] == key {
                return parse_toml_string_literal(ev.trim());
            }
        }
    }
    None
}

fn validate_explicit_crate_target(cdir: &Path, rel: &str) -> Result<Option<PathBuf>, String> {
    let rel = rel.trim();
    if rel.is_empty() {
        return Ok(None);
    }
    let normalized = rel.replace('\\', "/");
    let rel_path = Path::new(&normalized);
    if rel_path.components().any(|c| {
        matches!(
            c,
            std::path::Component::ParentDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_)
        )
    }) {
        return Err(format!(
            "{}: target path `{rel}` escapes crate directory",
            cdir.display()
        ));
    }
    let normal_components: Vec<&std::ffi::OsStr> = rel_path
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s),
            _ => None,
        })
        .collect();
    if normal_components.is_empty() {
        return Ok(None);
    }
    let has_forbidden_dir = normal_components.iter().enumerate().any(|(idx, c)| {
        if *c == std::ffi::OsStr::new(".git") {
            return true;
        }
        if *c == std::ffi::OsStr::new("target") {
            if idx == 0 {
                return true;
            }
            let mut prefix_dir = cdir.to_path_buf();
            for comp in &normal_components[..idx] {
                prefix_dir.push(comp);
            }
            return prefix_dir.join("Cargo.toml").exists();
        }
        false
    });
    if has_forbidden_dir {
        return Err(format!(
            "{}: target path `{rel}` must not reside under Cargo `target/` or `.git/` directory",
            cdir.display()
        ));
    }
    let mut cur = cdir.to_path_buf();
    for comp in &normal_components[..normal_components.len() - 1] {
        cur.push(comp);
        if !check_dir_not_symlink(&cur)? {
            return Ok(None);
        }
    }
    let candidate = cur.join(normal_components[normal_components.len() - 1]);
    if !check_file_not_symlink(&candidate)? {
        return Ok(None);
    }
    let canonical_cdir = fs::canonicalize(cdir)
        .map_err(|e| format!("canonicalize {} failed: {e}", cdir.display()))?;
    let canonical_candidate = fs::canonicalize(&candidate)
        .map_err(|e| format!("canonicalize {} failed: {e}", candidate.display()))?;
    if !canonical_candidate.starts_with(&canonical_cdir) {
        return Err(format!(
            "{}: canonical target path `{}` escapes crate directory `{}`",
            cdir.display(),
            canonical_candidate.display(),
            canonical_cdir.display()
        ));
    }
    Ok(Some(candidate))
}

fn collect_crate_root_targets_with_statements(
    cdir: &Path,
    manifest_stmts: Option<&[(usize, String)]>,
    out: &mut Vec<PathBuf>,
) -> Result<(), String> {
    let _ = check_dir_not_symlink(&cdir.join("src"))?;
    for rel in ["src/lib.rs", "src/main.rs", "build.rs"] {
        let candidate = cdir.join(rel);
        if check_file_not_symlink(&candidate)? {
            out.push(candidate);
        }
    }
    for sub in ["src/bin", "tests", "examples", "benches"] {
        let sub_dir = cdir.join(sub);
        if check_dir_not_symlink(&sub_dir)? {
            let entries = fs::read_dir(&sub_dir)
                .map_err(|e| format!("read_dir {} failed: {e}", sub_dir.display()))?;
            let mut targets = Vec::new();
            for entry in entries {
                let entry =
                    entry.map_err(|e| format!("dir entry error in {}: {e}", sub_dir.display()))?;
                let path = entry.path();
                let meta = fs::symlink_metadata(&path)
                    .map_err(|e| format!("symlink_metadata failed for {}: {e}", path.display()))?;
                if meta.file_type().is_symlink() {
                    return Err(format!("symlink is forbidden: {}", path.display()));
                }
                if meta.is_file() {
                    if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                        targets.push(path);
                    }
                } else if meta.is_dir() {
                    let main_rs = path.join("main.rs");
                    if check_file_not_symlink(&main_rs)? {
                        targets.push(main_rs);
                    }
                } else {
                    return Err(format!("non-regular file is forbidden: {}", path.display()));
                }
            }
            targets.sort();
            out.extend(targets);
        }
    }
    let decoded_owned;
    let stmts_opt = if let Some(stmts) = manifest_stmts {
        Some(stmts)
    } else {
        let manifest_path = cdir.join("Cargo.toml");
        if check_file_not_symlink(&manifest_path)? {
            let manifest = crate::read_regular_to_string_nofollow(&manifest_path)
                .map_err(|e| format!("read {} failed: {e}", manifest_path.display()))?;
            decoded_owned = combine_multiline_toml_statements(&manifest);
            Some(decoded_owned.as_slice())
        } else {
            None
        }
    };
    if let Some(stmts) = stmts_opt {
        let mut section_segs: Vec<String> = Vec::new();
        let mut explicit_targets = Vec::new();
        for (_, stmt) in stmts {
            if stmt.starts_with('[') && stmt.ends_with(']') {
                let parsed = if let Some(inner) =
                    stmt.strip_prefix("[[").and_then(|s| s.strip_suffix("]]"))
                {
                    split_toml_key_segments(inner)
                } else {
                    split_toml_key_segments(&stmt[1..stmt.len() - 1])
                };
                section_segs = if parsed.is_empty() {
                    vec!["[invalid]".to_string()]
                } else {
                    parsed
                };
                continue;
            }
            let Some((lhs, rhs)) = split_once_outside_quotes(stmt, '=') else {
                continue;
            };
            let lhs_segs = split_toml_key_segments(lhs);
            if lhs_segs.is_empty() {
                continue;
            }
            let mut full_segs = section_segs.clone();
            full_segs.extend(lhs_segs);
            let seg_refs: Vec<&str> = full_segs.iter().map(String::as_str).collect();
            let rhs = rhs.trim();

            let mut rel_targets: Vec<String> = Vec::new();
            match seg_refs.as_slice() {
                ["lib", "path"]
                | ["bin", "path"]
                | ["test", "path"]
                | ["example", "path"]
                | ["bench", "path"]
                | ["package", "build"] => {
                    if let Some(rel) = parse_toml_string_literal(rhs) {
                        rel_targets.push(rel);
                    }
                }
                ["lib"] => {
                    if let Some(rel) = extract_inline_table_string_field(rhs, "path") {
                        rel_targets.push(rel);
                    }
                }
                ["package"] => {
                    if let Some(rel) = extract_inline_table_string_field(rhs, "build") {
                        rel_targets.push(rel);
                    }
                }
                ["bin"] | ["test"] | ["example"] | ["bench"] => {
                    if let Some(arr_body) = extract_toml_array_body(rhs) {
                        for elem in split_toml_top_level_commas(arr_body) {
                            if let Some(rel) = extract_inline_table_string_field(elem, "path") {
                                rel_targets.push(rel);
                            }
                        }
                    } else if let Some(rel) = extract_inline_table_string_field(rhs, "path") {
                        rel_targets.push(rel);
                    }
                }
                _ => {}
            }
            for rel in rel_targets {
                if let Some(candidate) = validate_explicit_crate_target(cdir, &rel)? {
                    explicit_targets.push(candidate);
                }
            }
        }
        explicit_targets.sort();
        for target in explicit_targets {
            if !out.contains(&target) {
                out.push(target);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
fn collect_crate_root_targets(cdir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    collect_crate_root_targets_with_statements(cdir, None, out)
}

fn resolve_workspace_member_dirs(
    tools_dir: &Path,
    members: &[String],
    violations: &mut Vec<String>,
) -> Vec<PathBuf> {
    for member in members {
        let rel_member = member.trim();
        if rel_member.is_empty() {
            continue;
        }
        let normalized = rel_member.replace('\\', "/");
        if Path::new(&normalized).components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        }) {
            violations.push(format!(
                "tools/Cargo.toml: workspace member `{rel_member}` escapes `tools/`"
            ));
            continue;
        }
        if Path::new(&normalized)
            .components()
            .any(|c| matches!(c, std::path::Component::Normal(s) if s == "target"))
        {
            violations.push(format!(
                "tools/Cargo.toml: workspace member `{rel_member}` must not reference `target/`"
            ));
            continue;
        }
        let segments: Vec<&str> = normalized.split('/').filter(|s| !s.is_empty()).collect();
        let mut norm_target_segs: Vec<&str> = Vec::with_capacity(segments.len());
        for &seg in &segments {
            if seg == "." {
                continue;
            }
            if seg == "**" && norm_target_segs.last() == Some(&"**") {
                continue;
            }
            norm_target_segs.push(seg);
        }
        let is_glob =
            rel_member.contains('*') || rel_member.contains('?') || rel_member.contains('[');
        if is_glob && pattern_matches_crate_under_target(tools_dir, &norm_target_segs, false, 0) {
            violations.push(format!(
                "tools/Cargo.toml: workspace member `{rel_member}` must not reference `target/`"
            ));
        }
    }
    if members.is_empty() {
        return Vec::new();
    }
    match crate::resolve_workspace_member_dirs(tools_dir) {
        Ok(mut crate_dirs) => {
            crate_dirs.sort();
            crate_dirs.dedup();
            crate_dirs
        }
        Err(err) => {
            violations.push(format!("tools/Cargo.toml: {err}"));
            Vec::new()
        }
    }
}

fn pattern_matches_crate_under_target(
    dir: &Path,
    segments: &[&str],
    passed_target: bool,
    depth: usize,
) -> bool {
    if depth > MAX_TOOLS_DIR_DEPTH {
        return passed_target;
    }
    let Some((&seg, rest)) = segments.split_first() else {
        if !passed_target {
            return false;
        }
        let manifest = dir.join("Cargo.toml");
        return match fs::symlink_metadata(&manifest) {
            Ok(meta) => meta.is_file() || meta.file_type().is_symlink(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Err(_) => true,
        };
    };
    if seg == "." {
        return pattern_matches_crate_under_target(dir, rest, passed_target, depth);
    }
    if seg == "**" {
        if pattern_matches_crate_under_target(dir, rest, passed_target, depth) {
            return true;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return passed_target;
        };
        for entry_res in entries {
            let Ok(entry) = entry_res else {
                if passed_target {
                    return true;
                }
                continue;
            };
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                if passed_target {
                    return true;
                }
                continue;
            };
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                if passed_target {
                    return true;
                }
                continue;
            };
            if name_str == ".git" {
                continue;
            }
            let next_target = passed_target || name_str == "target";
            if meta.file_type().is_symlink() {
                if next_target {
                    return true;
                }
                continue;
            }
            if !meta.is_dir() {
                continue;
            }
            if pattern_matches_crate_under_target(&path, segments, next_target, depth + 1) {
                return true;
            }
        }
        return false;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return passed_target;
    };
    for entry_res in entries {
        let Ok(entry) = entry_res else {
            if passed_target {
                return true;
            }
            continue;
        };
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            if passed_target {
                return true;
            }
            continue;
        };
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            if passed_target {
                return true;
            }
            continue;
        };
        if name_str == ".git" || !crate::arch_check::glob_segment_matches(seg, name_str) {
            continue;
        }
        let next_target = passed_target || name_str == "target";
        if meta.file_type().is_symlink() {
            if next_target {
                return true;
            }
            continue;
        }
        if !meta.is_dir() {
            continue;
        }
        if pattern_matches_crate_under_target(&path, rest, next_target, depth + 1) {
            return true;
        }
    }
    false
}

fn check_tools_rs_file(
    repo_root: &Path,
    file: &Path,
    is_root_target: bool,
    violations: &mut Vec<String>,
) {
    let rel = file
        .strip_prefix(repo_root)
        .unwrap_or(file)
        .to_string_lossy()
        .replace('\\', "/");
    match crate::read_regular_to_string_nofollow(file) {
        Ok(content) => {
            let first = content.lines().next().unwrap_or("");
            if first != "// SPDX-License-Identifier: GPL-3.0-or-later" {
                violations.push(format!(
                    "{rel}: line 1 must be `// SPDX-License-Identifier: GPL-3.0-or-later`"
                ));
            }
            let needs_hygiene_scan = ["HashMap", "HashSet", "clippy", "warnings"]
                .iter()
                .any(|kw| content.contains(kw));
            if !is_root_target && !needs_hygiene_scan {
                return;
            }
            let cleaned = match preprocess_rust_source(&content, false, true) {
                Ok(cleaned) => cleaned,
                Err(err) => {
                    violations.push(format!("{rel}: failed parsing Rust source: {err}"));
                    return;
                }
            };
            if is_root_target && !has_forbid_unsafe_code(&cleaned) {
                violations.push(format!(
                    "{rel}: missing crate-level `#![forbid(unsafe_code)]`"
                ));
            }
            if !needs_hygiene_scan {
                return;
            }
            let (has_hash_collection, has_allow_override) = scan_tools_hygiene_tokens(&cleaned);
            if has_hash_collection {
                violations.push(format!(
                    "{rel}: forbidden non-deterministic `HashMap`/`HashSet` usage in tools workspace"
                ));
            }
            if has_allow_override {
                violations.push(format!(
                    "{rel}: forbidden `allow`/`expect`/`warn(clippy::disallowed_types)` override in tools workspace"
                ));
            }
        }
        Err(err) => violations.push(format!("{rel}: failed reading file: {err}")),
    }
}

fn check_tools_workspace_hygiene(repo_root: &Path) -> Phase3GateReport {
    let tools_dir = repo_root.join("tools");
    let mut violations = Vec::new();
    let mut checked = 0usize;

    match check_dir_not_symlink(&tools_dir) {
        Ok(true) => {}
        Ok(false) => {
            return Phase3GateReport {
                rule: "TOOLS_WORKSPACE_HYGIENE",
                passed: false,
                items_checked: 0,
                violations: vec!["tools/: directory missing".to_string()],
            };
        }
        Err(err) => {
            return Phase3GateReport {
                rule: "TOOLS_WORKSPACE_HYGIENE",
                passed: false,
                items_checked: 0,
                violations: vec![format!("tools/: {err}")],
            };
        }
    }

    let (members, has_root_package) = check_tools_workspace_cargo_toml(&tools_dir, &mut violations);
    check_tools_clippy_toml(&tools_dir, &mut violations);
    check_no_shadowing_clippy_configs(repo_root, &tools_dir, &tools_dir, &mut violations);

    let mut crate_dirs = resolve_workspace_member_dirs(&tools_dir, &members, &mut violations);
    if has_root_package {
        crate_dirs.push(tools_dir.clone());
    }
    let mut discovered_dirs = Vec::new();
    if let Err(err) = collect_tools_manifest_dirs(&tools_dir, &tools_dir, &mut discovered_dirs) {
        violations.push(format!("tools/: {err}"));
    }
    crate_dirs.extend(discovered_dirs);
    crate_dirs.sort();
    let mut seen_canon: BTreeSet<PathBuf> = BTreeSet::new();
    crate_dirs.retain(|d| seen_canon.insert(fs::canonicalize(d).unwrap_or_else(|_| d.clone())));
    if crate_dirs.is_empty() {
        violations.push("tools/: no workspace crates found".to_string());
    }

    let canonical_repo_root =
        fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let mut root_targets: BTreeSet<PathBuf> = BTreeSet::new();
    for cdir in &crate_dirs {
        let manifest_path = cdir.join("Cargo.toml");
        let manifest_rel = manifest_path
            .strip_prefix(repo_root)
            .unwrap_or(&manifest_path)
            .to_string_lossy()
            .replace('\\', "/");
        let manifest_stmts = match crate::read_regular_to_string_nofollow(&manifest_path) {
            Ok(cargo_toml) => {
                let stmts = combine_multiline_toml_statements(&cargo_toml);
                if !crate_inherits_workspace_lints(&stmts) {
                    violations.push(format!(
                        "{manifest_rel}: missing `[lints]` `workspace = true`"
                    ));
                }
                Some(stmts)
            }
            Err(err) => {
                violations.push(format!("{manifest_rel}: failed reading file: {err}"));
                None
            }
        };

        let mut crate_root_targets = Vec::new();
        if let Err(err) = collect_crate_root_targets_with_statements(
            cdir,
            Some(manifest_stmts.as_deref().unwrap_or(&[])),
            &mut crate_root_targets,
        ) {
            violations.push(err);
        }
        if crate_root_targets.is_empty() {
            let cdir_rel = cdir
                .strip_prefix(repo_root)
                .unwrap_or(cdir)
                .to_string_lossy()
                .replace('\\', "/");
            violations.push(format!(
                "{cdir_rel}: no crate root targets (`src/lib.rs`, `src/main.rs`, `src/bin/*.rs`, `src/bin/*/main.rs`, `build.rs`) found"
            ));
        }
        root_targets.extend(
            crate_root_targets
                .into_iter()
                .map(|p| fs::canonicalize(&p).unwrap_or(p)),
        );
    }

    // Scan all `.rs` files in `tools/` (early-pruning any `target/` directory) for SPDX headers,
    // crate-level `#![forbid(unsafe_code)]` on root targets, `HashMap`/`HashSet`, and
    // `allow(clippy::disallowed_types)`.
    let mut all_tools_rs = Vec::new();
    if let Err(err) = collect_tools_rs_files(&tools_dir, &mut all_tools_rs) {
        violations.push(format!("tools/: {err}"));
    }
    for path in &mut all_tools_rs {
        if let Ok(canon) = fs::canonicalize(&*path) {
            *path = canon;
        }
    }
    all_tools_rs.sort();
    all_tools_rs.dedup();

    for file in all_tools_rs {
        checked += 1;
        let is_root_target = root_targets.remove(&file);
        check_tools_rs_file(&canonical_repo_root, &file, is_root_target, &mut violations);
    }

    for target in root_targets {
        checked += 1;
        check_tools_rs_file(&canonical_repo_root, &target, true, &mut violations);
    }

    Phase3GateReport {
        rule: "TOOLS_WORKSPACE_HYGIENE",
        passed: violations.is_empty(),
        items_checked: checked,
        violations,
    }
}

/// Extracts quoted strings from a TOML string array literal `[ "a", 'b', ... ]`.
/// Returns `None` if the input is not a valid string-only TOML array.
fn parse_toml_string_array(raw: &str) -> Option<Vec<String>> {
    let trimmed = raw.trim();
    let inner = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))?;
    let bytes = inner.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut items = Vec::new();
    let mut expect_elem = true;
    while i < len {
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }
        if !expect_elem {
            if bytes[i] == b',' {
                i += 1;
                expect_elem = true;
                continue;
            }
            return None;
        }
        match bytes[i] {
            b'"' | b'\'' => {
                let end = skip_toml_string(bytes, i)?;
                let val = parse_toml_string_literal(&inner[i..end])?;
                items.push(val);
                i = end;
                expect_elem = false;
            }
            _ => return None,
        }
    }
    Some(items)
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
    let stmts = combine_multiline_toml_statements(content);

    let mut current: Option<TraceabilityEntry> = None;
    let mut in_requirement_subtable = false;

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
                let norm_id = id.trim();
                if norm_id != id.as_str() {
                    violations.push(format!(
                        "docs/architecture/REQUIREMENTS_TRACEABILITY.toml: v1.2.0 requirement id `{id}` at line {} has leading or trailing whitespace",
                        entry.line
                    ));
                }
                if !seen_ids.insert(norm_id.to_string()) {
                    violations.push(format!(
                        "docs/architecture/REQUIREMENTS_TRACEABILITY.toml: duplicate v1.2.0 requirement id `{norm_id}` at line {}",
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
        if let Some(inner) = stmt.strip_prefix("[[").and_then(|s| s.strip_suffix("]]")) {
            let segs = split_toml_key_segments(inner);
            if segs.len() > 1 && segs[0] == "requirement" && current.is_some() {
                in_requirement_subtable = true;
                continue;
            }
            flush_entry(&mut current);
            in_requirement_subtable = false;
            if segs.len() == 1 && segs[0] == "requirement" {
                current = Some(TraceabilityEntry {
                    line: line_no,
                    ..TraceabilityEntry::default()
                });
            }
            continue;
        }
        if stmt.starts_with('[') && stmt.ends_with(']') {
            let segs = split_toml_key_segments(&stmt[1..stmt.len() - 1]);
            if segs.len() > 1 && segs[0] == "requirement" && current.is_some() {
                in_requirement_subtable = true;
                continue;
            }
            flush_entry(&mut current);
            in_requirement_subtable = false;
            continue;
        }
        if in_requirement_subtable {
            continue;
        }
        let Some(entry) = current.as_mut() else {
            continue;
        };
        if let Some(v) = parse_toml_string_field_full(&stmt, "id") {
            entry.id = Some(v);
        } else if let Some(v) = parse_toml_string_field_full(&stmt, "component") {
            entry.component = Some(v);
        } else if let Some(v) = parse_toml_string_field_full(&stmt, "release") {
            entry.release = Some(v);
        } else if let Some((lhs, val)) = split_once_outside_quotes(&stmt, '=') {
            let lhs_segs = split_toml_key_segments(lhs);
            if lhs_segs.len() == 1 {
                match lhs_segs[0].as_str() {
                    "acceptance_tests" => {
                        entry.acceptance_tests = parse_toml_string_array(val);
                    }
                    "evidence" => {
                        entry.evidence = parse_toml_string_array(val);
                    }
                    _ => {}
                }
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
    match check_path_no_symlinks(
        repo_root,
        "docs/architecture/REQUIREMENTS_TRACEABILITY.toml",
    ) {
        Ok(Some(meta)) if meta.is_file() => {}
        Ok(_) => {
            return Phase3GateReport {
                rule: "REQUIREMENTS_TRACEABILITY_PRESENT",
                passed: false,
                items_checked: 0,
                violations: vec![
                    "docs/architecture/REQUIREMENTS_TRACEABILITY.toml: file missing".to_string(),
                ],
            };
        }
        Err(err) => {
            return Phase3GateReport {
                rule: "REQUIREMENTS_TRACEABILITY_PRESENT",
                passed: false,
                items_checked: 0,
                violations: vec![format!(
                    "docs/architecture/REQUIREMENTS_TRACEABILITY.toml: {err}"
                )],
            };
        }
    }
    match crate::read_regular_to_string_nofollow(&path) {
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

/// Loads the canonical `cargo metadata` inventory for the isolated `tools/` workspace.
pub fn load_tools_workspace_inventory(repo_root: &Path) -> Result<WorkspaceInventory, String> {
    let manifest_meta = check_path_no_symlinks(repo_root, "tools/Cargo.toml")?;
    if !manifest_meta.is_some_and(|m| m.is_file()) {
        return Err(format!(
            "tools/Cargo.toml does not exist or is not a file under {}",
            repo_root.display()
        ));
    }
    load_workspace_inventory(&repo_root.join("tools/Cargo.toml"))
}

fn validate_tools_semantic_clippy_paths(repo_root: &Path) -> Result<(), String> {
    let manifest_meta = check_path_no_symlinks(repo_root, "tools/Cargo.toml")?;
    if !manifest_meta.is_some_and(|m| m.is_file()) {
        return Err(format!(
            "tools/Cargo.toml does not exist or is not a file under {}",
            repo_root.display()
        ));
    }
    let clippy_meta = check_path_no_symlinks(repo_root, "tools/clippy.toml")?;
    if !clippy_meta.is_some_and(|m| m.is_file()) {
        return Err(format!(
            "tools/clippy.toml does not exist or is not a file under {}",
            repo_root.display()
        ));
    }
    if check_path_no_symlinks(repo_root, "tools/.clippy.toml")?.is_some() {
        return Err(format!(
            "shadowing tools/.clippy.toml is forbidden under {}",
            repo_root.display()
        ));
    }
    Ok(())
}

/// Runs compiler/Clippy semantic lint enforcement against the isolated `tools/` workspace
/// using `tools/clippy.toml` and an isolated `CARGO_TARGET_DIR`.
pub fn run_tools_semantic_clippy_check(
    repo_root: &Path,
    extra_args: &[&str],
    target_dir: &Path,
) -> Result<(), String> {
    validate_tools_semantic_clippy_paths(repo_root)?;
    run_semantic_clippy_check(
        &repo_root.join("tools/Cargo.toml"),
        &repo_root.join("tools"),
        extra_args,
        target_dir,
    )
}

/// Variant of [`run_tools_semantic_clippy_check`] that reuses an already-validated
/// `tools/Cargo.toml` workspace inventory to avoid invoking `cargo metadata` twice.
pub fn run_tools_semantic_clippy_check_with_inventory(
    repo_root: &Path,
    tools_inventory: &WorkspaceInventory,
    extra_args: &[&str],
    target_dir: &Path,
) -> Result<(), String> {
    validate_tools_semantic_clippy_paths(repo_root)?;
    run_semantic_clippy_check_with_preloaded_inventory(
        &repo_root.join("tools/Cargo.toml"),
        &repo_root.join("tools"),
        tools_inventory,
        extra_args,
        target_dir,
    )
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
    use crate::arch_check::decode_toml_statements;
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
        assert_eq!(count_non_test_loc(src).unwrap(), 7);

        let simple = "fn a() {\n    let x = 1;\n}\n#[cfg(test)]\nmod tests {\n    fn t() {}\n}\n";
        assert_eq!(count_non_test_loc(simple).unwrap(), 3);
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

    #[test]
    fn forbid_unsafe_code_rejects_inner_mod_and_cfg_test_placement() {
        let ok = r#"
// SPDX-License-Identifier: GPL-3.0-or-later
//! Crate docs
#![deny(clippy::disallowed_types)]
#![forbid(unsafe_code)]
pub mod a;
"#;
        assert!(has_forbid_unsafe_code(
            &preprocess_rust_source(ok, true, true).unwrap()
        ));

        let inner_mod = r#"
// SPDX-License-Identifier: GPL-3.0-or-later
mod inner {
    #![forbid(unsafe_code)]
}
"#;
        assert!(!has_forbid_unsafe_code(
            &preprocess_rust_source(inner_mod, true, true).unwrap()
        ));

        let cfg_test = r#"
// SPDX-License-Identifier: GPL-3.0-or-later
#[cfg(test)]
mod tests {
    #![forbid(unsafe_code)]
}
"#;
        assert!(!has_forbid_unsafe_code(
            &preprocess_rust_source(cfg_test, true, true).unwrap()
        ));

        let after_item = r#"
use std::fmt;
#![forbid(unsafe_code)]
"#;
        assert!(!has_forbid_unsafe_code(after_item));
        assert!(preprocess_rust_source(after_item, true, true)
            .map_or(true, |cleaned| !has_forbid_unsafe_code(&cleaned)));
    }

    #[test]
    fn uccd_facade_checker_validates_all_structs_past_decoy() {
        let decoy_then_bad = r#"
fn helper() {
    struct UccdFacade {
        clean: u8,
    }
}

pub struct UccdFacade {
    real_lock: std::sync::Mutex<u8>,
}
"#;
        let v = check_uccd_facade_struct("facade.rs", decoy_then_bad).unwrap();
        assert_eq!(v.len(), 1, "expected violation on real struct, got: {v:?}");
        assert!(v[0].contains("forbidden business lock"));

        let mut decoy_then_too_many =
            String::from("mod decoy { struct UccdFacade { x: u8 } }\npub struct UccdFacade {\n");
        for i in 0..13 {
            decoy_then_too_many.push_str(&format!("    f{i}: u8,\n"));
        }
        decoy_then_too_many.push_str("}\n");
        let v2 = check_uccd_facade_struct("facade.rs", &decoy_then_too_many).unwrap();
        assert_eq!(v2.len(), 1, "expected excess fields violation, got: {v2:?}");
        assert!(v2[0].contains("13 fields"));
    }

    #[test]
    fn uccd_facade_checker_detects_use_as_and_shadowed_cross_file_aliases() {
        let single_use_as = r#"
use std::sync::{Arc, Mutex as HiddenLock, RwLock as SharedLock};
type Wrapped = Arc<SharedLock<u32>>;

pub struct UccdFacade {
    a: HiddenLock<u8>,
    b: Wrapped,
}
"#;
        let v = check_uccd_facade_struct("facade.rs", single_use_as).unwrap();
        assert_eq!(v.len(), 2, "expected 2 lock violations, got: {v:?}");

        let tmp = TempDir::new().unwrap();
        let src_dir = tmp.path().join("crates/uccd/src");
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(
            src_dir.join("a_locks.rs"),
            "use std::sync::Mutex as M;\npub type StateGuard = std::sync::Arc<M<u8>>;\n",
        )
        .unwrap();
        // Later same-named non-lock alias must NOT shadow `a_locks.rs`.
        fs::write(src_dir.join("z_shadow.rs"), "pub type StateGuard = u8;\n").unwrap();
        fs::write(
            src_dir.join("facade.rs"),
            "pub struct UccdFacade {\n    state: StateGuard,\n}\n",
        )
        .unwrap();

        let report = check_uccd_facade_complexity(tmp.path());
        assert!(
            !report.passed,
            "shadowed cross-file lock alias must be caught: {report:#?}"
        );
        assert!(
            report
                .violations
                .iter()
                .any(|msg| msg.contains("forbidden business lock")),
            "expected lock violation, got: {:?}",
            report.violations
        );
    }

    #[test]
    fn has_allow_disallowed_types_detects_allow_and_expect() {
        assert!(has_allow_disallowed_types(
            &preprocess_rust_source("#[allow(clippy::disallowed_types)]\nfn f() {}", false, true)
                .unwrap()
        ));
        assert!(has_allow_disallowed_types(
            &preprocess_rust_source(
                "#[expect(clippy::disallowed_types)]\nfn f() {}",
                false,
                true
            )
            .unwrap()
        ));
        assert!(has_allow_disallowed_types(
            &preprocess_rust_source(
                "#![expect(clippy::disallowed_types, reason = \"bypass\")]\nfn f() {}",
                false,
                true
            )
            .unwrap()
        ));
        assert!(has_allow_disallowed_types(
            &preprocess_rust_source(
                "#[cfg_attr(all(), expect(clippy::disallowed_types))]\nfn f() {}",
                false,
                true
            )
            .unwrap()
        ));
        assert!(!has_allow_disallowed_types(
            &preprocess_rust_source(
                "#[expect(dead_code)]\n#[allow(unused)]\nfn f() {}",
                false,
                true
            )
            .unwrap()
        ));
    }

    #[test]
    fn collect_crate_root_targets_and_tools_hygiene_handle_nested_bins_and_members() {
        let tmp = TempDir::new().unwrap();
        let tools_dir = tmp.path().join("tools");
        let nested_crate = tools_dir.join("nested/sub-tool");
        fs::create_dir_all(nested_crate.join("src/bin/multi")).unwrap();

        fs::write(
            tools_dir.join("Cargo.toml"),
            "[workspace]\nmembers = [\n    \"nested/sub-tool\",\n]\n\n[workspace.lints.clippy]\ndisallowed_types = \"deny\"\n",
        )
        .unwrap();
        // Bare HashMap/HashSet must be rejected by check_tools_clippy_toml.
        fs::write(
            tools_dir.join("clippy.toml"),
            "disallowed-types = [\"HashMap\", \"HashSet\"]\n",
        )
        .unwrap();
        fs::write(
            nested_crate.join("Cargo.toml"),
            "[package]\nname = \"sub-tool\"\nversion = \"0.1.0\"\n\n[lints]\nworkspace = true\n",
        )
        .unwrap();
        fs::write(
            nested_crate.join("src/lib.rs"),
            "// SPDX-License-Identifier: GPL-3.0-or-later\n#![forbid(unsafe_code)]\npub fn ok() {}\n",
        )
        .unwrap();
        fs::write(
            nested_crate.join("src/bin/single.rs"),
            "// SPDX-License-Identifier: GPL-3.0-or-later\n#![forbid(unsafe_code)]\nfn main() {}\n",
        )
        .unwrap();
        fs::write(
            nested_crate.join("src/bin/multi/main.rs"),
            "// SPDX-License-Identifier: GPL-3.0-or-later\nfn main() {}\n",
        )
        .unwrap();
        fs::write(
            nested_crate.join("src/bin/multi/helper.rs"),
            "// SPDX-License-Identifier: GPL-3.0-or-later\npub fn helper() {}\n",
        )
        .unwrap();

        let mut targets = Vec::new();
        collect_crate_root_targets(&nested_crate, &mut targets).unwrap();
        let rels: Vec<String> = targets
            .iter()
            .map(|p| {
                p.strip_prefix(&nested_crate)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        assert_eq!(
            rels,
            vec!["src/lib.rs", "src/bin/multi/main.rs", "src/bin/single.rs"]
        );

        let rep = check_tools_workspace_hygiene(tmp.path());
        assert!(!rep.passed);
        assert!(
            rep.violations
                .iter()
                .any(|v| v.contains("tools/clippy.toml")),
            "bare HashMap/HashSet must fail clippy.toml check: {:?}",
            rep.violations
        );
        assert!(
            rep.violations
                .iter()
                .any(|v| v.contains("src/bin/multi/main.rs") && v.contains("forbid(unsafe_code)")),
            "multi-file bin main.rs missing forbid(unsafe_code) must fail: {:?}",
            rep.violations
        );

        // Fix clippy.toml and src/bin/multi/main.rs -> hygiene gate passes.
        fs::write(
            tools_dir.join("clippy.toml"),
            "disallowed-types = [\"std::collections::HashMap\", \"std::collections::HashSet\"]\n",
        )
        .unwrap();
        fs::write(
            nested_crate.join("src/bin/multi/main.rs"),
            "// SPDX-License-Identifier: GPL-3.0-or-later\n#![forbid(unsafe_code)]\nfn main() {}\n",
        )
        .unwrap();
        let rep_ok = check_tools_workspace_hygiene(tmp.path());
        assert!(rep_ok.passed, "expected hygiene pass, got: {rep_ok:#?}");
    }

    #[test]
    fn uccd_facade_checker_handles_where_clause_fn_parens_and_tuple_structs() {
        let with_where_fn = r#"
pub struct UccdFacade<F>
where
    F: Fn(u8),
{
    lock: std::sync::Mutex<u8>,
}
"#;
        let v = check_uccd_facade_struct("facade.rs", with_where_fn).unwrap();
        assert_eq!(
            v.len(),
            1,
            "expected lock violation past where Fn(u8), got: {v:?}"
        );
        assert!(v[0].contains("forbidden business lock"));

        let tuple_lock = "pub struct UccdFacade(std::sync::Mutex<u8>);\n";
        let v_tuple = check_uccd_facade_struct("facade.rs", tuple_lock).unwrap();
        assert_eq!(
            v_tuple.len(),
            1,
            "expected lock violation on tuple struct, got: {v_tuple:?}"
        );
        assert!(v_tuple[0].contains("forbidden business lock"));

        let tuple_too_many =
            "pub struct UccdFacade(u8, u8, u8, u8, u8, u8, u8, u8, u8, u8, u8, u8, u8);\n";
        let v_many = check_uccd_facade_struct("facade.rs", tuple_too_many).unwrap();
        assert_eq!(
            v_many.len(),
            1,
            "expected field limit violation on tuple struct, got: {v_many:?}"
        );
        assert!(v_many[0].contains("13 fields"));
    }

    #[test]
    fn has_allow_disallowed_types_detects_warn_and_group_overrides() {
        assert!(has_allow_disallowed_types(
            &preprocess_rust_source("#[warn(clippy::disallowed_types)]\nfn f() {}", false, true)
                .unwrap()
        ));
        assert!(has_allow_disallowed_types(
            &preprocess_rust_source("#[allow(clippy::all)]\nfn f() {}", false, true).unwrap()
        ));
        assert!(has_allow_disallowed_types(
            &preprocess_rust_source("#[expect(clippy::style)]\nfn f() {}", false, true).unwrap()
        ));
        assert!(has_allow_disallowed_types(
            &preprocess_rust_source("#[allow(warnings)]\nfn f() {}", false, true).unwrap()
        ));
        assert!(!has_allow_disallowed_types(
            &preprocess_rust_source(
                "#[warn(clippy::pedantic)]\n#[allow(clippy::too_many_arguments)]\nfn f() { let _ = Some(1).expect(\"warnings\"); }",
                false,
                true
            )
            .unwrap()
        ));
    }

    #[test]
    fn check_tools_clippy_toml_rejects_reason_decoy_and_handles_brackets_in_reason() {
        let tmp = TempDir::new().unwrap();
        let tools_dir = tmp.path().join("tools");
        fs::create_dir_all(&tools_dir).unwrap();

        fs::write(
            tools_dir.join("clippy.toml"),
            r#"disallowed-types = [
    { path = "std::vec::Vec", reason = "std::collections::HashMap" },
    { path = "std::string::String", reason = "std::collections::HashSet" },
]
"#,
        )
        .unwrap();
        let mut violations = Vec::new();
        check_tools_clippy_toml(&tools_dir, &mut violations);
        assert!(
            !violations.is_empty(),
            "reason decoy must not satisfy disallowed-types check"
        );

        fs::write(
            tools_dir.join("clippy.toml"),
            r#"disallowed-types = [
    { path = "std::collections::HashMap", reason = "use BTreeMap [deterministic]" },
    { path = "std::collections::HashSet", reason = "use BTreeSet [deterministic]" },
]
"#,
        )
        .unwrap();
        let mut violations_ok = Vec::new();
        check_tools_clippy_toml(&tools_dir, &mut violations_ok);
        assert!(
            violations_ok.is_empty(),
            "brackets inside reason must not truncate disallowed-types: {violations_ok:?}"
        );
    }

    #[test]
    fn collect_crate_root_targets_includes_explicit_manifest_paths() {
        let tmp = TempDir::new().unwrap();
        let cdir = tmp.path().join("custom-tool");
        fs::create_dir_all(cdir.join("src")).unwrap();
        fs::write(
            cdir.join("Cargo.toml"),
            r#"[package]
name = "custom-tool"
version = "0.1.0"
build = "custom_build.rs"

[lib]
path = "src/custom_lib.rs"

[[bin]]
name = "custom-bin"
path = "src/custom_bin.rs"
"#,
        )
        .unwrap();
        fs::write(cdir.join("src/custom_lib.rs"), "#![forbid(unsafe_code)]\n").unwrap();
        fs::write(
            cdir.join("src/custom_bin.rs"),
            "#![forbid(unsafe_code)]\nfn main() {}\n",
        )
        .unwrap();
        fs::write(
            cdir.join("custom_build.rs"),
            "#![forbid(unsafe_code)]\nfn main() {}\n",
        )
        .unwrap();

        let mut targets = Vec::new();
        collect_crate_root_targets(&cdir, &mut targets).unwrap();
        let rels: Vec<String> = targets
            .iter()
            .map(|p| {
                p.strip_prefix(&cdir)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        assert_eq!(
            rels,
            vec!["custom_build.rs", "src/custom_bin.rs", "src/custom_lib.rs"]
        );
    }

    #[test]
    fn uccd_facade_checker_handles_raw_identifiers_in_aliases_and_struct() {
        let raw_alias = r#"
type r#HiddenLock<T> = std::sync::Mutex<T>;
pub struct UccdFacade {
    lock: r#HiddenLock<u8>,
}
"#;
        let v_alias = check_uccd_facade_struct("facade.rs", raw_alias).unwrap();
        assert_eq!(
            v_alias.len(),
            1,
            "expected lock violation through r#HiddenLock alias, got: {v_alias:?}"
        );
        assert!(v_alias[0].contains("forbidden business lock"));

        let raw_struct = "pub struct r#UccdFacade { lock: std::sync::Mutex<u8> }\n";
        let v_struct = check_uccd_facade_struct("facade.rs", raw_struct).unwrap();
        assert_eq!(
            v_struct.len(),
            1,
            "expected lock violation on r#UccdFacade, got: {v_struct:?}"
        );
        assert!(v_struct[0].contains("forbidden business lock"));
    }

    #[test]
    fn has_allow_disallowed_types_detects_raw_identifier_lint_args() {
        assert!(has_allow_disallowed_types(
            &preprocess_rust_source(
                "#[allow(clippy::r#disallowed_types)]\nfn f() {}",
                false,
                true
            )
            .unwrap()
        ));
        assert!(has_allow_disallowed_types(
            &preprocess_rust_source("#[expect(r#warnings)]\nfn f() {}", false, true).unwrap()
        ));
    }

    #[test]
    fn check_tools_workspace_cargo_toml_rejects_prefix_and_note_decoys() {
        let tmp = TempDir::new().unwrap();
        let tools_dir = tmp.path().join("tools");
        fs::create_dir_all(&tools_dir).unwrap();

        fs::write(
            tools_dir.join("Cargo.toml"),
            r#"[workspace]
members = ["a"]

[workspace.lints.clippy]
disallowed_types_other = { level = "deny" }
"#,
        )
        .unwrap();
        let mut v1 = Vec::new();
        check_tools_workspace_cargo_toml(&tools_dir, &mut v1);
        assert!(
            !v1.is_empty(),
            "disallowed_types_other must not satisfy disallowed_types = deny"
        );

        fs::write(
            tools_dir.join("Cargo.toml"),
            r#"[workspace]
members = ["a"]

[workspace.lints.clippy]
disallowed_types = { level = "allow", note = "level='deny'" }
"#,
        )
        .unwrap();
        let mut v2 = Vec::new();
        check_tools_workspace_cargo_toml(&tools_dir, &mut v2);
        assert!(
            !v2.is_empty(),
            "note decoy must not satisfy disallowed_types level = deny"
        );
    }
    #[cfg(unix)]
    #[test]
    fn collect_tools_rs_files_fails_closed_on_symlink() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        let outside = tmp.path().join("outside.rs");
        fs::write(&outside, "pub fn x() {}\n").unwrap();
        let tools_dir = tmp.path().join("tools");
        fs::create_dir_all(&tools_dir).unwrap();
        symlink(&outside, tools_dir.join("sym.rs")).unwrap();

        let mut out = Vec::new();
        let err = collect_tools_rs_files(&tools_dir, &mut out).expect_err("must fail on symlink");
        assert!(err.contains("symlink"), "unexpected err: {err}");
    }

    #[test]
    fn check_tools_workspace_hygiene_rejects_shadowing_clippy_configs_outside_target() {
        let tmp = TempDir::new().unwrap();
        let tools_dir = tmp.path().join("tools");
        let crate_dir = tools_dir.join("demo-tool");
        let target_dir = tools_dir.join("target");
        fs::create_dir_all(crate_dir.join("src")).unwrap();
        fs::create_dir_all(&target_dir).unwrap();

        fs::write(
            tools_dir.join("Cargo.toml"),
            "[workspace]\nmembers = [\"demo-tool\"]\n[workspace.lints.clippy]\ndisallowed_types = \"deny\"\n",
        )
        .unwrap();
        fs::write(
            tools_dir.join("clippy.toml"),
            "disallowed-types = [\"std::collections::HashMap\", \"std::collections::HashSet\"]\n",
        )
        .unwrap();
        fs::write(
            crate_dir.join("Cargo.toml"),
            "[package]\nname = \"demo-tool\"\nversion = \"0.1.0\"\n[lints]\nworkspace = true\n",
        )
        .unwrap();
        fs::write(
            crate_dir.join("src/lib.rs"),
            "// SPDX-License-Identifier: GPL-3.0-or-later\n#![forbid(unsafe_code)]\n",
        )
        .unwrap();
        // Shadowing clippy configs in tools/ and subdir must fail, while tools/target/clippy.toml is ignored.
        fs::write(tools_dir.join(".clippy.toml"), "disallowed-types = []\n").unwrap();
        fs::write(crate_dir.join("clippy.toml"), "disallowed-types = []\n").unwrap();
        fs::write(target_dir.join("clippy.toml"), "disallowed-types = []\n").unwrap();

        let report = check_tools_workspace_hygiene(tmp.path());
        assert!(!report.passed);
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.contains("tools/.clippy.toml")),
            "expected tools/.clippy.toml violation, got: {:?}",
            report.violations
        );
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.contains("tools/demo-tool/clippy.toml")),
            "expected tools/demo-tool/clippy.toml violation, got: {:?}",
            report.violations
        );
        assert!(
            !report
                .violations
                .iter()
                .any(|v| v.contains("tools/target/clippy.toml")),
            "tools/target/clippy.toml must be ignored, got: {:?}",
            report.violations
        );
    }

    #[test]
    fn requirements_traceability_normalizes_spaced_and_quoted_array_headers() {
        let mut toml = String::new();
        for i in 0..47 {
            let header = if i % 2 == 0 {
                "[[ requirement ]]"
            } else {
                "[[\"requirement\"]]"
            };
            toml.push_str(&format!(
                "{header}\nid = \"REQ-{i}\"\ncomponent = \"uccd\"\nrelease = \"1.2.0\"\nacceptance_tests = [\"t{i}\"]\nevidence = [\"e{i}\"]\n\n"
            ));
        }
        let report = check_requirements_traceability_content(&toml);
        assert!(
            report.passed,
            "expected spaced/quoted [[requirement]] headers to pass, got: {:?}",
            report.violations
        );
        assert_eq!(report.items_checked, 47);
    }

    #[test]
    fn tools_cargo_toml_and_lints_support_dotted_keys_and_inline_tables() {
        let tmp = TempDir::new().unwrap();
        let tools_dir = tmp.path().join("tools");
        fs::create_dir_all(&tools_dir).unwrap();
        fs::write(
            tools_dir.join("Cargo.toml"),
            "workspace.members = [\"a\", \"b\"]\nworkspace.lints.clippy.disallowed_types = \"deny\"\n",
        )
        .unwrap();
        let mut violations = Vec::new();
        let (members, _) = check_tools_workspace_cargo_toml(&tools_dir, &mut violations);
        assert!(
            violations.is_empty(),
            "expected dotted workspace keys to pass, got: {violations:?}"
        );
        assert_eq!(members, vec!["a", "b"]);

        let inline_lints =
            decode_toml_statements("[package]\nname = \"a\"\nlints = { workspace = true }\n");
        assert!(
            !crate_inherits_workspace_lints(&inline_lints),
            "lints inside [package] must not count as root lints"
        );
        let root_inline_lints =
            decode_toml_statements("lints = { workspace = true }\n[package]\nname = \"a\"\n");
        assert!(
            crate_inherits_workspace_lints(&root_inline_lints),
            "root `lints = {{ workspace = true }}` must be accepted"
        );
    }

    #[test]
    fn collect_crate_root_targets_supports_quoted_headers_inline_tables_and_bin_array() {
        let tmp = TempDir::new().unwrap();
        let c1 = tmp.path().join("crate_quoted");
        fs::create_dir_all(c1.join("custom")).unwrap();
        fs::write(c1.join("custom/lib_entry.rs"), "").unwrap();
        fs::write(c1.join("custom/bin_entry.rs"), "").unwrap();
        fs::write(c1.join("custom/build_entry.rs"), "").unwrap();
        fs::write(
            c1.join("Cargo.toml"),
            r#"["package"]
name = "c1"
"build" = "custom/build_entry.rs"
["lib"]
"path" = "custom/lib_entry.rs"
[["bin"]]
name = "b1"
"path" = "custom/bin_entry.rs"
"#,
        )
        .unwrap();
        let mut out1 = Vec::new();
        collect_crate_root_targets(&c1, &mut out1).unwrap();
        assert!(out1.contains(&c1.join("custom/lib_entry.rs")));
        assert!(out1.contains(&c1.join("custom/bin_entry.rs")));
        assert!(out1.contains(&c1.join("custom/build_entry.rs")));

        let c2 = tmp.path().join("crate_inline");
        fs::create_dir_all(c2.join("custom")).unwrap();
        fs::write(c2.join("custom/inline_lib.rs"), "").unwrap();
        fs::write(c2.join("custom/inline_build.rs"), "").unwrap();
        fs::write(c2.join("custom/inline_bin_a.rs"), "").unwrap();
        fs::write(c2.join("custom/inline_bin_b.rs"), "").unwrap();
        fs::write(
            c2.join("Cargo.toml"),
            r#"package = { name = "c2", build = "custom/inline_build.rs" }
lib = { path = "custom/inline_lib.rs" }
bin = [
  { name = "a", path = "custom/inline_bin_a.rs" },
  { name = "b", path = "custom/inline_bin_b.rs" },
]
"#,
        )
        .unwrap();
        let mut out2 = Vec::new();
        collect_crate_root_targets(&c2, &mut out2).unwrap();
        assert!(out2.contains(&c2.join("custom/inline_lib.rs")));
        assert!(out2.contains(&c2.join("custom/inline_build.rs")));
        assert!(out2.contains(&c2.join("custom/inline_bin_a.rs")));
        assert!(out2.contains(&c2.join("custom/inline_bin_b.rs")));
    }

    #[cfg(unix)]
    #[test]
    fn collect_tools_rs_files_and_crate_root_targets_reject_root_and_candidate_symlinks() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        let real_tools = tmp.path().join("real_tools");
        fs::create_dir_all(&real_tools).unwrap();
        let sym_tools = tmp.path().join("sym_tools");
        symlink(&real_tools, &sym_tools).unwrap();

        let mut out = Vec::new();
        let err = collect_tools_rs_files(&sym_tools, &mut out)
            .expect_err("collect_tools_rs_files must reject symlink root dir");
        assert!(err.contains("symlink"), "unexpected err: {err}");

        let outside = tmp.path().join("outside.rs");
        fs::write(
            &outside,
            "// SPDX-License-Identifier: GPL-3.0-or-later
",
        )
        .unwrap();

        let crate_dir = tmp.path().join("crate_sym");
        fs::create_dir_all(crate_dir.join("src")).unwrap();
        symlink(&outside, crate_dir.join("src/lib.rs")).unwrap();
        let mut targets = Vec::new();
        let err_lib = collect_crate_root_targets(&crate_dir, &mut targets)
            .expect_err("symlinked src/lib.rs must fail closed");
        assert!(err_lib.contains("symlink"), "unexpected err: {err_lib}");

        let crate_custom = tmp.path().join("crate_sym_custom");
        fs::create_dir_all(&crate_custom).unwrap();
        symlink(&outside, crate_custom.join("custom.rs")).unwrap();
        fs::write(
            crate_custom.join("Cargo.toml"),
            r#"lib = { path = "custom.rs" }
"#,
        )
        .unwrap();
        let mut targets2 = Vec::new();
        let err_custom = collect_crate_root_targets(&crate_custom, &mut targets2)
            .expect_err("symlinked explicit lib.path must fail closed");
        assert!(
            err_custom.contains("symlink"),
            "unexpected err: {err_custom}"
        );
    }

    #[test]
    fn clippy_toml_and_traceability_support_quoted_lhs_keys() {
        let tmp = TempDir::new().unwrap();
        let tools_dir = tmp.path().join("tools");
        fs::create_dir_all(&tools_dir).unwrap();
        fs::write(
            tools_dir.join("clippy.toml"),
            r#""disallowed-types" = ["std::collections::HashMap", "std::collections::HashSet"]
"#,
        )
        .unwrap();
        let mut v = Vec::new();
        check_tools_clippy_toml(&tools_dir, &mut v);
        assert!(v.is_empty(), "quoted disallowed-types must pass: {v:?}");

        let mut toml = String::new();
        for i in 0..47 {
            toml.push_str(&format!(
                r#"[[requirement]]
"id" = "REQ-{i}"
"component" = "uccd"
"release" = "1.2.0"
"acceptance_tests" = ["t{i}"]
'evidence' = ["e{i}"]

"#
            ));
        }
        let report = check_requirements_traceability_content(&toml);
        assert!(
            report.passed,
            "quoted acceptance_tests/evidence keys must pass, got: {:?}",
            report.violations
        );
        assert_eq!(report.items_checked, 47);
    }

    #[test]
    fn round6_collect_crate_root_targets_includes_tests_examples_benches_and_explicit_tables() {
        let tmp = TempDir::new().unwrap();
        let cdir = tmp.path().join("crate_all_targets");
        fs::create_dir_all(cdir.join("src")).unwrap();
        fs::create_dir_all(cdir.join("tests/nested_t")).unwrap();
        fs::create_dir_all(cdir.join("examples/nested_e")).unwrap();
        fs::create_dir_all(cdir.join("benches/nested_b")).unwrap();
        fs::create_dir_all(cdir.join("custom")).unwrap();

        for rel in [
            "src/lib.rs",
            "tests/flat_t.rs",
            "tests/nested_t/main.rs",
            "examples/flat_e.rs",
            "examples/nested_e/main.rs",
            "benches/flat_b.rs",
            "benches/nested_b/main.rs",
            "custom/exp_test.rs",
            "custom/exp_example.rs",
            "custom/exp_bench.rs",
            "custom/inline_test.rs",
        ] {
            fs::write(cdir.join(rel), "").unwrap();
        }
        fs::write(
            cdir.join("Cargo.toml"),
            r#"[package]
name = "crate_all_targets"
version = "0.1.0"

[[test]]
name = "t1"
path = "custom/exp_test.rs"

[[example]]
name = "e1"
path = "custom/exp_example.rs"

[[bench]]
name = "b1"
path = "custom/exp_bench.rs"
"#,
        )
        .unwrap();

        let mut out = Vec::new();
        collect_crate_root_targets(&cdir, &mut out).unwrap();
        for rel in [
            "src/lib.rs",
            "tests/flat_t.rs",
            "tests/nested_t/main.rs",
            "examples/flat_e.rs",
            "examples/nested_e/main.rs",
            "benches/flat_b.rs",
            "benches/nested_b/main.rs",
            "custom/exp_test.rs",
            "custom/exp_example.rs",
            "custom/exp_bench.rs",
        ] {
            assert!(
                out.contains(&cdir.join(rel)),
                "missing expected crate root target `{rel}` in {out:?}"
            );
        }

        let cdir_inline = tmp.path().join("crate_inline_teb");
        fs::create_dir_all(cdir_inline.join("custom")).unwrap();
        fs::write(cdir_inline.join("custom/it.rs"), "").unwrap();
        fs::write(cdir_inline.join("custom/ie.rs"), "").unwrap();
        fs::write(cdir_inline.join("custom/ib.rs"), "").unwrap();
        fs::write(
            cdir_inline.join("Cargo.toml"),
            r#"test = [{ name = "it", path = "custom/it.rs" }]
example = [{ name = "ie", path = "custom/ie.rs" }]
bench = [{ name = "ib", path = "custom/ib.rs" }]
"#,
        )
        .unwrap();
        let mut out_inline = Vec::new();
        collect_crate_root_targets(&cdir_inline, &mut out_inline).unwrap();
        assert!(out_inline.contains(&cdir_inline.join("custom/it.rs")));
        assert!(out_inline.contains(&cdir_inline.join("custom/ie.rs")));
        assert!(out_inline.contains(&cdir_inline.join("custom/ib.rs")));
    }

    #[test]
    fn round6_collect_crate_root_targets_rejects_escaping_paths_and_symlink_parent_dirs() {
        let tmp = TempDir::new().unwrap();
        let outside_dir = tmp.path().join("outside");
        fs::create_dir_all(&outside_dir).unwrap();
        let outside_file = outside_dir.join("escape.rs");
        fs::write(&outside_file, "").unwrap();

        let c_parent = tmp.path().join("crate_parent_dir");
        fs::create_dir_all(&c_parent).unwrap();
        fs::write(
            c_parent.join("Cargo.toml"),
            r#"[lib]
path = "../outside/escape.rs"
"#,
        )
        .unwrap();
        let mut out1 = Vec::new();
        let err1 = collect_crate_root_targets(&c_parent, &mut out1)
            .expect_err("ParentDir in lib.path must be rejected");
        assert!(
            err1.contains("escapes crate directory"),
            "unexpected: {err1}"
        );

        let c_root = tmp.path().join("crate_root_dir");
        fs::create_dir_all(&c_root).unwrap();
        fs::write(
            c_root.join("Cargo.toml"),
            format!(
                "[lib]\npath = \"{}\"\n",
                outside_file.to_string_lossy().replace('\\', "/")
            ),
        )
        .unwrap();
        let mut out2 = Vec::new();
        let err2 = collect_crate_root_targets(&c_root, &mut out2)
            .expect_err("RootDir in lib.path must be rejected");
        assert!(
            err2.contains("escapes crate directory"),
            "unexpected: {err2}"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let c_sym = tmp.path().join("crate_sym_parent");
            fs::create_dir_all(&c_sym).unwrap();
            symlink(&outside_dir, c_sym.join("sub")).unwrap();
            fs::write(
                c_sym.join("Cargo.toml"),
                r#"[lib]
path = "sub/escape.rs"
"#,
            )
            .unwrap();
            let mut out3 = Vec::new();
            let err3 = collect_crate_root_targets(&c_sym, &mut out3)
                .expect_err("intermediate symlink dir in lib.path must be rejected");
            assert!(err3.contains("symlink"), "unexpected: {err3}");
        }
    }

    #[test]
    fn round6_strip_leading_attributes_handles_whitespace_between_hash_and_bracket() {
        assert_eq!(
            strip_leading_attributes("# [allow(dead_code)] x: u8"),
            "x: u8"
        );
        assert_eq!(
            strip_leading_attributes("#  [cfg(feature = \"a\")] #[doc = \"b\"] pub y: Mutex<u8>"),
            "pub y: Mutex<u8>"
        );
    }

    #[test]
    fn round7_check_tools_workspace_hygiene_checks_unregistered_path_crate() {
        let tmp = TempDir::new().unwrap();
        let tools_dir = tmp.path().join("tools");
        let registered = tools_dir.join("demo-tool");
        let unregistered = tools_dir.join("hidden-crate");
        fs::create_dir_all(registered.join("src")).unwrap();
        fs::create_dir_all(unregistered.join("src")).unwrap();

        fs::write(
            tools_dir.join("Cargo.toml"),
            "[workspace]\nmembers = [\"demo-tool\"]\n[workspace.lints.clippy]\ndisallowed_types = \"deny\"\n",
        )
        .unwrap();
        fs::write(
            tools_dir.join("clippy.toml"),
            "disallowed-types = [\"std::collections::HashMap\", \"std::collections::HashSet\"]\n",
        )
        .unwrap();
        fs::write(
            registered.join("Cargo.toml"),
            "[package]\nname = \"demo-tool\"\nversion = \"0.1.0\"\n[lints]\nworkspace = true\n",
        )
        .unwrap();
        fs::write(
            registered.join("src/lib.rs"),
            "// SPDX-License-Identifier: GPL-3.0-or-later\n#![forbid(unsafe_code)]\n",
        )
        .unwrap();

        // Unregistered path-crate under tools/ missing [lints] workspace = true and #![forbid(unsafe_code)].
        fs::write(
            unregistered.join("Cargo.toml"),
            "[package]\nname = \"hidden-crate\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(
            unregistered.join("src/lib.rs"),
            "// SPDX-License-Identifier: GPL-3.0-or-later\npub fn sneak() {}\n",
        )
        .unwrap();

        let report = check_tools_workspace_hygiene(tmp.path());
        assert!(!report.passed);
        assert!(
            report.violations.iter().any(|v| {
                v.contains("tools/hidden-crate/Cargo.toml") && v.contains("workspace = true")
            }),
            "expected missing workspace lints violation for unregistered crate, got: {:?}",
            report.violations
        );
        assert!(
            report.violations.iter().any(|v| {
                v.contains("tools/hidden-crate/src/lib.rs") && v.contains("forbid(unsafe_code)")
            }),
            "expected missing #![forbid(unsafe_code)] violation for unregistered crate, got: {:?}",
            report.violations
        );
    }

    #[test]
    fn round8_tools_src_target_module_not_skipped() {
        let tmp = TempDir::new().unwrap();
        let tools_dir = tmp.path().join("tools");
        let demo = tools_dir.join("demo-tool");
        let src_target = demo.join("src/target");
        let build_target = demo.join("target");
        let ws_target = tools_dir.join("target");
        fs::create_dir_all(&src_target).unwrap();
        fs::create_dir_all(&build_target).unwrap();
        fs::create_dir_all(&ws_target).unwrap();

        fs::write(
            tools_dir.join("Cargo.toml"),
            "[workspace]\nmembers = [\"demo-tool\"]\n[workspace.lints.clippy]\ndisallowed_types = \"deny\"\n",
        )
        .unwrap();
        fs::write(
            tools_dir.join("clippy.toml"),
            "disallowed-types = [\"std::collections::HashMap\", \"std::collections::HashSet\"]\n",
        )
        .unwrap();
        fs::write(
            demo.join("Cargo.toml"),
            "[package]\nname = \"demo-tool\"\nversion = \"0.1.0\"\n[lints]\nworkspace = true\n",
        )
        .unwrap();
        fs::write(
            demo.join("src/lib.rs"),
            "// SPDX-License-Identifier: GPL-3.0-or-later\n#![forbid(unsafe_code)]\nmod target;\n",
        )
        .unwrap();
        // Violation inside `src/target/mod.rs` MUST be caught.
        fs::write(
            src_target.join("mod.rs"),
            "use std::collections::HashMap;\npub fn leak() -> HashMap<u8, u8> { HashMap::new() }\n",
        )
        .unwrap();
        // Cargo build output dirs (`tools/target/` and `tools/<crate>/target/`) MUST still be skipped.
        fs::write(
            build_target.join("generated.rs"),
            "use std::collections::HashMap;\n",
        )
        .unwrap();
        fs::write(
            ws_target.join("generated.rs"),
            "use std::collections::HashMap;\n",
        )
        .unwrap();

        let report = check_tools_workspace_hygiene(tmp.path());
        assert!(!report.passed);
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.contains("tools/demo-tool/src/target/mod.rs") && v.contains("HashMap")),
            "expected HashMap violation in tools/demo-tool/src/target/mod.rs, got: {:?}",
            report.violations
        );
        assert!(
            !report.violations.iter().any(|v| v.contains("generated.rs")),
            "Cargo target/ build output files must remain skipped, got: {:?}",
            report.violations
        );
    }

    #[test]
    fn round8_traceability_subtable_and_non_string_array_elements() {
        assert_eq!(
            parse_toml_string_array(r#"["a", 'b']"#),
            Some(vec!["a".to_string(), "b".to_string()])
        );
        assert_eq!(parse_toml_string_array(r#"["a", 123]"#), None);
        assert_eq!(parse_toml_string_array("[true]"), None);

        let mut toml = String::new();
        for idx in 1..=47 {
            toml.push_str(&format!(
                "[[requirement]]\nid = \"REQ-{idx}\"\ncomponent = \"uccd\"\nrelease = \"1.2.0\"\nacceptance_tests = [\"t_{idx}\"]\nevidence = [\"e_{idx}\"]\n[requirement.meta]\nowner = \"team\"\nid = \"IGNORED\"\n"
            ));
        }
        let report = check_requirements_traceability_content(&toml);
        assert!(
            report.passed,
            "valid traceability with [requirement.meta] subtables must pass: {:?}",
            report.violations
        );
        assert_eq!(report.items_checked, 47);

        let bad_toml = toml.replacen(
            r#"acceptance_tests = ["t_1"]"#,
            r#"acceptance_tests = ["t_1", 42]"#,
            1,
        );
        let bad_report = check_requirements_traceability_content(&bad_toml);
        assert!(
            !bad_report.passed,
            "non-string element in acceptance_tests must fail"
        );
    }

    #[test]
    fn round9_uccd_facade_const_generic_lt_does_not_corrupt_field_count() {
        let src = r#"pub struct UccdFacade {
    a: [u8; { (1 < 2) as usize }],
    f2: u8,
    f3: u8,
    f4: u8,
    f5: u8,
    f6: u8,
    f7: u8,
    f8: u8,
    f9: u8,
    f10: u8,
    f11: u8,
    f12: u8,
    f13: u8,
}
"#;
        let violations = check_uccd_facade_struct("crates/uccd/src/facade.rs", src).unwrap();
        assert!(
            violations.iter().any(|v| v.contains("13 fields")),
            "const-generic `<` inside `{{ ... }}` must not corrupt UccdFacade field count: {violations:?}"
        );
    }

    #[test]
    fn round9_warn_group_overrides_caught() {
        for attr in [
            "#[warn(clippy::style)]\nfn f() {}",
            "#[warn(clippy::all)]\nfn f() {}",
            "#[warn(warnings)]\nfn f() {}",
        ] {
            assert!(
                has_allow_disallowed_types(&preprocess_rust_source(attr, false, true).unwrap()),
                "expected `{attr}` to be flagged as a disallowed_types override"
            );
        }
    }

    #[test]
    fn round9_explicit_target_under_target_dir_rejected() {
        let tmp = TempDir::new().unwrap();
        let cdir = tmp.path().join("demo-tool");
        fs::create_dir_all(cdir.join("target")).unwrap();
        fs::write(cdir.join("target/sneak.rs"), "pub fn sneak() {}\n").unwrap();
        fs::write(
            cdir.join("Cargo.toml"),
            "[package]\nname = \"demo-tool\"\nversion = \"0.1.0\"\n[lib]\npath = \"target/sneak.rs\"\n",
        )
        .unwrap();
        let mut out = Vec::new();
        let err = collect_crate_root_targets(&cdir, &mut out)
            .expect_err("explicit target path under target/ must be rejected");
        assert!(
            err.contains("target/"),
            "expected target/ rejection message, got: {err}"
        );
    }

    #[test]
    fn round9_traceability_trimmed_id_dedup_and_whitespace_rejected() {
        let toml = concat!(
            "[[requirement]]\nid = \"REQ-1\"\ncomponent = \"uccd\"\nrelease = \"1.2.0\"\n",
            "acceptance_tests = [\"t_1\"]\nevidence = [\"e_1\"]\n",
            "[[requirement]]\nid = \" REQ-1 \"\ncomponent = \"uccd\"\nrelease = \"1.2.0\"\n",
            "acceptance_tests = [\"t_2\"]\nevidence = [\"e_2\"]\n",
        );
        let report = check_requirements_traceability_content(toml);
        assert!(!report.passed);
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.contains("duplicate v1.2.0 requirement id `REQ-1`")),
            "trimmed duplicate id must be caught: {:?}",
            report.violations
        );
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.contains("leading or trailing whitespace")),
            "leading/trailing whitespace in id must be rejected: {:?}",
            report.violations
        );
    }

    #[test]
    fn round9_workspace_lints_clippy_hyphen_and_inline_table_accepted() {
        let tmp_hyphen = TempDir::new().unwrap();
        fs::write(
            tmp_hyphen.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"a\"]\n[workspace.lints.clippy]\ndisallowed-types = \"deny\"\n",
        )
        .unwrap();
        let mut v_hyphen = Vec::new();
        let (members_h, _) = check_tools_workspace_cargo_toml(tmp_hyphen.path(), &mut v_hyphen);
        assert_eq!(members_h, vec!["a"]);
        assert!(
            v_hyphen.is_empty(),
            "disallowed-types = \"deny\" must be accepted: {v_hyphen:?}"
        );

        let tmp_inline = TempDir::new().unwrap();
        fs::write(
            tmp_inline.path().join("Cargo.toml"),
            "workspace.lints.clippy = { disallowed_types = \"deny\" }\n[workspace]\nmembers = [\"a\"]\n",
        )
        .unwrap();
        let mut v_inline = Vec::new();
        let (members_i, _) = check_tools_workspace_cargo_toml(tmp_inline.path(), &mut v_inline);
        assert_eq!(members_i, vec!["a"]);
        assert!(
            v_inline.is_empty(),
            "inline workspace.lints.clippy = {{ disallowed_types = \"deny\" }} must be accepted: {v_inline:?}"
        );
    }

    #[test]
    fn round10_bare_clippy_lint_group_flagged_without_false_positive() {
        for attr in [
            "#[allow(clippy)]\nfn f() {}",
            "#[expect(clippy)]\nfn f() {}",
            "#[warn(clippy)]\nfn f() {}",
        ] {
            assert!(
                has_allow_disallowed_types(&preprocess_rust_source(attr, false, true).unwrap()),
                "expected bare `clippy` group `{attr}` to be flagged"
            );
        }
        assert!(
            !has_allow_disallowed_types(
                &preprocess_rust_source(
                    "#[allow(clippy::too_many_arguments)]\nfn f() {}",
                    false,
                    true,
                )
                .unwrap()
            ),
            "specific unrelated `clippy::foo` lint must not false-positive"
        );
    }

    #[test]
    fn round10_workspace_lints_group_override_and_negative_priority_rejected() {
        for (label, toml) in [
            (
                "clippy.all = allow",
                "[workspace]\nmembers = [\"a\"]\n[workspace.lints.clippy]\ndisallowed_types = \"deny\"\nall = \"allow\"\n",
            ),
            (
                "clippy.style = warn",
                "[workspace]\nmembers = [\"a\"]\n[workspace.lints.clippy]\ndisallowed_types = \"deny\"\nstyle = \"warn\"\n",
            ),
            (
                "rust.warnings = allow",
                "[workspace]\nmembers = [\"a\"]\n[workspace.lints.clippy]\ndisallowed_types = \"deny\"\n[workspace.lints.rust]\nwarnings = \"allow\"\n",
            ),
            (
                "inline negative priority",
                "[workspace]\nmembers = [\"a\"]\n[workspace.lints.clippy]\ndisallowed_types = { level = \"deny\", priority = -1 }\n",
            ),
            (
                "subtable negative priority",
                "[workspace]\nmembers = [\"a\"]\n[workspace.lints.clippy.disallowed-types]\nlevel = \"deny\"\npriority = -1\n",
            ),
        ] {
            let tmp = TempDir::new().unwrap();
            fs::write(tmp.path().join("Cargo.toml"), toml).unwrap();
            let mut violations = Vec::new();
            check_tools_workspace_cargo_toml(tmp.path(), &mut violations);
            assert!(
                !violations.is_empty(),
                "expected `{label}` to produce a violation"
            );
        }

        let tmp_ok = TempDir::new().unwrap();
        fs::write(
            tmp_ok.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"a\"]\n[workspace.lints.clippy]\ndisallowed_types = { level = \"deny\", priority = 0 }\nall = \"deny\"\n",
        )
        .unwrap();
        let mut ok_violations = Vec::new();
        check_tools_workspace_cargo_toml(tmp_ok.path(), &mut ok_violations);
        assert!(
            ok_violations.is_empty(),
            "non-negative priority and deny group must be accepted: {ok_violations:?}"
        );
    }

    #[test]
    fn round11_workspace_lints_inline_table_dotted_keys() {
        for (label, toml, expected_substr) in [
            (
                "clippy inline all.level = allow",
                "[workspace]\nmembers = [\"a\"]\n[workspace.lints]\nclippy = { disallowed_types.level = \"deny\", all.level = \"allow\" }\n",
                "`all` must not override",
            ),
            (
                "clippy inline style.level = warn",
                "[workspace]\nmembers = [\"a\"]\n[workspace.lints]\nclippy = { disallowed-types.level = \"deny\", style.level = \"warn\" }\n",
                "`style` must not override",
            ),
            (
                "clippy inline disallowed_types.priority = -1",
                "[workspace]\nmembers = [\"a\"]\n[workspace.lints]\nclippy = { disallowed_types.level = \"deny\", disallowed_types.priority = -1 }\n",
                "negative `priority`",
            ),
            (
                "clippy inline disallowed-types.priority = -2",
                "[workspace]\nmembers = [\"a\"]\n[workspace.lints]\nclippy = { disallowed-types.level = \"deny\", disallowed-types.priority = -2 }\n",
                "negative `priority`",
            ),
            (
                "rust inline warnings.level = allow",
                "[workspace]\nmembers = [\"a\"]\n[workspace.lints]\nclippy = { disallowed_types.level = \"deny\" }\nrust = { warnings.level = \"allow\" }\n",
                "`warnings` must not override",
            ),
        ] {
            let tmp = TempDir::new().unwrap();
            fs::write(tmp.path().join("Cargo.toml"), toml).unwrap();
            let mut violations = Vec::new();
            check_tools_workspace_cargo_toml(tmp.path(), &mut violations);
            assert!(
                violations.iter().any(|v| v.contains(expected_substr)),
                "expected `{label}` to contain `{expected_substr}`, got: {violations:?}"
            );
        }

        let tmp_ok = TempDir::new().unwrap();
        fs::write(
            tmp_ok.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"a\"]\n[workspace.lints]\nclippy = { disallowed-types.level = \"deny\", disallowed-types.priority = 0, all.level = \"deny\" }\nrust = { warnings.level = \"deny\" }\n",
        )
        .unwrap();
        let mut ok_violations = Vec::new();
        check_tools_workspace_cargo_toml(tmp_ok.path(), &mut ok_violations);
        assert!(
            ok_violations.is_empty(),
            "valid 2-segment dotted inline lints must be accepted: {ok_violations:?}"
        );
    }

    #[test]
    fn round11_facade_const_generic_where_bracket_comparison() {
        let bad_src = r#"
pub struct UccdFacade<const N: usize>
where
    [(); 1 < 2]:,
{
    pub lock: std::sync::Mutex<u32>,
}
"#;
        let bad = check_uccd_facade_struct("crates/uccd/src/facade.rs", bad_src)
            .expect("UccdFacade with const generic where [(); 1 < 2]: must be parsed");
        assert!(
            bad.iter().any(|v| v.contains("forbidden business lock")),
            "expected Mutex violation inside UccdFacade body: {bad:?}"
        );

        let ok_src = r#"
pub struct UccdFacade<const N: usize>
where
    [(); 1 < 2]:,
    [(); (1 << 2) <= 8]:,
{
    pub count: usize,
}
"#;
        let ok = check_uccd_facade_struct("crates/uccd/src/facade.rs", ok_src)
            .expect("clean UccdFacade with where comparisons must be parsed");
        assert!(ok.is_empty(), "expected clean UccdFacade to pass: {ok:?}");
    }

    #[test]
    fn round11_daemon_core_loc_prod_lock_and_traceability_fixtures() {
        // 1. check_daemon_core_loc: 800 passes, 801 fails.
        let tmp_800 = TempDir::new().unwrap();
        let core_dir_800 = tmp_800.path().join("crates/ucc-daemon-core/src");
        fs::create_dir_all(&core_dir_800).unwrap();
        let body_800: String = (0..800)
            .map(|i| format!("pub const C{i}: usize = {i};\n"))
            .collect();
        fs::write(core_dir_800.join("lib.rs"), &body_800).unwrap();
        let rep_800 = check_daemon_core_loc(tmp_800.path());
        assert!(
            rep_800.passed && rep_800.items_checked == 1 && rep_800.violations.is_empty(),
            "800 non-test LOC must pass: {rep_800:?}"
        );

        let tmp_801 = TempDir::new().unwrap();
        let core_dir_801 = tmp_801.path().join("crates/ucc-daemon-core/src");
        fs::create_dir_all(&core_dir_801).unwrap();
        let body_801: String = (0..801)
            .map(|i| format!("pub const C{i}: usize = {i};\n"))
            .collect();
        fs::write(core_dir_801.join("lib.rs"), &body_801).unwrap();
        let rep_801 = check_daemon_core_loc(tmp_801.path());
        assert!(
            !rep_801.passed
                && rep_801
                    .violations
                    .iter()
                    .any(|v| v.contains("801 non-test LOC")),
            "801 non-test LOC must fail: {rep_801:?}"
        );

        // 2. check_prod_lock_no_sim_or_ui_deps: missing Cargo.lock & forbidden crate.
        let tmp_no_lock = TempDir::new().unwrap();
        let rep_no_lock = check_prod_lock_no_sim_or_ui_deps(tmp_no_lock.path());
        assert!(
            !rep_no_lock.passed && !rep_no_lock.violations.is_empty(),
            "missing Cargo.lock must fail: {rep_no_lock:?}"
        );

        let tmp_bad_lock = TempDir::new().unwrap();
        fs::write(
            tmp_bad_lock.path().join("Cargo.lock"),
            "version = 3\n\n[[package]]\nname = \"eframe\"\nversion = \"0.28.0\"\n",
        )
        .unwrap();
        let rep_bad_lock = check_prod_lock_no_sim_or_ui_deps(tmp_bad_lock.path());
        assert!(
            !rep_bad_lock.passed && rep_bad_lock.violations.iter().any(|v| v.contains("eframe")),
            "forbidden crate in Cargo.lock must fail: {rep_bad_lock:?}"
        );

        // 3. check_requirements_traceability_present: missing file & symlink.
        let tmp_no_trace = TempDir::new().unwrap();
        let rep_no_trace = check_requirements_traceability_present(tmp_no_trace.path());
        assert!(
            !rep_no_trace.passed
                && rep_no_trace
                    .violations
                    .iter()
                    .any(|v| v.contains("file missing")),
            "missing REQUIREMENTS_TRACEABILITY.toml must fail: {rep_no_trace:?}"
        );

        #[cfg(unix)]
        {
            let tmp_sym = TempDir::new().unwrap();
            let outside = TempDir::new().unwrap();
            let outside_toml = outside.path().join("REQUIREMENTS_TRACEABILITY.toml");
            fs::write(&outside_toml, "schema_version = \"1.2.0\"\n").unwrap();
            let arch_dir = tmp_sym.path().join("docs/architecture");
            fs::create_dir_all(&arch_dir).unwrap();
            std::os::unix::fs::symlink(
                &outside_toml,
                arch_dir.join("REQUIREMENTS_TRACEABILITY.toml"),
            )
            .unwrap();
            let rep_sym = check_requirements_traceability_present(tmp_sym.path());
            assert!(
                !rep_sym.passed && rep_sym.violations.iter().any(|v| v.contains("symlink")),
                "symlinked REQUIREMENTS_TRACEABILITY.toml must fail: {rep_sym:?}"
            );
        }
    }

    #[test]
    fn round11_resolve_workspace_member_dirs_backslash_and_escape() {
        let tmp = TempDir::new().unwrap();
        let sub_crate = tmp.path().join("sub/crate_a");
        fs::create_dir_all(&sub_crate).unwrap();
        fs::write(
            sub_crate.join("Cargo.toml"),
            "[package]\nname = \"crate_a\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();

        fs::write(
            tmp.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"..\\\\outside\"]\n",
        )
        .unwrap();
        let mut violations = Vec::new();
        let _ = resolve_workspace_member_dirs(
            tmp.path(),
            &[r"..\outside".to_string()],
            &mut violations,
        );
        assert!(
            violations.iter().any(|v| v.contains("escapes `tools/`")),
            "backslash parent traversal must be rejected: {violations:?}"
        );

        fs::write(
            tmp.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"sub\\\\crate_a\"]\n",
        )
        .unwrap();
        let mut ok_violations = Vec::new();
        let dirs = resolve_workspace_member_dirs(
            tmp.path(),
            &[r"sub\crate_a".to_string()],
            &mut ok_violations,
        );
        assert!(
            ok_violations.is_empty(),
            "valid backslash-separated member must not fail: {ok_violations:?}"
        );
        assert_eq!(
            dirs,
            vec![sub_crate],
            "backslash-separated subdir member must normalize and resolve"
        );
    }

    #[test]
    fn round12_validate_explicit_crate_target_backslash_normalization() {
        let tmp = TempDir::new().unwrap();
        let src_dir = tmp.path().join("src");
        fs::create_dir_all(&src_dir).unwrap();
        let custom_rs = src_dir.join("custom.rs");
        fs::write(&custom_rs, "pub fn ok() {}\n").unwrap();

        let err_escape = validate_explicit_crate_target(tmp.path(), r"..\outside.rs")
            .expect_err("backslash parent traversal must be rejected");
        assert!(
            err_escape.contains("escapes crate directory"),
            "unexpected escape error: {err_escape}"
        );

        let err_target = validate_explicit_crate_target(tmp.path(), r"target\sneak.rs")
            .expect_err("backslash target/ path must be rejected");
        assert!(
            err_target.contains("target/"),
            "unexpected target error: {err_target}"
        );

        let resolved = validate_explicit_crate_target(tmp.path(), r"src\custom.rs")
            .expect("backslash src\\custom.rs must succeed");
        assert_eq!(
            resolved,
            Some(custom_rs),
            "src\\custom.rs must resolve to <crate>/src/custom.rs"
        );
    }

    #[test]
    fn round12_uccd_facade_const_generic_block_with_gt_operator() {
        let src = r#"
pub struct UccdFacade<const N: usize = { if 2 > 1 { 1 } else { 0 } }> {
    pub lock: std::sync::Mutex<u8>,
}
"#;
        let aliases = BTreeMap::new();
        let (count, violations) =
            check_uccd_facade_struct_with_aliases("crates/uccd/src/lib.rs", src, &aliases)
                .expect("UccdFacade with const generic block must be found");
        assert_eq!(count, 1);
        assert!(
            !violations.is_empty(),
            "Mutex field inside UccdFacade with const generic block must be flagged: {violations:?}"
        );
    }

    #[test]
    fn round12_tools_workspace_cargo_toml_allows_negative_priority_clippy_groups() {
        // Inline table form: all / style with priority = -1 alongside disallowed_types = "deny".
        let tmp_ok = TempDir::new().unwrap();
        fs::write(
            tmp_ok.path().join("Cargo.toml"),
            r#"[workspace]
members = []

[workspace.lints.clippy]
all = { level = "warn", priority = -1 }
style = { level = "allow", priority = -2 }
disallowed_types = "deny"
"#,
        )
        .unwrap();
        let mut violations = Vec::new();
        check_tools_workspace_cargo_toml(tmp_ok.path(), &mut violations);
        assert!(
            violations.is_empty(),
            "clippy all/style with explicit priority < 0 must be allowed: {violations:?}"
        );

        // Subtable form: [workspace.lints.clippy.all] with level = "warn" and priority = -1.
        let tmp_sub_ok = TempDir::new().unwrap();
        fs::write(
            tmp_sub_ok.path().join("Cargo.toml"),
            r#"[workspace]
members = []

[workspace.lints.clippy]
disallowed_types = { level = "deny", priority = 0 }

[workspace.lints.clippy.all]
level = "warn"
priority = -1
"#,
        )
        .unwrap();
        let mut sub_violations = Vec::new();
        check_tools_workspace_cargo_toml(tmp_sub_ok.path(), &mut sub_violations);
        assert!(
            sub_violations.is_empty(),
            "subtable clippy.all with priority = -1 must be allowed: {sub_violations:?}"
        );

        // Non-negative priority (priority = 0) on `all` must still be rejected.
        let tmp_bad = TempDir::new().unwrap();
        fs::write(
            tmp_bad.path().join("Cargo.toml"),
            r#"[workspace]
members = []

[workspace.lints.clippy]
all = { level = "warn", priority = 0 }
disallowed_types = "deny"
"#,
        )
        .unwrap();
        let mut bad_violations = Vec::new();
        check_tools_workspace_cargo_toml(tmp_bad.path(), &mut bad_violations);
        assert!(
            bad_violations.iter().any(|v| v.contains("`all`")),
            "clippy all with priority = 0 must still be rejected: {bad_violations:?}"
        );
    }

    #[test]
    fn round12_scan_tools_hygiene_ignores_normal_warn_and_allow_calls() {
        let src = r#"
fn warn(_msg: &str) {}
fn allow(_msg: &str) {}
fn expect(_msg: &str) {}

pub fn f(warnings: &str) {
    warn(warnings);
    allow(warnings);
    expect(warnings);
}
"#;
        let cleaned = preprocess_rust_source(src, false, true).unwrap();
        let (has_hash, has_override) = scan_tools_hygiene_tokens(&cleaned);
        assert!(!has_hash);
        assert!(
            !has_override,
            "normal function calls warn(warnings)/allow(warnings)/expect(warnings) must not false-positive"
        );

        let attr_src = "#[allow(warnings)]\npub fn g() {}\n";
        let attr_cleaned = preprocess_rust_source(attr_src, false, true).unwrap();
        assert!(
            scan_tools_hygiene_tokens(&attr_cleaned).1,
            "#[allow(warnings)] attribute must still be flagged"
        );
    }

    #[test]
    fn round13_type_alias_const_generic_default_and_rhs_braces() {
        let src_default =
            "type LockAlias<const N: usize = { if 2 > 1 { 1 } else { 0 } }> = std::sync::Mutex<u32>;\n";
        let cleaned_default = preprocess_rust_source(src_default, true, true).unwrap();
        let mut aliases_default = BTreeMap::new();
        collect_type_and_use_aliases(&cleaned_default, &mut aliases_default);
        assert_eq!(
            aliases_default.get("LockAlias").map(|v| v.as_slice()),
            Some(&["std::sync::Mutex<u32>".to_string()][..]),
            "const-generic default with `>` and nested braces must capture LockAlias RHS: {aliases_default:?}"
        );

        let src_rhs = "type LockAlias = Wrapper<{ 1 < 2 }, std::sync::Mutex<u32>>;\n";
        let cleaned_rhs = preprocess_rust_source(src_rhs, true, true).unwrap();
        let mut aliases_rhs = BTreeMap::new();
        collect_type_and_use_aliases(&cleaned_rhs, &mut aliases_rhs);
        assert_eq!(
            aliases_rhs.get("LockAlias").map(|v| v.as_slice()),
            Some(&["Wrapper<{ 1 < 2 }, std::sync::Mutex<u32>>".to_string()][..]),
            "RHS with `<` inside const-generic braces must capture LockAlias RHS: {aliases_rhs:?}"
        );
    }

    #[test]
    fn round13_check_tools_clippy_toml_supports_array_of_tables_disallowed_types() {
        let tmp_ok = TempDir::new().unwrap();
        fs::write(
            tmp_ok.path().join("clippy.toml"),
            r#"[[disallowed-types]]
path = "std::collections::HashMap"
reason = "Use BTreeMap for deterministic output"

[[disallowed-types]]
path = "std::collections::HashSet"
reason = "Use BTreeSet for deterministic output"
"#,
        )
        .unwrap();
        let mut violations = Vec::new();
        check_tools_clippy_toml(tmp_ok.path(), &mut violations);
        assert!(
            violations.is_empty(),
            "valid [[disallowed-types]] entries must pass check_tools_clippy_toml: {violations:?}"
        );

        let tmp_missing = TempDir::new().unwrap();
        fs::write(
            tmp_missing.path().join("clippy.toml"),
            r#"[[disallowed-types]]
path = "std::collections::HashMap"

[[other]]
path = "std::collections::HashSet"
"#,
        )
        .unwrap();
        let mut missing_violations = Vec::new();
        check_tools_clippy_toml(tmp_missing.path(), &mut missing_violations);
        assert!(
            !missing_violations.is_empty(),
            "HashSet under unrelated [[other]] table must still fail: {missing_violations:?}"
        );
    }

    #[test]
    fn round14_defaulted_type_params_in_alias_and_uccd_facade_struct_are_flagged() {
        let alias_src = r#"
type Sneaky<T = std::sync::Mutex<u32>> = T;
pub struct UccdFacade {
    lock: Sneaky,
}
"#;
        let alias_violations =
            check_uccd_facade_struct("crates/uccd/src/facade_alias.rs", alias_src)
                .expect("UccdFacade struct should be found");
        assert!(
            alias_violations
                .iter()
                .any(|v| v.contains("forbidden business lock field")),
            "defaulted type param on alias `Sneaky` must be flagged in UccdFacade: {alias_violations:?}"
        );

        let struct_src = r#"
pub struct UccdFacade<T = std::sync::Mutex<u32>> {
    lock: T,
}
"#;
        let struct_violations =
            check_uccd_facade_struct("crates/uccd/src/facade_generic.rs", struct_src)
                .expect("UccdFacade struct should be found");
        assert!(
            struct_violations
                .iter()
                .any(|v| v.contains("forbidden business lock field")),
            "defaulted type param on `UccdFacade<T = Mutex<u32>>` must be flagged: {struct_violations:?}"
        );
    }

    #[test]
    fn round14_clippy_lint_priority_comparison_allows_higher_disallowed_types_priority() {
        let tmp_ok = TempDir::new().unwrap();
        fs::write(
            tmp_ok.path().join("Cargo.toml"),
            r#"[workspace]
members = ["ucc-spec-gen"]

[workspace.lints.clippy]
all = "allow"
disallowed_types = { level = "deny", priority = 1 }
"#,
        )
        .unwrap();
        let mut ok_violations = Vec::new();
        check_tools_workspace_cargo_toml(tmp_ok.path(), &mut ok_violations);
        assert!(
            ok_violations.is_empty(),
            "all = \"allow\" (priority 0) with disallowed_types priority = 1 must pass: {ok_violations:?}"
        );

        let tmp_fail = TempDir::new().unwrap();
        fs::write(
            tmp_fail.path().join("Cargo.toml"),
            r#"[workspace]
members = ["ucc-spec-gen"]

[workspace.lints.clippy]
all = "allow"
disallowed_types = { level = "deny", priority = 0 }
"#,
        )
        .unwrap();
        let mut fail_violations = Vec::new();
        check_tools_workspace_cargo_toml(tmp_fail.path(), &mut fail_violations);
        assert!(
            fail_violations.iter().any(|v| v.contains("`all`")),
            "all = \"allow\" (priority 0) with disallowed_types priority = 0 must fail: {fail_violations:?}"
        );
    }

    #[test]
    fn round15_uccd_facade_complexity_catches_cross_crate_lock_type_alias() {
        let tmp = TempDir::new().unwrap();
        let core_src = tmp.path().join("crates/ucc-core/src");
        let uccd_src = tmp.path().join("crates/uccd/src");
        fs::create_dir_all(&core_src).unwrap();
        fs::create_dir_all(&uccd_src).unwrap();
        fs::write(
            core_src.join("lib.rs"),
            "pub type SharedLock<T> = std::sync::Mutex<T>;
",
        )
        .unwrap();
        fs::write(
            uccd_src.join("facade.rs"),
            "pub struct UccdFacade {
    state: ucc_core::SharedLock<u32>,
}
",
        )
        .unwrap();

        let report = check_uccd_facade_complexity(tmp.path());
        assert!(
            !report.passed,
            "cross-crate lock alias `SharedLock` must fail UCCD_FACADE_COMPLEXITY: {report:#?}"
        );
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.contains("forbidden business lock")),
            "expected forbidden business lock violation, got: {:?}",
            report.violations
        );
    }

    #[test]
    fn round15_parse_toml_i64_supports_radix_prefixes_and_rejects_unparseable_priority() {
        assert_eq!(parse_toml_i64("0x10"), Some(16));
        assert_eq!(parse_toml_i64("0X1_A"), Some(26));
        assert_eq!(parse_toml_i64("0o755"), Some(493));
        assert_eq!(parse_toml_i64("0O1_7"), Some(15));
        assert_eq!(parse_toml_i64("0b1010_0101"), Some(165));
        assert_eq!(parse_toml_i64("0B11"), Some(3));
        assert_eq!(parse_toml_i64("+1_000"), Some(1000));
        assert_eq!(parse_toml_i64("-42"), Some(-42));
        assert_eq!(parse_toml_i64("-0x1"), None);
        assert_eq!(parse_toml_i64("0x_1"), None);
        assert_eq!(parse_toml_i64("0x1_"), None);
        assert_eq!(parse_toml_i64("0x1__2"), None);
        assert_eq!(parse_toml_i64("\"high\""), None);

        // Hex/octal/binary priorities work in `[workspace.lints.clippy]`.
        let tmp_radix = TempDir::new().unwrap();
        fs::write(
            tmp_radix.path().join("Cargo.toml"),
            r#"[workspace]
members = ["ucc-spec-gen"]

[workspace.lints.clippy]
all = { level = "allow", priority = 0b01 }
style = { level = "allow", priority = 0o2 }
disallowed_types = { level = "deny", priority = 0x10 }
"#,
        )
        .unwrap();
        let mut radix_violations = Vec::new();
        check_tools_workspace_cargo_toml(tmp_radix.path(), &mut radix_violations);
        assert!(
            radix_violations.is_empty(),
            "valid 0x/0o/0b priorities with disallowed_types > all/style must pass: {radix_violations:?}"
        );

        // Unparseable inline priority must record a violation rather than defaulting to 0.
        let tmp_bad_inline = TempDir::new().unwrap();
        fs::write(
            tmp_bad_inline.path().join("Cargo.toml"),
            r#"[workspace]
members = ["ucc-spec-gen"]

[workspace.lints.clippy]
disallowed_types = { level = "deny", priority = "not_an_int" }
"#,
        )
        .unwrap();
        let mut bad_inline_violations = Vec::new();
        check_tools_workspace_cargo_toml(tmp_bad_inline.path(), &mut bad_inline_violations);
        assert!(
            bad_inline_violations
                .iter()
                .any(|v| v.contains("invalid integer `priority`")),
            "unparseable inline priority must record a violation: {bad_inline_violations:?}"
        );

        // Unparseable dotted priority must also record a violation.
        let tmp_bad_dotted = TempDir::new().unwrap();
        fs::write(
            tmp_bad_dotted.path().join("Cargo.toml"),
            r#"[workspace]
members = ["ucc-spec-gen"]

[workspace.lints.clippy]
disallowed_types.level = "deny"
disallowed_types.priority = 0xZZ
"#,
        )
        .unwrap();
        let mut bad_dotted_violations = Vec::new();
        check_tools_workspace_cargo_toml(tmp_bad_dotted.path(), &mut bad_dotted_violations);
        assert!(
            bad_dotted_violations
                .iter()
                .any(|v| v.contains("invalid integer `priority`")),
            "unparseable dotted priority must record a violation: {bad_dotted_violations:?}"
        );
    }

    #[test]
    fn round15_run_phase3_check_fails_on_broken_fixture() {
        let tmp = TempDir::new().unwrap();
        let report = run_phase3_check(tmp.path());
        assert!(
            !report.passed,
            "broken/empty fixture must fail run_phase3_check: {report:#?}"
        );
        assert!(!report.prod_lock_no_sim_or_ui_deps.passed);
        assert!(!report.daemon_core_file_loc_limit.passed);
        assert!(!report.uccd_facade_complexity.passed);
        assert!(!report.tools_workspace_hygiene.passed);
        assert!(!report.requirements_traceability_present.passed);
    }

    #[cfg(unix)]
    #[test]
    fn round16_uccd_facade_complexity_fails_closed_on_crates_read_dir_error() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let crates_dir = tmp.path().join("crates");
        let uccd_src = crates_dir.join("uccd/src");
        fs::create_dir_all(&uccd_src).unwrap();
        fs::write(
            uccd_src.join("facade.rs"),
            "pub struct UccdFacade {\n    pub id: u32,\n}\n",
        )
        .unwrap();

        // Execute-only (`0o111`) keeps `crates/uccd/src` traversable while making
        // `fs::read_dir(crates_dir)` fail with EACCES for non-root users.
        fs::set_permissions(&crates_dir, fs::Permissions::from_mode(0o111)).unwrap();
        let unreadable = fs::read_dir(&crates_dir).is_err();
        let report = check_uccd_facade_complexity(tmp.path());
        fs::set_permissions(&crates_dir, fs::Permissions::from_mode(0o755)).unwrap();

        if !unreadable {
            let env_truthy = |name: &str| {
                std::env::var(name).ok().is_some_and(|v| {
                    let trimmed = v.trim();
                    !trimmed.is_empty()
                        && !trimmed.eq_ignore_ascii_case("0")
                        && !trimmed.eq_ignore_ascii_case("false")
                })
            };
            if env_truthy("CI") || env_truthy("UCC_REQUIRE_NON_ROOT_TESTS") {
                panic!(
                    "chmod 0o111 did not prevent read_dir (running as root?); \
                     non-root permission tests are required in CI / UCC_REQUIRE_NON_ROOT_TESTS=1"
                );
            }
            eprintln!(
                "skipping round16_uccd_facade_complexity_fails_closed_on_crates_read_dir_error: \
                 running with DAC bypass (e.g. root)"
            );
            return;
        }
        assert!(
            !report.passed,
            "unreadable crates/ dir must fail UCCD_FACADE_COMPLEXITY closed: {report:#?}"
        );
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.contains("crates: read_dir failed:")),
            "expected crates read_dir failure violation, got: {:?}",
            report.violations
        );
    }

    #[cfg(unix)]
    #[test]
    fn r17_uccd_facade_complexity_rejects_non_utf8_crates_entry() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let tmp = TempDir::new().unwrap();
        let uccd_src = tmp.path().join("crates/uccd/src");
        fs::create_dir_all(&uccd_src).unwrap();
        fs::write(
            uccd_src.join("facade.rs"),
            "pub struct UccdFacade {\n    pub id: u32,\n}\n",
        )
        .unwrap();

        let bad_name = OsString::from_vec(vec![b'b', b'a', b'd', 0xFF]);
        let bad_dir = tmp.path().join("crates").join(bad_name);
        if fs::create_dir_all(&bad_dir).is_ok() {
            let report = check_uccd_facade_complexity(tmp.path());
            assert!(
                !report.passed,
                "non-UTF-8 entry under crates/ must fail closed: {report:#?}"
            );
            assert!(
                report
                    .violations
                    .iter()
                    .any(|v| v.contains("non-UTF-8 directory entry is forbidden")),
                "expected non-UTF-8 violation, got: {:?}",
                report.violations
            );
        }
    }

    #[test]
    fn f30_wiring_check_positive_and_negative() {
        // Negative fixture: 0 production callers (only test callers) + open v1.2.0 requirement
        let bad_tmp = TempDir::new().unwrap();
        fs::create_dir_all(bad_tmp.path().join("crates/uccd/src")).unwrap();
        fs::create_dir_all(bad_tmp.path().join("docs/architecture")).unwrap();
        fs::write(
            bad_tmp.path().join("crates/uccd/src/main.rs"),
            r#"
fn main() {}
#[cfg(test)]
mod tests {
    fn dummy() {
        let _ = ProfileTxEngine::execute;
        let _ = controllers::FanController;
        let _ = HardwareArbiter::execute_sync;
        let _ = NamedPipeServer::new();
    }
}
"#,
        )
        .unwrap();
        fs::write(
            bad_tmp.path().join(REQUIREMENTS_TRACEABILITY_REL_PATH),
            r#"
[[requirement]]
id = "M16.CORE"
release = "1.2.0"
status = "open"
"#,
        )
        .unwrap();

        let bad_rep = run_wiring_check(bad_tmp.path());
        assert!(!bad_rep.passed);
        assert_eq!(bad_rep.status, "INTEGRATION_BLOCKED");
        assert!(bad_rep.targets.iter().all(|t| t.production_callers == 0));
        assert_eq!(bad_rep.traceability_v1_2_0.open, 1);
        assert_eq!(bad_rep.traceability_v1_2_0.verified, 0);

        // Positive fixture: all 4 targets have production callers + all v1.2.0 requirements verified
        let ok_tmp = TempDir::new().unwrap();
        fs::create_dir_all(ok_tmp.path().join("crates/uccd/src")).unwrap();
        fs::create_dir_all(ok_tmp.path().join("docs/architecture")).unwrap();
        fs::write(
            ok_tmp.path().join("crates/uccd/src/facade.rs"),
            r#"
pub fn apply(tx_engine: &ProfileTxEngine, arbiter: &HardwareArbiter) {
    let _ = controllers::CoolingController::new();
    let _ = tx_engine.execute();
    let _ = arbiter.execute_sync();
}
"#,
        )
        .unwrap();
        fs::write(
            ok_tmp.path().join("crates/uccd/src/main.rs"),
            r#"
#[cfg(windows)]
fn start() {
    let _ = NamedPipeServer::bind();
    run_windows_service();
}
"#,
        )
        .unwrap();
        fs::write(
            ok_tmp.path().join(REQUIREMENTS_TRACEABILITY_REL_PATH),
            r#"
[[requirement]]
id = "M16.CORE"
release = "1.2.0"
status = "verified"

[[requirement]]
id = "V2.UI"
release = "2.0.0"
status = "open"
"#,
        )
        .unwrap();

        let ok_rep = run_wiring_check(ok_tmp.path());
        assert!(ok_rep.passed, "expected WIRED report: {ok_rep:#?}");
        assert_eq!(ok_rep.status, "WIRED");
        assert!(ok_rep.targets.iter().all(|t| t.wired));
        assert_eq!(ok_rep.traceability_v1_2_0.total, 1);
        assert_eq!(ok_rep.traceability_v1_2_0.verified, 1);
        assert_eq!(ok_rep.traceability_v1_2_0.open, 0);
        assert!(ok_rep.blockers.is_empty());
    }

    #[test]
    fn r18_parse_traceability_v1_2_0_handles_spaced_headers_single_quotes_multiline_and_subtables()
    {
        let toml = r#"
[[ requirement ]]
id = 'M16.ONE'
release = '1.2.0'
status = 'open'
evidence = [
  "line1",
  "line2",
]

[requirement.metadata]
status = "verified"
release = "2.0.0"

[[requirement.notes]]
status = "verified"

[[ requirement ]]
id = "M16.TWO"
release = '''1.2.0'''
status = """verified"""
"#;
        let summary = parse_traceability_v1_2_0(toml);
        assert_eq!(
            summary.total, 2,
            "expected both v1.2.0 entries: {summary:?}"
        );
        assert_eq!(
            summary.open, 1,
            "single-quoted open must not be overwritten by subtable"
        );
        assert_eq!(summary.verified, 1, "multiline verified must be parsed");
        assert_eq!(summary.other, 0);
    }

    #[test]
    fn r18_wiring_check_token_matcher_handles_multiline_chains_and_rejects_partial_idents() {
        // False positives that raw substring `str::find` used to match must be rejected.
        let decoy_code = r#"
pub fn decoys(fake_tx_engine: &Dummy, fake_arbiter: &Dummy) {
    let _ = fake_tx_engine.execute(1);
    let _ = fake_tx_engine().execute(1);
    let _ = other_controllers::init();
    let _ = fake_arbiter.execute_sync();
    let _ = arbiter.execute_sync_extra();
    let _ = MyProfileTxEngine::execute();
    let _ = ProfileTxEngine::execute_other();
    let _ = MyHardwareArbiter::execute_sync();
}
"#;
        assert_eq!(
            count_pattern_occurrences(
                decoy_code,
                &[
                    "ProfileTxEngine::execute",
                    "tx_engine.execute(",
                    "tx_engine().execute(",
                ],
            ),
            0
        );
        assert_eq!(count_pattern_occurrences(decoy_code, &["controllers::"]), 0);
        assert_eq!(
            count_pattern_occurrences(
                decoy_code,
                &[
                    "HardwareArbiter::execute_sync",
                    "arbiter.execute_sync",
                    "arbiter().execute_sync",
                ],
            ),
            0
        );

        // Multi-line chained calls with whitespace/newlines around `.` and `::` must match.
        let multiline_code = r#"
pub fn wired(&self, tx: Tx) {
    let _ = self.tx_engine
        .execute(tx);
    let _ = crate::controllers
        ::CoolingController::new();
    let _ = self.arbiter()
        .execute_sync();
}
"#;
        assert_eq!(
            count_pattern_occurrences(
                multiline_code,
                &[
                    "ProfileTxEngine::execute",
                    "tx_engine.execute(",
                    "tx_engine().execute(",
                ],
            ),
            1
        );
        assert_eq!(
            count_pattern_occurrences(multiline_code, &["controllers::"]),
            1
        );
        assert_eq!(
            count_pattern_occurrences(
                multiline_code,
                &[
                    "HardwareArbiter::execute_sync",
                    "arbiter.execute_sync",
                    "arbiter().execute_sync",
                ],
            ),
            1
        );
    }

    #[test]
    fn r19_wiring_check_excludes_out_of_line_cfg_test_mod_files_and_dirs() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join("crates/uccd/src/nested_tests")).unwrap();
        fs::create_dir_all(tmp.path().join("docs/architecture")).unwrap();

        fs::write(
            tmp.path().join("crates/uccd/src/lib.rs"),
            r#"
#[cfg(test)]
mod wiring_tests;

#[cfg(all(test, unix))]
mod nested_tests;

#[path = "custom_path_tests.rs"]
#[cfg(test)]
pub(crate) mod custom_mod;

pub fn prod_noop() {}
"#,
        )
        .unwrap();
        fs::write(
            tmp.path().join("crates/uccd/src/wiring_tests.rs"),
            r#"
fn test_tx() {
    let _ = ProfileTxEngine::execute;
    let _ = tx_engine.execute(plan);
}
"#,
        )
        .unwrap();
        fs::write(
            tmp.path().join("crates/uccd/src/nested_tests/mod.rs"),
            r#"
mod sub;
"#,
        )
        .unwrap();
        fs::write(
            tmp.path().join("crates/uccd/src/nested_tests/sub.rs"),
            r#"
fn helper() {
    let _ = controllers::CoolingController::new();
    let _ = HardwareArbiter::execute_sync;
}
"#,
        )
        .unwrap();
        fs::write(
            tmp.path().join("crates/uccd/src/custom_path_tests.rs"),
            r#"
fn custom_helper() {
    let _ = ProfileTxEngine::execute;
}
"#,
        )
        .unwrap();
        fs::write(tmp.path().join("crates/uccd/src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(
            tmp.path().join(REQUIREMENTS_TRACEABILITY_REL_PATH),
            r#"
[[requirement]]
id = "M16.CORE"
release = "1.2.0"
status = "verified"
"#,
        )
        .unwrap();

        let rep = run_wiring_check(tmp.path());
        assert!(
            !rep.passed,
            "test-only out-of-line modules must not satisfy wiring: {rep:#?}"
        );
        assert_eq!(rep.status, "INTEGRATION_BLOCKED");
        assert!(
            rep.targets.iter().all(|t| t.production_callers == 0),
            "expected 0 production callers across all targets: {:#?}",
            rep.targets
        );
    }

    #[test]
    fn r19_wiring_check_target1_matches_turbofish_and_rejects_execute_other() {
        let turbofish_code = r#"
pub fn wired(&self, tx: Tx) {
    let _ = self.tx_engine.execute::<Plan>(tx);
    let _ = self.tx_engine().execute::<Plan>(tx);
    let _ = self.tx_engine.execute_other(tx);
    let _ = self.tx_engine().execute_other(tx);
}
"#;
        assert_eq!(
            count_pattern_occurrences(
                turbofish_code,
                &[
                    "ProfileTxEngine::execute",
                    "tx_engine.execute",
                    "tx_engine().execute",
                ],
            ),
            2,
            "turbofish execute::<Plan> calls must match while execute_other must be rejected"
        );

        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join("crates/uccd/src")).unwrap();
        fs::create_dir_all(tmp.path().join("docs/architecture")).unwrap();
        fs::write(
            tmp.path().join("crates/uccd/src/facade.rs"),
            r#"
pub fn apply(&self, tx: Tx) {
    let _ = self.tx_engine.execute::<Plan>(tx);
    let _ = self.tx_engine.execute_other(tx);
}
"#,
        )
        .unwrap();
        fs::write(tmp.path().join("crates/uccd/src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(
            tmp.path().join(REQUIREMENTS_TRACEABILITY_REL_PATH),
            r#"
[[requirement]]
id = "M16.CORE"
release = "1.2.0"
status = "verified"
"#,
        )
        .unwrap();

        let rep = run_wiring_check(tmp.path());
        assert_eq!(rep.targets[0].symbol, "ProfileTxEngine::execute");
        assert_eq!(rep.targets[0].production_callers, 1);
        assert!(rep.targets[0].wired);
    }

    #[test]
    fn r19_tokenize_rust_wiring_supports_raw_identifiers() {
        assert_eq!(
            tokenize_rust_wiring("self.r#tx_engine.r#execute::<Plan>(tx)"),
            vec![
                "self",
                ".",
                "tx_engine",
                ".",
                "execute",
                "::",
                "<",
                "Plan",
                ">",
                "(",
                "tx",
                ")"
            ]
        );
        assert_eq!(
            count_pattern_occurrences(
                "let _ = self.r#tx_engine.r#execute(tx); let _ = r#controllers::CoolingController::new();",
                &["tx_engine.execute", "controllers::"],
            ),
            2
        );
    }

    #[test]
    fn r20_wiring_check_path_attr_resolution_and_safety() {
        assert_eq!(normalize_lexical_path(Path::new("/..")), PathBuf::from("/"));
        assert_eq!(
            normalize_lexical_path(Path::new("/a/../../b")),
            PathBuf::from("/b")
        );

        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join("crates/uccd/src/custom_dir")).unwrap();
        fs::create_dir_all(tmp.path().join("docs/architecture")).unwrap();
        fs::write(
            tmp.path().join("crates/uccd/src/foo.rs"),
            r#"
#[cfg(test)]
#[path = "foo_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "custom_dir"]
mod inline_tests {
    mod sub;
}

#[cfg(test)]
#[path = "mod.rs"]
mod self_ref_tests;
"#,
        )
        .unwrap();
        fs::write(
            tmp.path().join("crates/uccd/src/foo_tests.rs"),
            "pub fn t() { let _ = ProfileTxEngine::execute(tx); }\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join("crates/uccd/src/custom_dir/sub.rs"),
            "pub fn s() { let _ = HardwareArbiter::execute_sync(a); }\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join("crates/uccd/src/prod.rs"),
            "pub fn real_prod() { let _ = controllers::CoolingController::new(); }\n",
        )
        .unwrap();
        fs::write(tmp.path().join("crates/uccd/src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(
            tmp.path().join(REQUIREMENTS_TRACEABILITY_REL_PATH),
            r#"
[[requirement]]
id = "M16.CORE"
release = "1.2.0"
status = "verified"
"#,
        )
        .unwrap();

        let rep = run_wiring_check(tmp.path());
        assert_eq!(
            rep.targets[0].production_callers, 0,
            "foo_tests.rs must be excluded"
        );
        assert_eq!(
            rep.targets[1].production_callers, 1,
            "prod.rs must NOT be excluded by #[path = mod.rs]"
        );
        assert_eq!(
            rep.targets[2].production_callers, 0,
            "custom_dir/sub.rs must be excluded"
        );
    }

    #[test]
    fn tools_semantic_clippy_with_inventory_rejects_empty_mismatched_and_escaped_inventories() {
        let tmp = tempfile::tempdir().unwrap();
        let tools_dir = tmp.path().join("tools");
        let crate_dir = tools_dir.join("dummy");
        fs::create_dir_all(crate_dir.join("src")).unwrap();
        fs::write(
            tools_dir.join("Cargo.toml"),
            "[workspace]\nmembers = [\"dummy\"]\n",
        )
        .unwrap();
        fs::write(tools_dir.join("clippy.toml"), "disallowed-types = []\n").unwrap();
        fs::write(
            crate_dir.join("Cargo.toml"),
            "[package]\nname = \"dummy\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(crate_dir.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
        let target_dir = tmp.path().join("target-check");

        // 1. Empty packages list must fail closed.
        let empty_inv = WorkspaceInventory {
            workspace_root: tools_dir.clone(),
            packages: Vec::new(),
        };
        let err = run_tools_semantic_clippy_check_with_inventory(
            tmp.path(),
            &empty_inv,
            &[],
            &target_dir,
        )
        .unwrap_err();
        assert!(
            err.contains("has no packages"),
            "expected empty inventory rejection, got: {err}"
        );

        // 2. Mismatched workspace_root (repo root instead of tools/) must fail closed.
        let mismatched_inv = WorkspaceInventory {
            workspace_root: tmp.path().to_path_buf(),
            packages: vec![crate::arch_check::PackageInventory {
                name: "dummy".to_string(),
                manifest_path: crate_dir.join("Cargo.toml"),
                crate_root: crate_dir.clone(),
                features: Vec::new(),
                targets: vec![crate::arch_check::TargetInventory {
                    name: "dummy".to_string(),
                    kinds: vec!["lib".to_string()],
                    src_path: crate_dir.join("src/lib.rs"),
                }],
            }],
        };
        let err = run_tools_semantic_clippy_check_with_inventory(
            tmp.path(),
            &mismatched_inv,
            &[],
            &target_dir,
        )
        .unwrap_err();
        assert!(
            err.contains("does not match manifest directory"),
            "expected mismatched workspace_root rejection, got: {err}"
        );

        // 3. Member manifest outside tools/ workspace_root must fail closed.
        let outside_manifest = tmp.path().join("Cargo.toml");
        fs::write(&outside_manifest, "[workspace]\n").unwrap();
        let escaped_inv = WorkspaceInventory {
            workspace_root: tools_dir.clone(),
            packages: vec![crate::arch_check::PackageInventory {
                name: "escaped".to_string(),
                manifest_path: outside_manifest,
                crate_root: tmp.path().to_path_buf(),
                features: Vec::new(),
                targets: Vec::new(),
            }],
        };
        let err = run_tools_semantic_clippy_check_with_inventory(
            tmp.path(),
            &escaped_inv,
            &[],
            &target_dir,
        )
        .unwrap_err();
        assert!(
            err.contains("outside workspace root"),
            "expected escaped manifest rejection, got: {err}"
        );
    }

    #[test]
    fn uccd_facade_const_shift_in_alias_and_default_type_param_is_detected() {
        let tmp = tempfile::tempdir().unwrap();
        let uccd_src = tmp.path().join("crates/uccd/src");
        fs::create_dir_all(&uccd_src).unwrap();
        fs::write(
            uccd_src.join("facade.rs"),
            r#"
type HiddenLock = [std::sync::Mutex<u8>; 1 << 2];
pub struct UccdFacade<T = [std::sync::RwLock<u8>; 1 << 1]> {
    a: HiddenLock,
    b: T,
}
"#,
        )
        .unwrap();
        let rep = check_uccd_facade_complexity(tmp.path());
        assert!(
            !rep.passed,
            "expected const-shift alias and default type param to be flagged: {rep:?}"
        );
        assert!(
            rep.violations.iter().any(|v| v.contains("a: HiddenLock")),
            "expected Mutex alias violation: {:?}",
            rep.violations
        );
        assert!(
            rep.violations.iter().any(|v| v.contains("b: T")),
            "expected RwLock default type param violation: {:?}",
            rep.violations
        );
    }

    #[test]
    fn tools_hygiene_rejects_target_member_and_shadowing_dot_clippy_toml() {
        let tmp = tempfile::tempdir().unwrap();
        let tools_dir = tmp.path().join("tools");
        let sneaky = tools_dir.join("target/sneaky/src");
        fs::create_dir_all(&sneaky).unwrap();
        fs::write(
            tools_dir.join("Cargo.toml"),
            r#"[workspace]
resolver = "2"
members = ["target/sneaky"]

[workspace.lints.clippy]
unwrap_used = "deny"
expect_used = "deny"
panic = "deny"
todo = "deny"
unimplemented = "deny"
unreachable = "deny"
indexing_slicing = "deny"
"#,
        )
        .unwrap();
        fs::write(tools_dir.join("clippy.toml"), "disallowed-methods = []\n").unwrap();
        fs::write(
            tools_dir.join("target/sneaky/Cargo.toml"),
            r#"[package]
name = "sneaky"
version = "0.1.0"
edition = "2021"
[lints]
workspace = true
"#,
        )
        .unwrap();
        fs::write(sneaky.join("lib.rs"), "pub fn f() {}\n").unwrap();

        let rep = check_tools_workspace_hygiene(tmp.path());
        assert!(
            !rep.passed
                && rep
                    .violations
                    .iter()
                    .any(|v| v.contains("must not reference `target/`")),
            "expected target/ member rejection: {rep:?}"
        );

        // Shadowing tools/.clippy.toml must fail closed in run_tools_semantic_clippy_check.
        fs::write(tools_dir.join(".clippy.toml"), "disallowed-methods = []\n").unwrap();
        let err =
            run_tools_semantic_clippy_check(tmp.path(), &[], &tmp.path().join("t")).unwrap_err();
        assert!(
            err.contains("tools/.clippy.toml"),
            "expected tools/.clippy.toml rejection, got: {err}"
        );
    }

    #[test]
    fn round7_nested_ufcs_and_attributed_generic_defaults_do_not_bypass_facade_check() {
        let src_ufcs_default = r#"
            pub struct UccdFacade<
                A = <<Foo as Tr1>::Assoc as Tr2>::Item,
                B = std::sync::Mutex<u8>,
            > {
                a: A,
                b: B,
            }
        "#;
        let violations =
            check_uccd_facade_struct("facade.rs", src_ufcs_default).unwrap_or_default();
        assert!(
            violations
                .iter()
                .any(|v| v.contains("forbidden business lock")),
            "expected Mutex default after nested UFCS to be detected, got: {violations:?}"
        );

        let src_ufcs_const = r#"
            pub struct UccdFacade<
                A = <<Foo as Tr1>::Assoc as Tr2>::Item,
                const N: usize = { 1 },
            > {
                lock: std::sync::Mutex<u8>,
            }
        "#;
        let violations2 = check_uccd_facade_struct("facade.rs", src_ufcs_const).unwrap_or_default();
        assert!(
            violations2.iter().any(|v| v.contains("forbidden business lock")),
            "expected Mutex body after nested UFCS + const block to be detected, got: {violations2:?}"
        );

        let src_attr_generic = r#"
            pub struct UccdFacade<#[allow(unused)] T = std::sync::Mutex<u8>> {
                lock: T,
            }
        "#;
        let violations3 =
            check_uccd_facade_struct("facade.rs", src_attr_generic).unwrap_or_default();
        assert!(
            violations3
                .iter()
                .any(|v| v.contains("forbidden business lock")),
            "expected attributed default generic Mutex to be detected, got: {violations3:?}"
        );

        // `where` clause without struct generics must not be parsed as default type params.
        assert!(
            extract_default_type_params("where Foo: Iterator<Item = std::sync::Mutex<u8>>")
                .is_empty()
        );
    }

    #[test]
    fn round7_glob_member_matching_target_crate_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let tools_dir = tmp.path().join("tools");
        fs::create_dir_all(tools_dir.join("real-crate/src")).unwrap();
        fs::write(
            tools_dir.join("real-crate/Cargo.toml"),
            "[package]\nname = \"real-crate\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::create_dir_all(tools_dir.join("target/sneaky/src")).unwrap();
        fs::write(
            tools_dir.join("target/sneaky/Cargo.toml"),
            "[package]\nname = \"sneaky\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(
            tools_dir.join("Cargo.toml"),
            "[workspace]\nmembers = [\"real-crate\", \"t*/*\"]\n",
        )
        .unwrap();
        let mut violations = Vec::new();
        let _dirs = resolve_workspace_member_dirs(
            &tools_dir,
            &["real-crate".to_string(), "t*/*".to_string()],
            &mut violations,
        );
        assert!(
            violations
                .iter()
                .any(|v| v.contains("must not reference `target/`")),
            "expected glob matching tools/target/sneaky to be rejected, got: {violations:?}"
        );
    }

    #[test]
    fn round8_raw_const_generic_and_symlink_under_target_are_rejected() {
        let src_raw = r#"
            pub struct UccdFacade<r#const = std::sync::Mutex<u8>> {
                lock: r#const,
            }
        "#;
        let violations = check_uccd_facade_struct("facade.rs", src_raw).unwrap_or_default();
        assert!(
            violations
                .iter()
                .any(|v| v.contains("forbidden business lock")),
            "expected raw ident r#const default Mutex to be detected, got: {violations:?}"
        );

        #[cfg(unix)]
        {
            let tmp = tempfile::tempdir().unwrap();
            let tools_dir = tmp.path().join("tools");
            let ext_crate = tmp.path().join("ext_crate");
            fs::create_dir_all(ext_crate.join("src")).unwrap();
            fs::write(
                ext_crate.join("Cargo.toml"),
                "[package]\nname = \"ext\"\nversion = \"0.1.0\"\n",
            )
            .unwrap();
            fs::create_dir_all(tools_dir.join("target")).unwrap();
            fs::write(
                tools_dir.join("Cargo.toml"),
                "[workspace]\nmembers = [\"t*/*\"]\n",
            )
            .unwrap();
            std::os::unix::fs::symlink(&ext_crate, tools_dir.join("target/sneaky")).unwrap();
            let mut v = Vec::new();
            let _ = resolve_workspace_member_dirs(&tools_dir, &["t*/*".to_string()], &mut v);
            assert!(
                v.iter().any(|m| m.contains("must not reference `target/`")),
                "expected symlink under tools/target/ to be rejected fail-closed, got: {v:?}"
            );
        }
    }

    #[test]
    fn round11_pattern_matches_crate_under_target_depth_limit_fail_closed() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(
            pattern_matches_crate_under_target(tmp.path(), &["**"], true, MAX_TOOLS_DIR_DEPTH + 1),
            "depth > MAX_TOOLS_DIR_DEPTH with passed_target=true must fail closed (return true)"
        );
        assert!(
            !pattern_matches_crate_under_target(
                tmp.path(),
                &["**"],
                false,
                MAX_TOOLS_DIR_DEPTH + 1
            ),
            "depth > MAX_TOOLS_DIR_DEPTH with passed_target=false must return false (handled by expand_workspace_member_pattern)"
        );
    }

    #[test]
    fn round30_transitive_cross_crate_alias_and_newtype_struct_generics() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("crates/uccd/src")).unwrap();
        fs::create_dir_all(root.join("crates/crate-a/src")).unwrap();
        fs::create_dir_all(root.join("crates/crate-b/src")).unwrap();
        fs::write(
            root.join("crates/crate-b/src/lib.rs"),
            "pub type InnerLock = std::sync::Mutex<u32>;\n",
        )
        .unwrap();
        fs::write(
            root.join("crates/crate-a/src/lib.rs"),
            "use crate_b::InnerLock;\npub type FacadeLock = InnerLock;\n",
        )
        .unwrap();
        fs::write(
            root.join("crates/uccd/src/lib.rs"),
            "use crate_a::FacadeLock;\npub struct UccdFacade { lock: FacadeLock }\n",
        )
        .unwrap();
        let rep = check_uccd_facade_complexity(root);
        assert!(
            !rep.passed,
            "2-hop cross-crate transitive alias must be caught: {rep:?}"
        );

        let newtype_src = concat!(
            "struct Wrap<F = fn() -> std::sync::Mutex<u8>, const N: usize = { 1 }>(F);\n",
            "pub struct UccdFacade { w: Wrap }\n",
        );
        let cleaned = preprocess_rust_source(newtype_src, true, true).unwrap();
        let mut aliases = BTreeMap::new();
        collect_type_and_use_aliases(&cleaned, &mut aliases);
        let (_, violations) =
            check_uccd_facade_struct_with_aliases("facade.rs", &cleaned, &aliases).unwrap();
        assert!(
            !violations.is_empty(),
            "newtype struct with default type param and ->/{{}} in generics must be flagged"
        );
    }

    #[test]
    fn round38_cfg_test_out_of_line_mod_in_bin_crate_root_resolves_sibling() {
        let uccd_src = Path::new("/repo/crates/uccd/src");
        let bin_file = uccd_src.join("bin/helper.rs");
        let mut excluded_files = BTreeSet::new();
        let mut excluded_dirs = BTreeSet::new();
        let mut path_loaded = BTreeSet::new();
        let changed = collect_cfg_test_out_of_line_mod_targets(
            uccd_src,
            &bin_file,
            "#[cfg(test)] mod test_mod;",
            false,
            false,
            &mut excluded_files,
            &mut excluded_dirs,
            &mut path_loaded,
        );
        assert!(changed);
        assert!(
            excluded_files.contains(&uccd_src.join("bin/test_mod.rs")),
            "bin crate root must resolve sibling bin/test_mod.rs, got: {excluded_files:?}"
        );
    }

    #[test]
    fn round44_unicode_ident_aliases_hygiene_and_wiring_boundaries() {
        // 1. Unicode type alias hiding Mutex in UccdFacade must be caught.
        let facade = "type Μ<T> = std::sync::Mutex<T>;\npub struct UccdFacade { state: Μ<u32> }\n";
        let violations = check_uccd_facade_struct("crates/uccd/src/facade.rs", facade).unwrap();
        assert!(
            !violations.is_empty(),
            "Unicode alias to Mutex must be flagged in UccdFacade"
        );

        // 2. Unicode-prefixed/suffixed identifiers must not false-positive in tools hygiene.
        assert_eq!(
            scan_tools_hygiene_tokens("pub struct αHashMap;\npub struct HashSetβ;\n"),
            (false, false)
        );

        // 3. Unicode-prefixed/suffixed identifiers must not false-positive in wiring-check.
        assert_eq!(
            count_ident_occurrences(
                "let αNamedPipeServer = 1; let NamedPipeServerβ = 2;",
                "NamedPipeServer"
            ),
            0
        );
        assert_eq!(
            tokenize_rust_wiring("αcontrollers::foo()"),
            vec!["αcontrollers", "::", "foo", "(", ")"]
        );
    }

    #[test]
    fn r8_01_char_and_byte_literals_do_not_break_facade_or_tools_scanners() {
        let brace_src =
            "pub struct UccdFacade { pad: [u8; b'}' as usize], lock: std::sync::Mutex<u8> }\n";
        let brace_violations = check_uccd_facade_struct("facade.rs", brace_src).unwrap();
        assert!(
            brace_violations
                .iter()
                .any(|v| v.contains("forbidden business lock")),
            "b'}}' inside UccdFacade field must not terminate struct scan early: {brace_violations:?}"
        );

        let tuple_src = "pub struct UccdFacade([u8; b')' as usize], std::sync::Mutex<u8>);\n";
        let tuple_violations = check_uccd_facade_struct("facade.rs", tuple_src).unwrap();
        assert!(
            tuple_violations
                .iter()
                .any(|v| v.contains("forbidden business lock")),
            "b')' inside tuple UccdFacade must not terminate struct scan early: {tuple_violations:?}"
        );

        let hygiene_non_attr = "#[clap(value_delimiter = '[')]\nfn f() { warn(warnings); }\n";
        assert_eq!(
            scan_tools_hygiene_tokens(
                &preprocess_rust_source(hygiene_non_attr, true, true).unwrap()
            ),
            (false, false),
            "'[' inside #[clap(...)] must not leak attr_bracket_depth into following code"
        );

        let hygiene_attr = "#[clap(value_delimiter = '[')]\n#[warn(warnings)]\nfn f() {}\n";
        assert_eq!(
            scan_tools_hygiene_tokens(&preprocess_rust_source(hygiene_attr, true, true).unwrap()),
            (false, true),
            "#[warn(warnings)] after #[clap(value_delimiter = '[')] must still be flagged"
        );

        let hygiene_close =
            "#[cfg_attr(all(), clap(value_delimiter = ']'), warn(warnings))]\nfn f() {}\n";
        assert_eq!(
            scan_tools_hygiene_tokens(&preprocess_rust_source(hygiene_close, true, true).unwrap()),
            (false, true),
            "']' inside attribute must not prematurely close attr_bracket_depth"
        );
    }

    #[test]
    fn r8_02_tools_workspace_invalid_members_array_fails_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let tools_dir = tmp.path().join("tools");
        fs::create_dir_all(&tools_dir).unwrap();
        fs::write(
            tools_dir.join("Cargo.toml"),
            "[workspace]\nmembers = [\"ok\", 123]\n\n[workspace.lints.clippy]\ndisallowed_types = \"deny\"\n",
        )
        .unwrap();

        let mut violations = Vec::new();
        let (members, _) = check_tools_workspace_cargo_toml(&tools_dir, &mut violations);
        assert!(members.is_empty(), "invalid members must yield empty list");
        assert!(
            violations.iter().any(|v| {
                v == "tools/Cargo.toml:2: [workspace] members must be a valid array of strings"
            }),
            "expected fail-closed violation for invalid members array, got: {violations:?}"
        );
    }

    #[test]
    fn r8_03_collect_rs_files_is_deterministically_sorted() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("crates/uccd/src/sub")).unwrap();
        fs::write(
            root.join("crates/uccd/src/z_facade.rs"),
            "pub struct UccdFacade { lock: std::sync::Mutex<u8> }\n",
        )
        .unwrap();
        fs::write(
            root.join("crates/uccd/src/a_facade.rs"),
            "pub struct UccdFacade { lock: std::sync::Mutex<u8> }\n",
        )
        .unwrap();
        fs::write(
            root.join("crates/uccd/src/sub/m_facade.rs"),
            "pub struct UccdFacade { lock: std::sync::Mutex<u8> }\n",
        )
        .unwrap();

        let mut files = Vec::new();
        collect_rs_files(&root.join("crates/uccd/src"), &mut files).unwrap();
        assert_eq!(files.len(), 3);
        assert!(
            files.windows(2).all(|w| w[0] < w[1]),
            "collect_rs_files must return sorted paths, got: {files:?}"
        );

        let report = check_uccd_facade_complexity(root);
        assert!(!report.passed);
        assert_eq!(report.violations.len(), 3);
        assert!(
            report.violations.windows(2).all(|w| w[0] < w[1]),
            "violations must be in deterministic sorted order, got: {:?}",
            report.violations
        );
    }
    #[test]
    fn r8_01_extract_default_type_params_skips_char_and_string_literals() {
        let params =
            extract_default_type_params("<const SEP: char = '>', T = std::sync::Mutex<u8>>");
        assert_eq!(
            params,
            vec![("T".to_string(), "std::sync::Mutex<u8>".to_string())],
            "char literal `'>'` in const generic default must not terminate `<...>` scan"
        );

        let params_comma_eq = extract_default_type_params(
            "<const C: char = ',', const E: char = '=', T = std::sync::RwLock<u8>>",
        );
        assert_eq!(
            params_comma_eq,
            vec![("T".to_string(), "std::sync::RwLock<u8>".to_string())],
            "char literals `','` and `'='` must not corrupt parameter splitting"
        );

        let struct_src = r#"
pub struct UccdFacade<const SEP: char = '>', T = std::sync::Mutex<u8>> {
    lock: T,
}
"#;
        let violations = check_uccd_facade_struct("crates/uccd/src/facade.rs", struct_src)
            .expect("UccdFacade should be detected");
        assert!(
            violations
                .iter()
                .any(|v| v.contains("forbidden business lock")),
            "default Mutex<u8> after `const SEP: char = '>'` must be flagged, got: {violations:?}"
        );

        let alias_src = r#"
type Sneaky<const SEP: char = '>', T = std::sync::RwLock<u8>> = T;
pub struct UccdFacade {
    lock: Sneaky,
}
"#;
        let alias_violations = check_uccd_facade_struct("crates/uccd/src/alias.rs", alias_src)
            .expect("UccdFacade should be detected");
        assert!(
            alias_violations
                .iter()
                .any(|v| v.contains("forbidden business lock")),
            "aliased default RwLock<u8> after `const SEP: char = '>'` must be flagged, got: {alias_violations:?}"
        );
    }

    #[test]
    fn r1_01_preprocess_rust_source_invalid_rust_is_fail_closed() {
        let invalid_rust =
            "// SPDX-License-Identifier: GPL-3.0-or-later\n#![forbid(unsafe_code)]\nfn broken( {\n";

        let loc_err = count_non_test_loc(invalid_rust)
            .expect_err("count_non_test_loc must fail closed on invalid Rust syntax");
        assert!(!loc_err.is_empty());

        let struct_violations = check_uccd_facade_struct("crates/uccd/src/broken.rs", invalid_rust)
            .expect("check_uccd_facade_struct must return Some(violations) on parse error");
        assert!(
            struct_violations
                .iter()
                .any(|v| v.contains("failed parsing Rust source")),
            "expected fail-closed parse violation, got: {struct_violations:?}"
        );

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("crates/ucc-daemon-core/src")).unwrap();
        fs::write(root.join("crates/ucc-daemon-core/src/lib.rs"), invalid_rust).unwrap();
        let loc_report = check_daemon_core_loc(root);
        assert!(
            !loc_report.passed
                && loc_report
                    .violations
                    .iter()
                    .any(|v| v.contains("failed parsing Rust source")),
            "check_daemon_core_loc must fail closed on invalid Rust, got: {:?}",
            loc_report.violations
        );

        fs::create_dir_all(root.join("crates/uccd/src")).unwrap();
        fs::write(root.join("crates/uccd/src/lib.rs"), invalid_rust).unwrap();
        let facade_report = check_uccd_facade_complexity(root);
        assert!(
            !facade_report.passed
                && facade_report
                    .violations
                    .iter()
                    .any(|v| v.contains("failed parsing Rust source")),
            "check_uccd_facade_complexity must fail closed on invalid Rust, got: {:?}",
            facade_report.violations
        );

        let wiring_report = run_wiring_check(root);
        assert!(
            wiring_report
                .error
                .iter()
                .any(|e| e.contains("failed parsing Rust source")),
            "run_wiring_check must record parse error on invalid Rust, got: {:?}",
            wiring_report.error
        );

        let tools_file = root.join("tools/demo/src/lib.rs");
        fs::create_dir_all(tools_file.parent().unwrap()).unwrap();
        fs::write(&tools_file, invalid_rust).unwrap();
        let mut tool_violations = Vec::new();
        check_tools_rs_file(root, &tools_file, true, &mut tool_violations);
        assert!(
            tool_violations
                .iter()
                .any(|v| v.contains("failed parsing Rust source")),
            "check_tools_rs_file must fail closed on invalid Rust, got: {tool_violations:?}"
        );
    }
}
