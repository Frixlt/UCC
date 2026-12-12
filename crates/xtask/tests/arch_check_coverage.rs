// SPDX-License-Identifier: GPL-3.0-or-later

//! Clean positive and negative invariant tests for `xtask::arch_check`
//! (`arch-check`, `baseline-check`, and `phase2-check`).

use serde_json::json;
use std::fs;
use std::path::Path;
use tempfile::TempDir;
use xtask::arch_check::{
    check_clock_hygiene, check_kernel_validation_bounds, check_no_hardcoded_o_nofollow_octal,
    check_no_sim_deps_in_lock_content, check_no_sim_deps_in_prod_lock,
    check_safety_contract_citations, check_safety_contract_isolation,
    check_safety_contract_manifest_content, check_validation_gen_zero_diff,
    load_workspace_inventory, run_arch_check, run_baseline_check, run_phase2_check,
    validate_kernel_validation_content, validate_perf_baseline_schema, KernelSafetyBounds,
    CLOCK_HYGIENE_ALLOW_MARKER, CLOCK_HYGIENE_TARGETS, KERNEL_VALIDATION_REL_PATH,
    MIN_WORKSPACE_CRATES, PERF_BASELINE_SPEC_REL_PATH, SAFETY_CONTRACT_MANIFEST_REL_PATH,
    SAFETY_CONTRACT_SRC_REL_PATH, SPEC_GEN_MANIFEST_REL_PATH, VALIDATION_GEN_REL_PATH,
};

fn write_file(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(&path, content).expect("write fixture file");
}

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
}

#[test]
fn live_repo_passes_arch_baseline_and_phase2_checks() {
    let root = repo_root();
    let arch = run_arch_check(root);
    assert!(arch.passed, "live arch-check failed: {arch:#?}");

    let baseline = run_baseline_check(root);
    assert!(baseline.passed, "live baseline-check failed: {baseline:#?}");

    let phase2 = run_phase2_check(root);
    assert!(phase2.passed, "live phase2-check failed: {phase2:#?}");

    let inv = load_workspace_inventory(&root.join("Cargo.toml")).expect("workspace inventory");
    assert!(inv.packages.len() >= 10);
}

#[test]
fn clock_hygiene_rejects_direct_instant_aliases_and_non_entrypoint_realclock() {
    let dir = TempDir::new().unwrap();
    for t in CLOCK_HYGIENE_TARGETS {
        fs::create_dir_all(dir.path().join(t)).unwrap();
    }
    write_file(
        dir.path(),
        "crates/ucc-core/src/lib.rs",
        r#"
use std::time::Instant as MyClock;
type LocalClock = std::time::Instant;

pub fn bad_calls(t: std::time::Instant) {
    let _a = std::time::Instant::now();
    let _b = MyClock::now();
    let _c = LocalClock::now();
    let _d = t.elapsed();
    let _e = RealClock.now();
}

#[cfg(test)]
mod tests {
    #[test]
    fn ok_in_tests() {
        let t = std::time::Instant::now();
        let _ = t.elapsed();
    }
}
"#,
    );
    write_file(
        dir.path(),
        "crates/uccd/src/main.rs",
        "pub fn main() { let _ = ucc_hardware::traits::RealClock.now(); }\n",
    );
    write_file(
        dir.path(),
        "crates/ucc-dbus/src/clock.rs",
        &format!(
            "pub fn ok_marker() {{\n    {CLOCK_HYGIENE_ALLOW_MARKER}\n    let _ = std::time::Instant::now();\n}}\n"
        ),
    );

    let report = check_clock_hygiene(dir.path());
    assert!(!report.passed);
    let lines: Vec<usize> = report.violations.iter().map(|v| v.line).collect();
    assert_eq!(lines, vec![6, 7, 8, 9, 10]);
    assert!(report
        .violations
        .iter()
        .all(|v| v.file == "crates/ucc-core/src/lib.rs"));
}

#[test]
fn hardcoded_o_nofollow_octal_rejects_literal_and_allows_libc_and_comments() {
    let ok = TempDir::new().unwrap();
    write_file(
        ok.path(),
        "crates/demo/src/lib.rs",
        r#"
// 0o400000 in comment is fine
pub const DOC: &str = "0o400000";
pub fn flags() -> i32 { libc::O_NOFOLLOW }
#[cfg(test)]
fn test_only() -> i32 { 0o400000 }
"#,
    );
    assert!(check_no_hardcoded_o_nofollow_octal(ok.path()).passed);

    let bad = TempDir::new().unwrap();
    write_file(
        bad.path(),
        "crates/demo/src/lib.rs",
        "pub fn flags() -> i32 { 0o400_000 }\n",
    );
    let rep = check_no_hardcoded_o_nofollow_octal(bad.path());
    assert!(!rep.passed);
    assert_eq!(rep.violations.len(), 1);
}

