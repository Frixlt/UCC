// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use tempfile::TempDir;
use xtask::arch_check::{
    check_no_hardcoded_o_nofollow_octal, check_safety_contract_citations,
    check_safety_contract_isolation, load_workspace_inventory, run_semantic_clippy_check,
    CLOCK_BOUNDARY_ADAPTER_REL,
};
use xtask::phase3_check::{load_tools_workspace_inventory, run_tools_semantic_clippy_check};

fn write_file(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(&path, content).expect("write fixture file");
}

fn canonical_tempdir() -> (TempDir, PathBuf) {
    let tmp = TempDir::new().expect("tempdir");
    let root = fs::canonicalize(tmp.path()).expect("canonicalize tempdir");
    (tmp, root)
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
    let (_tmp, tmp_root) = canonical_tempdir();
    let (manifest_path, _, _) = create_multi_crate_fixture(
        &tmp_root,
        "pub struct Instant;\nimpl Instant { pub fn now() -> Self { Self } }\n",
        "pub fn sample() -> clock_types::Instant { clock_types::Instant::now() }\n",
        "fn main() { let _ = consumer::sample(); }\n",
        "fn main() { let _ = consumer::sample(); }\n",
    );

    let inventory = load_workspace_inventory(&manifest_path)
        .expect("load_workspace_inventory should succeed on clean offline fixture");

    assert_eq!(
        fs::canonicalize(&inventory.workspace_root).expect("canon workspace_root"),
        tmp_root
    );
    assert_eq!(inventory.packages.len(), 2);

    let clock_types = inventory
        .packages
        .iter()
        .find(|p| p.name == "clock_types")
        .expect("clock_types package must be discovered");
    assert_eq!(
        fs::canonicalize(&clock_types.crate_root).expect("canon clock_types root"),
        fs::canonicalize(tmp_root.join("crates/clock_types")).expect("canon expected root")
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
    let (_tmp, tmp_root) = canonical_tempdir();
    let (manifest_path, clippy_conf_dir, target_dir) = create_multi_crate_fixture(
        &tmp_root,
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
    let (_tmp_direct, tmp_direct_root) = canonical_tempdir();
    let (manifest_direct, clippy_conf_direct, target_direct) = create_multi_crate_fixture(
        &tmp_direct_root,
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
    let (_tmp_cfg, tmp_cfg_root) = canonical_tempdir();
    let (manifest_cfg, clippy_conf_cfg, target_cfg) = create_multi_crate_fixture(
        &tmp_cfg_root,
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
    let (_tmp, tmp_root) = canonical_tempdir();
    let (manifest_path, clippy_conf_dir, target_dir) = create_multi_crate_fixture(
        &tmp_root,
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
    let file_target = tmp_root.join("not_a_dir");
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

    let (_tmp, tmp_root) = canonical_tempdir();
    let (manifest_path, clippy_conf_dir, target_dir) = create_multi_crate_fixture(
        &tmp_root,
        "pub struct Instant;\nimpl Instant { pub fn now() -> Self { Self } }\n",
        "pub fn sample() -> clock_types::Instant { clock_types::Instant::now() }\n",
        "fn main() { let _ = consumer::sample(); }\n",
        "fn main() { let _ = consumer::sample(); }\n",
    );

    // 1. Symlinked root manifest passed to load_workspace_inventory & run_semantic_clippy_check.
    let symlink_manifest = tmp_root.join("Cargo.symlink.toml");
    symlink(&manifest_path, &symlink_manifest).expect("create symlink manifest");
    let inv_err = load_workspace_inventory(&symlink_manifest)
        .expect_err("symlinked manifest must be rejected by load_workspace_inventory");
    assert!(
        inv_err.contains("symlink") && inv_err.contains("Cargo.symlink.toml"),
        "expected symlink diagnostic naming Cargo.symlink.toml, got: {inv_err}"
    );
    let clippy_manifest_err =
        run_semantic_clippy_check(&symlink_manifest, &clippy_conf_dir, &[], &target_dir)
            .expect_err("symlinked manifest must be rejected by run_semantic_clippy_check");
    assert!(
        clippy_manifest_err.contains("symlink") && clippy_manifest_err.contains("Cargo.symlink.toml"),
        "expected symlink diagnostic naming Cargo.symlink.toml in clippy check, got: {clippy_manifest_err}"
    );

    // 2. Symlinked clippy_conf_dir passed to run_semantic_clippy_check.
    let symlink_conf_dir = tmp_root.join("clippy_conf_link");
    symlink(&clippy_conf_dir, &symlink_conf_dir).expect("create symlink clippy_conf_dir");
    let conf_dir_err =
        run_semantic_clippy_check(&manifest_path, &symlink_conf_dir, &[], &target_dir)
            .expect_err("symlinked clippy_conf_dir must be rejected");
    assert!(
        conf_dir_err.contains("symlink") && conf_dir_err.contains("clippy_conf_link"),
        "expected symlink diagnostic naming clippy_conf_link, got: {conf_dir_err}"
    );

    // 3. Real clippy_conf_dir containing a symlinked clippy.toml.
    let real_conf_dir = tmp_root.join("clippy_conf_with_symlink_toml");
    fs::create_dir_all(&real_conf_dir).expect("create real_conf_dir");
    symlink(
        clippy_conf_dir.join("clippy.toml"),
        real_conf_dir.join("clippy.toml"),
    )
    .expect("create symlink clippy.toml");
    let conf_file_err = run_semantic_clippy_check(&manifest_path, &real_conf_dir, &[], &target_dir)
        .expect_err("symlinked clippy.toml must be rejected");
    assert!(
        conf_file_err.contains("symlink") && conf_file_err.contains("clippy.toml"),
        "expected symlink diagnostic naming clippy.toml, got: {conf_file_err}"
    );

    // 4. Symlinked target_dir passed to run_semantic_clippy_check.
    let symlink_target_dir = tmp_root.join("target_link");
    symlink(&target_dir, &symlink_target_dir).expect("create symlink target_dir");
    let target_err =
        run_semantic_clippy_check(&manifest_path, &clippy_conf_dir, &[], &symlink_target_dir)
            .expect_err("symlinked target_dir must be rejected");
    assert!(
        target_err.contains("symlink") && target_err.contains("target_link"),
        "expected symlink diagnostic naming target_link, got: {target_err}"
    );

    // 5. Symlinked target src_path discovered via cargo metadata.
    let real_lib = tmp_root.join("real_consumer_lib.rs");
    fs::write(
        &real_lib,
        "pub fn sample() -> clock_types::Instant { clock_types::Instant::now() }\n",
    )
    .expect("write real_lib");
    let consumer_lib = tmp_root.join("crates/consumer/src/lib.rs");
    fs::remove_file(&consumer_lib).expect("remove original consumer lib.rs");
    symlink(&real_lib, &consumer_lib).expect("symlink consumer lib.rs");
    let src_err = load_workspace_inventory(&manifest_path)
        .expect_err("symlinked target src_path must be rejected by load_workspace_inventory");
    assert!(
        src_err.contains("symlink") && src_err.contains("lib.rs"),
        "expected symlink diagnostic naming lib.rs, got: {src_err}"
    );

    // 6. Phase 3 tools helpers reject symlinked tools/Cargo.toml and tools/clippy.toml.
    let fake_repo = tmp_root.join("fake_repo");
    fs::create_dir_all(fake_repo.join("tools")).expect("create fake tools dir");
    symlink(&manifest_path, fake_repo.join("tools/Cargo.toml")).expect("symlink tools/Cargo.toml");
    let tools_inv_err = load_tools_workspace_inventory(&fake_repo)
        .expect_err("symlinked tools/Cargo.toml must be rejected");
    assert!(
        tools_inv_err.contains("symlink") && tools_inv_err.contains("Cargo.toml"),
        "expected symlink diagnostic naming tools/Cargo.toml, got: {tools_inv_err}"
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
        tools_clippy_err.contains("symlink") && tools_clippy_err.contains("clippy.toml"),
        "expected symlink diagnostic naming tools/clippy.toml, got: {tools_clippy_err}"
    );
}

fn relative_path_between(from: &Path, to: &Path) -> PathBuf {
    let from_comps: Vec<Component<'_>> = from.components().collect();
    let to_comps: Vec<Component<'_>> = to.components().collect();
    let mut common = 0usize;
    while common < from_comps.len()
        && common < to_comps.len()
        && from_comps[common] == to_comps[common]
    {
        common += 1;
    }
    let mut rel = PathBuf::new();
    for _ in common..from_comps.len() {
        rel.push("..");
    }
    for comp in &to_comps[common..] {
        rel.push(comp.as_os_str());
    }
    rel
}

#[test]
fn semantic_clippy_negative_disallowed_type_hashmap_fails() {
    let (_tmp, tmp_root) = canonical_tempdir();
    let (manifest_path, clippy_conf_dir, target_dir) = create_multi_crate_fixture(
        &tmp_root,
        "pub struct Instant;\nimpl Instant { pub fn now() -> Self { Self } }\n",
        r#"pub fn disallowed_map() -> std::collections::HashMap<String, usize> {
    std::collections::HashMap::new()
}
"#,
        "fn main() { let _ = consumer::disallowed_map(); }\n",
        "fn main() { let _ = consumer::disallowed_map(); }\n",
    );

    let err = run_semantic_clippy_check(
        &manifest_path,
        &clippy_conf_dir,
        &["--all-targets"],
        &target_dir,
    )
    .expect_err("`std::collections::HashMap` must fail semantic clippy check");
    assert!(
        err.contains("disallowed_types") || err.contains("disallowed type"),
        "expected disallowed_types diagnostic for HashMap usage, got:\n{err}"
    );
}

#[test]
fn semantic_clippy_relative_clippy_conf_dir_is_canonicalized() {
    let (_tmp, tmp_canon) = canonical_tempdir();
    let cwd = fs::canonicalize(std::env::current_dir().expect("current_dir")).expect("canon cwd");
    // Size fixture nesting dynamically from `cwd` depth so `ws_root.join(&rel_clippy_conf_dir)`
    // can never clamp at `/` and accidentally resolve back to `clippy_conf_dir`.
    let extra_levels = cwd
        .components()
        .count()
        .saturating_sub(tmp_canon.components().count())
        + 4;
    let mut ws_root = tmp_canon.clone();
    for idx in 0..extra_levels {
        ws_root.push(format!("d{idx}"));
    }
    ws_root.push("ws");
    let (manifest_path, clippy_conf_dir, target_dir) = create_multi_crate_fixture(
        &ws_root,
        "pub struct Instant;\nimpl Instant { pub fn now() -> Self { Self } }\n",
        r#"pub fn direct_clock() -> std::time::Instant {
    std::time::Instant::now()
}
"#,
        "fn main() { let _ = consumer::direct_clock(); }\n",
        "fn main() { let _ = consumer::direct_clock(); }\n",
    );
    let abs_conf = fs::canonicalize(&clippy_conf_dir).expect("canon clippy_conf_dir");
    let rel_clippy_conf_dir = relative_path_between(&cwd, &abs_conf);

    assert!(
        rel_clippy_conf_dir.is_relative(),
        "expected relative clippy_conf_dir, got: {}",
        rel_clippy_conf_dir.display()
    );
    assert!(
        rel_clippy_conf_dir.join("clippy.toml").is_file(),
        "relative clippy_conf_dir must resolve from test CWD: {}",
        rel_clippy_conf_dir.display()
    );
    assert!(
        !ws_root.join(&rel_clippy_conf_dir).exists(),
        "relative clippy_conf_dir must not resolve from fixture workspace root"
    );

    let err = run_semantic_clippy_check(
        &manifest_path,
        &rel_clippy_conf_dir,
        &["--all-targets"],
        &target_dir,
    )
    .expect_err("relative clippy_conf_dir must be canonicalized and catch disallowed usage");
    assert!(
        err.contains("disallowed_methods") || err.contains("disallowed method"),
        "expected disallowed_methods diagnostic with relative clippy_conf_dir, got:\n{err}"
    );
}

#[cfg(unix)]
#[test]
fn workspace_inventory_and_semantic_clippy_reject_intermediate_dir_symlinks() {
    use std::os::unix::fs::symlink;

    // 1. Intermediate-directory symlink at `crates/consumer/src`.
    let (_tmp_src, tmp_src_root) = canonical_tempdir();
    let (manifest_src, clippy_conf_src, target_src) = create_multi_crate_fixture(
        &tmp_src_root,
        "pub struct Instant;\nimpl Instant { pub fn now() -> Self { Self } }\n",
        "pub fn sample() -> clock_types::Instant { clock_types::Instant::now() }\n",
        "fn main() { let _ = consumer::sample(); }\n",
        "fn main() { let _ = consumer::sample(); }\n",
    );

    let real_src_dir = tmp_src_root.join("real_consumer_src");
    fs::rename(tmp_src_root.join("crates/consumer/src"), &real_src_dir)
        .expect("move crates/consumer/src aside");
    symlink(&real_src_dir, tmp_src_root.join("crates/consumer/src"))
        .expect("symlink crates/consumer/src");

    let inv_err = load_workspace_inventory(&manifest_src)
        .expect_err("intermediate symlink at crates/consumer/src must be rejected");
    assert!(
        inv_err.contains("symlink") && inv_err.contains("consumer") && inv_err.contains("src"),
        "expected symlink diagnostic naming crates/consumer/src, got: {inv_err}"
    );
    let clippy_src_err =
        run_semantic_clippy_check(&manifest_src, &clippy_conf_src, &[], &target_src)
            .expect_err("semantic clippy check must reject intermediate symlink in member src");
    assert!(
        clippy_src_err.contains("symlink")
            && clippy_src_err.contains("consumer")
            && clippy_src_err.contains("src"),
        "expected symlink diagnostic naming crates/consumer/src from semantic clippy check, got: {clippy_src_err}"
    );

    // 2. Non-existent `target_dir` under a symlinked parent directory, and
    //    `clippy_conf_dir` under a symlinked parent directory.
    let (_tmp_parent, tmp_parent_root) = canonical_tempdir();
    let (manifest_parent, clippy_conf_parent, _target_parent) = create_multi_crate_fixture(
        &tmp_parent_root,
        "pub struct Instant;\nimpl Instant { pub fn now() -> Self { Self } }\n",
        "pub fn sample() -> clock_types::Instant { clock_types::Instant::now() }\n",
        "fn main() { let _ = consumer::sample(); }\n",
        "fn main() { let _ = consumer::sample(); }\n",
    );

    let real_parent = tmp_parent_root.join("real_parent");
    fs::create_dir_all(&real_parent).expect("create real_parent");
    let symlink_parent = tmp_parent_root.join("symlink_parent");
    symlink(&real_parent, &symlink_parent).expect("create symlink_parent");

    let nonexistent_target = symlink_parent.join("nonexistent_target_dir");
    assert!(!nonexistent_target.exists());
    let target_parent_err = run_semantic_clippy_check(
        &manifest_parent,
        &clippy_conf_parent,
        &[],
        &nonexistent_target,
    )
    .expect_err("non-existent target_dir under symlinked parent must be rejected");
    assert!(
        target_parent_err.contains("symlink")
            && (target_parent_err.contains("symlink_parent")
                || target_parent_err.contains("nonexistent_target_dir")),
        "expected symlink diagnostic naming symlink_parent/nonexistent_target_dir, got: {target_parent_err}"
    );

    let conf_under_real = real_parent.join("nested_clippy_conf");
    write_file(&conf_under_real, "clippy.toml", "disallowed-types = []\n");
    let conf_under_symlink_parent = symlink_parent.join("nested_clippy_conf");
    let valid_target = tmp_parent_root.join("valid_target");
    let conf_parent_err = run_semantic_clippy_check(
        &manifest_parent,
        &conf_under_symlink_parent,
        &[],
        &valid_target,
    )
    .expect_err("clippy_conf_dir under symlinked parent must be rejected");
    assert!(
        conf_parent_err.contains("symlink")
            && (conf_parent_err.contains("symlink_parent")
                || conf_parent_err.contains("nested_clippy_conf")),
        "expected symlink diagnostic naming symlink_parent/nested_clippy_conf, got: {conf_parent_err}"
    );
}

#[test]
fn workspace_inventory_rejects_member_and_target_escaping_workspace_root() {
    // 1. Workspace member outside workspace root (`../outside`).
    let (_tmp_member, tmp_member_root) = canonical_tempdir();
    let ws_root = tmp_member_root.join("ws");
    let outside = tmp_member_root.join("outside");
    write_file(
        &outside,
        "Cargo.toml",
        "[package]\nname = \"outside\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(&outside, "src/lib.rs", "pub fn escaped() -> u32 { 1 }\n");
    write_file(
        &ws_root,
        "Cargo.toml",
        "[workspace]\nresolver = \"2\"\nmembers = [\"../outside\"]\n",
    );

    let err_member = load_workspace_inventory(&ws_root.join("Cargo.toml"))
        .expect_err("member escaping workspace via `../outside` must be rejected");
    assert!(
        err_member.contains("outside workspace root")
            || err_member.contains("path traversal")
            || err_member.contains("not hierarchically below the workspace root"),
        "expected outside-workspace diagnostic, got: {err_member}"
    );

    // 2. Target `src_path` escaping workspace root (`path = "../../../outside_lib.rs"`).
    let (_tmp_target, tmp_target_root) = canonical_tempdir();
    let ws_root2 = tmp_target_root.join("ws");
    write_file(
        &tmp_target_root,
        "outside_lib.rs",
        "pub fn escaped_target() -> u32 { 2 }\n",
    );
    write_file(
        &ws_root2,
        "Cargo.toml",
        "[workspace]\nresolver = \"2\"\nmembers = [\"crates/inner\"]\n",
    );
    write_file(
        &ws_root2,
        "crates/inner/Cargo.toml",
        "[package]\nname = \"inner\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\npath = \"../../../outside_lib.rs\"\n",
    );

    let err_target = load_workspace_inventory(&ws_root2.join("Cargo.toml"))
        .expect_err("target src_path escaping workspace via `../` must be rejected");
    assert!(
        err_target.contains("outside workspace root") || err_target.contains("path traversal"),
        "expected outside-workspace diagnostic for target, got: {err_target}"
    );
}

#[test]
fn safety_contract_allows_include_var_and_rejects_include_macro() {
    let ok_tmp = TempDir::new().expect("tempdir ok include var");
    write_file(
        ok_tmp.path(),
        "tools/ucc-safety-contract/Cargo.toml",
        "[package]\nname = \"ucc-safety-contract\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        ok_tmp.path(),
        "tools/ucc-safety-contract/src/lib.rs",
        r#"
pub enum SafetySource { PhysicalLimit }
pub struct SafetyInvariant { pub source: SafetySource, pub citation: &'static str }
pub fn keep_item(flag: bool) -> bool {
    let include = true;
    include && flag
}
pub const INV: SafetyInvariant = SafetyInvariant {
    source: SafetySource::PhysicalLimit,
    citation: "Intel Core Ultra 200HX Datasheet Vol.1 §5.2 TjMax=105C",
};
"#,
    );

    let ok_iso = check_safety_contract_isolation(ok_tmp.path());
    assert!(
        ok_iso.passed,
        "`let include = true;` must be allowed by isolation gate: {ok_iso:?}"
    );
    let ok_cit = check_safety_contract_citations(ok_tmp.path());
    assert!(
        ok_cit.passed,
        "`let include = true;` must be allowed by citations gate: {ok_cit:?}"
    );

    let bad_tmp = TempDir::new().expect("tempdir bad include macro");
    write_file(
        bad_tmp.path(),
        "tools/ucc-safety-contract/Cargo.toml",
        "[package]\nname = \"ucc-safety-contract\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        bad_tmp.path(),
        "tools/ucc-safety-contract/src/lib.rs",
        r#"
pub enum SafetySource { PhysicalLimit }
pub struct SafetyInvariant { pub source: SafetySource, pub citation: &'static str }
include!("evil.rs");
pub const INV: SafetyInvariant = SafetyInvariant {
    source: SafetySource::PhysicalLimit,
    citation: "Intel Core Ultra 200HX Datasheet Vol.1 §5.2 TjMax=105C",
};
"#,
    );

    let bad_iso = check_safety_contract_isolation(bad_tmp.path());
    assert!(
        bad_iso.error.is_none(),
        "isolation gate should report a structured violation, not an error: {bad_iso:?}"
    );
    assert!(
        !bad_iso.passed,
        "`include!(\"evil.rs\")` must be rejected by isolation gate: {bad_iso:?}"
    );
    assert!(
        bad_iso.violations.iter().any(|v| v.contains("include!")),
        "expected `include!` violation in isolation gate: {bad_iso:?}"
    );
    let bad_cit = check_safety_contract_citations(bad_tmp.path());
    assert!(
        bad_cit.error.is_none(),
        "citations gate should report a structured violation, not an error: {bad_cit:?}"
    );
    assert!(
        !bad_cit.passed,
        "`include!(\"evil.rs\")` must be rejected by citations gate: {bad_cit:?}"
    );
    assert!(
        bad_cit.violations.iter().any(|v| v.contains("include!")),
        "expected `include!` violation in citations gate: {bad_cit:?}"
    );
}

#[test]
fn arch_check_forbids_hardcoded_0o400000_in_crates() {
    let tmp = TempDir::new().expect("tempdir 0o400000");
    write_file(
        tmp.path(),
        "crates/sample/src/lib.rs",
        "pub const fn bad_flag() -> i32 { 0o400000 }\n",
    );
    let rep = check_no_hardcoded_o_nofollow_octal(tmp.path());
    assert!(
        !rep.passed,
        "hardcoded 0o400000 in crates/ must fail NO_HARDCODED_O_NOFOLLOW_OCTAL"
    );
    assert!(
        rep.violations.iter().any(|v| v.contains("0o400000")),
        "expected 0o400000 diagnostic, got: {:?}",
        rep.violations
    );
}

#[cfg(unix)]
#[test]
fn semantic_clippy_rejects_symlink_dot_clippy_toml_even_when_regular_clippy_toml_exists() {
    let (_tmp, tmp_root) = canonical_tempdir();
    let (manifest_path, clippy_conf_dir, target_dir) = create_multi_crate_fixture(
        &tmp_root,
        "pub struct Instant;\nimpl Instant { pub fn now() -> Self { Self } }\n",
        "pub fn sample() -> clock_types::Instant { clock_types::Instant::now() }\n",
        "fn main() { let _ = consumer::sample(); }\n",
        "fn main() { let _ = consumer::sample(); }\n",
    );

    // clippy.toml is already a regular file created by create_multi_crate_fixture;
    // adding a symlink `.clippy.toml` beside it must still fail closed.
    let dot_clippy = clippy_conf_dir.join(".clippy.toml");
    std::os::unix::fs::symlink(clippy_conf_dir.join("clippy.toml"), &dot_clippy)
        .expect("create symlink .clippy.toml");

    let err = run_semantic_clippy_check(
        &manifest_path,
        &clippy_conf_dir,
        &["--all-targets"],
        &target_dir,
    )
    .expect_err("symlink `.clippy.toml` alongside regular `clippy.toml` must be rejected");
    assert!(
        err.to_ascii_lowercase().contains("symlink") || err.contains(".clippy.toml"),
        "expected symlink diagnostic for `.clippy.toml`, got:\n{err}"
    );
}
