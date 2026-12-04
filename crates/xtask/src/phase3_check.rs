// SPDX-License-Identifier: GPL-3.0-or-later
//! Phase 3 (`v1.2.0`) architectural and release hygiene gates (`cargo xtask phase3-check`).
//!
//! Enforces:
//! 1. `PROD_LOCK_NO_SIM_OR_UI_DEPS` (`STAND.GRAPH`): root `Cargo.lock` contains 0 sim/stand-only crates.
//! 2. `DAEMON_CORE_FILE_LOC_LIMIT` (`M16.3`): every `.rs` file in `crates/ucc-daemon-core/src` has `<= 800` non-test LOC.
//! 3. `UCCD_FACADE_COMPLEXITY` (`M16.5`): `struct UccdFacade` (once introduced) has `<= 12` fields and `0` business mutexes.
//! 4. `TOOLS_WORKSPACE_HYGIENE`: every `tools/*` crate has SPDX headers on `.rs` files and `#![forbid(unsafe_code)]` + `#![deny(clippy::disallowed_types)]` in `src/lib.rs`.

use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

const MAX_DAEMON_CORE_NON_TEST_LOC: usize = 800;
const MAX_UCCD_FACADE_FIELDS: usize = 12;

const FORBIDDEN_PROD_LOCK_PACKAGES: &[&str] = &[
    "ucc-sim-runtime",
    "ucc-sim-verify",
    "ucc-sim-cal",
    "ucc-sim-periph",
    "ucc-cleanroom-sim",
    "ucc-safety-contract",
    "ucc-spec-gen",
    "ucc-stand-ui",
    "ucc-e6-registry",
    "proptest",
    "stateright",
    "ratatui",
    "crossterm",
    "egui",
    "eframe",
    "slint",
];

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

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

/// Counts non-test, non-empty, non-comment lines of Rust code (stopping at `#[cfg(test)]`).
pub fn count_non_test_loc(source: &str) -> usize {
    let mut count = 0usize;
    for line in source.lines() {
        let trimmed = line.trim();
        if trimmed == "#[cfg(test)]" || trimmed.starts_with("#[cfg(test)]") {
            break;
        }
        if trimmed.is_empty() || trimmed.starts_with("//") {
            continue;
        }
        count += 1;
    }
    count
}

/// Parses `struct UccdFacade { ... }` fields and flags `> 12` fields or `Mutex`/`RwLock` fields.
pub fn check_uccd_facade_struct(rel_path: &str, source: &str) -> Option<Vec<String>> {
    let needle = "struct UccdFacade";
    let start = source.find(needle)?;
    let rest = &source[start + needle.len()..];
    let open = rest.find('{')?;
    let body_rest = &rest[open + 1..];
    let mut depth = 1usize;
    let mut end = None;
    for (idx, ch) in body_rest.char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    end = Some(idx);
                    break;
                }
            }
            _ => {}
        }
    }
    let body = &body_rest[..end?];
    let mut violations = Vec::new();
    let mut field_count = 0usize;
    for raw_line in body.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("//") || line.starts_with('#') {
            continue;
        }
        if line.contains(':') {
            field_count += 1;
            if line.contains("Mutex<") || line.contains("RwLock<") {
                violations.push(format!(
                    "{rel_path}: `UccdFacade` contains forbidden business lock field `{line}`"
                ));
            }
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
    let lock_path = repo_root.join("Cargo.lock");
    let mut violations = Vec::new();
    let mut checked = 0usize;
    match fs::read_to_string(&lock_path) {
        Ok(content) => {
            for line in content.lines() {
                let trimmed = line.trim();
                if let Some(rest) = trimmed.strip_prefix("name = \"") {
                    if let Some(pkg) = rest.strip_suffix('"') {
                        checked += 1;
                        if FORBIDDEN_PROD_LOCK_PACKAGES.contains(&pkg) {
                            violations.push(format!(
                                "Cargo.lock: forbidden sim/stand-only dependency `{pkg}` in production graph"
                            ));
                        }
                    }
                }
            }
            if checked == 0 {
                violations.push("Cargo.lock: contains zero [[package]] entries".to_string());
            }
        }
        Err(err) => violations.push(format!("Cargo.lock: failed reading file: {err}")),
    }
    Phase3GateReport {
        rule: "PROD_LOCK_NO_SIM_OR_UI_DEPS",
        passed: violations.is_empty(),
        items_checked: checked,
        violations,
    }
}

