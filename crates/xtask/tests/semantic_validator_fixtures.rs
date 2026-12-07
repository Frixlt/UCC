// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use tempfile::TempDir;
use xtask::arch_check::{
    load_workspace_inventory, run_semantic_clippy_check, CLOCK_BOUNDARY_ADAPTER_REL,
};
use xtask::phase3_check::load_tools_workspace_inventory;

fn write_file(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(&path, content).expect("write fixture file");
}

fn create_multi_crate_fixture(
    root: &Path,
    clock_types_lib: &str,
    consumer_lib: &str,
    consumer_main: &str,
    consumer_example: &str,
) -> (PathBuf, PathBuf, PathBuf) {
    write_file(
        root,
        "Cargo.toml",
        r#"[workspace]
resolver = "2"
members = [
    "crates/clock_types",
    "crates/consumer",
]
"#,
    );

    write_file(
        root,
        "crates/clock_types/Cargo.toml",
        r#"[package]
name = "clock_types"
version = "0.1.0"
edition = "2021"
"#,
    );
    write_file(root, "crates/clock_types/src/lib.rs", clock_types_lib);

    write_file(
        root,
        "crates/consumer/Cargo.toml",
        r#"[package]
name = "consumer"
version = "0.1.0"
edition = "2021"

[features]
default = []
alt_clock = []

[dependencies]
clock_types = { path = "../clock_types" }
"#,
    );
    write_file(root, "crates/consumer/src/lib.rs", consumer_lib);
    write_file(root, "crates/consumer/src/main.rs", consumer_main);
    write_file(root, "crates/consumer/examples/demo.rs", consumer_example);

    let clippy_conf_dir = root.join("clippy_conf");
    write_file(
        &clippy_conf_dir,
        "clippy.toml",
        r#"disallowed-methods = [
    { path = "std::time::Instant::now" },
]
disallowed-types = [
    "std::collections::HashMap",
]
"#,
    );

    let target_dir = root.join("isolated_target");
    fs::create_dir_all(&target_dir).expect("create isolated target dir");

    (root.join("Cargo.toml"), clippy_conf_dir, target_dir)
}

#[test]
fn cargo_metadata_inventory_discovers_multi_target_graphs_and_features() {
    let tmp = TempDir::new().expect("tempdir");
    let (manifest_path, _, _) = create_multi_crate_fixture(
        tmp.path(),
        "pub struct Instant;\nimpl Instant { pub fn now() -> Self { Self } }\n",
        "pub fn sample() -> clock_types::Instant { clock_types::Instant::now() }\n",
        "fn main() { let _ = consumer::sample(); }\n",
        "fn main() { let _ = consumer::sample(); }\n",
    );

    let inventory = load_workspace_inventory(&manifest_path)
        .expect("load_workspace_inventory should succeed on clean offline fixture");

    assert_eq!(
        fs::canonicalize(&inventory.workspace_root).expect("canon workspace_root"),
        fs::canonicalize(tmp.path()).expect("canon tempdir")
    );
    assert_eq!(inventory.packages.len(), 2);

    let clock_types = inventory
        .packages
        .iter()
        .find(|p| p.name == "clock_types")
        .expect("clock_types package must be discovered");
    assert_eq!(
        fs::canonicalize(&clock_types.crate_root).expect("canon clock_types root"),
        fs::canonicalize(tmp.path().join("crates/clock_types")).expect("canon expected root")
    );
    assert!(
        clock_types
            .targets
            .iter()
            .any(|t| t.kinds.iter().any(|k| k == "lib")),
        "clock_types must expose a lib target: {:?}",
        clock_types.targets
    );

    let consumer = inventory
        .packages
        .iter()
        .find(|p| p.name == "consumer")
        .expect("consumer package must be discovered");
    assert!(
        consumer.features.iter().any(|f| f == "alt_clock"),
        "consumer must expose `alt_clock` feature: {:?}",
        consumer.features
    );

    let consumer_kinds: BTreeSet<&str> = consumer
        .targets
        .iter()
        .flat_map(|t| t.kinds.iter().map(String::as_str))
        .collect();
    for expected_kind in ["lib", "bin", "example"] {
        assert!(
            consumer_kinds.contains(expected_kind),
            "consumer must expose target kind `{expected_kind}`; found {consumer_kinds:?}"
        );
    }
}

#[test]
fn semantic_clippy_positive_two_crate_homonymous_type_passes() {
    let tmp = TempDir::new().expect("tempdir");
    let (manifest_path, clippy_conf_dir, target_dir) = create_multi_crate_fixture(
        tmp.path(),
        r#"pub struct Instant;
impl Instant {
    pub fn now() -> Self {
        Self
    }
}
"#,
        r#"pub fn read_custom_clock() -> clock_types::Instant {
    clock_types::Instant::now()
}
"#,
        r#"fn main() {
    let _ = consumer::read_custom_clock();
}
"#,
        r#"fn main() {
    let _ = consumer::read_custom_clock();
}
"#,
    );

    run_semantic_clippy_check(
        &manifest_path,
        &clippy_conf_dir,
        &["--all-targets", "--all-features"],
        &target_dir,
    )
    .expect("homonymous user `clock_types::Instant::now()` must not false-positive under Clippy");
}

