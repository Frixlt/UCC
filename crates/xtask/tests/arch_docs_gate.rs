// SPDX-License-Identifier: GPL-3.0-or-later
//! Integration tests for modular `xtask::arch_docs` (Phase 2 decomposition + fail-closed `rc-gate`).

use std::path::{Path, PathBuf};
use xtask::arch_docs::{
    evidence::{compute_hybrid_key_fingerprint, TRUST_ANCHORS_REL},
    leak_guard::has_acpi_or_asl_signature,
    resolve_release_gate_routing, run_arch_docs_check, ArchDocsConfig, ArchDocsMode,
};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

#[test]
fn live_repo_passes_arch_docs_design_mode() {
    let cfg = ArchDocsConfig {
        repo_root: repo_root(),
        mode: ArchDocsMode::Design,
        target_release: None,
        expected_revision: None,
        trust_anchors_path: None,
        pqc_verifier_bin: None,
        evidence_dir: None,
        min_trust_floor_epoch: None,
    };
    let report = run_arch_docs_check(&cfg);
    assert!(
        report.passed,
        "xtask arch-docs --mode design failed with {} error(s): {:#?}",
        report.error_count, report.errors
    );
}

#[test]
fn rc_gate_fails_closed_on_mismatched_revision_and_missing_verifier() {
    let cfg = ArchDocsConfig {
        repo_root: repo_root(),
        mode: ArchDocsMode::RcGate,
        target_release: Some("1.2.0".to_string()),
        expected_revision: Some("0".repeat(40)),
        trust_anchors_path: None,
        pqc_verifier_bin: Some(PathBuf::from("/nonexistent/ucc-e6-verify")),
        evidence_dir: None,
        min_trust_floor_epoch: None,
    };
    let report = run_arch_docs_check(&cfg);
    assert!(!report.passed, "rc-gate must fail closed");
    assert!(
        report
            .errors
            .iter()
            .any(|e| e.contains("RC-gate evidence check") && e.contains("!= expected")),
        "expected revision mismatch error, got: {:#?}",
        report.errors
    );
    assert!(
        report
            .errors
            .iter()
            .any(|e| e.contains("RC-gate evidence check") && e.contains("ucc-e6-verify")),
        "expected missing ucc-e6-verify error, got: {:#?}",
        report.errors
    );
}

#[test]
fn trust_floor_rollback_is_rejected() {
    let cfg = ArchDocsConfig {
        repo_root: repo_root(),
        mode: ArchDocsMode::Design,
        target_release: None,
        expected_revision: None,
        trust_anchors_path: Some(repo_root().join(TRUST_ANCHORS_REL)),
        pqc_verifier_bin: None,
        evidence_dir: None,
        min_trust_floor_epoch: Some(999_999),
    };
    let report = run_arch_docs_check(&cfg);
    assert!(!report.passed);
    assert!(
        report
            .errors
            .iter()
            .any(|e| e.contains("external trust floor rollback rejected")),
        "expected rollback error, got: {:#?}",
        report.errors
    );
}

#[test]
fn routing_matches_semver_policy() {
    assert_eq!(
        resolve_release_gate_routing("v1.2.0-rc.3").unwrap(),
        (ArchDocsMode::RcGate, Some("1.2.0"), true)
    );
    assert_eq!(
        resolve_release_gate_routing("1.2.0").unwrap(),
        (ArchDocsMode::ReleaseGate, Some("1.2.0"), false)
    );
    assert_eq!(
        resolve_release_gate_routing("2.0.0-alpha.1").unwrap(),
        (ArchDocsMode::RcGate, Some("2.0.0"), true)
    );
    assert_eq!(
        resolve_release_gate_routing("1.1.3").unwrap(),
        (ArchDocsMode::Design, None, false)
    );
    assert!(resolve_release_gate_routing("1.2.0-01").is_err());
    assert!(resolve_release_gate_routing("not-semver").is_err());
}

#[test]
fn leak_guard_detects_acpi_binary_and_asl_signatures() {
    let def_block = format!(
        "{}Block (\"t.aml\", \"{}\", 2, \"OEM\", \"TBL\", 1) {{}}",
        "Definition", "DSDT"
    );
    let op_region = format!(
        "{}Region (ERAM, {}Control, Zero, 0xFF)",
        "Operation", "Embedded"
    );
    assert!(has_acpi_or_asl_signature(def_block.as_bytes()));
    assert!(has_acpi_or_asl_signature(op_region.as_bytes()));
    assert!(!has_acpi_or_asl_signature(
        b"fn normal_rust_code() -> i32 { 42 }"
    ));

    let mut fake_dsdt = vec![0u8; 36];
    fake_dsdt[0..4].copy_from_slice(b"DSDT");
    fake_dsdt[4..8].copy_from_slice(&(36u32).to_le_bytes());
    let sum = fake_dsdt.iter().fold(0u8, |acc, b| acc.wrapping_add(*b));
    fake_dsdt[9] = 0u8.wrapping_sub(sum);
    assert!(has_acpi_or_asl_signature(&fake_dsdt));
}

#[test]
fn hybrid_key_fingerprint_matches_live_trust_anchors() {
    let raw = xtask::read_regular_to_string_nofollow(&repo_root().join(TRUST_ANCHORS_REL))
        .expect("read trust_anchors.json");
    let v: serde_json::Value = serde_json::from_str(&raw).expect("parse trust_anchors.json");
    let signer = &v["signers"][0];
    let fp = compute_hybrid_key_fingerprint(
        signer["ed25519_public_key_hex"].as_str().unwrap(),
        signer["ml_dsa_87_public_key_hex"].as_str().unwrap(),
    )
    .expect("fingerprint");
    assert_eq!(fp, signer["key_fingerprint_sha256"].as_str().unwrap());
}