fn check_daemon_core_loc(repo_root: &Path) -> Phase3GateReport {
    let core_src = repo_root.join("crates/ucc-daemon-core/src");
    let mut files = Vec::new();
    if core_src.is_dir() {
        collect_rs_files(&core_src, &mut files);
    }
    let mut violations = Vec::new();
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
    if uccd_src.is_dir() {
        collect_rs_files(&uccd_src, &mut files);
    }
    let mut violations = Vec::new();
    let mut checked = 0usize;
    for file in &files {
        let rel = file
            .strip_prefix(repo_root)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/");
        if let Ok(content) = fs::read_to_string(file) {
            if let Some(found_violations) = check_uccd_facade_struct(&rel, &content) {
                checked += 1;
                violations.extend(found_violations);
            }
        }
    }
    Phase3GateReport {
        rule: "UCCD_FACADE_COMPLEXITY",
        passed: violations.is_empty(),
        items_checked: checked,
        violations,
    }
}

fn check_tools_workspace_hygiene(repo_root: &Path) -> Phase3GateReport {
    let tools_dir = repo_root.join("tools");
    let mut violations = Vec::new();
    let mut checked = 0usize;
    let Ok(entries) = fs::read_dir(&tools_dir) else {
        return Phase3GateReport {
            rule: "TOOLS_WORKSPACE_HYGIENE",
            passed: false,
            items_checked: 0,
            violations: vec!["tools/: directory missing".to_string()],
        };
    };
    let mut crate_dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir() && p.join("Cargo.toml").is_file())
        .collect();
    crate_dirs.sort();

    for cdir in crate_dirs {
        let lib_rs = cdir.join("src/lib.rs");
        if lib_rs.is_file() {
            let rel = lib_rs
                .strip_prefix(repo_root)
                .unwrap_or(&lib_rs)
                .to_string_lossy()
                .replace('\\', "/");
            match fs::read_to_string(&lib_rs) {
                Ok(content) => {
                    if !content.contains("#![forbid(unsafe_code)]") {
                        violations.push(format!("{rel}: missing `#![forbid(unsafe_code)]`"));
                    }
                    let cargo_toml =
                        fs::read_to_string(cdir.join("Cargo.toml")).unwrap_or_default();
                    let inherits_workspace_lints =
                        cargo_toml.contains("[lints]") && cargo_toml.contains("workspace = true");
                    if !content.contains("#![deny(clippy::disallowed_types)]")
                        && !inherits_workspace_lints
                    {
                        violations.push(format!(
                            "{rel}: missing `#![deny(clippy::disallowed_types)]` or `[lints] workspace = true`"
                        ));
                    }
                }
                Err(err) => violations.push(format!("{rel}: failed reading file: {err}")),
            }
        }

        let mut rs_files = Vec::new();
        collect_rs_files(&cdir.join("src"), &mut rs_files);
        collect_rs_files(&cdir.join("tests"), &mut rs_files);
        for file in rs_files {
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
                }
                Err(err) => violations.push(format!("{rel}: failed reading file: {err}")),
            }
        }
    }

    Phase3GateReport {
        rule: "TOOLS_WORKSPACE_HYGIENE",
        passed: violations.is_empty(),
        items_checked: checked,
        violations,
    }
}

fn check_requirements_traceability_present(repo_root: &Path) -> Phase3GateReport {
    let path = repo_root.join("docs/architecture/REQUIREMENTS_TRACEABILITY.toml");
    let mut violations = Vec::new();
    let mut count_v12 = 0usize;
    match fs::read_to_string(&path) {
        Ok(content) => {
            for line in content.lines() {
                if line.trim() == r#"release = "1.2.0""# {
                    count_v12 += 1;
                }
            }
            if count_v12 < 47 {
                violations.push(format!(
                    "docs/architecture/REQUIREMENTS_TRACEABILITY.toml: expected >= 47 v1.2.0 requirements, found {count_v12}"
                ));
            }
        }
        Err(err) => violations.push(format!(
            "docs/architecture/REQUIREMENTS_TRACEABILITY.toml: failed reading file: {err}"
        )),
    }
    Phase3GateReport {
        rule: "REQUIREMENTS_TRACEABILITY_PRESENT",
        passed: violations.is_empty(),
        items_checked: count_v12,
        violations,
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
    }

    #[test]
    fn uccd_facade_checker_rejects_business_mutex_and_excess_fields() {
        let bad = r#"
pub struct UccdFacade {
    a: u8,
    b: u8,
    lock: std::sync::Mutex<u8>,
}
"#;
        let v = check_uccd_facade_struct("facade.rs", bad).unwrap();
        assert_eq!(v.len(), 1);
        assert!(v[0].contains("forbidden business lock"));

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
    fn non_test_loc_stops_at_cfg_test() {
        let src = "fn a() {\n    let x = 1;\n}\n#[cfg(test)]\nmod tests {\n    fn t() {}\n}\n";
        assert_eq!(count_non_test_loc(src), 3);
    }
}