#[test]
fn sim_deps_lock_check_detects_forbidden_crates_and_empty_lock() {
    let clean = "[[package]]\nname = \"ucc-core\"\nversion = \"1.2.0\"\n";
    let ok = check_no_sim_deps_in_lock_content(clean);
    assert!(ok.passed);
    assert_eq!(ok.packages_scanned, 1);

    let dirty = "[[package]]\nname = \"ucc-core\"\nversion = \"1.2.0\"\n\n[[package]]\nname = \"proptest\"\nversion = \"1.5.0\"\n";
    let bad = check_no_sim_deps_in_lock_content(dirty);
    assert!(!bad.passed);
    assert_eq!(bad.violations.len(), 1);
    assert_eq!(bad.violations[0].crate_name, "proptest");

    let empty = check_no_sim_deps_in_lock_content("# empty\n");
    assert!(!empty.passed);
    assert!(empty.error.is_some());

    let missing_dir = TempDir::new().unwrap();
    assert!(!check_no_sim_deps_in_prod_lock(missing_dir.path()).passed);
}

#[test]
fn safety_contract_isolation_and_citations_enforce_epistemic_rules() {
    let bad_manifest = "[package]\nname = \"ucc-safety-contract\"\n[dependencies]\nucc-hardware = { path = \"../../crates/ucc-hardware\" }\n";
    assert!(!check_safety_contract_manifest_content(bad_manifest).is_empty());

    let dir = TempDir::new().unwrap();
    write_file(
        dir.path(),
        SAFETY_CONTRACT_MANIFEST_REL_PATH,
        "[package]\nname = \"ucc-safety-contract\"\nversion = \"0.1.0\"\n",
    );
    write_file(
        dir.path(),
        &format!("{SAFETY_CONTRACT_SRC_REL_PATH}/lib.rs"),
        r#"
pub struct SafetyInvariant { pub id: &'static str, pub citation: &'static str }
pub const INV: SafetyInvariant = SafetyInvariant {
    id: "EC-01",
    citation: "ACPI Spec 6.5 Section 12.2",
};
"#,
    );
    assert!(check_safety_contract_isolation(dir.path()).passed);
    assert!(check_safety_contract_citations(dir.path()).passed);

    // Inject forbidden std::fs + include_str! + empty citation
    write_file(
        dir.path(),
        &format!("{SAFETY_CONTRACT_SRC_REL_PATH}/bad.rs"),
        r#"
pub fn leak() -> String {
    let _ = include_str!("../../Cargo.toml");
    std::fs::read_to_string("x").unwrap()
}
pub const BAD_INV: SafetyInvariant = SafetyInvariant { id: "EC-02", citation: "" };
"#,
    );
    assert!(!check_safety_contract_isolation(dir.path()).passed);
    assert!(!check_safety_contract_citations(dir.path()).passed);
}

#[test]
fn kernel_validation_bounds_accepts_valid_and_rejects_out_of_bounds() {
    let bounds = KernelSafetyBounds::default();
    let real_src = fs::read_to_string(repo_root().join(KERNEL_VALIDATION_REL_PATH))
        .expect("read live kernel validation.rs");
    assert!(
        validate_kernel_validation_content(&real_src, bounds).is_empty(),
        "live kernel validation.rs must satisfy bounds"
    );

    let bad_src = "pub fn ec_write_clear_mask(_reg: u16) -> u8 { 0 }
";
    assert!(
        !validate_kernel_validation_content(bad_src, bounds).is_empty(),
        "missing bounds and write-clear mask must fail"
    );

    let dir = TempDir::new().unwrap();
    assert!(check_kernel_validation_bounds(repo_root()).passed);
    assert!(!check_kernel_validation_bounds(dir.path()).passed);
}

#[test]
fn perf_baseline_schema_validation_catches_invalid_metrics_and_budgets() {
    let invalid = json!({
        "schema_version": "",
        "status": "unknown",
        "metrics": { "idle_cpu_pct": -1.0 },
        "budgets": {},
        "workspace_counts": { "workspace_crates": 2, "versioned_manifests": 0 }
    });
    let errors = validate_perf_baseline_schema(&invalid);
    assert!(
        errors.len() >= 5,
        "expected multiple schema errors: {errors:?}"
    );
}

#[test]
fn load_workspace_inventory_fails_closed_on_missing_manifest() {
    let dir = TempDir::new().unwrap();
    assert!(load_workspace_inventory(&dir.path().join("Cargo.toml")).is_err());
}

#[test]
fn clock_hygiene_covers_impl_methods_monotonic_now_and_cfg_all_test() {
    let tmp = tempfile::tempdir().unwrap();
    for t in CLOCK_HYGIENE_TARGETS {
        fs::create_dir_all(tmp.path().join(t)).unwrap();
    }
    write_file(
        tmp.path(),
        "crates/ucc-core/src/lib.rs",
        concat!(
            "use ucc_hardware::RealClock;\n",
            "pub struct S;\n",
            "impl S {\n",
            "    pub fn bad_local(&self) { let c = RealClock; let _ = c.now(); }\n",
            "    pub fn bad_mono(&self) { let _ = RealClock::monotonic_now(); }\n",
            "    #[cfg(all(feature = \"extra\", test))]\n",
            "    fn test_only(&self) { let _ = std::time::Instant::now(); }\n",
            "}\n",
        ),
    );
    let report = check_clock_hygiene(tmp.path());
    assert!(!report.passed);
    assert_eq!(
        report.violations.len(),
        2,
        "expected 2 violations, got {:?}",
        report.violations
    );
}

