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
    check_safety_contract_manifest_content, load_workspace_inventory, run_arch_check,
    run_baseline_check, run_phase2_check, validate_kernel_validation_content,
    validate_perf_baseline_schema, KernelSafetyBounds, CLOCK_HYGIENE_ALLOW_MARKER,
    CLOCK_HYGIENE_TARGETS, KERNEL_VALIDATION_REL_PATH, SAFETY_CONTRACT_MANIFEST_REL_PATH,
    SAFETY_CONTRACT_SRC_REL_PATH,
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
