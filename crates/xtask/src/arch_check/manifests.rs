// SPDX-License-Identifier: GPL-3.0-or-later

//! Workspace inventory (`cargo metadata --no-deps --offline`), production
//! `Cargo.lock` dependency checks, performance baseline validation, and
//! compact TOML/glob manifest helpers.

use super::{
    check_dir_not_symlink, check_existing_ancestors_no_symlinks, check_file_not_symlink,
    check_path_no_symlinks, glob_segment_matches, PackageInventory, SimDepViolation,
    SimDepsLockReport, TargetInventory, WorkspaceInventory, FORBIDDEN_SIM_CRATES,
};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

fn lock_err(
    packages_scanned: usize,
    violations: Vec<SimDepViolation>,
    err: String,
) -> SimDepsLockReport {
    SimDepsLockReport {
        rule: "NO_SIM_DEPS_IN_PROD_LOCK",
        passed: false,
        packages_scanned,
        violations,
        error: Some(err),
    }
}

pub(super) fn has_forbidden_path_components(p: &Path) -> bool {
    p.components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    })
}

/// Loads workspace packages and targets via `cargo metadata --format-version 1 --no-deps --offline`.
pub fn load_workspace_inventory(manifest_path: &Path) -> Result<WorkspaceInventory, String> {
    check_existing_ancestors_no_symlinks(manifest_path, "manifest_path")?;
    if !check_file_not_symlink(manifest_path)? {
        return Err(format!(
            "manifest path missing or not a file: {}",
            manifest_path.display()
        ));
    }
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let disp = manifest_path.display();
    let out = std::process::Command::new(&cargo)
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--offline",
            "--manifest-path",
        ])
        .arg(manifest_path)
        .output()
        .map_err(|e| format!("failed to execute `cargo metadata` for {disp}: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "`cargo metadata` failed for {disp} ({}): {}",
            out.status,
            stderr.trim()
        ));
    }
    let json: Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("`cargo metadata` malformed JSON for {disp}: {e}"))?;
    let inv = parse_workspace_inventory_json(&json)?;
    validate_workspace_inventory(&inv)?;
    Ok(inv)
}

fn req_str<'a>(
    obj: &'a serde_json::Map<String, Value>,
    key: &str,
    ctx: &str,
) -> Result<&'a str, String> {
    obj.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("{ctx} missing non-empty string `{key}`"))
}

