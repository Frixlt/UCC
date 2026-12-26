// SPDX-License-Identifier: GPL-3.0-or-later
//! Ratchet-based `LOC_LIMIT_500` gate for production Rust source files under `crates/*/src/`.
use super::{collect_rs_files_sorted, gate_json, to_repo_rel};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

pub const LOC_LIMIT: usize = 500;
pub const LOC_BASELINE_REL_PATH: &str = "crates/xtask/loc_baseline.json";

fn load_baseline(repo_root: &Path) -> Result<(usize, BTreeMap<String, usize>), String> {
    let path = repo_root.join(LOC_BASELINE_REL_PATH);
    let raw = crate::read_regular_to_string_nofollow(&path)
        .map_err(|e| format!("{LOC_BASELINE_REL_PATH}: {e}"))?;
    let val: Value =
        serde_json::from_str(&raw).map_err(|e| format!("{LOC_BASELINE_REL_PATH}: {e}"))?;
    if let Some(raw_limit) = val.get("limit").and_then(Value::as_u64) {
        if raw_limit as usize > LOC_LIMIT {
            return Err(format!(
                "{LOC_BASELINE_REL_PATH}: `limit` ({raw_limit}) exceeds immutable LOC_LIMIT ({LOC_LIMIT})"
            ));
        }
    }
    let limit = LOC_LIMIT;
    let obj = val["files"]
        .as_object()
        .ok_or_else(|| format!("{LOC_BASELINE_REL_PATH}: missing `files` object"))?;
    let mut files = BTreeMap::new();
    for (k, v) in obj {
        let n = v
            .as_u64()
            .ok_or_else(|| format!("{LOC_BASELINE_REL_PATH}: invalid count for `{k}`"))?;
        files.insert(k.clone(), n as usize);
    }
    Ok((limit, files))
}

// Repository directory discovery for LOC_LIMIT_500 scanning.
#[allow(clippy::disallowed_methods)]
fn collect_crate_src_dirs(repo_root: &Path) -> Result<Vec<std::path::PathBuf>, String> {
    let crates_dir = repo_root.join("crates");
    if !crates_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut dirs = Vec::new();
    for entry in fs::read_dir(&crates_dir).map_err(|e| format!("crates/: {e}"))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let src_dir = entry.path().join("src");
        if src_dir.is_dir() {
            dirs.push(src_dir);
        }
    }
    dirs.sort();
    Ok(dirs)
}

pub fn check_loc_limit_500(repo_root: &Path) -> Value {
    let (limit, baseline) = match load_baseline(repo_root) {
        Ok(b) => b,
        Err(e) => {
            return gate_json(
                "LOC_LIMIT_500",
                Some(("files_scanned", 0)),
                json!([]),
                Some(e),
            )
        }
    };
    let src_dirs = match collect_crate_src_dirs(repo_root) {
        Ok(d) => d,
        Err(e) => {
            return gate_json(
                "LOC_LIMIT_500",
                Some(("files_scanned", 0)),
                json!([]),
                Some(e),
            )
        }
    };
    let mut files_scanned = 0usize;
    let mut grandfathered = 0usize;
    let mut reductions = 0usize;
    let mut violations = Vec::new();
    for src_dir in src_dirs {
        let rs_files = match collect_rs_files_sorted(&src_dir) {
            Ok(f) => f,
            Err(e) => {
                return gate_json(
                    "LOC_LIMIT_500",
                    Some(("files_scanned", files_scanned)),
                    json!([]),
                    Some(e),
                );
            }
        };
        for file_path in rs_files {
            let rel = to_repo_rel(repo_root, &file_path);
            if rel.starts_with("src/gui/") || rel.contains("/target/") {
                continue;
            }
            let content = match crate::read_regular_to_string_nofollow(&file_path) {
                Ok(s) => s,
                Err(e) => {
                    return gate_json(
                        "LOC_LIMIT_500",
                        Some(("files_scanned", files_scanned)),
                        json!([]),
                        Some(format!("{rel}: {e}")),
                    );
                }
            };
            files_scanned += 1;
            let loc = content.lines().count();
            if loc <= limit {
                if baseline.contains_key(&rel) {
                    reductions += 1;
                }
                continue;
            }
            match baseline.get(&rel).copied() {
                None => violations.push(json!({
                    "file": rel,
                    "loc": loc,
                    "limit": limit,
                    "reason": "new_file_over_limit",
                })),
                Some(base_loc) if loc > base_loc => violations.push(json!({
                    "file": rel,
                    "loc": loc,
                    "baseline_loc": base_loc,
                    "limit": limit,
                    "reason": "grew_over_baseline",
                })),
                Some(base_loc) => {
                    grandfathered += 1;
                    if loc < base_loc {
                        reductions += 1;
                    }
                }
            }
        }
    }
    let mut rep = gate_json(
        "LOC_LIMIT_500",
        Some(("files_scanned", files_scanned)),
        Value::Array(violations),
        None,
    );
    rep["limit"] = json!(limit);
    rep["grandfathered"] = json!(grandfathered);
    rep["reductions"] = json!(reductions);
    rep["baseline_path"] = json!(LOC_BASELINE_REL_PATH);
    rep
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write_baseline(root: &Path, files: Value) {
        let p = root.join(LOC_BASELINE_REL_PATH);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        let body = json!({ "limit": 500, "files": files });
        fs::write(p, serde_json::to_string_pretty(&body).unwrap()).unwrap();
    }

    fn lines(n: usize) -> String {
        "fn f() {}\n".repeat(n)
    }

    #[test]
    fn ratchet_allows_grandfathered_and_reductions_and_rejects_new_or_growth() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let src = root.join("crates/demo/src");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(root.join("src/gui")).unwrap();
        fs::create_dir_all(src.join("target")).unwrap();
        fs::write(root.join("src/gui/legacy.rs"), lines(700)).unwrap();
        fs::write(src.join("target/gen.rs"), lines(700)).unwrap();
        fs::write(src.join("ok.rs"), lines(500)).unwrap();
        fs::write(src.join("big.rs"), lines(600)).unwrap();
        write_baseline(root, json!({ "crates/demo/src/big.rs": 610 }));

        let rep = check_loc_limit_500(root);
        assert_eq!(rep["passed"], true, "{rep}");
        assert_eq!(rep["grandfathered"], 1);
        assert_eq!(rep["reductions"], 1);

        // Existing grandfathered file growing over baseline must fail.
        fs::write(src.join("big.rs"), lines(611)).unwrap();
        let rep = check_loc_limit_500(root);
        assert_eq!(rep["passed"], false);
        assert_eq!(rep["violations"][0]["reason"], "grew_over_baseline");

        // Reset big.rs and add a new file > 500 LOC.
        fs::write(src.join("big.rs"), lines(600)).unwrap();
        fs::write(src.join("new_big.rs"), lines(501)).unwrap();
        let rep = check_loc_limit_500(root);
        assert_eq!(rep["passed"], false);
        assert_eq!(rep["violations"][0]["reason"], "new_file_over_limit");
    }
}
