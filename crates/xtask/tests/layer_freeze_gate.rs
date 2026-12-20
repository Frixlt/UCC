// SPDX-License-Identifier: GPL-3.0-or-later
//! Integration tests for Phase 5 (`G-LAYER-FREEZE`) gate in `xtask`.

use std::path::{Path, PathBuf};
use xtask::layer_freeze::run_layer_freeze_check;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

#[test]
fn live_repo_respects_layer_freeze_boundaries() {
    let report = run_layer_freeze_check(&repo_root());
    assert!(
        report.passed,
        "G-LAYER-FREEZE failed: {:#?}",
        report.violations
    );
    assert_eq!(report.layers.len(), 6);
    assert!(report.layers.iter().all(|l| l.forbid_unsafe_ok));
}