fn parse_workspace_inventory_json(root: &Value) -> Result<WorkspaceInventory, String> {
    let obj = root
        .as_object()
        .ok_or("cargo metadata root JSON must be an object")?;
    let ws_root = PathBuf::from(req_str(obj, "workspace_root", "cargo metadata")?);
    let member_filter: Option<BTreeSet<&str>> = match obj.get("workspace_members") {
        Some(v) => {
            let arr = v
                .as_array()
                .ok_or("cargo metadata `workspace_members` must be an array")?;
            let mut set = BTreeSet::new();
            for item in arr {
                set.insert(
                    item.as_str()
                        .filter(|s| !s.is_empty())
                        .ok_or("invalid workspace_members entry")?,
                );
            }
            Some(set)
        }
        None => None,
    };
    let raw_pkgs = obj
        .get("packages")
        .and_then(Value::as_array)
        .ok_or("cargo metadata missing `packages`")?;
    let mut packages = Vec::new();
    for raw in raw_pkgs {
        let p = raw
            .as_object()
            .ok_or("cargo metadata package must be an object")?;
        if let Some(ref members) = member_filter {
            if !members.contains(req_str(p, "id", "package")?) {
                continue;
            }
        }
        let name = req_str(p, "name", "package")?.to_string();
        let manifest_path = PathBuf::from(req_str(p, "manifest_path", &name)?);
        let crate_root = manifest_path
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .ok_or_else(|| format!("package `{name}` manifest_path has no parent"))?
            .to_path_buf();
        let mut features: Vec<String> = p
            .get("features")
            .and_then(Value::as_object)
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        features.sort();
        let targets = p
            .get("targets")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|t| {
                        let o = t.as_object()?;
                        let src = o.get("src_path")?.as_str().filter(|s| !s.is_empty())?;
                        let t_name = o
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let kinds = o
                            .get("kind")
                            .and_then(Value::as_array)
                            .map(|k| {
                                k.iter()
                                    .filter_map(Value::as_str)
                                    .map(ToString::to_string)
                                    .collect()
                            })
                            .unwrap_or_default();
                        Some(TargetInventory {
                            name: t_name,
                            kinds,
                            src_path: PathBuf::from(src),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        packages.push(PackageInventory {
            name,
            manifest_path,
            crate_root,
            features,
            targets,
        });
    }
    if packages.is_empty() {
        return Err("cargo metadata returned zero workspace packages".to_string());
    }
    packages.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(WorkspaceInventory {
        workspace_root: ws_root,
        packages,
    })
}

fn validate_member_path(
    ws_root: &Path,
    path: &Path,
    label: &str,
    expect_dir: bool,
) -> Result<(), String> {
    let rel = path
        .strip_prefix(ws_root)
        .map_err(|_| format!("{label} outside workspace root: {}", path.display()))?;
    if has_forbidden_path_components(rel) {
        return Err(format!(
            "{label} contains disallowed path traversal: {}",
            path.display()
        ));
    }
    let rel_str = rel
        .to_str()
        .ok_or_else(|| format!("{label} not valid UTF-8"))?;
    if !rel_str.is_empty() {
        let _ = check_path_no_symlinks(ws_root, rel_str)?;
    }
    let ok = if expect_dir {
        check_dir_not_symlink(path)?
    } else {
        check_file_not_symlink(path)?
    };
    if !ok {
        return Err(format!("{label} missing or wrong type: {}", path.display()));
    }
    Ok(())
}

fn validate_workspace_inventory(inv: &WorkspaceInventory) -> Result<(), String> {
    check_existing_ancestors_no_symlinks(&inv.workspace_root, "workspace_root")?;
    if !check_dir_not_symlink(&inv.workspace_root)? {
        return Err(format!(
            "workspace root missing: {}",
            inv.workspace_root.display()
        ));
    }
    let r = &inv.workspace_root;
    for p in &inv.packages {
        validate_member_path(
            r,
            &p.manifest_path,
            &format!("package `{}` manifest", p.name),
            false,
        )?;
        validate_member_path(
            r,
            &p.crate_root,
            &format!("package `{}` crate_root", p.name),
            true,
        )?;
        for t in &p.targets {
            validate_member_path(
                r,
                &t.src_path,
                &format!("target `{}` src_path", t.name),
                false,
            )?;
        }
    }
    Ok(())
}

/// Runs Clippy semantic lint enforcement (`clippy::disallowed_types` and `clippy::disallowed_methods`).
pub fn run_semantic_clippy_check(
    manifest_path: &Path,
    clippy_conf_dir: &Path,
    extra_args: &[&str],
    target_dir: &Path,
) -> Result<(), String> {
    run_semantic_clippy_check_impl(manifest_path, clippy_conf_dir, extra_args, target_dir, None)
}

pub(crate) fn run_semantic_clippy_check_with_preloaded_inventory(
    manifest_path: &Path,
    clippy_conf_dir: &Path,
    inventory: &WorkspaceInventory,
    extra_args: &[&str],
    target_dir: &Path,
) -> Result<(), String> {
    run_semantic_clippy_check_impl(
        manifest_path,
        clippy_conf_dir,
        extra_args,
        target_dir,
        Some(inventory),
    )
}

fn run_semantic_clippy_check_impl(
    manifest_path: &Path,
    clippy_conf_dir: &Path,
    extra_args: &[&str],
    target_dir: &Path,
    preloaded: Option<&WorkspaceInventory>,
) -> Result<(), String> {
    check_existing_ancestors_no_symlinks(manifest_path, "manifest_path")?;
    if !check_file_not_symlink(manifest_path)? {
        return Err(format!(
            "manifest path missing: {}",
            manifest_path.display()
        ));
    }
    check_existing_ancestors_no_symlinks(clippy_conf_dir, "clippy_conf_dir")?;
    let conf_ok = if check_dir_not_symlink(clippy_conf_dir)? {
        let has_clippy_toml = check_file_not_symlink(&clippy_conf_dir.join("clippy.toml"))?;
        let has_dot_clippy_toml = check_file_not_symlink(&clippy_conf_dir.join(".clippy.toml"))?;
        has_clippy_toml || has_dot_clippy_toml
    } else {
        false
    };
    if !conf_ok {
        return Err(format!(
            "invalid clippy config dir (missing clippy.toml): {}",
            clippy_conf_dir.display()
        ));
    }
    let abs_conf = fs::canonicalize(clippy_conf_dir)
        .map_err(|e| format!("canonicalize {}: {e}", clippy_conf_dir.display()))?;
    check_existing_ancestors_no_symlinks(target_dir, "target_dir")?;
    if let Ok(m) = fs::symlink_metadata(target_dir) {
        if m.file_type().is_symlink() || !m.is_dir() {
            return Err(format!(
                "invalid target_dir (symlink or not a directory): {}",
                target_dir.display()
            ));
        }
    }
    if let Some(inv) = preloaded {
        validate_workspace_inventory(inv)?;
        if inv.packages.is_empty() {
            return Err("preloaded workspace inventory has no packages".to_string());
        }
        let mdir = manifest_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let exp = fs::canonicalize(mdir).map_err(|e| format!("canonicalize failed: {e}"))?;
        let act = fs::canonicalize(&inv.workspace_root)
            .map_err(|e| format!("canonicalize failed: {e}"))?;
        if act != exp {
            return Err(format!(
                "preloaded workspace_root {} does not match manifest directory {}",
                act.display(),
                exp.display()
            ));
        }
    } else {
        let _ = load_workspace_inventory(manifest_path)?;
    }

    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut cmd = std::process::Command::new(&cargo);
    cmd.args(["clippy", "--manifest-path"])
        .arg(manifest_path)
        .arg("--offline")
        .args(extra_args)
        .args([
            "--",
            "-D",
            "clippy::disallowed_types",
            "-D",
            "clippy::disallowed_methods",
        ])
        .env("CLIPPY_CONF_DIR", &abs_conf)
        .env("CARGO_TARGET_DIR", target_dir);
    if std::env::var_os("CARGO_INCREMENTAL").is_none() {
        cmd.env("CARGO_INCREMENTAL", "0");
    }
    if std::env::var_os("RUSTFLAGS").is_none() {
        cmd.env("RUSTFLAGS", "-C debuginfo=0");
    }
    let out = cmd
        .output()
        .map_err(|e| format!("failed to execute `cargo clippy`: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "`cargo clippy` semantic check failed ({}):\n{}\n{}",
            out.status,
            String::from_utf8_lossy(&out.stdout).trim(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

/// Checks that no simulation/tools crates appear in the root production `Cargo.lock`.
pub fn check_no_sim_deps_in_prod_lock(repo_root: &Path) -> SimDepsLockReport {
    let mut forbidden: BTreeSet<String> = FORBIDDEN_SIM_CRATES
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    match discover_tools_package_names(repo_root) {
        Ok(dynamic) => forbidden.extend(dynamic),
        Err(err) => return lock_err(0, Vec::new(), err),
    }
    let lock_path = repo_root.join("Cargo.lock");
    if let Err(err) = check_file_not_symlink(&lock_path) {
        return lock_err(0, Vec::new(), err);
    }
    let content = match crate::read_regular_to_string_nofollow(&lock_path) {
        Ok(c) => c,
        Err(err) => {
            return lock_err(
                0,
                Vec::new(),
                format!("Failed to read {}: {err}", lock_path.display()),
            )
        }
    };
    check_no_sim_deps_in_lock_content_with_forbidden(&content, &forbidden)
}

/// Scans raw `Cargo.lock` content for [`FORBIDDEN_SIM_CRATES`].
pub fn check_no_sim_deps_in_lock_content(lock_content: &str) -> SimDepsLockReport {
    let forbidden: BTreeSet<String> = FORBIDDEN_SIM_CRATES
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    check_no_sim_deps_in_lock_content_with_forbidden(lock_content, &forbidden)
}

fn check_no_sim_deps_in_lock_content_with_forbidden(
    lock_content: &str,
    forbidden: &BTreeSet<String>,
) -> SimDepsLockReport {
    let (mut scanned, mut violations) = (0usize, Vec::new());
    let (mut in_pkg, mut cur_name, mut cur_ver) = (false, None::<String>, None::<String>);

    let flush = |name: &mut Option<String>,
                 ver: &mut Option<String>,
                 n: &mut usize,
                 out: &mut Vec<SimDepViolation>| {
        if let Some(pkg_name) = name.take() {
            *n += 1;
            let version = ver.take().unwrap_or_default();
            if forbidden.contains(&pkg_name) {
                out.push(SimDepViolation {
                    crate_name: pkg_name,
                    version,
                });
            }
        } else {
            *ver = None;
        }
    };

    for (_, stmt) in combine_multiline_toml_statements(lock_content) {
        if let Some(inner) = stmt.strip_prefix("[[").and_then(|s| s.strip_suffix("]]")) {
            flush(&mut cur_name, &mut cur_ver, &mut scanned, &mut violations);
            let segs = split_toml_key_segments(inner);
            in_pkg = segs.len() == 1 && segs[0] == "package";
            continue;
        }
        if stmt.starts_with('[') && stmt.ends_with(']') {
            flush(&mut cur_name, &mut cur_ver, &mut scanned, &mut violations);
            in_pkg = false;
            continue;
        }
        if !in_pkg {
            continue;
        }
        if let Some(v) = parse_toml_string_field(&stmt, "name") {
            cur_name = Some(v);
        } else if let Some(v) = parse_toml_string_field(&stmt, "version") {
            cur_ver = Some(v);
        }
    }
    flush(&mut cur_name, &mut cur_ver, &mut scanned, &mut violations);

    let error = (scanned == 0).then(|| "No [[package]] entries found in Cargo.lock".to_string());
    SimDepsLockReport {
        rule: "NO_SIM_DEPS_IN_PROD_LOCK",
        passed: error.is_none() && violations.is_empty(),
        packages_scanned: scanned,
        violations,
        error,
    }
}

fn discover_tools_package_names(repo_root: &Path) -> Result<Vec<String>, String> {
    let tools_dir = repo_root.join("tools");
    match fs::symlink_metadata(&tools_dir) {
        Ok(m) if m.file_type().is_symlink() => {
            return Err(format!("symlink forbidden: {}", tools_dir.display()))
        }
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Err(format!("expected dir at {}", tools_dir.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("symlink_metadata {}: {e}", tools_dir.display())),
    }
    let mut manifests = Vec::new();
    collect_cargo_tomls(&tools_dir, 0, &mut manifests)?;
    let mut names = BTreeSet::new();
    for m in manifests {
        let content = crate::read_regular_to_string_nofollow(&m)
            .map_err(|e| format!("Failed to read {}: {e}", m.display()))?;
        if let Some(name) = extract_package_name_from_toml(&content) {
            names.insert(name);
        }
    }
    Ok(names.into_iter().collect())
}

fn collect_cargo_tomls(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) -> Result<(), String> {
    if depth > 16 {
        return Err(format!(
            "directory nesting too deep under {}",
            dir.display()
        ));
    }
    for entry in fs::read_dir(dir).map_err(|e| format!("read_dir {}: {e}", dir.display()))? {
        let entry = entry.map_err(|e| format!("dir entry: {e}"))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("symlink_metadata {}: {e}", path.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!("symlink forbidden: {}", path.display()));
        }
        let fname = entry.file_name();
        if meta.is_dir() && fname != "target" && fname != ".git" {
            collect_cargo_tomls(&path, depth + 1, out)?;
        } else if meta.is_file() && fname == "Cargo.toml" {
            out.push(path);
        }
    }
    Ok(())
}

fn extract_package_name_from_toml(content: &str) -> Option<String> {
    let (mut in_root, mut in_pkg) = (true, false);
    for (_, stmt) in combine_multiline_toml_statements(content) {
        if stmt.starts_with('[') && stmt.ends_with(']') {
            let segs = split_toml_key_segments(stmt.trim_matches(|c| c == '[' || c == ']'));
            in_root = false;
            in_pkg = segs.len() == 1 && segs[0] == "package";
            continue;
        }
        if let Some((lhs, rhs)) = split_once_outside_quotes(&stmt, '=') {
            let segs = split_toml_key_segments(lhs);
            if (in_pkg && segs.len() == 1 && segs[0] == "name")
                || (in_root && segs.len() == 2 && segs[0] == "package" && segs[1] == "name")
            {
                return crate::phase3_check::parse_toml_string_literal(rhs);
            }
            if in_root && segs.len() == 1 && segs[0] == "package" {
                if let Some(inner) = rhs
                    .trim()
                    .strip_prefix('{')
                    .and_then(|s| s.strip_suffix('}'))
                {
                    for part in split_top_level_commas(inner) {
                        if let Some(val) = parse_toml_string_field(part, "name") {
                            return Some(val);
                        }
                    }
                }
            }
        }
    }
    None
}

// ----------------------------------------------------------------------------
// Compact TOML and workspace glob helpers (shared with lib.rs / phase3_check)
// ----------------------------------------------------------------------------

pub(crate) fn parse_toml_string_field(stmt: &str, key: &str) -> Option<String> {
    let (lhs, rhs) = split_once_outside_quotes(stmt, '=')?;
    let segs = split_toml_key_segments(lhs);
    (segs.len() == 1 && segs[0] == key)
        .then(|| crate::phase3_check::parse_toml_string_literal(rhs))
        .flatten()
}

pub(super) fn parse_workspace_array_from_toml(content: &str, key: &str) -> Vec<String> {
    let (mut in_root, mut in_ws, mut out) = (true, false, Vec::new());
    for (_, stmt) in combine_multiline_toml_statements(content) {
        if stmt.starts_with('[') && stmt.ends_with(']') {
            let segs = split_toml_key_segments(stmt.trim_matches(|c| c == '[' || c == ']'));
            in_root = false;
            in_ws = segs.len() == 1 && segs[0] == "workspace";
            continue;
        }
        if let Some((lhs, rhs)) = split_once_outside_quotes(&stmt, '=') {
            let segs = split_toml_key_segments(lhs);
            let matched = (in_ws && segs.len() == 1 && segs[0] == key)
                || (in_root && segs.len() == 2 && segs[0] == "workspace" && segs[1] == key);
            if matched {
                if let Some(arr) = rhs
                    .trim()
                    .strip_prefix('[')
                    .and_then(|s| s.strip_suffix(']'))
                {
                    for item in split_top_level_commas(arr) {
                        if let Some(s) = crate::phase3_check::parse_toml_string_literal(item) {
                            out.push(s);
                        }
                    }
                }
            }
        }
    }
    out
}

fn step_quote(quote: &mut Option<char>, esc: &mut bool, ch: char) -> bool {
    if let Some(q) = *quote {
        if *esc {
            *esc = false;
        } else if q == '"' && ch == '\\' {
            *esc = true;
        } else if ch == q {
            *quote = None;
        }
        return true;
    }
    if ch == '"' || ch == '\'' {
        *quote = Some(ch);
        return true;
    }
    false
}

pub(crate) fn split_toml_key_segments(key_path: &str) -> Vec<String> {
    let (mut segs, mut cur, mut quote, mut esc, mut saw_q) =
        (Vec::new(), String::new(), None, false, false);
    for ch in key_path.chars() {
        let (was_q, was_esc) = (quote.is_some(), esc);
        if step_quote(&mut quote, &mut esc, ch) {
            saw_q = true;
            if was_q && (was_esc || (!esc && quote.is_some())) {
                cur.push(ch);
            }
            continue;
        }
        if ch == '.' {
            let seg = if saw_q {
                cur.clone()
            } else {
                cur.trim().to_string()
            };
            if !saw_q && seg.is_empty() {
                return Vec::new();
            }
            segs.push(seg);
            cur.clear();
            saw_q = false;
        } else if !ch.is_whitespace() || (!saw_q && !cur.is_empty()) {
            cur.push(ch);
        }
    }
    if quote.is_some() {
        return Vec::new();
    }
    let seg = if saw_q { cur } else { cur.trim().to_string() };
    if !saw_q && seg.is_empty() {
        return Vec::new();
    }
    segs.push(seg);
    segs
}

fn skip_toml_string(s: &str, i: usize) -> Option<usize> {
    let b = s.as_bytes();
    let len = b.len();
    let &q = b.get(i)?;
    if q != b'"' && q != b'\'' {
        return None;
    }
    let triple = i + 2 < len && b[i + 1] == q && b[i + 2] == q;
    let mut j = i + if triple { 3 } else { 1 };
    while j < len {
        if q == b'"' && b[j] == b'\\' && j + 1 < len {
            j += 1 + s[j + 1..].chars().next().map_or(1, char::len_utf8);
            continue;
        }
        if triple {
            if j + 2 < len && b[j] == q && b[j + 1] == q && b[j + 2] == q {
                j += 3;
                let mut extra = 0usize;
                while extra < 2 && j < len && b[j] == q {
                    j += 1;
                    extra += 1;
                }
                return Some(j);
            }
        } else if b[j] == q {
            return Some(j + 1);
        }
        j += s[j..].chars().next().map_or(1, char::len_utf8);
    }
    Some(len)
}

pub(crate) fn split_once_outside_quotes(s: &str, delim: char) -> Option<(&str, &str)> {
    let mut i = 0usize;
    while i < s.len() {
        if let Some(next_i) = skip_toml_string(s, i) {
            i = next_i;
            continue;
        }
        let ch = s[i..].chars().next()?;
        if ch == delim {
            return Some((&s[..i], &s[i + ch.len_utf8()..]));
        }
        i += ch.len_utf8();
    }
    None
}

fn split_top_level_commas(s: &str) -> Vec<&str> {
    let (mut parts, mut start, mut depth, mut i) = (Vec::new(), 0usize, 0usize, 0usize);
    let bytes = s.as_bytes();
    while i < bytes.len() {
        if let Some(next_i) = skip_toml_string(s, i) {
            i = next_i;
            continue;
        }
        match bytes[i] {
            b'[' | b'{' => depth += 1,
            b']' | b'}' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                if !s[start..i].trim().is_empty() {
                    parts.push(s[start..i].trim());
                }
                start = i + 1;
            }
            _ => {}
        }
        i += s[i..].chars().next().map_or(1, char::len_utf8);
    }
    if !s[start..].trim().is_empty() {
        parts.push(s[start..].trim());
    }
    parts
}

pub(crate) fn combine_multiline_toml_statements(content: &str) -> Vec<(usize, String)> {
    let (mut out, mut acc, mut start_line, mut brk, mut brc) =
        (Vec::new(), String::new(), 0, 0isize, 0isize);
    let mut scanner = crate::TomlLineScanner::new();
    for (idx, raw) in content.lines().enumerate() {
        let stripped = scanner.strip_line(raw);
        let trimmed = stripped.trim();
        if !trimmed.is_empty() {
            if acc.is_empty() {
                start_line = idx + 1;
            } else {
                acc.push(' ');
            }
            acc.push_str(trimmed);
            let (bd, brd) = crate::toml_bracket_brace_deltas(trimmed);
            brk += bd;
            brc += brd;
        }
        if !acc.is_empty() && !scanner.in_multiline_string() && brk <= 0 && brc <= 0 {
            brk = 0;
            brc = 0;
            out.push((start_line, std::mem::take(&mut acc)));
        }
    }
    if !acc.is_empty() {
        out.push((start_line, acc));
    }
    out
}

pub(crate) fn expand_workspace_member_pattern(
    base: &Path,
    segs: &[&str],
    out: &mut Vec<PathBuf>,
) -> Result<(), String> {
    expand_workspace_pattern_inner(base, segs, true, 0, out)
}

pub(crate) fn expand_workspace_exclude_pattern(
    base: &Path,
    segs: &[&str],
    out: &mut Vec<PathBuf>,
) -> Result<(), String> {
    expand_workspace_pattern_inner(base, segs, false, 0, out)
}

fn expand_workspace_pattern_inner(
    cur: &Path,
    segs: &[&str],
    require_cargo_toml: bool,
    depth: usize,
    out: &mut Vec<PathBuf>,
) -> Result<(), String> {
    if depth > 24 {
        return Err(format!("workspace glob too deep under {}", cur.display()));
    }
    let Some((&head, rest)) = segs.split_first() else {
        if check_dir_not_symlink(cur)?
            && (!require_cargo_toml || check_file_not_symlink(&cur.join("Cargo.toml"))?)
        {
            out.push(cur.to_path_buf());
        }
        return Ok(());
    };
    if head == "**" || head.contains(['*', '?', '[']) {
        if head == "**" {
            expand_workspace_pattern_inner(cur, rest, require_cargo_toml, depth + 1, out)?;
        }
        if check_dir_not_symlink(cur)? {
            let next_segs = if head == "**" { segs } else { rest };
            for e in fs::read_dir(cur).map_err(|e| format!("read_dir {}: {e}", cur.display()))? {
                let e = e.map_err(|e| format!("dir entry: {e}"))?;
                let fname = e.file_name();
                if head == "**" && (fname == "target" || fname == ".git") {
                    continue;
                }
                let matched = head == "**"
                    || fname
                        .to_str()
                        .is_some_and(|s| glob_segment_matches(head, s));
                let p = e.path();
                if matched && check_dir_not_symlink(&p)? {
                    expand_workspace_pattern_inner(
                        &p,
                        next_segs,
                        require_cargo_toml,
                        depth + 1,
                        out,
                    )?;
                }
            }
        }
    } else {
        let next = cur.join(head);
        if check_dir_not_symlink(&next)? {
            expand_workspace_pattern_inner(&next, rest, require_cargo_toml, depth + 1, out)?;
        }
    }
    Ok(())
}
