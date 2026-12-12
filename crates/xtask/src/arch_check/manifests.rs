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
use std::collections::{BTreeSet, HashSet};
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
    let doc = match toml_edit::Document::parse(lock_content) {
        Ok(doc) => doc,
        Err(err) => {
            return lock_err(
                0,
                Vec::new(),
                format!("Failed to parse Cargo.lock as valid TOML: {err}"),
            );
        }
    };

    let (mut scanned, mut violations) = (0usize, Vec::new());
    let mut record_pkg = |name: &str, version: &str| {
        scanned += 1;
        if forbidden.contains(name) {
            violations.push(SimDepViolation {
                crate_name: name.to_string(),
                version: version.to_string(),
            });
        }
    };

    match doc.get("package") {
        Some(toml_edit::Item::ArrayOfTables(packages)) => {
            for (idx, table) in packages.iter().enumerate() {
                let Some(name) = table
                    .get("name")
                    .and_then(|item| item.as_str())
                    .filter(|s| !s.is_empty())
                else {
                    return lock_err(
                        scanned,
                        violations,
                        format!(
                            "Malformed [[package]] entry #{idx} in Cargo.lock: missing non-empty string `name`"
                        ),
                    );
                };
                let version = table
                    .get("version")
                    .and_then(|item| item.as_str())
                    .unwrap_or_default();
                record_pkg(name, version);
            }
        }
        Some(toml_edit::Item::Value(toml_edit::Value::Array(packages))) => {
            for (idx, val) in packages.iter().enumerate() {
                let Some(table) = val.as_inline_table() else {
                    return lock_err(
                        scanned,
                        violations,
                        format!(
                            "Malformed `package` array entry #{idx} in Cargo.lock: expected inline table"
                        ),
                    );
                };
                let Some(name) = table
                    .get("name")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                else {
                    return lock_err(
                        scanned,
                        violations,
                        format!(
                            "Malformed `package` entry #{idx} in Cargo.lock: missing non-empty string `name`"
                        ),
                    );
                };
                let version = table
                    .get("version")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                record_pkg(name, version);
            }
        }
        Some(_) => {
            return lock_err(
                0,
                Vec::new(),
                "Invalid `package` entry in Cargo.lock (expected [[package]] array of tables)"
                    .to_string(),
            );
        }
        None => {}
    }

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
        if let Some(name) = extract_package_name_from_toml(&content)
            .map_err(|e| format!("Failed to parse {}: {e}", m.display()))?
        {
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

fn extract_package_name_from_toml(content: &str) -> Result<Option<String>, String> {
    let doc = toml_edit::Document::parse(content)
        .map_err(|e| format!("invalid TOML in manifest: {e}"))?;
    for section in ["package", "project"] {
        if let Some(item) = doc.get(section) {
            let table = item
                .as_table_like()
                .ok_or_else(|| format!("malformed `[{section}]` section (expected table)"))?;
            let name_item = table
                .get("name")
                .ok_or_else(|| format!("missing `name` in `[{section}]`"))?;
            let name = name_item
                .as_str()
                .ok_or_else(|| format!("non-string `name` in `[{section}]`"))?;
            if name.trim().is_empty() {
                return Err(format!("empty `name` in `[{section}]`"));
            }
            return Ok(Some(name.to_string()));
        }
    }
    Ok(None)
}

// ----------------------------------------------------------------------------
// Compact TOML and workspace glob helpers (shared with lib.rs / phase3_check)
// ----------------------------------------------------------------------------

pub(crate) fn split_toml_key_segments(key_path: &str) -> Vec<String> {
    toml_edit::Key::parse(key_path)
        .map(|keys| keys.into_iter().map(|k| k.get().to_string()).collect())
        .unwrap_or_default()
}

pub(crate) fn combine_multiline_toml_statements(content: &str) -> Vec<(usize, String)> {
    let (mut out, mut acc, mut start_line) = (Vec::new(), String::new(), 0);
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
        }
        if !acc.is_empty() && !scanner.in_multiline_string() {
            let (brk, brc) = crate::toml_bracket_brace_deltas(&acc);
            if brk <= 0 && brc <= 0 {
                out.push((start_line, std::mem::take(&mut acc)));
            }
        }
    }
    if !acc.is_empty() {
        out.push((start_line, acc));
    }
    out
}

