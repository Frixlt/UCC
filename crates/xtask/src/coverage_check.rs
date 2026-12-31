// SPDX-License-Identifier: GPL-3.0-or-later
//! `G-COVERAGE` threshold and durability verification gate (`xtask coverage-check`).

use serde::Serialize;
use serde_json::Value;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CoverageProfile {
    V1_3,
    V2_0,
}

impl CoverageProfile {
    pub fn min_line_pct(self) -> f64 {
        match self {
            Self::V1_3 => 90.0,
            Self::V2_0 => 95.0,
        }
    }

    pub fn min_branch_pct(self) -> f64 {
        match self {
            Self::V1_3 => 80.0,
            Self::V2_0 => 90.0,
        }
    }

    pub fn min_mutant_kill_pct(self) -> f64 {
        match self {
            Self::V1_3 => 85.0,
            Self::V2_0 => 92.0,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CoverageCheckReport {
    pub rule: &'static str,
    pub profile: CoverageProfile,
    pub passed: bool,
    pub durability_fsync_verified: bool,
    pub line_coverage_pct: Option<f64>,
    pub branch_coverage_pct: Option<f64>,
    pub mutant_kill_pct: Option<f64>,
    pub violations: Vec<String>,
}

pub fn run_coverage_check(
    repo_root: &Path,
    profile: CoverageProfile,
    llvm_cov_json: Option<&Path>,
    mutants_json: Option<&Path>,
) -> CoverageCheckReport {
    run_coverage_check_with_options(repo_root, profile, llvm_cov_json, mutants_json, false)
}

pub fn run_coverage_check_with_options(
    repo_root: &Path,
    profile: CoverageProfile,
    llvm_cov_json: Option<&Path>,
    mutants_json: Option<&Path>,
    durability_only: bool,
) -> CoverageCheckReport {
    let mut violations = Vec::new();
    let durability_ok = check_m16_durability_fsync(repo_root, &mut violations);

    if !durability_only && llvm_cov_json.is_none() && mutants_json.is_none() {
        violations.push(
            "G-COVERAGE: at least one of `--llvm-cov-json` or `--mutants-json` is required unless `--durability-only` is set."
                .to_string(),
        );
    }

    let (line_pct, branch_pct) = match llvm_cov_json {
        Some(path) => evaluate_llvm_cov_report(path, profile, &mut violations),
        None if durability_only => (None, None),
        None => {
            violations.push(
                "G-COVERAGE: missing required `--llvm-cov-json` (pass `--durability-only` to skip coverage reports)."
                    .to_string(),
            );
            (None, None)
        }
    };
    let mutant_pct = match mutants_json {
        Some(p) => evaluate_mutants_report(p, profile, &mut violations),
        None if durability_only => None,
        None => {
            violations.push(
                "G-COVERAGE: missing required `--mutants-json` (pass `--durability-only` to skip mutation reports)."
                    .to_string(),
            );
            None
        }
    };

    CoverageCheckReport {
        rule: "G-COVERAGE",
        profile,
        passed: violations.is_empty(),
        durability_fsync_verified: durability_ok,
        line_coverage_pct: line_pct,
        branch_coverage_pct: branch_pct,
        mutant_kill_pct: mutant_pct,
        violations,
    }
}

fn check_m16_durability_fsync(repo_root: &Path, violations: &mut Vec<String>) -> bool {
    let mut ok = true;
    let guard_rel = "crates/ucc-daemon-core/src/journal_guard.rs";
    match crate::read_regular_to_string_nofollow(&repo_root.join(guard_rel)) {
        Ok(text) => {
            if !text.contains("sync_all") || !text.contains("ensure_parent_dir_durable") {
                violations.push(format!(
                    "G-COVERAGE: `{guard_rel}` missing `sync_all` + `ensure_parent_dir_durable` durability proof."
                ));
                ok = false;
            }
        }
        Err(e) => {
            violations.push(format!("G-COVERAGE: unable to read `{guard_rel}`: {e}"));
            ok = false;
        }
    }
    let persist_rel = "crates/ucc-config/src/persistence.rs";
    match crate::read_regular_to_string_nofollow(&repo_root.join(persist_rel)) {
        Ok(text) => {
            if !text.contains("sync_all") {
                violations.push(format!(
                    "G-COVERAGE: `{persist_rel}` missing `sync_all` atomic persistence durability."
                ));
                ok = false;
            }
        }
        Err(e) => {
            violations.push(format!("G-COVERAGE: unable to read `{persist_rel}`: {e}"));
            ok = false;
        }
    }
    ok
}

fn evaluate_llvm_cov_report(
    path: &Path,
    profile: CoverageProfile,
    violations: &mut Vec<String>,
) -> (Option<f64>, Option<f64>) {
    let raw = match crate::read_regular_to_string_nofollow(path) {
        Ok(s) => s,
        Err(e) => {
            violations.push(format!(
                "G-COVERAGE: unable to read llvm-cov report `{}`: {e}",
                path.display()
            ));
            return (None, None);
        }
    };
    let val: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            violations.push(format!("G-COVERAGE: invalid llvm-cov JSON: {e}"));
            return (None, None);
        }
    };
    let totals = val
        .get("data")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|d| d.get("totals"));
    let line_pct = totals
        .and_then(|t| t.get("lines"))
        .and_then(|l| l.get("percent"))
        .and_then(Value::as_f64);
    let branch_pct = totals
        .and_then(|t| t.get("branches"))
        .and_then(|b| b.get("percent"))
        .and_then(Value::as_f64);

