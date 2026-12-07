// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use tempfile::TempDir;
use xtask::arch_check::{
    load_workspace_inventory, run_semantic_clippy_check, CLOCK_BOUNDARY_ADAPTER_REL,
};
use xtask::phase3_check::{load_tools_workspace_inventory, run_tools_semantic_clippy_check};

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

#[test]
fn semantic_clippy_fails_closed_when_clippy_toml_missing_or_target_dir_invalid() {
    let tmp = TempDir::new().expect("tempdir");
    let (manifest_path, clippy_conf_dir, target_dir) = create_multi_crate_fixture(
        tmp.path(),
        "pub struct Instant;\nimpl Instant { pub fn now() -> Self { Self } }\n",
        "pub fn sample() -> clock_types::Instant { clock_types::Instant::now() }\n",
        "fn main() { let _ = consumer::sample(); }\n",
        "fn main() { let _ = consumer::sample(); }\n",
    );

    // Case 1: remove clippy.toml so clippy_conf_dir is an empty existing directory.
    fs::remove_file(clippy_conf_dir.join("clippy.toml")).expect("remove clippy.toml");
    let err = run_semantic_clippy_check(&manifest_path, &clippy_conf_dir, &[], &target_dir)
        .expect_err("missing clippy.toml must fail closed");
    assert!(
        err.contains("clippy.toml"),
        "expected missing clippy.toml diagnostic, got: {err}"
    );

    // Case 2: restore clippy.toml, but pass a regular file as target_dir.
    write_file(&clippy_conf_dir, "clippy.toml", "disallowed-types = []\n");
    let file_target = tmp.path().join("not_a_dir");
    fs::write(&file_target, "placeholder").expect("write file_target");
    let err = run_semantic_clippy_check(&manifest_path, &clippy_conf_dir, &[], &file_target)
        .expect_err("non-directory target_dir must fail closed");
    assert!(
        err.contains("target_dir") && err.contains("not a directory"),
        "expected invalid target_dir diagnostic, got: {err}"
    );
}