fn normalize_glob_segments<'a>(segs: &[&'a str]) -> Result<Vec<&'a str>, String> {
    let mut normalized: Vec<&'a str> = Vec::with_capacity(segs.len());
    for &seg in segs {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".."
            || seg.contains('/')
            || seg.contains('\\')
            || has_forbidden_path_components(Path::new(seg))
        {
            return Err(format!("invalid workspace glob segment `{seg}`"));
        }
        if seg == "**" && normalized.last().copied() == Some("**") {
            continue;
        }
        normalized.push(seg);
    }
    Ok(normalized)
}

fn glob_segments_match(pattern: &[&str], path_segs: &[&str]) -> bool {
    let m = pattern.len();
    let n = path_segs.len();
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[0][0] = true;
    for i in 1..=m {
        if pattern[i - 1] == "**" {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for i in 1..=m {
        for j in 1..=n {
            if pattern[i - 1] == "**" {
                dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
            } else if glob_segment_matches(pattern[i - 1], path_segs[j - 1]) {
                dp[i][j] = dp[i - 1][j - 1];
            }
        }
    }
    dp[m][n]
}

fn is_path_pruned_by_excludes(base: &Path, candidate: &Path, exclude_globs: &[Vec<&str>]) -> bool {
    if exclude_globs.is_empty() {
        return false;
    }
    let Ok(rel) = candidate.strip_prefix(base) else {
        return false;
    };
    let mut rel_segs = Vec::new();
    for comp in rel.components() {
        if let Component::Normal(seg) = comp {
            let Some(s) = seg.to_str() else {
                return false;
            };
            rel_segs.push(s);
        }
    }
    exclude_globs
        .iter()
        .any(|pat| (0..=rel_segs.len()).any(|k| glob_segments_match(pat, &rel_segs[..k])))
}

pub(crate) fn expand_workspace_member_pattern(
    base: &Path,
    segs: &[&str],
    exclude_patterns: &[Vec<String>],
    out: &mut Vec<PathBuf>,
) -> Result<bool, String> {
    let normalized = normalize_glob_segments(segs)?;
    let mut exclude_globs: Vec<Vec<&str>> = Vec::with_capacity(exclude_patterns.len());
    for pat in exclude_patterns {
        let pat_refs: Vec<&str> = pat.iter().map(String::as_str).collect();
        exclude_globs.push(normalize_glob_segments(&pat_refs)?);
    }
    let mut visited: HashSet<(PathBuf, usize)> = HashSet::new();
    let mut found: BTreeSet<PathBuf> = BTreeSet::new();
    let mut pruned_any = false;
    let mut ctx = ExpandWorkspaceCtx {
        base,
        full_segs: &normalized,
        require_cargo_toml: true,
        exclude_globs: &exclude_globs,
        visited: &mut visited,
        found: &mut found,
        pruned_any: &mut pruned_any,
    };
    expand_workspace_pattern_inner(base, 0, 0, &mut ctx)?;
    for path in found {
        if !out.contains(&path) {
            out.push(path);
        }
    }
    Ok(pruned_any)
}

struct ExpandWorkspaceCtx<'a> {
    base: &'a Path,
    full_segs: &'a [&'a str],
    require_cargo_toml: bool,
    exclude_globs: &'a [Vec<&'a str>],
    visited: &'a mut HashSet<(PathBuf, usize)>,
    found: &'a mut BTreeSet<PathBuf>,
    pruned_any: &'a mut bool,
}

