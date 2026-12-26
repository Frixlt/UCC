// SPDX-License-Identifier: GPL-3.0-or-later
//! Workspace inventory, Clippy semantic checks, and `Cargo.lock` hygiene.
use super::{gate_json, FORBIDDEN_SIM_CRATES};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;
use std::{fs, process::Command};
pub fn load_workspace_inventory(manifest: &Path) -> Result<Value, String> {
    let mut cmd = Command::new(crate::cargo_bin());
    cmd.args("metadata --format-version 1 --no-deps --offline --manifest-path".split(' '));
    let out = cmd.arg(manifest).output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        let e = String::from_utf8_lossy(&out.stderr);
        return Err(format!("cargo metadata failed: {e}"));
    }
    let v: Value = serde_json::from_slice(&out.stdout).map_err(|e| format!("JSON: {e}"))?;
    let ws = v["workspace_root"]
        .as_str()
        .ok_or("missing workspace_root")?;
    let members: Option<BTreeSet<&str>> = v["workspace_members"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect());
    let (mut pkgs, mut targets, mut features) = (0, 0, 0);
    for p in v["packages"].as_array().ok_or("missing packages")? {
        let id = p["id"].as_str().unwrap_or("");
        if members.as_ref().is_some_and(|m| !m.contains(id)) {
            continue;
        }
        pkgs += 1;
        targets += p["targets"].as_array().map_or(0, Vec::len);
        features += p["features"].as_object().map_or(0, serde_json::Map::len);
    }
    (pkgs > 0)
        .then(|| json!({ "workspace_root": ws, "package_count": pkgs, "target_count": targets, "feature_count": features }))
        .ok_or_else(|| "zero workspace packages".into())
}
// Checks clippy.toml presence before invoking cargo clippy.
#[allow(clippy::disallowed_methods)]
pub fn run_semantic_clippy_check(
    m: &Path,
    conf: &Path,
    inv: &Value,
    extra: &[&str],
    td: &Path,
) -> Result<(), String> {
    if !conf.join("clippy.toml").is_file() && !conf.join(".clippy.toml").is_file() {
        return Err(format!("missing clippy.toml in {}", conf.display()));
    }
    let ws = inv["workspace_root"].as_str().unwrap_or("");
    let mdir = m
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    match (fs::canonicalize(ws), fs::canonicalize(mdir)) {
        (Ok(a), Ok(b)) if a == b => {}
        _ => return Err("preloaded workspace_root mismatch".into()),
    }
    let cdir = fs::canonicalize(conf).map_err(|e| e.to_string())?;
    let mut cmd = Command::new(crate::cargo_bin());
    cmd.args(["clippy", "--manifest-path"])
        .arg(m)
        .arg("--offline")
        .args(extra);
    cmd.args("-- -D clippy::disallowed_types -D clippy::disallowed_methods".split(' '));
    let out = cmd
        .env("CLIPPY_CONF_DIR", cdir)
        .env("CARGO_TARGET_DIR", td)
        .output();
    let out = out.map_err(|e| e.to_string())?;
    let err = || {
        format!(
            "cargo clippy failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )
    };
    out.status.success().then_some(()).ok_or_else(err)
}
#[rustfmt::skip]
fn lock_gate(n: usize, v: Vec<Value>, err: Option<String>) -> Value {
    gate_json("NO_SIM_DEPS_IN_PROD_LOCK", Some(("packages_scanned", n)), Value::Array(v), err)
}
// Optional tools/ workspace directory presence probe.
#[allow(clippy::disallowed_methods)]
pub fn check_no_sim_deps_in_prod_lock(repo_root: &Path) -> Value {
    let mut bad: BTreeSet<String> = FORBIDDEN_SIM_CRATES.iter().map(|&s| s.into()).collect();
    if repo_root.join("tools").is_dir() {
        let Ok(dirs) = crate::resolve_workspace_member_dirs(&repo_root.join("tools")) else {
            return lock_gate(0, vec![], Some("failed resolving tools members".into()));
        };
        for d in dirs {
            let doc = match crate::load_toml(&d.join("Cargo.toml")) {
                Ok(doc) => doc,
                Err(e) => return lock_gate(0, vec![], Some(e)),
            };
            let name = doc
                .get("package")
                .and_then(|p| p.get("name"))
                .and_then(|n| n.as_str());
            let Some(n) = name else {
                let m = format!("{}/Cargo.toml: missing package.name", d.display());
                return lock_gate(0, vec![], Some(m));
            };
            bad.insert(n.into());
        }
    }
    match crate::read_regular_to_string_nofollow(&repo_root.join("Cargo.lock")) {
        Ok(c) => check_lock(&c, &bad),
        Err(e) => lock_gate(0, vec![], Some(e.to_string())),
    }
}
pub fn check_no_sim_deps_in_lock_content(lock_content: &str) -> Value {
    let bad: BTreeSet<String> = FORBIDDEN_SIM_CRATES.iter().map(|&s| s.into()).collect();
    check_lock(lock_content, &bad)
}
fn check_lock(content: &str, forbidden: &BTreeSet<String>) -> Value {
    let Ok(doc) = content.parse::<toml_edit::DocumentMut>() else {
        return lock_gate(0, vec![], Some("invalid TOML".into()));
    };
    let Some(pkgs) = doc.get("package").and_then(|i| i.as_array_of_tables()) else {
        return lock_gate(0, vec![], Some("No [[package]]".into()));
    };
    let (mut n, mut v) = (0usize, Vec::new());
    for t in pkgs {
        let nm = t
            .get("name")
            .and_then(|x| x.as_str())
            .filter(|s| !s.trim().is_empty());
        let Some(name) = nm else {
            return lock_gate(n, v, Some("missing package name".into()));
        };
        n += 1;
        if forbidden.contains(name) {
            let ver = t
                .get("version")
                .and_then(|x| x.as_str())
                .unwrap_or_default();
            v.push(json!({ "crate_name": name, "version": ver }));
        }
    }
    lock_gate(
        n,
        v,
        (n == 0).then(|| "No [[package]] entries found".into()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_check_flags_forbidden_crate() {
        let ok =
            check_no_sim_deps_in_lock_content("[[package]]\nname = \"serde\"\nversion = \"1.0\"\n");
        assert!(ok["passed"] == true && ok["packages_scanned"] == 1);
        let bad = check_no_sim_deps_in_lock_content(
            "[[package]]\nname = \"proptest\"\nversion = \"1.0\"\n",
        );
        assert!(bad["passed"] == false && bad["violations"].as_array().unwrap().len() == 1);
    }
}