#[cfg(unix)]
#[test]
fn workspace_inventory_and_semantic_clippy_reject_symlinks() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().expect("tempdir");
    let (manifest_path, clippy_conf_dir, target_dir) = create_multi_crate_fixture(
        tmp.path(),
        "pub struct Instant;\nimpl Instant { pub fn now() -> Self { Self } }\n",
        "pub fn sample() -> clock_types::Instant { clock_types::Instant::now() }\n",
        "fn main() { let _ = consumer::sample(); }\n",
        "fn main() { let _ = consumer::sample(); }\n",
    );

    // 1. Symlinked root manifest passed to load_workspace_inventory & run_semantic_clippy_check.
    let symlink_manifest = tmp.path().join("Cargo.symlink.toml");
    symlink(&manifest_path, &symlink_manifest).expect("create symlink manifest");
    let inv_err = load_workspace_inventory(&symlink_manifest)
        .expect_err("symlinked manifest must be rejected by load_workspace_inventory");
    assert!(
        inv_err.contains("symlink"),
        "expected symlink diagnostic for manifest, got: {inv_err}"
    );
    let clippy_manifest_err =
        run_semantic_clippy_check(&symlink_manifest, &clippy_conf_dir, &[], &target_dir)
            .expect_err("symlinked manifest must be rejected by run_semantic_clippy_check");
    assert!(
        clippy_manifest_err.contains("symlink"),
        "expected symlink diagnostic for manifest in clippy check, got: {clippy_manifest_err}"
    );

    // 2. Symlinked clippy_conf_dir passed to run_semantic_clippy_check.
    let symlink_conf_dir = tmp.path().join("clippy_conf_link");
    symlink(&clippy_conf_dir, &symlink_conf_dir).expect("create symlink clippy_conf_dir");
    let conf_dir_err =
        run_semantic_clippy_check(&manifest_path, &symlink_conf_dir, &[], &target_dir)
            .expect_err("symlinked clippy_conf_dir must be rejected");
    assert!(
        conf_dir_err.contains("symlink"),
        "expected symlink diagnostic for clippy_conf_dir, got: {conf_dir_err}"
    );

    // 3. Real clippy_conf_dir containing a symlinked clippy.toml.
    let real_conf_dir = tmp.path().join("clippy_conf_with_symlink_toml");
    fs::create_dir_all(&real_conf_dir).expect("create real_conf_dir");
    symlink(
        clippy_conf_dir.join("clippy.toml"),
        real_conf_dir.join("clippy.toml"),
    )
    .expect("create symlink clippy.toml");
    let conf_file_err = run_semantic_clippy_check(&manifest_path, &real_conf_dir, &[], &target_dir)
        .expect_err("symlinked clippy.toml must be rejected");
    assert!(
        conf_file_err.contains("symlink"),
        "expected symlink diagnostic for clippy.toml, got: {conf_file_err}"
    );

    // 4. Symlinked target_dir passed to run_semantic_clippy_check.
    let symlink_target_dir = tmp.path().join("target_link");
    symlink(&target_dir, &symlink_target_dir).expect("create symlink target_dir");
    let target_err =
        run_semantic_clippy_check(&manifest_path, &clippy_conf_dir, &[], &symlink_target_dir)
            .expect_err("symlinked target_dir must be rejected");
    assert!(
        target_err.contains("symlink"),
        "expected symlink diagnostic for target_dir, got: {target_err}"
    );

    // 5. Symlinked target src_path discovered via cargo metadata.
    let real_lib = tmp.path().join("real_consumer_lib.rs");
    fs::write(
        &real_lib,
        "pub fn sample() -> clock_types::Instant { clock_types::Instant::now() }\n",
    )
    .expect("write real_lib");
    let consumer_lib = tmp.path().join("crates/consumer/src/lib.rs");
    fs::remove_file(&consumer_lib).expect("remove original consumer lib.rs");
    symlink(&real_lib, &consumer_lib).expect("symlink consumer lib.rs");
    let src_err = load_workspace_inventory(&manifest_path)
        .expect_err("symlinked target src_path must be rejected by load_workspace_inventory");
    assert!(
        src_err.contains("symlink"),
        "expected symlink diagnostic for target src_path, got: {src_err}"
    );

    // 6. Phase 3 tools helpers reject symlinked tools/Cargo.toml and tools/clippy.toml.
    let fake_repo = tmp.path().join("fake_repo");
    fs::create_dir_all(fake_repo.join("tools")).expect("create fake tools dir");
    symlink(&manifest_path, fake_repo.join("tools/Cargo.toml")).expect("symlink tools/Cargo.toml");
    let tools_inv_err = load_tools_workspace_inventory(&fake_repo)
        .expect_err("symlinked tools/Cargo.toml must be rejected");
    assert!(
        tools_inv_err.contains("symlink"),
        "expected symlink diagnostic for tools/Cargo.toml, got: {tools_inv_err}"
    );

    fs::remove_file(fake_repo.join("tools/Cargo.toml")).expect("remove symlink tools/Cargo.toml");
    write_file(
        &fake_repo,
        "tools/Cargo.toml",
        "[workspace]\nresolver = \"2\"\nmembers = []\n",
    );
    symlink(
        clippy_conf_dir.join("clippy.toml"),
        fake_repo.join("tools/clippy.toml"),
    )
    .expect("symlink tools/clippy.toml");
    let tools_clippy_err = run_tools_semantic_clippy_check(&fake_repo, &[], &target_dir)
        .expect_err("symlinked tools/clippy.toml must be rejected");
    assert!(
        tools_clippy_err.contains("symlink"),
        "expected symlink diagnostic for tools/clippy.toml, got: {tools_clippy_err}"
    );
}
