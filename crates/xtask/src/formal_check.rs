// SPDX-License-Identifier: GPL-3.0-or-later
//! `G-FORMAL` inventory, isolation, and harness verification gate (`xtask formal-check`).

use serde::Serialize;
use std::path::Path;

const FORBIDDEN_FORMAL_IN_PROD_LOCK: &[&str] = &[
    "kani",
    "kani-verifier",
    "loom",
    "libfuzzer-sys",
    "arbitrary",
    "bolero",
    "stateright",
];

#[derive(Debug, Clone, Serialize)]
pub struct FormalCheckReport {
    pub rule: &'static str,
    pub passed: bool,
    pub kani_proof_files: Vec<String>,
    pub kani_proof_count: usize,
    pub tla_spec_files: Vec<String>,
    pub fuzz_corpus_files: Vec<String>,
    pub prod_lock_isolation_ok: bool,
    pub violations: Vec<String>,
}

pub fn run_formal_check(repo_root: &Path) -> FormalCheckReport {
    let mut violations = Vec::new();

    let (kani_files, kani_count) = scan_kani_proofs(repo_root, &mut violations);
    let tla_files = scan_tla_specs(repo_root);
    let fuzz_files = scan_fuzz_corpora(repo_root);
    let prod_lock_ok = check_prod_lock_formal_isolation(repo_root, &mut violations);

    if kani_count == 0 {
        violations
            .push("G-FORMAL: zero `#[kani::proof]` harnesses found in workspace.".to_string());
    }
    if fuzz_files.is_empty() {
        violations
            .push("G-FORMAL: zero fuzz targets or fuzz regression corpora found.".to_string());
    }

    FormalCheckReport {
        rule: "G-FORMAL",
        passed: violations.is_empty(),
        kani_proof_files: kani_files,
        kani_proof_count: kani_count,
        tla_spec_files: tla_files,
        fuzz_corpus_files: fuzz_files,
        prod_lock_isolation_ok: prod_lock_ok,
        violations,
    }
}

fn scan_kani_proofs(repo_root: &Path, violations: &mut Vec<String>) -> (Vec<String>, usize) {
    let mut proof_files = Vec::new();
    let mut total_proofs = 0usize;
    let crates_dir = repo_root.join("crates");
    let files = match crate::walk_files_sorted(&crates_dir, "rs", true) {
        Ok(f) => f,
        Err(e) => {
            violations.push(format!("G-FORMAL: failed to scan crates/: {e}"));
            return (proof_files, 0);
        }
    };
    for path in files {
        let rel = path
            .strip_prefix(repo_root)
            .map(|r| r.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        if rel == "crates/xtask/src/formal_check.rs" {
            continue;
        }
        let Ok(text) = crate::read_regular_to_string_nofollow(&path) else {
            continue;
        };
        let count = text.matches(concat!("#[kani::", "proof]")).count();
        if count > 0 {
            total_proofs += count;
            if !rel.is_empty() {
                proof_files.push(rel);
            }
        }
    }
    (proof_files, total_proofs)
}

// Repository directory existence check before walk_files_sorted.
#[allow(clippy::disallowed_methods)]
fn scan_tla_specs(repo_root: &Path) -> Vec<String> {
    let mut specs = Vec::new();
    for dir_rel in ["specs", "verification", "docs"] {
        let dir = repo_root.join(dir_rel);
        if !dir.is_dir() {
            continue;
        }
        if let Ok(files) = crate::walk_files_sorted(&dir, "tla", true) {
            for p in files {
                if let Ok(rel) = p.strip_prefix(repo_root) {
                    specs.push(rel.to_string_lossy().replace('\\', "/"));
                }
            }
        }
    }
    specs.sort();
    specs
}

// Repository directory existence check before walk_files_sorted.
#[allow(clippy::disallowed_methods)]
fn scan_fuzz_corpora(repo_root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for dir_rel in ["crates", "fuzz", "verification"] {
        let dir = repo_root.join(dir_rel);
        if !dir.is_dir() {
            continue;
        }
        if let Ok(files) = crate::walk_files_sorted(&dir, "rs", true) {
            for p in files {
                let rel = p
                    .strip_prefix(repo_root)
                    .map(|r| r.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default();
                let lower = rel.to_ascii_lowercase();
                if lower.contains("fuzz") {
                    found.push(rel);
                }
            }
        }
    }
    found.sort();
    found
}

fn check_prod_lock_formal_isolation(repo_root: &Path, violations: &mut Vec<String>) -> bool {
    let lock_path = repo_root.join("Cargo.lock");
    let raw = match crate::read_regular_to_string_nofollow(&lock_path) {
        Ok(s) => s,
        Err(e) => {
            violations.push(format!("G-FORMAL: unable to read root Cargo.lock: {e}"));
            return false;
        }
    };
    let mut ok = true;
    for line in raw.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("name = \"") else {
            continue;
        };
        let Some(name) = rest.strip_suffix('"') else {
            continue;
        };
        if FORBIDDEN_FORMAL_IN_PROD_LOCK.contains(&name) {
            violations.push(format!(
                "G-FORMAL: formal/fuzz dependency `{name}` leaked into root Cargo.lock."
            ));
            ok = false;
        }
    }
    ok
}
