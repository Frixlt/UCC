// SPDX-License-Identifier: GPL-3.0-or-later
//! Architecture guardrails (`arch-check`), baseline verification, and Phase 2 safety gates.
mod baseline;
mod clock_hygiene;
mod loc_limit;
mod manifests;
mod os_boundaries;
mod phase2;
pub(crate) mod rust_ast;
mod safety_contract;
pub use baseline::{run_baseline_check, validate_perf_baseline_schema};
pub use clock_hygiene::check_clock_hygiene;
pub use loc_limit::{check_loc_limit_500, LOC_BASELINE_REL_PATH, LOC_LIMIT};
pub use manifests::{
    check_no_sim_deps_in_lock_content, check_no_sim_deps_in_prod_lock, load_workspace_inventory,
    run_semantic_clippy_check,
};
pub use os_boundaries::{
    check_dbus_no_auto_start_client_hygiene, check_nvml_drop_d3cold_guard,
    check_systemctl_no_block_in_sleep_hooks, check_systemd_unit_invariants,
};
pub use phase2::{check_kernel_validation_bounds, check_validation_gen_zero_diff};
pub use rust_ast::check_no_hardcoded_o_nofollow_octal;
pub(crate) use rust_ast::{
    has_cfg_test_attr, item_is_cfg_test, parse_prod_rs_files, path_segs, preprocess_rust_source,
    unraw_ident,
};
pub use safety_contract::{
    check_safety_contract_citations, check_safety_contract_isolation,
    check_safety_contract_manifest_content, collect_contract_rs_files,
};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
#[rustfmt::skip]
pub const CLOCK_HYGIENE_TARGETS: &[&str] = &[
    "crates/ucc-core/src", "crates/ucc-contracts/src", "crates/ucc-daemon-core/src",
    "crates/ucc-hardware/src", "crates/uccd/src", "crates/ucc-dbus/src", "crates/ucc-lighting/src",
];
pub const CLOCK_HYGIENE_ALLOW_MARKER: &str = "// CLOCK_HYGIENE: RealClock adapter";
pub const CLOCK_BOUNDARY_ADAPTER_REL: &str = "crates/ucc-hardware/src/traits.rs";
#[rustfmt::skip]
pub const FORBIDDEN_SIM_CRATES: &[&str] = &[
    "proptest", "stateright", "loom", "libm", "ratatui", "crossterm", "egui", "eframe", "slint",
    "ucc-sim-runtime", "ucc-sim-verify", "ucc-sim-cal", "ucc-sim-periph", "ucc-cleanroom-sim",
    "ucc-spec-gen", "ucc-safety-contract", "ucc-stand-ui", "ucc-e6-registry",
];
pub const PERF_BASELINE_SPEC_REL_PATH: &str = "specs/perf-baseline-v1.0.json";
pub const MIN_WORKSPACE_CRATES: usize = 10;
#[rustfmt::skip]
pub const VERSIONED_MANIFEST_REL_PATHS: &[&str] = &[
    "Cargo.toml", "tools/Cargo.toml", "crates/ucc-i18n/Cargo.toml", "crates/ucc-ui/Cargo.toml",
    "PKGBUILD", "ucc.spec", "package.nix", "debian/changelog",
    "kernel/uwcc-rs/dkms.conf", "kernel/uwcc-rs/packaging/arch/PKGBUILD",
];
#[rustfmt::skip]
pub const FORBIDDEN_SAFETY_CONTRACT_DEPS: &[&str] = &[
    "ucc-hardware", "ucc_hardware", "uwcc-rs", "uwcc_rs", "ucc-spec-gen", "ucc_spec_gen",
    "hardware-spec", "hardware_spec", "HardwareSpec",
];
pub const SAFETY_CONTRACT_MANIFEST_REL_PATH: &str = "tools/ucc-safety-contract/Cargo.toml";
pub const SAFETY_CONTRACT_SRC_REL_PATH: &str = "tools/ucc-safety-contract/src";
pub const SPEC_GEN_MANIFEST_REL_PATH: &str = "tools/ucc-spec-gen/Cargo.toml";
pub const VALIDATION_GEN_REL_PATH: &str = "kernel/uwcc-rs/src/validation_gen.rs";
pub const KERNEL_VALIDATION_REL_PATH: &str = "kernel/uwcc-rs/src/validation.rs";
pub(crate) fn gate_json(
    rule: &str,
    count_key: Option<(&str, usize)>,
    violations: Value,
    error: Option<String>,
) -> Value {
    let empty = violations.as_array().is_some_and(Vec::is_empty);
    let mut obj =
        json!({ "rule": rule, "passed": error.is_none() && empty, "violations": violations });
    if let Some((k, n)) = count_key {
        obj[k] = json!(n);
    }
    if let Some(e) = error {
        obj["error"] = json!(e);
    }
    obj
}
pub fn run_arch_check(repo_root: &Path) -> Value {
    let (c, parsed) = rust_ast::check_octal_and_parsed(repo_root);
    let a =
        clock_hygiene::check_clock_hygiene_with(repo_root, c["error"].is_null().then_some(&parsed));
    let b = check_no_sim_deps_in_prod_lock(repo_root);
    let d = check_loc_limit_500(repo_root);
    let e = check_systemd_unit_invariants(repo_root);
    let f = check_systemctl_no_block_in_sleep_hooks(repo_root);
    let g = check_dbus_no_auto_start_client_hygiene(repo_root);
    let h = check_nvml_drop_d3cold_guard(repo_root);
    let passed = [&a, &b, &c, &d, &e, &f, &g, &h]
        .iter()
        .all(|x| x["passed"] == true);
    json!({
        "passed": passed, "clock_hygiene": a,
        "no_sim_deps_in_prod_lock": b, "no_hardcoded_o_nofollow_octal": c,
        "loc_limit_500": d,
        "systemd_unit_invariants": e,
        "systemctl_no_block_in_sleep_hooks": f,
        "dbus_no_auto_start_client_hygiene": g,
        "nvml_drop_d3cold_guard": h,
    })
}
pub fn run_phase2_check(repo_root: &Path) -> Value {
    let (a, b, c, d) = (
        check_safety_contract_isolation(repo_root),
        check_safety_contract_citations(repo_root),
        check_validation_gen_zero_diff(repo_root),
        check_kernel_validation_bounds(repo_root),
    );
    let passed = [&a, &b, &c, &d].iter().all(|x| x["passed"] == true);
    json!({
        "passed": passed, "safety_contract_isolation": a, "safety_contract_citations": b,
        "validation_gen_zero_diff": c, "kernel_validation_bounds": d,
    })
}
pub(crate) fn collect_rs_files_sorted(dir: &Path) -> Result<Vec<PathBuf>, String> {
    crate::walk_files_sorted(dir, "rs", false)
}
pub(crate) fn to_repo_rel(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn collect_rs_files_sorted_skips_target_and_non_rs() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join("src/sub")).unwrap();
        fs::create_dir_all(tmp.path().join("target/debug")).unwrap();
        fs::write(tmp.path().join("src/b.rs"), "").unwrap();
        fs::write(tmp.path().join("src/sub/a.rs"), "").unwrap();
        fs::write(tmp.path().join("src/readme.md"), "").unwrap();
        fs::write(tmp.path().join("target/debug/gen.rs"), "").unwrap();
        let files = collect_rs_files_sorted(tmp.path()).unwrap();
        let rels: Vec<String> = files.iter().map(|p| to_repo_rel(tmp.path(), p)).collect();
        assert_eq!(rels, vec!["src/b.rs", "src/sub/a.rs"]);
    }
}