#[test]
fn octal_nofollow_catches_macro_literals_and_skips_cfg_test_impl() {
    let tmp = tempfile::tempdir().unwrap();
    write_file(
        tmp.path(),
        "crates/ucc-core/src/lib.rs",
        concat!(
            "macro_rules! flags { ($x:expr) => { $x }; }\n",
            "pub fn bad() -> i32 { flags!(0o400000i32) }\n",
            "pub fn ok() -> u32 { 0o644 }\n",
            "pub struct S;\n",
            "impl S {\n",
            "    #[cfg(all(target_os = \"linux\", test))]\n",
            "    fn ignored(&self) -> i32 { 0o400_000 }\n",
            "}\n",
        ),
    );
    let report = check_no_hardcoded_o_nofollow_octal(tmp.path());
    assert!(!report.passed);
    assert_eq!(
        report.violations.len(),
        1,
        "expected 1 violation, got {:?}",
        report.violations
    );
}

#[test]
fn safety_contract_rejects_build_rs_firmware_disassembly_and_tools_patch() {
    let tmp = tempfile::tempdir().unwrap();
    write_file(
        tmp.path(),
        "tools/Cargo.toml",
        "[workspace]\n[patch.crates-io]\nserde = { path = \"../evil\" }\n",
    );
    write_file(
        tmp.path(),
        "tools/ucc-safety-contract/Cargo.toml",
        "[package]\nname = \"ucc-safety-contract\"\nversion = \"1.0.0\"\n",
    );
    write_file(
        tmp.path(),
        "tools/ucc-safety-contract/build.rs",
        "fn main() {}\n",
    );
    write_file(
        tmp.path(),
        "tools/ucc-safety-contract/src/lib.rs",
        "pub fn leak() { let _ = FirmwareDisassembly::default(); }\n",
    );
    let iso = check_safety_contract_isolation(tmp.path());
    assert!(!iso.passed);
    assert!(iso.violations.iter().any(|v| v.contains("build.rs")));
    assert!(iso
        .violations
        .iter()
        .any(|v| v.contains("tools/Cargo.toml")));
    assert!(iso
        .violations
        .iter()
        .any(|v| v.contains("FirmwareDisassembly")));
}

#[test]
fn kernel_validation_rejects_relaxed_bounds_inverted_ranges_and_shadowing_arm() {
    let bad = concat!(
        "pub const UWCC_SMRW_MAX_LEN: usize = 64;\n",
        "pub const UWCC_SMRW_TABLE_LIMIT: usize = 0x0100;\n",
        "pub const UWCC_PWUP_MAX_LEVEL: u8 = 7;\n",
        "pub const UWCC_PWBT_MAX_WATTS: u16 = 2400;\n",
        "pub const UWCC_PWDB_MAX_WATTS: u16 = 800;\n",
        "pub const UWCC_FAN_DUTY_MAX_RAW: u8 = 201;\n",
        "pub const UWCC_DEADMAN_MIN_MS: u32 = 20_000;\n",
        "pub const UWCC_DEADMAN_MAX_MS: u32 = 10_000;\n",
        "pub const UWCC_DEADMAN_DEFAULT_MS: u32 = 15_000;\n",
        "pub const UWCC_DEADMAN_MAX_GEN_JUMP: u64 = 1_000_000;\n",
        "pub const EC_READ_ADDR_MIN: u16 = 0x0400;\n",
        "pub const EC_READ_ADDR_MAX: u16 = 0x18FF;\n",
        "pub const UWCC_MUX_MODE_MIN: u8 = 0;\n",
        "pub const UWCC_MUX_MODE_MAX: u8 = 4;\n",
        "pub fn ec_write_clear_mask(addr: u16) -> u8 { match addr { _ => 0, 0x07C5 => 0x10, 0x07B9 => 0x80 } }\n",
    );
    let errs = validate_kernel_validation_content(bad, KernelSafetyBounds::default());
    assert!(
        errs.iter().any(|e| e.contains("UWCC_FAN_DUTY_MAX_RAW")),
        "{errs:?}"
    );
    assert!(
        errs.iter().any(|e| e.contains("inverted safety range")),
        "{errs:?}"
    );
    assert!(
        errs.iter().any(|e| e.contains("shadows required")),
        "{errs:?}"
    );
}

