// SPDX-License-Identifier: GPL-3.0-or-later
//! Integration tests for Phase 4 (`G-FORMAL` + `G-COVERAGE`) gates in `xtask`.

use std::path::{Path, PathBuf};
use xtask::coverage_check::{run_coverage_check, run_coverage_check_with_options, CoverageProfile};
use xtask::formal_check::run_formal_check;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

#[test]
fn live_repo_passes_formal_check() {
    let report = run_formal_check(&repo_root());
    assert!(report.passed, "G-FORMAL failed: {:#?}", report.violations);
    assert!(report.kani_proof_count > 0);
    assert!(report.prod_lock_isolation_ok);
    assert!(!report.fuzz_corpus_files.is_empty());
}

#[test]
fn live_repo_passes_coverage_durability_check() {
    let report =
        run_coverage_check_with_options(&repo_root(), CoverageProfile::V1_3, None, None, true);
    assert!(
        report.passed,
        "G-COVERAGE durability check failed: {:#?}",
        report.violations
    );
    assert!(report.durability_fsync_verified);
}

#[test]
fn coverage_thresholds_enforce_v1_3_and_v2_0_bars() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cov_ok = dir.path().join("cov_ok.json");
    std::fs::write(
        &cov_ok,
        r#"{"data":[{"totals":{"lines":{"percent":92.5},"branches":{"percent":84.0}}}]}"#,
    )
    .expect("write cov");
    let mut_ok = dir.path().join("mut_ok.json");
    std::fs::write(&mut_ok, r#"{"caught":88,"missed":12}"#).expect("write mut");

    let r13 = run_coverage_check(
        &repo_root(),
        CoverageProfile::V1_3,
        Some(&cov_ok),
        Some(&mut_ok),
    );
    assert!(r13.passed, "expected v1.3 pass: {:#?}", r13.violations);

    let r20 = run_coverage_check(
        &repo_root(),
        CoverageProfile::V2_0,
        Some(&cov_ok),
        Some(&mut_ok),
    );
    assert!(!r20.passed, "expected v2.0 failure for 92.5%/84%/88%");
    assert_eq!(r20.violations.len(), 3);
}