    match line_pct {
        Some(pct) if pct >= profile.min_line_pct() => {}
        Some(pct) => violations.push(format!(
            "G-COVERAGE: line coverage {pct:.2}% < required {:.2}%.",
            profile.min_line_pct()
        )),
        None => violations
            .push("G-COVERAGE: llvm-cov report missing `totals.lines.percent`.".to_string()),
    }
    match branch_pct {
        Some(pct) if pct >= profile.min_branch_pct() => {}
        Some(pct) => violations.push(format!(
            "G-COVERAGE: branch coverage {pct:.2}% < required {:.2}%.",
            profile.min_branch_pct()
        )),
        None => violations
            .push("G-COVERAGE: llvm-cov report missing `totals.branches.percent`.".to_string()),
    }
    (line_pct, branch_pct)
}

fn evaluate_mutants_report(
    path: &Path,
    profile: CoverageProfile,
    violations: &mut Vec<String>,
) -> Option<f64> {
    let raw = match crate::read_regular_to_string_nofollow(path) {
        Ok(s) => s,
        Err(e) => {
            violations.push(format!(
                "G-COVERAGE: unable to read cargo-mutants report `{}`: {e}",
                path.display()
            ));
            return None;
        }
    };
    let val: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            violations.push(format!("G-COVERAGE: invalid cargo-mutants JSON: {e}"));
            return None;
        }
    };
    let caught = val.get("caught").and_then(Value::as_u64).unwrap_or(0);
    let missed = val.get("missed").and_then(Value::as_u64).unwrap_or(0);
    let total = caught.saturating_add(missed);
    if total == 0 {
        violations.push("G-COVERAGE: cargo-mutants report has zero testable mutants.".to_string());
        return None;
    }
    let kill_pct = (caught as f64 / total as f64) * 100.0;
    if kill_pct < profile.min_mutant_kill_pct() {
        violations.push(format!(
            "G-COVERAGE: mutant kill-rate {kill_pct:.2}% < required {:.2}% ({caught}/{total}).",
            profile.min_mutant_kill_pct()
        ));
    }
    Some(kill_pct)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn make_mock_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let guard = dir
            .path()
            .join("crates/ucc-daemon-core/src/journal_guard.rs");
        fs::create_dir_all(guard.parent().unwrap()).unwrap();
        fs::write(&guard, "sync_all(); ensure_parent_dir_durable();").unwrap();
        let persist = dir.path().join("crates/ucc-config/src/persistence.rs");
        fs::create_dir_all(persist.parent().unwrap()).unwrap();
        fs::write(&persist, "sync_all();").unwrap();
        dir
    }

    #[test]
    fn coverage_check_rejects_missing_reports_unless_durability_only() {
        let repo = make_mock_repo();
        let fail_rep = run_coverage_check(repo.path(), CoverageProfile::V1_3, None, None);
        assert!(!fail_rep.passed);
        assert!(fail_rep.durability_fsync_verified);
        assert!(!fail_rep.violations.is_empty());

        let dur_rep =
            run_coverage_check_with_options(repo.path(), CoverageProfile::V1_3, None, None, true);
        assert!(dur_rep.passed);
        assert!(dur_rep.durability_fsync_verified);
        assert!(dur_rep.violations.is_empty());
    }
}