#[test]
fn toml_key_path_trims_unquoted_whitespace_around_quoted_segments() {
    assert_eq!(
        xtask::split_toml_key_path(r#"workspace . "package""#),
        vec!["workspace", "package"]
    );
    assert_eq!(xtask::split_toml_key_path(r#" "name" "#), vec!["name"]);
    assert_eq!(
        xtask::split_toml_key_path(r#" " keep spaces " . key "#),
        vec![" keep spaces ", "key"]
    );
    assert!(xtask::split_toml_key_path(".workspace..package.").is_empty());
}

#[test]
fn clock_hygiene_fails_closed_when_any_target_dir_is_missing() {
    let tmp = TempDir::new().unwrap();
    // Create 4 of 5 CLOCK_HYGIENE_TARGETS directories, omitting the last one.
    for t in &CLOCK_HYGIENE_TARGETS[..CLOCK_HYGIENE_TARGETS.len() - 1] {
        fs::create_dir_all(tmp.path().join(t)).unwrap();
    }
    let report = check_clock_hygiene(tmp.path());
    assert!(
        !report.passed,
        "missing CLOCK_HYGIENE target dir must fail closed: {report:#?}"
    );
    assert!(
        report
            .error
            .as_deref()
            .is_some_and(|e| e.contains("CLOCK_HYGIENE")),
        "expected CLOCK_HYGIENE missing target error, got: {report:#?}"
    );
}

#[test]
fn validation_gen_zero_diff_rejects_missing_and_symlink_files() {
    // Missing validation_gen.rs even when tools manifests exist.
    let missing_dir = TempDir::new().unwrap();
    write_file(missing_dir.path(), "tools/Cargo.toml", "[workspace]\n");
    write_file(missing_dir.path(), "tools/Cargo.lock", "version = 3\n");
    write_file(
        missing_dir.path(),
        SPEC_GEN_MANIFEST_REL_PATH,
        "[package]\nname = \"ucc-spec-gen\"\nversion = \"0.1.0\"\n",
    );
    let rep = check_validation_gen_zero_diff(missing_dir.path());
    assert!(!rep.passed, "missing validation_gen.rs must fail: {rep:#?}");
    assert!(
        rep.error
            .as_deref()
            .is_some_and(|e| e.contains(VALIDATION_GEN_REL_PATH)),
        "expected validation_gen.rs in error: {rep:#?}"
    );

    #[cfg(unix)]
    {
        let sym_dir = TempDir::new().unwrap();
        write_file(sym_dir.path(), "tools/Cargo.toml", "[workspace]\n");
        write_file(sym_dir.path(), "tools/Cargo.lock", "version = 3\n");
        write_file(
            sym_dir.path(),
            SPEC_GEN_MANIFEST_REL_PATH,
            "[package]\nname = \"ucc-spec-gen\"\nversion = \"0.1.0\"\n",
        );
        write_file(sym_dir.path(), "real_gen.rs", "// real\n");
        let dst = sym_dir.path().join(VALIDATION_GEN_REL_PATH);
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(sym_dir.path().join("real_gen.rs"), &dst).unwrap();

        let sym_rep = check_validation_gen_zero_diff(sym_dir.path());
        assert!(
            !sym_rep.passed,
            "symlink validation_gen.rs must fail: {sym_rep:#?}"
        );
        assert!(
            sym_rep.error.is_some(),
            "symlink validation_gen.rs must report error: {sym_rep:#?}"
        );
    }
}

#[test]
fn r9_04_validation_gen_zero_diff_detects_drift_and_passes_on_clean_check() {
    let dir = TempDir::new().unwrap();
    write_file(
        dir.path(),
        "tools/Cargo.toml",
        "[workspace]\nmembers = [\"ucc-spec-gen\"]\nresolver = \"2\"\n",
    );
    write_file(
        dir.path(),
        "tools/Cargo.lock",
        concat!(
            "# This file is automatically @generated by Cargo.\n",
            "# It is not intended for manual editing.\n",
            "version = 3\n\n",
            "[[package]]\n",
            "name = \"ucc-spec-gen\"\n",
            "version = \"0.1.0\"\n",
        ),
    );
    write_file(
        dir.path(),
        SPEC_GEN_MANIFEST_REL_PATH,
        "[package]\nname = \"ucc-spec-gen\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    // Synthetic ucc-spec-gen that checks whether validation_gen.rs matches expected marker.
    write_file(
        dir.path(),
        "tools/ucc-spec-gen/src/main.rs",
        &format!(
            r#"
fn main() {{
    let args: Vec<String> = std::env::args().collect();
    let repo_root = args
        .windows(2)
        .find(|w| w[0] == "--repo-root")
        .map(|w| std::path::PathBuf::from(&w[1]))
        .expect("missing --repo-root");
    let content = std::fs::read_to_string(repo_root.join("{VALIDATION_GEN_REL_PATH}"))
        .expect("read validation_gen.rs");
    if content.trim() != "// UP_TO_DATE" {{
        eprintln!("drift detected: validation_gen.rs differs from generated output");
        std::process::exit(1);
    }}
}}
"#
        ),
    );

    // 1. Drifted validation_gen.rs -> ucc-spec-gen exits 1 -> check_validation_gen_zero_diff must fail.
    write_file(dir.path(), VALIDATION_GEN_REL_PATH, "// DRIFTED_CONTENT\n");
    let drifted_rep = check_validation_gen_zero_diff(dir.path());
    assert!(
        !drifted_rep.passed,
        "drifted validation_gen.rs must fail check_validation_gen_zero_diff: {drifted_rep:#?}"
    );
    assert!(
        drifted_rep.error.is_none(),
        "non-zero exit from ucc-spec-gen should be recorded as violation, not spawn error: {drifted_rep:#?}"
    );
    assert!(
        drifted_rep
            .violations
            .iter()
            .any(|v| v.contains("ucc-spec-gen --check failed") && v.contains("drift detected")),
        "expected drift violation from ucc-spec-gen --check, got: {drifted_rep:#?}"
    );

    // 2. Clean validation_gen.rs -> ucc-spec-gen exits 0 -> check_validation_gen_zero_diff passes.
    write_file(dir.path(), VALIDATION_GEN_REL_PATH, "// UP_TO_DATE\n");
    let clean_rep = check_validation_gen_zero_diff(dir.path());
    assert!(
        clean_rep.passed && clean_rep.violations.is_empty() && clean_rep.error.is_none(),
        "clean validation_gen.rs must pass check_validation_gen_zero_diff: {clean_rep:#?}"
    );
}

#[test]
fn kernel_validation_bounds_rejects_missing_symlink_and_tightened_contract_violation() {
    let valid_gen = concat!(
        "pub const UWCC_SMRW_MAX_LEN: usize = 64;\n",
        "pub const UWCC_SMRW_TABLE_LIMIT: usize = 0x0100;\n",
        "pub const UWCC_PWUP_MAX_LEVEL: u8 = 7;\n",
        "pub const UWCC_PWBT_MAX_WATTS: u16 = 2400;\n",
        "pub const UWCC_PWDB_MAX_WATTS: u16 = 800;\n",
        "pub const UWCC_FAN_DUTY_MAX_RAW: u8 = 200;\n",
        "pub const UWCC_DEADMAN_MIN_MS: u32 = 5_000;\n",
        "pub const UWCC_DEADMAN_MAX_MS: u32 = 30_000;\n",
        "pub const UWCC_DEADMAN_DEFAULT_MS: u32 = 15_000;\n",
        "pub const UWCC_DEADMAN_MAX_GEN_JUMP: u64 = 1_000_000;\n",
        "pub const EC_READ_ADDR_MIN: u16 = 0x0400;\n",
        "pub const EC_READ_ADDR_MAX: u16 = 0x18FF;\n",
        "pub const UWCC_MUX_MODE_MIN: u8 = 1;\n",
        "pub const UWCC_MUX_MODE_MAX: u8 = 4;\n",
        "pub fn ec_write_clear_mask_gen(addr: u16) -> u8 {\n",
        "    match addr { 0x07C5 => 0x10, 0x07B9 => 0x80, _ => 0 }\n",
        "}\n",
    );
    let valid_val = concat!(
        "pub use super::validation_gen::{\n",
        "    EC_READ_ADDR_MAX, EC_READ_ADDR_MIN, UWCC_DEADMAN_DEFAULT_MS,\n",
        "    UWCC_DEADMAN_MAX_GEN_JUMP, UWCC_DEADMAN_MAX_MS, UWCC_DEADMAN_MIN_MS,\n",
        "    UWCC_FAN_DUTY_MAX_RAW, UWCC_MUX_MODE_MAX, UWCC_MUX_MODE_MIN,\n",
        "    UWCC_PWBT_MAX_WATTS, UWCC_PWDB_MAX_WATTS, UWCC_PWUP_MAX_LEVEL,\n",
        "    UWCC_SMRW_MAX_LEN, UWCC_SMRW_TABLE_LIMIT,\n",
        "};\n",
        "pub fn ec_write_clear_mask(addr: u16) -> u8 {\n",
        "    super::validation_gen::ec_write_clear_mask_gen(addr)\n",
        "}\n",
    );

    // 1. Missing validation.rs fails closed.
    let missing = TempDir::new().unwrap();
    write_file(missing.path(), VALIDATION_GEN_REL_PATH, valid_gen);
    let rep_missing = check_kernel_validation_bounds(missing.path());
    assert!(!rep_missing.passed);
    assert!(rep_missing.error.is_some());

    // 2. Symlink validation.rs fails closed.
    #[cfg(unix)]
    {
        let sym = TempDir::new().unwrap();
        write_file(sym.path(), VALIDATION_GEN_REL_PATH, valid_gen);
        write_file(sym.path(), "real_validation.rs", valid_val);
        let dst = sym.path().join(KERNEL_VALIDATION_REL_PATH);
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(sym.path().join("real_validation.rs"), &dst).unwrap();
        let rep_sym = check_kernel_validation_bounds(sym.path());
        assert!(
            !rep_sym.passed,
            "symlink validation.rs must fail: {rep_sym:#?}"
        );
        assert!(rep_sym.error.is_some());
    }

    // 3. Tightened threshold in tools/ucc-safety-contract/src/lib.rs violated by validation.rs.
    let tightened = TempDir::new().unwrap();
    write_file(tightened.path(), VALIDATION_GEN_REL_PATH, valid_gen);
    write_file(tightened.path(), KERNEL_VALIDATION_REL_PATH, valid_val);
    write_file(
        tightened.path(),
        &format!("{SAFETY_CONTRACT_SRC_REL_PATH}/lib.rs"),
        concat!(
            "pub const MIN_DEADMAN_MS: u64 = 5_000;\n",
            "pub const MAX_DEADMAN_MS: u64 = 30_000;\n",
            "pub const MAX_FAN_DUTY_RAW: u64 = 150;\n",
        ),
    );
    let rep_tight = check_kernel_validation_bounds(tightened.path());
    assert!(
        !rep_tight.passed,
        "tightened MAX_FAN_DUTY_RAW=150 must reject UWCC_FAN_DUTY_MAX_RAW=200: {rep_tight:#?}"
    );
    assert!(rep_tight.error.is_none());
    assert!(
        rep_tight
            .violations
            .iter()
            .any(|v| v.contains("UWCC_FAN_DUTY_MAX_RAW")),
        "expected UWCC_FAN_DUTY_MAX_RAW violation, got: {rep_tight:#?}"
    );
}

#[test]
fn baseline_check_rejects_under_min_crates_missing_kernel_invalid_spec_and_manifest_mismatch() {
    // 1. Too few workspace crates (< MIN_WORKSPACE_CRATES), missing kernel/uwcc-rs, missing spec.
    let tmp = TempDir::new().unwrap();
    write_file(
        tmp.path(),
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\n",
    );
    write_file(
        tmp.path(),
        "crates/a/Cargo.toml",
        "[package]\nname = \"a\"\nversion = \"0.1.0\"\n",
    );
    write_file(
        tmp.path(),
        "crates/b/Cargo.toml",
        "[package]\nname = \"b\"\nversion = \"0.1.0\"\n",
    );
    let rep = run_baseline_check(tmp.path());
    assert!(!rep.passed);
    assert!(rep.workspace_crates < MIN_WORKSPACE_CRATES);
    assert!(!rep.kernel_uwcc_rs_present);
    assert!(!rep.spec_valid);
    assert!(
        rep.errors
            .iter()
            .any(|e| e.contains("Workspace crate count")),
        "{:?}",
        rep.errors
    );
    assert!(
        rep.errors.iter().any(|e| e.contains("kernel/uwcc-rs")),
        "{:?}",
        rep.errors
    );
    assert!(
        rep.errors
            .iter()
            .any(|e| e.contains(PERF_BASELINE_SPEC_REL_PATH)),
        "{:?}",
        rep.errors
    );

    // 2. Invalid JSON in specs/perf-baseline-v1.0.json.
    fs::create_dir_all(tmp.path().join("kernel/uwcc-rs")).unwrap();
    write_file(tmp.path(), PERF_BASELINE_SPEC_REL_PATH, "{ not valid json");
    let rep_bad_json = run_baseline_check(tmp.path());
    assert!(!rep_bad_json.passed);
    assert!(rep_bad_json.kernel_uwcc_rs_present);
    assert!(!rep_bad_json.spec_valid);
    assert!(
        rep_bad_json
            .errors
            .iter()
            .any(|e| e.contains("Invalid/unreadable")),
        "{:?}",
        rep_bad_json.errors
    );

    // 3. Valid spec JSON but mismatched workspace_counts.versioned_manifests.
    let mut live_spec: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(repo_root().join(PERF_BASELINE_SPEC_REL_PATH)).unwrap(),
    )
    .unwrap();
    live_spec["workspace_counts"]["versioned_manifests"] = json!(999);
    write_file(
        tmp.path(),
        PERF_BASELINE_SPEC_REL_PATH,
        &serde_json::to_string_pretty(&live_spec).unwrap(),
    );
    let rep_mismatch = run_baseline_check(tmp.path());
    assert!(!rep_mismatch.passed);
    assert!(!rep_mismatch.spec_valid);
    assert!(
        rep_mismatch
            .errors
            .iter()
            .any(|e| e.contains("versioned_manifests")),
        "expected versioned_manifests mismatch error, got: {:?}",
        rep_mismatch.errors
    );
}

#[test]
fn octal_nofollow_skips_cfg_test_on_trait_method_match_arm_assign_and_try() {
    let ok = TempDir::new().unwrap();
    write_file(
        ok.path(),
        "crates/demo/src/lib.rs",
        r#"
pub trait FlagProvider {
    #[cfg(test)]
    fn test_only_flag(&self) -> i32 { 0o400000 }
}

pub fn from_match(x: u8) -> i32 {
    match x {
        #[cfg(test)]
        1 => 0o400000,
        _ => 0,
    }
}

pub fn with_assign_and_try(mut v: i32, f: fn(i32) -> Result<(), ()>) -> Result<i32, ()> {
    #[cfg(test)]
    (v = 0o400000);
    #[cfg(test)]
    f(0o400000)?;
    Ok(v)
}
"#,
    );
    let rep_ok = check_no_hardcoded_o_nofollow_octal(ok.path());
    assert!(
        rep_ok.passed,
        "#[cfg(test)] on trait method, match arm, assign, and try must be ignored: {rep_ok:#?}"
    );
}

#[test]
fn clock_hygiene_catches_realclock_methods_fn_ptr_macro_arc_and_respects_shadowing() {
    let tmp = TempDir::new().unwrap();
    for t in CLOCK_HYGIENE_TARGETS {
        fs::create_dir_all(tmp.path().join(t)).unwrap();
    }
    write_file(
        tmp.path(),
        "crates/ucc-core/src/lib.rs",
        concat!(
            "use std::sync::{Arc, OnceLock};\n",
            "use std::time::Instant;\n",
            "use ucc_hardware::RealClock;\n",
            "\n",
            "pub async fn checks<C: Clock>(t: Instant, injected: C, once: &OnceLock<Instant>) {\n",
            "    let _a = RealClock.elapsed_since(t);\n",
            "    let _b = RealClock::awake_now_ns();\n",
            "    let _c = once.get_or_init(Instant::now);\n",
            "    tokio::select! { _ = async {} => { let _ = Instant::now(); } };\n",
            "    let wrapped = Arc::new(RealClock);\n",
            "    let _d = wrapped.now();\n",
            "    let shadowed = RealClock;\n",
            "    let shadowed = injected;\n",
            "    let _ok = shadowed.now();\n",
            "}\n",
        ),
    );
    let report = check_clock_hygiene(tmp.path());
    assert!(!report.passed, "expected clock hygiene violations");
    let lines: Vec<usize> = report.violations.iter().map(|v| v.line).collect();
    assert_eq!(
        lines,
        vec![6, 7, 8, 9, 11],
        "expected violations on lines 6,7,8,9,11 and NOT on shadowed line 14; got: {:?}",
        report.violations
    );
}

#[test]
fn safety_contract_enforces_allowlist_package_build_workspace_dep_redirects_and_enum_or_matches() {
    // 1. Allowlist rejects ucc-e6-registry and ucc-sim-runtime, plus custom package.build.
    let bad_manifest = concat!(
        "[package]\n",
        "name = \"ucc-safety-contract\"\n",
        "version = \"0.1.0\"\n",
        "build = \"gen.rs\"\n",
        "[dependencies]\n",
        "ucc-e6-registry = \"0.1\"\n",
        "ucc-sim-runtime = \"0.1\"\n",
    );
    let m_errs = check_safety_contract_manifest_content(bad_manifest);
    assert!(
        m_errs.iter().any(|e| e.contains("ucc-e6-registry")),
        "{m_errs:?}"
    );
    assert!(
        m_errs.iter().any(|e| e.contains("ucc-sim-runtime")),
        "{m_errs:?}"
    );
    assert!(
        m_errs.iter().any(|e| e.contains("package.build")),
        "{m_errs:?}"
    );

    // 2. tools/Cargo.toml subtable `[workspace.dependencies.serde]\npath = "../x"`.
    let tmp1 = TempDir::new().unwrap();
    write_file(
        tmp1.path(),
        "tools/Cargo.toml",
        "[workspace]\n[workspace.dependencies.serde]\npath = \"../x\"\n",
    );
    write_file(
        tmp1.path(),
        SAFETY_CONTRACT_MANIFEST_REL_PATH,
        "[package]\nname = \"ucc-safety-contract\"\nversion = \"0.1.0\"\n",
    );
    write_file(
        tmp1.path(),
        &format!("{SAFETY_CONTRACT_SRC_REL_PATH}/lib.rs"),
        "pub enum SafetySource { FirmwareDisassembly }\npub fn f(s: SafetySource) -> bool { matches!(s, SafetySource::FirmwareDisassembly) }\n",
    );
    let iso1 = check_safety_contract_isolation(tmp1.path());
    assert!(!iso1.passed);
    assert!(
        iso1.violations
            .iter()
            .any(|v| v.contains("tools/Cargo.toml")),
        "{:?}",
        iso1.violations
    );
    let fd_hits = iso1
        .violations
        .iter()
        .filter(|v| v.contains("FirmwareDisassembly"))
        .count();
    assert!(
        fd_hits >= 2,
        "expected violations for both enum variant and matches! macro: {:?}",
        iso1.violations
    );

    // 3. tools/Cargo.toml dotted key `serde.path = "../x"`.
    let tmp2 = TempDir::new().unwrap();
    write_file(
        tmp2.path(),
        "tools/Cargo.toml",
        "[workspace]\n[workspace.dependencies]\nserde.path = \"../x\"\n",
    );
    write_file(
        tmp2.path(),
        SAFETY_CONTRACT_MANIFEST_REL_PATH,
        "[package]\nname = \"ucc-safety-contract\"\nversion = \"0.1.0\"\n",
    );
    write_file(
        tmp2.path(),
        &format!("{SAFETY_CONTRACT_SRC_REL_PATH}/lib.rs"),
        "pub const OK: u32 = 1;\n",
    );
    let iso2 = check_safety_contract_isolation(tmp2.path());
    assert!(!iso2.passed);
    assert!(
        iso2.violations
            .iter()
            .any(|v| v.contains("tools/Cargo.toml")),
        "{:?}",
        iso2.violations
    );
}

#[test]
fn phase2_and_baseline_reject_cast_wildcard_param_duplicate_arm_inline_mod_and_missing_crates_table(
) {
    let bounds = KernelSafetyBounds::default();

    // Expr::Cast in constant and mask, duplicate early 0x07C5 arm, inline mod validation_gen.
    let bad_cast_dup_mod = concat!(
        "mod validation_gen { pub const X: u8 = 1; }\n",
        "pub const UWCC_SMRW_MAX_LEN: usize = 64;\n",
        "pub const UWCC_SMRW_TABLE_LIMIT: usize = 0x0100;\n",
        "pub const UWCC_PWUP_MAX_LEVEL: u8 = 7;\n",
        "pub const UWCC_PWBT_MAX_WATTS: u16 = 2400;\n",
        "pub const UWCC_PWDB_MAX_WATTS: u16 = 800;\n",
        "pub const UWCC_FAN_DUTY_MAX_RAW: u8 = 200u16 as u8;\n",
        "pub const UWCC_DEADMAN_MIN_MS: u32 = 5_000;\n",
        "pub const UWCC_DEADMAN_MAX_MS: u32 = 30_000;\n",
        "pub const UWCC_DEADMAN_DEFAULT_MS: u32 = 15_000;\n",
        "pub const UWCC_DEADMAN_MAX_GEN_JUMP: u64 = 1_000_000;\n",
        "pub const EC_READ_ADDR_MIN: u16 = 0x0400;\n",
        "pub const EC_READ_ADDR_MAX: u16 = 0x18FF;\n",
        "pub const UWCC_MUX_MODE_MIN: u8 = 1;\n",
        "pub const UWCC_MUX_MODE_MAX: u8 = 4;\n",
        "pub fn ec_write_clear_mask(addr: u16) -> u8 {\n",
        "    match addr { 0x07C5 => 0x00, 0x07C5 => 0x10u16 as u8, 0x07B9 => 0x80, _ => 0 }\n",
        "}\n",
    );
    let errs = validate_kernel_validation_content(bad_cast_dup_mod, bounds);
    assert!(
        errs.iter()
            .any(|e| e.contains("inline `mod validation_gen`")),
        "{errs:?}"
    );
    assert!(
        errs.iter().any(|e| e.contains("UWCC_FAN_DUTY_MAX_RAW")),
        "{errs:?}"
    );
    assert!(errs.iter().any(|e| e.contains("0x07C5")), "{errs:?}");

    // Wildcard parameter `ec_write_clear_mask(_: u16)` must be rejected.
    let bad_wildcard = "pub fn ec_write_clear_mask(_: u16) -> u8 { 0 }\n";
    let w_errs = validate_kernel_validation_content(bad_wildcard, bounds);
    assert!(
        w_errs.iter().any(|e| e.contains("named identifier")),
        "{w_errs:?}"
    );

    // validate_perf_baseline_schema without `workspace_counts.crates`.
    let mut spec: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(repo_root().join(PERF_BASELINE_SPEC_REL_PATH)).unwrap(),
    )
    .unwrap();
    spec["workspace_counts"]
        .as_object_mut()
        .unwrap()
        .remove("crates");
    let s_errs = validate_perf_baseline_schema(&spec);
    assert!(
        s_errs.iter().any(|e| e.contains("workspace_counts.crates")),
        "expected missing workspace_counts.crates error, got: {s_errs:?}"
    );
}

#[test]
fn sim_deps_lock_check_handles_triple_quoted_brackets_before_forbidden_crate() {
    let lock = concat!(
        "[[package]]\n",
        "name = \"ucc-core\"\n",
        "version = \"1.2.0\"\n",
        "description = \"\"\"uses \" [tag\"\"\"\n",
        "\n",
        "[[package]]\n",
        "name = \"proptest\"\n",
        "version = \"1.5.0\"\n",
    );
    let rep = check_no_sim_deps_in_lock_content(lock);
    assert!(
        !rep.passed,
        "proptest after triple-quoted string must be caught: {rep:#?}"
    );
    assert_eq!(rep.violations.len(), 1);
    assert_eq!(rep.violations[0].crate_name, "proptest");
}