#[test]
fn semantic_clippy_negative_direct_clock_and_cfg_alias_fail() {
    // Negative case A: direct `std::time::Instant::now()` call fails with `disallowed_methods`.
    let tmp_direct = TempDir::new().expect("tempdir direct");
    let (manifest_direct, clippy_conf_direct, target_direct) = create_multi_crate_fixture(
        tmp_direct.path(),
        "pub struct Instant;\nimpl Instant { pub fn now() -> Self { Self } }\n",
        r#"pub fn direct_clock() -> std::time::Instant {
    std::time::Instant::now()
}
"#,
        "fn main() { let _ = consumer::direct_clock(); }\n",
        "fn main() { let _ = consumer::direct_clock(); }\n",
    );

    let direct_err = run_semantic_clippy_check(
        &manifest_direct,
        &clippy_conf_direct,
        &["--all-targets"],
        &target_direct,
    )
    .expect_err("direct `std::time::Instant::now()` must fail semantic clippy check");
    assert!(
        direct_err.contains("disallowed_methods") || direct_err.contains("disallowed method"),
        "expected disallowed_methods diagnostic for direct clock call, got:\n{direct_err}"
    );

    // Negative case B: `#[cfg(feature = "alt_clock")]` alias passes without feature,
    // and fails when checked with `--all-targets --all-features`.
    let tmp_cfg = TempDir::new().expect("tempdir cfg");
    let (manifest_cfg, clippy_conf_cfg, target_cfg) = create_multi_crate_fixture(
        tmp_cfg.path(),
        "pub struct Instant;\nimpl Instant { pub fn now() -> Self { Self } }\n",
        r#"pub fn clean_clock() -> clock_types::Instant {
    clock_types::Instant::now()
}

#[cfg(feature = "alt_clock")]
type SysInstant = std::time::Instant;

#[cfg(feature = "alt_clock")]
pub fn feature_gated_clock() -> SysInstant {
    SysInstant::now()
}
"#,
        "fn main() { let _ = consumer::clean_clock(); }\n",
        "fn main() { let _ = consumer::clean_clock(); }\n",
    );

    run_semantic_clippy_check(&manifest_cfg, &clippy_conf_cfg, &[], &target_cfg)
        .expect("default feature set without `alt_clock` should pass");

    let cfg_err = run_semantic_clippy_check(
        &manifest_cfg,
        &clippy_conf_cfg,
        &["--all-targets", "--all-features"],
        &target_cfg,
    )
    .expect_err("`--all-targets --all-features` must catch cfg-gated `SysInstant::now()` alias");
    assert!(
        cfg_err.contains("disallowed_methods") || cfg_err.contains("disallowed method"),
        "expected disallowed_methods diagnostic for cfg-gated alias, got:\n{cfg_err}"
    );
}

#[test]
fn live_repo_workspace_inventory_covers_root_and_tools_workspaces() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir
        .parent()
        .expect("crates dir")
        .parent()
        .expect("repo root");

    assert!(
        repo_root.join(CLOCK_BOUNDARY_ADAPTER_REL).is_file(),
        "CLOCK_BOUNDARY_ADAPTER_REL `{CLOCK_BOUNDARY_ADAPTER_REL}` must exist in live repo"
    );

    let root_inv = load_workspace_inventory(&repo_root.join("Cargo.toml"))
        .expect("root Cargo.toml inventory must load");
    for expected_pkg in ["ucc-core", "uccd", "xtask"] {
        let pkg = root_inv
            .packages
            .iter()
            .find(|p| p.name == expected_pkg)
            .unwrap_or_else(|| panic!("root workspace missing package `{expected_pkg}`"));
        assert!(
            !pkg.targets.is_empty(),
            "root workspace package `{expected_pkg}` must have at least one target"
        );
    }

    let tools_inv = load_workspace_inventory(&repo_root.join("tools/Cargo.toml"))
        .expect("tools/Cargo.toml inventory must load");
    let tools_inv_via_phase3 =
        load_tools_workspace_inventory(repo_root).expect("phase3 tools inventory helper must load");
    assert_eq!(tools_inv, tools_inv_via_phase3);

    for expected_pkg in ["ucc-stand-ui", "ucc-e6-registry", "ucc-sim-runtime"] {
        let pkg = tools_inv
            .packages
            .iter()
            .find(|p| p.name == expected_pkg)
            .unwrap_or_else(|| panic!("tools workspace missing package `{expected_pkg}`"));
        assert!(
            !pkg.targets.is_empty(),
            "tools workspace package `{expected_pkg}` must have at least one target"
        );
    }
}