fn expand_workspace_pattern_inner(
    cur: &Path,
    mut seg_idx: usize,
    dir_depth: usize,
    ctx: &mut ExpandWorkspaceCtx<'_>,
) -> Result<(), String> {
    if dir_depth > 24 {
        return Err(format!("workspace glob too deep under {}", cur.display()));
    }
    while seg_idx + 1 < ctx.full_segs.len()
        && ctx.full_segs[seg_idx] == "**"
        && ctx.full_segs[seg_idx + 1] == "**"
    {
        seg_idx += 1;
    }
    if !ctx.visited.insert((cur.to_path_buf(), seg_idx)) {
        return Ok(());
    }
    if is_path_pruned_by_excludes(ctx.base, cur, ctx.exclude_globs) {
        *ctx.pruned_any = true;
        return Ok(());
    }
    let Some(&head) = ctx.full_segs.get(seg_idx) else {
        if check_dir_not_symlink(cur)?
            && (!ctx.require_cargo_toml || check_file_not_symlink(&cur.join("Cargo.toml"))?)
        {
            ctx.found.insert(cur.to_path_buf());
        }
        return Ok(());
    };
    if head.is_empty() || head == "." {
        return expand_workspace_pattern_inner(cur, seg_idx + 1, dir_depth, ctx);
    }
    if head == ".."
        || head.contains('/')
        || head.contains('\\')
        || has_forbidden_path_components(Path::new(head))
    {
        return Err(format!("invalid workspace glob segment `{head}`"));
    }
    if head == "**" || head.contains(['*', '?', '[']) {
        if head == "**" {
            expand_workspace_pattern_inner(cur, seg_idx + 1, dir_depth, ctx)?;
        }
        if check_dir_not_symlink(cur)? {
            let next_idx = if head == "**" { seg_idx } else { seg_idx + 1 };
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
                if !matched {
                    continue;
                }
                let p = e.path();
                if is_path_pruned_by_excludes(ctx.base, &p, ctx.exclude_globs) {
                    *ctx.pruned_any = true;
                    continue;
                }
                if check_dir_not_symlink(&p)? {
                    expand_workspace_pattern_inner(&p, next_idx, dir_depth + 1, ctx)?;
                }
            }
        }
    } else {
        let next = cur.join(head);
        if is_path_pruned_by_excludes(ctx.base, &next, ctx.exclude_globs) {
            *ctx.pruned_any = true;
            return Ok(());
        }
        if check_dir_not_symlink(&next)? {
            expand_workspace_pattern_inner(&next, seg_idx + 1, dir_depth + 1, ctx)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r4_01_lock_check_catches_multiline_triple_quoted_and_unicode_escaped_sim_deps() {
        let ml_dq = concat!(
            "[[package]]\n",
            "name = \"\"\"\nproptest\"\"\"\n",
            "version = \"1.5.0\"\n",
        );
        let rep = check_no_sim_deps_in_lock_content(ml_dq);
        assert!(
            !rep.passed,
            "multiline basic string proptest must be caught: {rep:?}"
        );
        assert_eq!(rep.packages_scanned, 1);
        assert_eq!(rep.violations.len(), 1);
        assert_eq!(rep.violations[0].crate_name, "proptest");

        let ml_sq = "[[package]]\nname = '''\nloom'''\nversion = '''0.7.0'''\n";
        let rep_sq = check_no_sim_deps_in_lock_content(ml_sq);
        assert!(
            !rep_sq.passed,
            "multiline literal string loom must be caught: {rep_sq:?}"
        );
        assert_eq!(rep_sq.violations.len(), 1);
        assert_eq!(rep_sq.violations[0].crate_name, "loom");

        let unicode_esc = concat!(
            "[[\"\\u0070ackage\"]]\n",
            "\"\\u006eame\" = \"\\u0070roptest\"\n",
            "\"\\U00000076ersion\" = \"1.5.0\"\n",
        );
        let rep_u = check_no_sim_deps_in_lock_content(unicode_esc);
        assert!(
            !rep_u.passed,
            "unicode-escaped key/value must be caught: {rep_u:?}"
        );
        assert_eq!(rep_u.violations.len(), 1);
        assert_eq!(rep_u.violations[0].crate_name, "proptest");

        let inline_arr = "package = [{ name = \"stateright\", version = \"0.30.0\" }]\n";
        let rep_inline = check_no_sim_deps_in_lock_content(inline_arr);
        assert!(
            !rep_inline.passed,
            "inline table array must be caught: {rep_inline:?}"
        );
        assert_eq!(rep_inline.violations.len(), 1);
        assert_eq!(rep_inline.violations[0].crate_name, "stateright");

        let malformed = "[[package]\nname = \"ucc-core\"\n";
        let rep_bad = check_no_sim_deps_in_lock_content(malformed);
        assert!(
            !rep_bad.passed,
            "malformed Cargo.lock TOML must fail closed"
        );
        assert!(rep_bad.error.is_some());
    }

    #[test]
    fn r4_02_split_toml_key_segments_decodes_unicode_escapes_and_rejects_invalid() {
        assert_eq!(split_toml_key_segments(r#""\u006eame""#), vec!["name"]);
        assert_eq!(
            split_toml_key_segments(r#""\U00000070ackage"."\u006eame""#),
            vec!["package", "name"]
        );
        assert_eq!(
            split_toml_key_segments(r#"workspace . "package""#),
            vec!["workspace", "package"]
        );
        assert!(split_toml_key_segments(".invalid..key").is_empty());
    }

    #[test]
    fn r4_02_discover_tools_package_names_handles_multiline_and_unicode_escapes() {
        let tmp = tempfile::tempdir().unwrap();
        let tool_dir = tmp.path().join("tools/sim-tool");
        fs::create_dir_all(&tool_dir).unwrap();
        fs::write(
            tool_dir.join("Cargo.toml"),
            concat!(
                "[\"\\u0070ackage\"]\n",
                "\"\\u006eame\" = \"\"\"\nsim-hidden\"\"\"\n",
                "version = \"0.1.0\"\n",
            ),
        )
        .unwrap();
        fs::write(
            tmp.path().join("Cargo.lock"),
            "[[package]]\nname = \"sim-hidden\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();

        let rep = check_no_sim_deps_in_prod_lock(tmp.path());
        assert!(
            !rep.passed,
            "dynamically discovered tool crate must be blocked: {rep:?}"
        );
        assert_eq!(rep.violations.len(), 1);
        assert_eq!(rep.violations[0].crate_name, "sim-hidden");
    }

    #[test]
    fn r4_03_expand_workspace_pattern_collapses_double_stars_and_validates_head() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("crates/nested/demo");
        fs::create_dir_all(&target).unwrap();
        fs::write(
            target.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();

        let mut segs = vec!["**"; 30];
        segs.push("demo");
        let mut out = Vec::new();
        expand_workspace_member_pattern(tmp.path(), &segs, &[], &mut out)
            .expect("collapsed ** must not hit depth limit");
        assert_eq!(out, vec![target]);

        for bad in [
            vec!["crates", "..", "etc"],
            vec!["/etc"],
            vec!["crates/a"],
            vec!["crates\\a"],
        ] {
            let mut bad_out = Vec::new();
            let err = expand_workspace_member_pattern(tmp.path(), &bad, &[], &mut bad_out)
                .expect_err("forbidden glob segment must be rejected");
            assert!(
                err.contains("invalid workspace glob segment"),
                "unexpected error for {bad:?}: {err}"
            );
        }
    }

    #[test]
    fn r4_03_expand_workspace_pattern_memoizes_and_deduplicates_deterministically() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a/b/c/d/e/f/crate_z");
        let b = tmp.path().join("a/b/c/d/e/crate_a");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("Cargo.toml"), "[package]\nname = \"crate_z\"\n").unwrap();
        fs::write(b.join("Cargo.toml"), "[package]\nname = \"crate_a\"\n").unwrap();

        // Alternating `**/*/**/...` would blow up exponentially without (PathBuf, usize) memoization
        // and produce duplicate matches without deterministic deduplication.
        let pattern = [
            "**", "*", "**", "*", "**", "*", "**", "*", "**", "*", "**", "*", "**",
        ];
        let mut out = Vec::new();
        expand_workspace_member_pattern(tmp.path(), &pattern, &[], &mut out)
            .expect("memoized alternating **/* pattern must complete quickly");
        assert_eq!(out, vec![b, a]);
    }

    #[test]
    fn r4_04_lock_check_fails_closed_on_malformed_package_and_extract_supports_legacy_project() {
        // [[package]] missing `name` must fail closed rather than being silently skipped.
        let missing_name = concat!(
            "[[package]]\n",
            "name = \"ucc-core\"\n",
            "version = \"1.0.0\"\n",
            "[[package]]\n",
            "version = \"0.1.0\"\n",
        );
        let rep = check_no_sim_deps_in_lock_content(missing_name);
        assert!(
            !rep.passed,
            "[[package]] missing name must fail closed: {rep:?}"
        );
        assert!(
            rep.error
                .as_deref()
                .is_some_and(|e| e.contains("missing non-empty string `name`")),
            "unexpected error: {rep:?}"
        );

        // Inline table array missing `name` or containing a non-table must also fail closed.
        let inline_missing = "package = [{ version = \"1.0.0\" }]\n";
        let rep_im = check_no_sim_deps_in_lock_content(inline_missing);
        assert!(
            !rep_im.passed,
            "inline package missing name must fail closed: {rep_im:?}"
        );
        assert!(rep_im.error.is_some());

        let inline_non_table = "package = [\"not-a-table\"]\n";
        let rep_nt = check_no_sim_deps_in_lock_content(inline_non_table);
        assert!(
            !rep_nt.passed,
            "inline non-table entry must fail closed: {rep_nt:?}"
        );
        assert!(rep_nt.error.is_some());

        // Legacy `[project]` manifest section is recognized by extract_package_name_from_toml.
        let legacy = "[project]\nname = \"legacy-sim-tool\"\nversion = \"0.1.0\"\n";
        assert_eq!(
            extract_package_name_from_toml(legacy).unwrap().as_deref(),
            Some("legacy-sim-tool")
        );

        // `[package]` takes precedence if present.
        let modern = "[package]\nname = \"modern-tool\"\n";
        assert_eq!(
            extract_package_name_from_toml(modern).unwrap().as_deref(),
            Some("modern-tool")
        );
    }

    #[test]
    fn r4_03_and_r4_04_extract_package_name_fail_closed_and_multiline_toml_statements() {
        // Missing [package]/[project] (virtual workspace) -> Ok(None)
        assert_eq!(
            extract_package_name_from_toml("[workspace]\nmembers = []\n").unwrap(),
            None
        );

        // Malformed table, missing name, non-string name, empty name -> Err
        for bad in [
            "package = \"not-a-table\"\n",
            "project = 42\n",
            "[package]\nversion = \"0.1.0\"\n",
            "[project]\nversion = \"0.1.0\"\n",
            "[package]\nname = 123\n",
            "[package]\nname = \"\"\n",
            "[package]\nname = \"   \"\n",
        ] {
            assert!(
                extract_package_name_from_toml(bad).is_err(),
                "expected error for malformed manifest:\n{bad}"
            );
        }

        // R4-03: brackets/braces inside multiline strings do not corrupt statement grouping
        let toml = concat!(
            "desc = \"\"\"\n",
            "contains [ unclosed { brace\n",
            "\"\"\"\n",
            "members = [\n",
            "  \"a\",\n",
            "]\n",
        );
        let stmts = combine_multiline_toml_statements(toml);
        assert_eq!(stmts.len(), 2, "{stmts:?}");
        assert_eq!(stmts[0].0, 1);
        assert_eq!(stmts[1].0, 4);
        assert!(stmts[1].1.contains("\"a\""));
    }
}
