// SPDX-License-Identifier: GPL-3.0-or-later

//! Deterministic integration tests targeting uncovered branches in
//! `crates/xtask/src/arch_check.rs`. All filesystem tests operate strictly
//! inside `tempfile::TempDir`.

use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use tempfile::TempDir;
use xtask::arch_check::{
    check_clock_hygiene, check_kernel_validation_bounds, check_no_hardcoded_o_nofollow_octal,
    check_no_sim_deps_in_lock_content, check_no_sim_deps_in_prod_lock,
    check_safety_contract_citations, check_safety_contract_isolation,
    check_safety_contract_manifest_content, compare_validation_gen_bytes, is_rust_ident_char,
    load_workspace_inventory, run_arch_check, run_baseline_check, run_semantic_clippy_check,
    validate_kernel_validation_content, validate_perf_baseline_schema, KernelSafetyBounds,
    CLOCK_BOUNDARY_ADAPTER_REL, CLOCK_HYGIENE_ALLOW_MARKER, CLOCK_HYGIENE_TARGETS,
    KERNEL_VALIDATION_REL_PATH, MIN_WORKSPACE_CRATES, PERF_BASELINE_SPEC_REL_PATH,
    SAFETY_CONTRACT_MANIFEST_REL_PATH, SAFETY_CONTRACT_SRC_REL_PATH, VALIDATION_GEN_REL_PATH,
    VERSIONED_MANIFEST_REL_PATHS,
};

fn write_file(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(&path, content).expect("write fixture file");
}

fn write_bytes(root: &Path, rel: &str, content: &[u8]) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(&path, content).expect("write fixture bytes");
}

#[cfg(unix)]
fn make_symlink(target: &Path, link: &Path) {
    if let Some(parent) = link.parent() {
        fs::create_dir_all(parent).expect("create symlink parent");
    }
    std::os::unix::fs::symlink(target, link).expect("create symlink");
}

fn seed_all_clock_targets_clean(root: &Path) {
    for target in CLOCK_HYGIENE_TARGETS {
        write_file(
            root,
            &format!("{target}/lib.rs"),
            "pub fn ok() -> u32 { 1 }\n",
        );
    }
}

fn valid_perf_baseline_json() -> Value {
    let mut crates_obj = serde_json::Map::new();
    for i in 0..MIN_WORKSPACE_CRATES {
        crates_obj.insert(
            format!("crate-{i}"),
            json!({ "rs_files": 2, "loc": 100, "tests": 3 }),
        );
    }
    json!({
        "schema_version": "1.0",
        "baseline_commit": "abc1234",
        "status": "provisional_budget_pending_hil",
        "metrics": {
            "idle_cpu_pct": 0.5,
            "rss_kib": 10000.0,
            "pss_kib": 8000.0,
            "wakeups_per_sec": 2.0,
            "dbus_read_p50_us": 100.0,
            "dbus_read_p99_us": 250.0,
            "dbus_write_p50_us": 120.0,
            "dbus_write_p99_us": 300.0
        },
        "budgets": {
            "max_idle_cpu_pct": 1.0,
            "max_rss_kib": 20000.0,
            "max_pss_kib": 15000.0,
            "max_wakeups_per_sec": 10.0,
            "max_dbus_read_p50_us": 500.0,
            "max_dbus_read_p99_us": 1000.0,
            "max_dbus_write_p50_us": 500.0,
            "max_dbus_write_p99_us": 1000.0
        },
        "workspace_counts": {
            "workspace_crates": MIN_WORKSPACE_CRATES,
            "versioned_manifests": VERSIONED_MANIFEST_REL_PATHS.len(),
            "rust_source_files": MIN_WORKSPACE_CRATES * 2,
            "rust_loc": MIN_WORKSPACE_CRATES * 100,
            "rust_tests": MIN_WORKSPACE_CRATES * 3,
            "crates": crates_obj
        }
    })
}

fn valid_kernel_validation_source() -> &'static str {
    r#"
pub const UWCC_SMRW_MAX_LEN: usize = 64;
pub const UWCC_SMRW_TABLE_LIMIT: u16 = 0x0100;
pub const UWCC_PWUP_MAX_LEVEL: u8 = 7;
pub const UWCC_PWBT_MAX_WATTS: u16 = 2400;
pub const UWCC_PWDB_MAX_WATTS: u16 = 800;
pub const UWCC_FAN_DUTY_MAX_RAW: u8 = 200;
pub const UWCC_DEADMAN_MIN_MS: u32 = 5_000;
pub const UWCC_DEADMAN_MAX_MS: u32 = 30_000;
pub const UWCC_DEADMAN_DEFAULT_MS: u32 = 10_000;
pub const UWCC_DEADMAN_MAX_GEN_JUMP: u64 = 1_000_000;
pub const EC_READ_ADDR_MIN: u16 = 0x0400;
pub const EC_READ_ADDR_MAX: u16 = 0x18FF;
pub const UWCC_MUX_MODE_MIN: u8 = 1;
pub const UWCC_MUX_MODE_MAX: u8 = 4;

pub const fn ec_write_clear_mask(addr: u16) -> u8 {
    match addr {
        0x07C5 => 0x10,
        0x07B9 => 0x80,
        _ => 0x00,
    }
}
"#
}

// ============================================================================
// 1. Workspace inventory & semantic clippy validation paths
// ============================================================================

#[test]
fn load_workspace_inventory_and_semantic_clippy_validate_paths() {
    let tmp = TempDir::new().expect("tempdir");
    let root_buf = tmp.path().canonicalize().expect("canonicalize tempdir");
    let root = root_buf.as_path();

    // Missing manifest fails closed.
    let err = load_workspace_inventory(&root.join("Cargo.toml")).unwrap_err();
    assert!(err.contains("does not exist"), "unexpected err: {err}");

    // Parent-dir traversal after normal component is rejected.
    let traversal = root.join("sub").join("..").join("Cargo.toml");
    let err = load_workspace_inventory(&traversal).unwrap_err();
    assert!(
        err.contains("parent-dir traversal"),
        "unexpected err: {err}"
    );

    // CurDir component is accepted by ancestor walk and fails on missing file.
    let curdir_path = root.join(".").join("Cargo.toml");
    let err = load_workspace_inventory(&curdir_path).unwrap_err();
    assert!(err.contains("does not exist"), "unexpected err: {err}");

    // Invalid Cargo.toml triggers `cargo metadata` failure.
    write_file(root, "bad/Cargo.toml", "[package\nnot_valid_toml");
    let err = load_workspace_inventory(&root.join("bad/Cargo.toml")).unwrap_err();
    assert!(
        err.contains("`cargo metadata` failed"),
        "unexpected err: {err}"
    );

    // Valid minimal package succeeds in load_workspace_inventory.
    write_file(
        root,
        "good/Cargo.toml",
        "[package]\nname = \"mini_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(root, "good/src/lib.rs", "pub fn ping() -> u8 { 1 }\n");
    let manifest = root.join("good/Cargo.toml");
    let inv = load_workspace_inventory(&manifest).expect("valid inventory");
    assert_eq!(inv.packages.len(), 1);
    assert_eq!(inv.packages[0].name, "mini_pkg");

    // run_semantic_clippy_check rejects missing clippy_conf_dir.
    let err = run_semantic_clippy_check(
        &manifest,
        &root.join("no_such_conf"),
        &[],
        &root.join("target_out"),
    )
    .unwrap_err();
    assert!(
        err.contains("clippy config directory does not exist"),
        "unexpected err: {err}"
    );

    // Rejects clippy_conf_dir without clippy.toml / .clippy.toml.
    let empty_conf = root.join("empty_conf");
    fs::create_dir_all(&empty_conf).expect("mkdir");
    let err = run_semantic_clippy_check(&manifest, &empty_conf, &[], &root.join("target_out"))
        .unwrap_err();
    assert!(
        err.contains("must contain a non-symlink `clippy.toml`"),
        "unexpected err: {err}"
    );

    // Rejects file-as-target_dir.
    write_file(root, "conf/clippy.toml", "disallowed-methods = []\n");
    write_file(root, "not_a_dir", "file");
    let err =
        run_semantic_clippy_check(&manifest, &root.join("conf"), &[], &root.join("not_a_dir"))
            .unwrap_err();
    assert!(
        err.contains("target_dir exists but is not a directory"),
        "unexpected err: {err}"
    );

    #[cfg(unix)]
    {
        let sym_manifest = root.join("sym_manifest.toml");
        make_symlink(&manifest, &sym_manifest);
        let err = load_workspace_inventory(&sym_manifest).unwrap_err();
        assert!(
            err.contains("symlink is forbidden"),
            "unexpected err: {err}"
        );

        let sym_target = root.join("sym_target");
        make_symlink(&empty_conf, &sym_target);
        let err =
            run_semantic_clippy_check(&manifest, &root.join("conf"), &[], &sym_target).unwrap_err();
        assert!(
            err.contains("target_dir symlink is forbidden"),
            "unexpected err: {err}"
        );
    }
}

// ============================================================================
// 2. Hardcoded O_NOFOLLOW octal scanner
// ============================================================================

#[test]
fn hardcoded_o_nofollow_octal_error_paths_and_suffixes() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();

    // Missing `crates/` directory.
    let rep = check_no_hardcoded_o_nofollow_octal(root);
    assert!(!rep.passed);
    assert_eq!(rep.error.as_deref(), Some("crates: directory missing"));

    // Empty `crates/` with a non-crate subdir (no `src/`).
    fs::create_dir_all(root.join("crates/misc_dir")).expect("mkdir");
    let rep = check_no_hardcoded_o_nofollow_octal(root);
    assert!(!rep.passed);
    assert!(
        rep.error
            .as_deref()
            .unwrap_or("")
            .contains("scanned 0 Rust files"),
        "unexpected report: {rep:?}"
    );

    // Octal literals with integer suffixes: both forbidden (0o400000) and benign (0o755, 0o100000i32).
    write_file(
        root,
        "crates/alpha/src/lib.rs",
        concat!(
            "pub const OK_MODE: u32 = 0o755u32;\n",
            "pub const OK_OTHER: i32 = 0o100000i32;\n",
            "pub const BAD_I32: i32 = 0o400000i32;\n",
            "pub const BAD_U32: u32 = 0o400_000u32;\n",
            "pub const BAD_UPPER: usize = 0O400000usize;\n",
        ),
    );
    // Non-UTF-8 file triggers read error violation.
    write_bytes(root, "crates/beta/src/bad_utf8.rs", &[0xFF, 0xFE, 0x00]);

    let rep = check_no_hardcoded_o_nofollow_octal(root);
    assert!(!rep.passed);
    assert_eq!(rep.files_scanned, 2);
    assert!(rep
        .violations
        .iter()
        .any(|v| v.contains("alpha/src/lib.rs:3")));
    assert!(rep
        .violations
        .iter()
        .any(|v| v.contains("alpha/src/lib.rs:4")));
    assert!(rep
        .violations
        .iter()
        .any(|v| v.contains("alpha/src/lib.rs:5")));
    assert!(!rep
        .violations
        .iter()
        .any(|v| v.contains("alpha/src/lib.rs:1")));
    assert!(!rep
        .violations
        .iter()
        .any(|v| v.contains("alpha/src/lib.rs:2")));
    assert!(rep
        .violations
        .iter()
        .any(|v| v.contains("beta/src/bad_utf8.rs: failed reading file")));

    #[cfg(unix)]
    {
        // Symlinked `crates/symcrate/src`.
        let real_src = root.join("outside_src");
        fs::create_dir_all(&real_src).expect("mkdir");
        make_symlink(&real_src, &root.join("crates/symcrate/src"));
        let rep = check_no_hardcoded_o_nofollow_octal(root);
        assert!(!rep.passed);
        assert!(rep
            .violations
            .iter()
            .any(|v| v.contains("crates/symcrate/src") && v.contains("symlink")));

        // Symlinked top-level `crates` dir.
        let tmp2 = TempDir::new().expect("tempdir");
        make_symlink(&real_src, &tmp2.path().join("crates"));
        let rep2 = check_no_hardcoded_o_nofollow_octal(tmp2.path());
        assert!(!rep2.passed);
        assert!(rep2
            .error
            .as_deref()
            .unwrap_or("")
            .contains("symlink is forbidden"));
    }
}

// ============================================================================
// 3. Clock hygiene: filesystem errors, Rust preprocessor, aliases, turbofish
// ============================================================================

#[test]
fn clock_hygiene_filesystem_and_symlink_errors() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();

    // Missing targets produce error report.
    let rep = check_clock_hygiene(root);
    assert!(!rep.passed);
    assert!(rep
        .error
        .as_deref()
        .unwrap_or("")
        .contains("target path missing"));

    // Intermediate path is a regular file instead of directory.
    seed_all_clock_targets_clean(root);
    fs::remove_dir_all(root.join("crates/ucc-hardware")).expect("rm");
    write_file(root, "crates/ucc-hardware", "not a dir");
    let rep = check_clock_hygiene(root);
    assert!(!rep.passed);
    assert!(rep
        .error
        .as_deref()
        .unwrap_or("")
        .contains("crates/ucc-hardware/src: target path missing"));

    // R2-002: Replacing a target `src` directory with a regular file must fail closed on its own.
    {
        let tmp_reg = TempDir::new().expect("tempdir");
        let r_reg = tmp_reg.path();
        seed_all_clock_targets_clean(r_reg);
        fs::remove_dir_all(r_reg.join("crates/ucc-contracts/src")).expect("rm");
        write_file(r_reg, "crates/ucc-contracts/src", "not a dir");
        let rep_reg = check_clock_hygiene(r_reg);
        assert!(
            !rep_reg.passed,
            "regular file replacing CLOCK_HYGIENE_TARGETS dir must fail closed"
        );
        assert!(
            rep_reg
                .error
                .as_deref()
                .unwrap_or("")
                .contains("crates/ucc-contracts/src: expected directory, found regular file"),
            "unexpected error: {:?}",
            rep_reg.error
        );
    }

    #[cfg(unix)]
    {
        let tmp2 = TempDir::new().expect("tempdir");
        let r2 = tmp2.path();
        seed_all_clock_targets_clean(r2);
        let dummy_dir = r2.join("dummy_dir");
        fs::create_dir_all(&dummy_dir).expect("mkdir");

        // Symlinked intermediate segment (`crates/ucc-hardware`).
        fs::remove_dir_all(r2.join("crates/ucc-hardware")).expect("rm");
        make_symlink(&dummy_dir, &r2.join("crates/ucc-hardware"));

        // Symlinked leaf target (`crates/ucc-dbus/src`).
        fs::remove_dir_all(r2.join("crates/ucc-dbus/src")).expect("rm");
        make_symlink(&dummy_dir, &r2.join("crates/ucc-dbus/src"));

        let rep = check_clock_hygiene(r2);
        assert!(!rep.passed);
        let err = rep.error.as_deref().unwrap_or("");
        assert!(
            err.contains("crates/ucc-hardware/src: symlink is forbidden"),
            "{err}"
        );
        assert!(
            err.contains("crates/ucc-dbus/src: symlink is forbidden"),
            "{err}"
        );
    }
}

#[test]
fn clock_hygiene_preprocessor_closures_comments_and_attributes() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    seed_all_clock_targets_clean(root);

    // Exercise nested block comments, raw/byte/c strings, char literals, closure pipes,
    // vertical-tab/form-feed gaps in attributes, Unicode identifiers, and cfg(test) stripping.
    let tricky_rs = concat!(
        "/* outer /* inner */ still outer */\n",
        "pub fn closures_and_literals() {\n",
        "    let café = 1;\n",
        "    let _ = café | 2;\n",
        "    let _ = /* nested /* blk */ */ |a: fn() -> (), b: [u8; 2], c: Vec<u8>| -> usize {\n",
        "        // line comment inside closure\n",
        "        let _s = \"escaped \\\"quote\\\"\";\n",
        "        let _b = b\"byte \\\"str\\\"\";\n",
        "        let _r = r#\"raw \"Instant::now()\"\"#;\n",
        "        let _c1 = '\\'';\n",
        "        let _c2 = 'a';\n",
        "        let _c3 = 'é';\n",
        "        let _cmp = (1 <= 2) || (3 >= 2) || (1 << 2) == 4;\n",
        "        let mut x = 1;\n",
        "        x |= 2;\n",
        "        let _as = x as usize;\n",
        "        match x { 1 => 10, _ => 20 }\n",
        "    };\n",
        "    let _arr = [1, 2, 3];\n",
        "    let _lt = (café < 10) && (café > 0);\n",
        "}\n",
        "# // comment before attr bracket\n",
        "/* outer /* inner */ */ \x0b\x0c [allow( /* c1 /* c2 */ */ dead_code // line\n",
        "    )] \n",
        "#[cfg(test)]\n",
        "mod stripped_tests {\n",
        "    use std::time::Instant;\n",
        "    fn ok_in_test() { let _ = Instant::now(); }\n",
        "}\n",
        "#[allow(clippy::all)]\n",
        "#[cfg(test)]\n",
        "fn single_test_fn() { let _ = std::time::Instant::now(); }\n",
    );
    write_file(root, "crates/ucc-hardware/src/tricky.rs", tricky_rs);

    let rep = check_clock_hygiene(root);
    assert!(rep.passed, "expected clean report, got: {rep:?}");
    assert!(rep.violations.is_empty());
}

#[test]
fn clock_hygiene_generic_aliases_impl_headers_and_turbofish() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    seed_all_clock_targets_clean(root);

    // Generic alias chains, defaults, nested Applied args, cyclic alias (depth >= 16),
    // complex impl headers, turbofish on Instant and on `now`, plus malformed `<` guards.
    let alias_rs = r#"
use std::time::Instant as RawInst;

type Wrap<T> = T;
type Inner<U> = Wrap<U>;
type Outer<V = ::std::time::Instant> = Inner<V>;
type DefaultInst = Outer<>;
type NestedInst = Inner<Wrap<RawInst>>;
type Cyclic<T> = Cyclic<T>;
type CyclicUse = Cyclic<u8>;
type WithBounds<T: Fn() -> (), const N: usize = 4, U = RawInst> = U;
type ComplexParam<(A, B), [u8; 4]> = RawInst;

pub struct Holder;
impl /* c1 /* c2 */ */ Holder {
    // line comment in impl header
    pub fn via_self() {
        type SelfAlias = Wrap<Self>;
    }
}

pub trait Marker {}
impl<const N: usize> Marker for [u8; {
    let _q = '\'';
    let _a = 'a';
    let _u = 'é';
    let _s = "str \"x\"";
    if 1 <= 2 && 2 >= 1 && (1 << 1) > 0 && (4 >> 1) > 0 { 1 } else { 2 }
}] {
    type r#type = RawInst;
}

pub fn violations_and_edge_calls() {
    let _a = DefaultInst::now();
    let _b = NestedInst::now();
    let _c = ::std::time::Instant::<dyn Fn() -> (), [u8; { 1 }], Vec<u8>>::now();
    let _d = RawInst<dyn Fn() -> (), [u8; { 1 }], Vec<u8>>::now();
    let _e = RawInst::now::<dyn Fn() -> (), [u8; 1], Vec<u8>>();
    // Malformed / non-call `<` patterns that must not panic or hang:
    let _f = (RawInst < 1);
    let _g = [RawInst < 1];
    let _h = { RawInst < 1 };
    let _i = RawInst::<1);
    let _j = RawInst::<1];
    let _k = RawInst::<1};
    let _l = RawInst::<1;
    let _m = RawInst::now::<1);
    let _n = RawInst::now::<1];
    let _o = RawInst::now::<1;
}
"#;
    write_file(root, "crates/ucc-hardware/src/aliases.rs", alias_rs);

    // Also test `RealClock` adapter allow-marker in `crates/ucc-hardware/src/traits.rs`.
    let traits_rs = format!(
        r#"
use std::time::Instant;
pub struct RealClock;
pub trait Clock {{ fn now(&self) -> Instant; }}
impl Clock for RealClock {{
    fn now(&self) -> Instant {{
        {CLOCK_HYGIENE_ALLOW_MARKER}
        Instant::now()
    }}
}}
impl RealClock {{
    pub fn helper() -> Instant {{
        Instant::now() {CLOCK_HYGIENE_ALLOW_MARKER}
    }}
}}
"#
    );
    write_file(root, CLOCK_BOUNDARY_ADAPTER_REL, &traits_rs);

    let rep = check_clock_hygiene(root);
    assert!(!rep.passed);
    assert!(rep.error.is_none(), "unexpected error: {:?}", rep.error);
    // `DefaultInst::now()`, `NestedInst::now()`, and all three turbofish forms must be flagged.
    assert_eq!(
        rep.violations.len(),
        8,
        "expected exact 8 violations (5 calls + 3 malformed RawInst::now::<... forms), got: {:?}",
        rep.violations
    );
    for expected in [
        "DefaultInst::now()",
        "NestedInst::now()",
        "::std::time::Instant::<dyn Fn() -> (), [u8; { 1 }], Vec<u8>>::now()",
        "RawInst<dyn Fn() -> (), [u8; { 1 }], Vec<u8>>::now()",
        "RawInst::now::<dyn Fn() -> (), [u8; 1], Vec<u8>>()",
        "RawInst::now::<1)",
        "RawInst::now::<1]",
        "RawInst::now::<1;",
    ] {
        assert!(
            rep.violations.iter().any(|v| v.snippet.contains(expected)),
            "missing expected violation `{expected}` in: {:?}",
            rep.violations
        );
    }
    // `RealClock` lines with allow markers must NOT be flagged.
    assert!(
        !rep.violations
            .iter()
            .any(|v| v.file == CLOCK_BOUNDARY_ADAPTER_REL),
        "RealClock adapter lines should be permitted: {:?}",
        rep.violations
    );

    // Run `run_arch_check` end-to-end on the temp repo (also covers lockfile + octal).
    write_file(
        root,
        "Cargo.lock",
        "version = 3\n\n[[package]]\nname = \"ok\"\nversion = \"0.1.0\"\n",
    );
    let full = run_arch_check(root);
    assert!(!full.passed);
    assert!(!full.clock_hygiene.passed);
    assert!(full.no_sim_deps_in_prod_lock.passed);
    assert!(full.no_hardcoded_o_nofollow_octal.passed);
}

// ============================================================================
// 4. Sim deps lockfile, TOML escapes/multiline, baseline check, perf schema
// ============================================================================

#[test]
fn sim_deps_lock_content_toml_escapes_and_sections() {
    let lock = concat!(
        "version = 3\r\n",
        "\r\n",
        "[[package]]\r\n",
        "name = \"\"\"\r\n",
        "proptest\\\r\n",
        "\"\"\"\r\n",
        "version = '''\r\n",
        "1.0.0\r\n",
        "'''\r\n",
        "\r\n",
        "[metadata]\r\n",
        "note = \"escapes: \\b\\t\\n\\f\\r\\\"\\\\\\u0041\\U00000042\\Ubad\"\r\n",
        "multi = \"\"\"\nline1\n\"quoted\" and \\\\ and \\n and \\\" and \\   \n  cont\"\"\"\n",
        "lit = '''\nraw \"quote\" and \\\\ slash\n'''\n",
        "\n",
        "[[package]]\n",
        "name = 'loom'\n",
        "version = \"0.7.0\"\n",
        "\n",
        "[[package]]\n",
        "name = \"esc\\\"name\\\\x\"\n",
        "version = \"0.1.0\"\n",
    );
    let rep = check_no_sim_deps_in_lock_content(lock);
    assert!(!rep.passed);
    assert_eq!(rep.packages_scanned, 3);
    assert!(rep.violations.iter().any(|v| v.crate_name == "proptest"));
    assert!(rep.violations.iter().any(|v| v.crate_name == "loom"));
}

#[test]
fn sim_deps_prod_lock_discovers_tools_members_and_rejects_symlinks() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();

    // tools/Cargo.toml with inline workspace table, single quotes, escaped quotes, globs (`*`, `?`, `**`),
    // `[[bin]]` section, and `.git` / `target` directories to skip.
    write_file(
        root,
        "tools/Cargo.toml",
        concat!(
            "workspace = { members = ['sim-?', \"nested/*\", \"deep/**\", \".git/ignored\", \"no_match/*\"], exclude = [\"nested/skip\"] }\n",
            "[[bin]]\n",
            "name = \"ignored-bin\"\n",
        ),
    );
    write_file(
        root,
        "tools/sim-a/Cargo.toml",
        "[package]\nname = \"sim-alpha\"\nversion = \"0.1.0\"\n",
    );
    write_file(
        root,
        "tools/nested/pkg1/Cargo.toml",
        "[package]\nname = 'sim-nested'\nversion = \"0.1.0\"\n",
    );
    write_file(
        root,
        "tools/nested/skip/Cargo.toml",
        "[package]\nname = \"sim-excluded\"\nversion = \"0.1.0\"\n",
    );
    write_file(
        root,
        "tools/target/Cargo.toml",
        "[package]\nname = \"should-skip-target\"\nversion = \"0.1.0\"\n",
    );
    write_file(
        root,
        "tools/deep/.git/Cargo.toml",
        "[package]\nname = \"should-skip-git\"\nversion = \"0.1.0\"\n",
    );
    write_file(
        root,
        "tools/deep/sub/Cargo.toml",
        "[package]\nname = \"sim-deep\"\nversion = \"0.1.0\"\n",
    );
    write_file(
        root,
        "Cargo.lock",
        concat!(
            "version = 3\n\n",
            "[[package]]\nname = \"sim-alpha\"\nversion = \"0.1.0\"\n\n",
            "[[package]]\nname = \"sim-nested\"\nversion = \"0.1.0\"\n\n",
            "[[package]]\nname = \"sim-deep\"\nversion = \"0.1.0\"\n\n",
            "[[package]]\nname = \"sim-excluded\"\nversion = \"0.1.0\"\n\n",
            "[[package]]\nname = \"should-skip-target\"\nversion = \"0.1.0\"\n\n",
            "[[package]]\nname = \"should-skip-git\"\nversion = \"0.1.0\"\n",
        ),
    );

    let rep = check_no_sim_deps_in_prod_lock(root);
    assert!(!rep.passed);
    let names: Vec<&str> = rep
        .violations
        .iter()
        .map(|v| v.crate_name.as_str())
        .collect();
    assert!(names.contains(&"sim-alpha"), "{names:?}");
    assert!(names.contains(&"sim-nested"), "{names:?}");
    assert!(names.contains(&"sim-deep"), "{names:?}");
    assert!(names.contains(&"sim-excluded"), "{names:?}");
    assert!(!names.contains(&"should-skip-target"), "{names:?}");
    assert!(!names.contains(&"should-skip-git"), "{names:?}");

    #[cfg(unix)]
    {
        // Symlinked tools/Cargo.toml
        let tmp2 = TempDir::new().expect("tempdir");
        write_file(tmp2.path(), "real.toml", "[workspace]\nmembers = []\n");
        make_symlink(
            &tmp2.path().join("real.toml"),
            &tmp2.path().join("tools/Cargo.toml"),
        );
        let rep2 = check_no_sim_deps_in_prod_lock(tmp2.path());
        assert!(!rep2.passed);
        assert!(rep2
            .error
            .as_deref()
            .unwrap_or("")
            .contains("symlink is forbidden"));

        // Symlinked Cargo.lock
        let tmp3 = TempDir::new().expect("tempdir");
        write_file(tmp3.path(), "real.lock", "version = 3\n");
        make_symlink(
            &tmp3.path().join("real.lock"),
            &tmp3.path().join("Cargo.lock"),
        );
        let rep3 = check_no_sim_deps_in_prod_lock(tmp3.path());
        assert!(!rep3.passed);
        assert!(rep3
            .error
            .as_deref()
            .unwrap_or("")
            .contains("symlink is forbidden"));
    }
}

#[test]
fn validate_perf_baseline_schema_covers_all_error_branches() {
    // Valid baseline passes with zero errors.
    let valid = valid_perf_baseline_json();
    assert!(validate_perf_baseline_schema(&valid).is_empty());

    // Non-object root.
    let errs = validate_perf_baseline_schema(&json!(123));
    assert_eq!(errs, vec!["Root of perf baseline JSON must be an object"]);

    // Missing metrics, missing status, missing budgets, missing workspace_counts.
    let errs = validate_perf_baseline_schema(&json!({
        "schema_version": "",
        "baseline_commit": "abc"
    }));
    assert!(errs.iter().any(|e| e.contains("schema_version")));
    assert!(errs.iter().any(|e| e.contains("object field `metrics`")));
    assert!(errs
        .iter()
        .any(|e| e.contains("Missing required string field: status")));
    assert!(errs.iter().any(|e| e.contains("budgets")));
    assert!(errs.iter().any(|e| e.contains("workspace_counts")));

    // Inverted p99 < p50 for read & write, pss > rss, invalid status, invalid budget,
    // metric > budget, low workspace_crates, zero versioned_manifests, bad crate entry.
    let mut bad = valid_perf_baseline_json();
    bad["status"] = json!("bogus_status");
    bad["metrics"]["dbus_read_p99_us"] = json!(50.0);
    bad["metrics"]["dbus_write_p99_us"] = json!(50.0);
    bad["metrics"]["pss_kib"] = json!(15000.0);
    bad["metrics"]["idle_cpu_pct"] = json!(5.0);
    bad["budgets"]["max_rss_kib"] = json!(-1.0);
    bad["workspace_counts"]["workspace_crates"] = json!(2);
    bad["workspace_counts"]["versioned_manifests"] = json!(0);
    bad["workspace_counts"]["crates"]["crate-0"] = json!("not-an-object");
    bad["workspace_counts"]["crates"]["crate-1"] = json!({ "rs_files": 2 });
    let errs = validate_perf_baseline_schema(&bad);
    assert!(errs.iter().any(|e| e.contains("dbus_read_p99_us")));
    assert!(errs.iter().any(|e| e.contains("dbus_write_p99_us")));
    assert!(errs.iter().any(|e| e.contains("pss_kib")));
    assert!(errs
        .iter()
        .any(|e| e.contains("Invalid perf baseline status")));
    assert!(errs
        .iter()
        .any(|e| e.contains("exceeds `budgets.max_idle_cpu_pct`")));
    assert!(errs.iter().any(|e| e.contains("budgets.max_rss_kib")));
    assert!(errs.iter().any(|e| e.contains("workspace_crates")));
    assert!(errs.iter().any(|e| e.contains("versioned_manifests")));
    assert!(errs.iter().any(|e| e.contains("crates.crate-0")));
    assert!(errs.iter().any(|e| e.contains("crates.crate-1.loc")));

    // Missing workspace_crates, missing versioned_manifests, missing totals, empty crates object.
    let mut bad2 = valid_perf_baseline_json();
    let wc = bad2["workspace_counts"].as_object_mut().unwrap();
    wc.remove("workspace_crates");
    wc.remove("versioned_manifests");
    wc.remove("rust_source_files");
    wc.remove("rust_loc");
    wc.remove("rust_tests");
    let errs2 = validate_perf_baseline_schema(&bad2);
    assert!(errs2
        .iter()
        .any(|e| e.contains("Missing numeric field `workspace_counts.workspace_crates`")));
    assert!(errs2
        .iter()
        .any(|e| e.contains("Missing numeric field `workspace_counts.versioned_manifests`")));
    assert!(errs2
        .iter()
        .any(|e| e.contains("workspace_counts.rust_source_files")));

    let mut bad3 = valid_perf_baseline_json();
    bad3["workspace_counts"]["crates"] = json!({});
    let errs3 = validate_perf_baseline_schema(&bad3);
    assert!(errs3
        .iter()
        .any(|e| e.contains("Invalid or empty object field `workspace_counts.crates`")));
}

#[test]
fn run_baseline_check_error_and_mismatch_paths() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();

    // Missing Cargo.toml and missing perf baseline spec.
    let rep = run_baseline_check(root);
    assert!(!rep.passed);
    assert!(!rep.spec_valid);
    assert!(rep.errors.iter().any(|e| e.contains("Cargo.toml")));
    assert!(rep
        .errors
        .iter()
        .any(|e| e.contains(PERF_BASELINE_SPEC_REL_PATH)));

    // Seed workspace with glob members, glob exclude, non-existent literal exclude, and invalid JSON spec.
    write_file(
        root,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"crates/skip-*\", \"crates/missing_excl\"]\n",
    );
    for i in 0..MIN_WORKSPACE_CRATES {
        write_file(
            root,
            &format!("crates/c{i}/Cargo.toml"),
            &format!("[package]\nname = \"c{i}\"\nversion = \"0.1.0\"\n"),
        );
    }
    write_file(
        root,
        "crates/skip-one/Cargo.toml",
        "[package]\nname = \"skip-one\"\nversion = \"0.1.0\"\n",
    );
    for rel in VERSIONED_MANIFEST_REL_PATHS {
        if *rel != "Cargo.toml" {
            write_file(root, rel, "# manifest\n");
        }
    }
    write_file(
        root,
        "kernel/uwcc-rs/Cargo.toml",
        "[package]\nname = \"uwcc\"\n",
    );
    write_file(root, PERF_BASELINE_SPEC_REL_PATH, "{ not valid json");

    let rep = run_baseline_check(root);
    assert!(!rep.passed);
    assert_eq!(rep.workspace_crates, MIN_WORKSPACE_CRATES);
    assert!(rep.kernel_uwcc_rs_present);
    assert!(rep.errors.iter().any(|e| e.contains("Invalid JSON")));

    // Valid JSON but mismatched `workspace_counts.crates` length vs actual workspace_crates.
    let mut spec = valid_perf_baseline_json();
    spec["workspace_counts"]["crates"]
        .as_object_mut()
        .unwrap()
        .insert(
            "extra".to_string(),
            json!({ "rs_files": 1, "loc": 10, "tests": 0 }),
        );
    write_file(root, PERF_BASELINE_SPEC_REL_PATH, &spec.to_string());
    let rep = run_baseline_check(root);
    assert!(!rep.passed);
    assert!(rep
        .errors
        .iter()
        .any(|e| e.contains("Baseline mismatch: `workspace_counts.crates`")));

    #[cfg(unix)]
    {
        // 1. Symlinked perf-baseline spec file alone must be rejected.
        let real = root.join("real_spec.json");
        fs::write(&real, valid_perf_baseline_json().to_string()).expect("write");
        fs::remove_file(root.join(PERF_BASELINE_SPEC_REL_PATH)).expect("rm");
        make_symlink(&real, &root.join(PERF_BASELINE_SPEC_REL_PATH));

        let rep_spec = run_baseline_check(root);
        assert!(!rep_spec.passed);
        assert!(rep_spec.errors.iter().any(|e| e.contains("symlink")));

        // 2. Restore spec file and symlink a versioned manifest (`kernel/uwcc-rs/dkms.conf`) alone.
        fs::remove_file(root.join(PERF_BASELINE_SPEC_REL_PATH)).expect("rm");
        write_file(
            root,
            PERF_BASELINE_SPEC_REL_PATH,
            &valid_perf_baseline_json().to_string(),
        );
        let real_dkms = root.join("real_dkms.conf");
        fs::write(&real_dkms, "PACKAGE_VERSION=\"1.2.0\"\n").expect("write");
        fs::remove_file(root.join("kernel/uwcc-rs/dkms.conf")).expect("rm");
        make_symlink(&real_dkms, &root.join("kernel/uwcc-rs/dkms.conf"));

        let rep_dkms = run_baseline_check(root);
        assert!(!rep_dkms.passed);
        assert!(rep_dkms.errors.iter().any(|e| e.contains("symlink")));
    }
}

// ============================================================================
// 5. Safety contract manifest, isolation, and citation checks
// ============================================================================

#[test]
fn safety_contract_manifest_content_rejects_all_forbidden_patterns() {
    let manifest = concat!(
        "[package]\n",
        "name = \"ucc-safety-contract\"\n",
        "version = \"0.1.0\"\n",
        "\n",
        "[patch.crates-io]\n",
        "foo = { path = \"../foo\" }\n",
        "\n",
        "[replace]\n",
        "bar = \"0.1.0\"\n",
        "\n",
        "[dependencies.ucc-hardware]\n",
        "path = \"../../crates/ucc-hardware\"\n",
        "\n",
        "[package.metadata]\n",
        "patch = { a = 1 }\n",
        "dependencies = { dep1 = { version = \"1.0\", features = [\"a\\\"b\"], nested = { k = \"v\" } } }\n",
        "[dependencies]\n",
        "hw_spec = { path = \"../../specs/hardware/ec\" }\n",
        "bad_opt = { optional = true, nested = { x = [\"a\\\"b\"] }, ok = false }\n",
    );
    let violations = check_safety_contract_manifest_content(manifest);
    assert!(violations.iter().any(|v| v.contains("[patch]`/`[replace]")));
    assert!(violations
        .iter()
        .any(|v| v.contains("forbidden dependency section")));
    assert!(violations
        .iter()
        .any(|v| v.contains("`patch`/`replace` entry")));
    assert!(violations
        .iter()
        .any(|v| v.contains("inline dependency table")));
    assert!(violations.iter().any(|v| v.contains("specs/hardware")));
}

#[test]
fn safety_contract_isolation_error_and_source_rules() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();

    // Missing manifest.
    let rep = check_safety_contract_isolation(root);
    assert!(!rep.passed);
    assert!(rep
        .error
        .as_deref()
        .unwrap_or("")
        .contains("Missing or unreadable"));

    // Valid manifest, empty src dir -> error "No .rs files found".
    write_file(
        root,
        SAFETY_CONTRACT_MANIFEST_REL_PATH,
        "[package]\nname = \"ucc-safety-contract\"\nversion = \"0.1.0\"\n",
    );
    fs::create_dir_all(root.join(SAFETY_CONTRACT_SRC_REL_PATH)).expect("mkdir");
    let rep = check_safety_contract_isolation(root);
    assert!(!rep.passed);
    assert!(rep
        .error
        .as_deref()
        .unwrap_or("")
        .contains("No .rs files found"));

    // Production source with forbidden macro_rules!/File/include_str!, plus tests/ with various include_str! forms,
    // plus dotdot path traversal with multi-byte UTF-8 and double slashes.
    write_file(
        root,
        "tools/ucc-safety-contract/src/lib.rs",
        concat!(
            "macro_rules! bad { () => {} }\n",
            "pub fn f() {\n",
            "    let _ = File::open(\"a//b/./../café/../crates/ucc-hardware\");\n",
            "    let _s = include_str!(\"../Cargo.toml\");\n",
            "}\n",
        ),
    );
    write_file(
        root,
        "tools/ucc-safety-contract/tests/ok_and_bad.rs",
        concat!(
            "fn ok_forms() {\n",
            "    let _1 = include_str!(\"../Cargo.toml\");\n",
            "    let _2 = include_str![\"../Cargo.toml\"];\n",
            "    let _3 = include_str!{\"../Cargo.toml\"};\n",
            "    let _4 = include_str!(r#\"../Cargo.toml\"#);\n",
            "    let _5 = my_include_str!(\"other\");\n",
            "}\n",
        ),
    );
    write_file(
        root,
        "tools/ucc-safety-contract/tests/bad_non_cargo.rs",
        "fn bad() { let _ = include_str!(\"../other.txt\"); }\n",
    );
    write_file(
        root,
        "tools/ucc-safety-contract/tests/bad_no_bang.rs",
        "fn bad() { let _ = include_str(\"../Cargo.toml\"); }\n",
    );
    write_file(
        root,
        "tools/ucc-safety-contract/tests/bad_non_lit.rs",
        "fn bad() { let _ = include_str!(SOME_CONST); }\n",
    );
    write_file(
        root,
        "tools/ucc-safety-contract/tests/bad_delim.rs",
        "fn bad() { let _ = include_str! \"../Cargo.toml\"; }\n",
    );

    let rep = check_safety_contract_isolation(root);
    assert!(!rep.passed);
    assert!(rep.violations.iter().any(|v| v.contains("macro_rules!")));
    assert!(rep
        .violations
        .iter()
        .any(|v| v.contains("include_str!` is forbidden")));
    assert!(rep
        .violations
        .iter()
        .any(|v| v.contains("bad_non_cargo.rs")));
    assert!(rep.violations.iter().any(|v| v.contains("bad_no_bang.rs")));
    assert!(rep.violations.iter().any(|v| v.contains("bad_non_lit.rs")));
    assert!(rep.violations.iter().any(|v| v.contains("bad_delim.rs")));
    assert!(!rep.violations.iter().any(|v| v.contains("ok_and_bad.rs")));

    // Non-UTF-8 source file triggers read error.
    write_bytes(
        root,
        "tools/ucc-safety-contract/src/non_utf8.rs",
        &[0xFF, 0xFE],
    );
    let rep_utf8 = check_safety_contract_isolation(root);
    assert!(!rep_utf8.passed);
    assert!(rep_utf8
        .error
        .as_deref()
        .unwrap_or("")
        .contains("Failed reading"));

    #[cfg(unix)]
    {
        let tmp2 = TempDir::new().expect("tempdir");
        let r2 = tmp2.path();
        write_file(r2, "real.toml", "[package]\nname = \"x\"\n");
        make_symlink(
            &r2.join("real.toml"),
            &r2.join(SAFETY_CONTRACT_MANIFEST_REL_PATH),
        );
        let rep = check_safety_contract_isolation(r2);
        assert!(!rep.passed);
        assert!(rep.error.as_deref().unwrap_or("").contains("symlink"));

        // Symlinked tools/Cargo.toml
        let tmp3 = TempDir::new().expect("tempdir");
        let r3 = tmp3.path();
        write_file(
            r3,
            SAFETY_CONTRACT_MANIFEST_REL_PATH,
            "[package]\nname = \"ucc-safety-contract\"\nversion = \"0.1.0\"\n",
        );
        write_file(
            r3,
            "tools/ucc-safety-contract/src/lib.rs",
            "pub fn x() {}\n",
        );
        write_file(r3, "real_ws.toml", "[workspace]\n");
        make_symlink(&r3.join("real_ws.toml"), &r3.join("tools/Cargo.toml"));
        let rep = check_safety_contract_isolation(r3);
        assert!(!rep.passed);
        assert!(rep.error.as_deref().unwrap_or("").contains("symlink"));
    }
}

#[test]
fn safety_contract_citations_parser_escapes_and_contexts() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();

    // Empty src dir -> error.
    fs::create_dir_all(root.join(SAFETY_CONTRACT_SRC_REL_PATH)).expect("mkdir");
    let rep = check_safety_contract_citations(root);
    assert!(!rep.passed);
    assert!(rep
        .error
        .as_deref()
        .unwrap_or("")
        .contains("No .rs files found"));

    // Rich fixture exercising:
    // - Cow<'a, str>, std::borrow::Cow<'static, str>, Option<&'a mut str>, strip_balanced_angle_brackets
    // - Rust string unescaping: \r, \t, \0, \\, \", \', \x41, \u{0042}, \u{invalid}, line continuation, \z, raw string r#"..."#
    // - Mut borrow on receiver via indexing `arr[0].source` and `addr_of_mut!(item.source)`
    // - Struct literal field shorthand in `match` arm (`=>`), `if`, `for ... in`, array `[...]`, generic `Foo::<Bar<Baz>>`
    let src = r##"
use std::borrow::Cow;

pub enum SafetySource {
    AcpiSpec,
}

pub struct SafetyInvariant {
    pub source: SafetySource,
    pub citation: &'static str,
}

pub struct CitationSpec<'a> {
    pub source: Cow<'a, str>,
    pub citation: std::borrow::Cow<'static, str>,
    pub rationale: Option<&'a mut str>,
}

pub fn valid_citations<'a>() -> CitationSpec<'a> {
    let s1 = "IEEE 1625\r\t\0\\\"\' \x41 \u{0042} \u{zzzz} \z \
        continued";
    let s2 = r#"ACPI 6.5 Section 12.2"#;
    let source = Cow::Borrowed(s1);
    let citation = Cow::Borrowed(s2);
    let _ = match 1u8 {
        1 => {
            let _a = [CitationSpec { source: Cow::Borrowed("ACPI 6.5"), citation: Cow::Borrowed("ACPI 6.5"), rationale: None }];
            1
        }
        _ => 2,
    };
    if true {
        let _b = Wrapper::<Vec<u8>> { citation: String::from("ACPI 6.5"), _m: core::marker::PhantomData };
    }
    for _x in [1, 2] {
        let _c = Wrapper { citation: String::from("ACPI 6.5"), _m: core::marker::PhantomData };
    }
    CitationSpec {
        source,
        citation,
        rationale: None,
    }
}

pub struct Wrapper<T = ()> {
    pub citation: String,
    pub _m: core::marker::PhantomData<T>,
}

pub fn bad_mutations(arr: &mut [Wrapper<()>]) {
    arr[0].citation.clear();
    let _p = core::ptr::addr_of_mut!(arr[0].citation);
}
"##;
    write_file(root, "tools/ucc-safety-contract/src/lib.rs", src);

    let rep = check_safety_contract_citations(root);
    assert!(!rep.passed);
    assert!(
        rep.violations
            .iter()
            .any(|v| v.contains("mutating method") || v.contains("clear")),
        "expected citation mutating method violation: {rep:?}"
    );
    assert!(
        rep.violations
            .iter()
            .any(|v| v.contains(":52:") && v.contains("raw-mut borrow")),
        "expected citation raw-mut borrow violation: {rep:?}"
    );

    // Non-UTF-8 file in src -> error.
    write_bytes(root, "tools/ucc-safety-contract/src/bad.rs", &[0xFF, 0xFE]);
    let rep2 = check_safety_contract_citations(root);
    assert!(!rep2.passed);
    assert!(rep2
        .error
        .as_deref()
        .unwrap_or("")
        .contains("Failed reading"));

    #[cfg(unix)]
    {
        let tmp2 = TempDir::new().expect("tempdir");
        let real = tmp2.path().join("real_src");
        fs::create_dir_all(&real).expect("mkdir");
        make_symlink(&real, &tmp2.path().join(SAFETY_CONTRACT_SRC_REL_PATH));
        let rep3 = check_safety_contract_citations(tmp2.path());
        assert!(!rep3.passed);
        assert!(rep3.error.as_deref().unwrap_or("").contains("symlink"));
    }
}

// ============================================================================
// 6. Kernel validation bounds & validation_gen byte comparison
// ============================================================================

#[test]
fn compare_validation_gen_bytes_and_ident_char() {
    assert!(compare_validation_gen_bytes(b"same", b"same").is_ok());
    let err = compare_validation_gen_bytes(b"a\nb", b"a\nc").unwrap_err();
    assert!(
        err.contains("byte offset 2") && err.contains("expected 3 bytes, actual 3 bytes"),
        "expected exact byte offset and lengths in diff error, got: {err}"
    );

    assert!(is_rust_ident_char('a'));
    assert!(is_rust_ident_char('_'));
    assert!(is_rust_ident_char('9'));
    assert!(!is_rust_ident_char('-'));
    assert!(!is_rust_ident_char(' '));
}

#[test]
fn validate_kernel_validation_content_edge_cases() {
    let bounds = KernelSafetyBounds::default();
    assert!(
        validate_kernel_validation_content(valid_kernel_validation_source(), bounds).is_empty()
    );

    // Binary/octal literals, relaxed min bound, inverted range, out-of-range default,
    // #[macro_export(...)], #![macro_export], missing `=`, unterminated const,
    // malformed match arm, wrong 0x07B9 arm, missing 0x07C5 arm.
    let broken = r#"
#![macro_export]
#[macro_export(local_inner_macros)]
pub const UWCC_SMRW_MAX_LEN: usize = 0b1000000;
pub const UWCC_SMRW_TABLE_LIMIT: u16 = 0o400;
pub const UWCC_PWUP_MAX_LEVEL: u8;
pub const UWCC_PWBT_MAX_WATTS: u16 = 2400
pub const UWCC_PWDB_MAX_WATTS: u16 = 800;
pub const UWCC_FAN_DUTY_MAX_RAW: u8 = 200;
pub const UWCC_DEADMAN_MIN_MS: u32 = 1_000;
pub const UWCC_DEADMAN_MAX_MS: u32 = 500;
pub const UWCC_DEADMAN_DEFAULT_MS: u32 = 99_999;
pub const UWCC_DEADMAN_MAX_GEN_JUMP: u64 = 1_000_000;
pub const EC_READ_ADDR_MIN: u16 = 0x18FF;
pub const EC_READ_ADDR_MAX: u16 = 0x0400;

trait Dummy { fn decl_only(); }

pub const fn r#ec_write_clear_mask(addr: u16) -> u8 {
    match addr {
        0x07B9 => 0x00,
    }
}
"#;
    let errs = validate_kernel_validation_content(broken, bounds);
    assert!(
        errs.iter().any(|e| e.contains("missing `=` initializer")),
        "{errs:?}"
    );
    assert!(
        errs.iter().any(|e| e.contains("UWCC_DEADMAN_MIN_MS")),
        "{errs:?}"
    );
    assert!(
        errs.iter().any(|e| e.contains("inverted range")),
        "{errs:?}"
    );
    assert!(
        errs.iter().any(|e| e.contains("0x07B9 => 0x80")),
        "{errs:?}"
    );
    assert!(
        errs.iter()
            .any(|e| e.contains("missing mandatory `0x07C5 => 0x10`")),
        "{errs:?}"
    );

    let missing_07b9 = concat!(
        "pub const fn ec_write_clear_mask(addr: u16) -> u8 { match addr { 0x07C5 => 0x10 } }\n",
        "pub const UWCC_SMRW_MAX_LEN: usize = 64",
    );
    let errs_b9 = validate_kernel_validation_content(missing_07b9, bounds);
    assert!(
        errs_b9
            .iter()
            .any(|e| e.contains("missing mandatory `0x07B9 => 0x80`")),
        "{errs_b9:?}"
    );
    assert!(
        errs_b9
            .iter()
            .any(|e| e.contains("unterminated safety constant")),
        "{errs_b9:?}"
    );

    // Wrong match scrutinee, malformed match (no braces), malformed match arm (no `=>`),
    // nested fn (brace_depth > 0), duplicate fn, missing UWCC_DEADMAN_DEFAULT_MS & min const.
    let bad_scrutinee = r#"
pub const fn ec_write_clear_mask(addr: u16) -> u8 {
    match other {
        0x07C5 => 0x10,
        0x07B9 => 0x80,
        _ => 0x00,
    }
}
"#;
    let errs2 = validate_kernel_validation_content(bad_scrutinee, bounds);
    assert!(
        errs2.iter().any(|e| e.contains("match scrutinee")),
        "{errs2:?}"
    );
    assert!(
        errs2
            .iter()
            .any(|e| e.contains("missing required safety constant `UWCC_DEADMAN_DEFAULT_MS`")),
        "{errs2:?}"
    );
    assert!(
        errs2
            .iter()
            .any(|e| e.contains("missing required safety constant `UWCC_DEADMAN_MIN_MS`")),
        "{errs2:?}"
    );

    let bad_match_body = "pub const fn ec_write_clear_mask(addr: u16) -> u8 { match addr }\n";
    let errs3 = validate_kernel_validation_content(bad_match_body, bounds);
    assert!(
        errs3
            .iter()
            .any(|e| e.contains("must be a direct `match <param>`")),
        "{errs3:?}"
    );

    let bad_arm = "pub const fn ec_write_clear_mask(addr: u16) -> u8 { match addr { bad_arm } }\n";
    let errs4 = validate_kernel_validation_content(bad_arm, bounds);
    assert!(
        errs4.iter().any(|e| e.contains("malformed match arm")),
        "{errs4:?}"
    );

    let nested_fn = "mod inner { pub const fn ec_write_clear_mask(addr: u16) -> u8 { 0 } }\n";
    let errs5 = validate_kernel_validation_content(nested_fn, bounds);
    assert!(
        errs5.iter().any(|e| e.contains("top-level module scope")),
        "{errs5:?}"
    );

    let dup_fn = concat!(
        "pub const fn ec_write_clear_mask(addr: u16) -> u8 { 0 }\n",
        "pub const fn ec_write_clear_mask(addr: u16) -> u8 { 0 }\n",
    );
    let errs6 = validate_kernel_validation_content(dup_fn, bounds);
    assert!(
        errs6
            .iter()
            .any(|e| e.contains("duplicate `fn ec_write_clear_mask()`")),
        "{errs6:?}"
    );
}

#[test]
fn check_kernel_validation_bounds_repo_error_and_reexport_paths() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();

    // Missing validation.rs, then present validation.rs + missing validation_gen.rs.
    write_file(
        root,
        KERNEL_VALIDATION_REL_PATH,
        valid_kernel_validation_source(),
    );
    let rep = check_kernel_validation_bounds(root);
    assert!(!rep.passed);
    assert!(rep
        .error
        .as_deref()
        .unwrap_or("")
        .contains(VALIDATION_GEN_REL_PATH));

    // Present validation_gen.rs, missing safety contract src dir.
    write_file(
        root,
        VALIDATION_GEN_REL_PATH,
        valid_kernel_validation_source(),
    );
    let rep = check_kernel_validation_bounds(root);
    assert!(!rep.passed);
    assert!(rep
        .error
        .as_deref()
        .unwrap_or("")
        .contains(SAFETY_CONTRACT_SRC_REL_PATH));

    // Empty safety contract src dir.
    fs::create_dir_all(root.join(SAFETY_CONTRACT_SRC_REL_PATH)).expect("mkdir");
    let rep = check_kernel_validation_bounds(root);
    assert!(!rep.passed);
    assert!(rep
        .error
        .as_deref()
        .unwrap_or("")
        .contains("No .rs files found"));

    // Duplicate re-export + redefine in validation.rs, plus single-item `pub use super::validation_gen::...;`
    // and out-of-range delegated `UWCC_DEADMAN_DEFAULT_MS`.
    let dup_validation = format!(
        concat!(
            "pub use super::validation_gen::UWCC_SMRW_MAX_LEN;\n",
            "pub use super::validation_gen::UWCC_DEADMAN_MIN_MS;\n",
            "pub use super::validation_gen::UWCC_DEADMAN_DEFAULT_MS;\n",
            "{}"
        ),
        valid_kernel_validation_source()
    );
    write_file(root, KERNEL_VALIDATION_REL_PATH, &dup_validation);
    write_file(
        root,
        "tools/ucc-safety-contract/src/lib.rs",
        r#"
pub struct SafetyLimits { pub deadman_min_ms: u32, pub deadman_max_ms: u32 }
pub const LIMITS: SafetyLimits = SafetyLimits {
    deadman_min_ms: 5_000,
    deadman_max_ms: 30_000,
};
"#,
    );
    let rep = check_kernel_validation_bounds(root);
    assert!(!rep.passed);
    assert!(rep
        .violations
        .iter()
        .any(|v| v.contains("duplicate safety constant `UWCC_SMRW_MAX_LEN`")));
    assert!(rep
        .violations
        .iter()
        .any(|v| v.contains("duplicate safety constant `UWCC_DEADMAN_MIN_MS`")));
    assert!(rep
        .violations
        .iter()
        .any(|v| v.contains("duplicate safety constant `UWCC_DEADMAN_DEFAULT_MS`")));

    // Non-UTF-8 files trigger read errors.
    write_bytes(root, "tools/ucc-safety-contract/src/bad.rs", &[0xFF, 0xFE]);
    let rep_c = check_kernel_validation_bounds(root);
    assert!(!rep_c.passed);
    assert!(rep_c
        .error
        .as_deref()
        .unwrap_or("")
        .contains("Failed reading"));

    write_bytes(root, VALIDATION_GEN_REL_PATH, &[0xFF, 0xFE]);
    let rep_g = check_kernel_validation_bounds(root);
    assert!(!rep_g.passed);
    assert!(rep_g
        .error
        .as_deref()
        .unwrap_or("")
        .contains("Failed reading"));

    write_bytes(root, KERNEL_VALIDATION_REL_PATH, &[0xFF, 0xFE]);
    let rep_v = check_kernel_validation_bounds(root);
    assert!(!rep_v.passed);
    assert!(rep_v
        .error
        .as_deref()
        .unwrap_or("")
        .contains("Failed reading"));

    #[cfg(unix)]
    {
        let tmp2 = TempDir::new().expect("tempdir");
        let r2 = tmp2.path();
        write_file(r2, "real.rs", valid_kernel_validation_source());
        make_symlink(&r2.join("real.rs"), &r2.join(KERNEL_VALIDATION_REL_PATH));
        let rep = check_kernel_validation_bounds(r2);
        assert!(!rep.passed);
        assert!(rep.error.as_deref().unwrap_or("").contains("symlink"));
    }
}

// ============================================================================
// 7. Second-pass deep branch coverage: citations unescape & shorthand,
//    qualified-path Instant::now, preprocessor lookahead, inline TOML, clippy
// ============================================================================

#[test]
fn safety_contract_citations_direct_escapes_and_field_shorthand() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();

    // Direct string literals in `source:` and `citation:` hit `unescape_rust_string_body`,
    // and field shorthand `Holder { source }` in `match`/`if`/`for`/`[...]`/`::<...>` hits
    // `is_struct_literal_field_shorthand_context`.
    let src = r##"
use std::borrow::Cow;

pub struct Holder<'a> {
    pub source: Cow<'a, str>,
    pub citation: Option<&'a str>,
}

pub fn direct_escapes_and_shorthand<'a>(cond: bool, items: &[u8]) {
    let _direct = Holder {
        source: Cow::Borrowed("IEEE 1625\r\t\0\\\"\' \x41 \u{0042} \u{zzzz} \z \
            continued"),
        citation: Some(r#"ACPI 6.5 Section 12.2"#),
    };
    let source = Cow::Borrowed("IEC 62368-1");
    let citation = Some("IEC 62368-1");
    let _in_arr = [Holder { source, citation }];
    let _in_match = match items.len() {
        0 => Holder { source, citation },
        _ if cond => Holder { source, citation },
        _ => Holder::<_> { source, citation },
    };
    if cond {
        let _in_if = Holder { source, citation };
    }
    for _x in items {
        let _in_for = Holder { source, citation };
    }
}
"##;
    write_file(root, "tools/ucc-safety-contract/src/lib.rs", src);

    let rep = check_safety_contract_citations(root);
    // Field shorthand `Holder { source, citation }` uses non-literal identifiers, so the
    // citation gate inspects every shorthand context and flags dynamic/indirect citations.
    assert!(
        rep.error.is_none(),
        "unexpected IO error in citation check: {rep:?}"
    );
    assert!(
        !rep.passed && !rep.violations.is_empty(),
        "expected shorthand non-literal citations to fail gate: {rep:?}"
    );
    assert!(
        rep.violations
            .iter()
            .any(|v| v.contains("non-literal field-init shorthand for `citation`")),
        "expected source shorthand violation: {:?}",
        rep.violations
    );
}

#[test]
fn clock_hygiene_qualified_paths_and_preprocessor_lookahead() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    seed_all_clock_targets_clean(root);

    // 1. Preprocessor lookahead inside `< ... >` and `| ... |` and backwards block comments.
    let lookahead_rs = r##"
pub fn lookahead_cases(a: usize, b: usize) {
    let _c1 = /* outer /* inner */ */ | // line in pipe
        /* blk /* nested */ */ x: [u8; { let _s = "esc\"q"; 1 }] | -> usize { x[0] as usize };
    let _c2 = (a | b);
    let _c3 = [a | b];
    let _c4 = a | b || true;
    let _c5 = a | b <= 10;
    let _c6 = a | b << 1;
    let _g1 = Vec::< // line in angle
        /* blk /* nested */ */
        [u8; { let _r = r#"raw"#; let _b = b"esc\""; let _ch = 'a'; 1 }]
    > /* trailing /* nested */ */ // trailing line
    ::new();
    let _g2 = a < b && b <= 5 && a >= 0;
    let _g3 = match a < b { true => 1, false => 2 };
    let _g4 = (a < b) as usize;
}
"##;
    write_file(root, "crates/ucc-core/src/lookahead.rs", lookahead_rs);

    let clean_rep = check_clock_hygiene(root);
    assert!(
        clean_rep.passed,
        "lookahead fixture should have no Instant::now violations: {clean_rep:?}"
    );

    // 2. Qualified-path turbofish and associated generic args on `Instant`.
    let qpath_rs = r#"
pub fn qualified_instant_calls() {
    let _1 = <std::time::Instant as MyTrait>::<dyn Fn() -> (), [u8; { 1 }], Vec<u8>>::now();
    let _2 = <std::time::Instant as MyTrait>::Assoc<dyn Fn() -> (), [u8; { 1 }], Vec<u8>>::now();
    let _3 = <std::time::Instant as MyTrait>::<1);
    let _4 = <std::time::Instant as MyTrait>::<1];
    let _5 = <std::time::Instant as MyTrait>::<1};
    let _6 = <std::time::Instant as MyTrait>::<1;
    let _7 = <std::time::Instant as MyTrait>::Assoc<1);
    let _8 = <std::time::Instant as MyTrait>::Assoc<1];
    let _9 = <std::time::Instant as MyTrait>::Assoc<1};
    let _10 = <std::time::Instant as MyTrait>::Assoc<1;
    let _11 = <std::time::Instant as MyTrait>::123;
}
"#;
    write_file(root, "crates/ucc-core/src/qpath.rs", qpath_rs);

    let rep = check_clock_hygiene(root);
    assert!(!rep.passed);
    assert!(rep.error.is_none(), "unexpected error: {:?}", rep.error);
    assert_eq!(
        rep.violations.len(),
        2,
        "expected exact 2 qualified-path Instant::now violations, got: {:?}",
        rep.violations
    );
    for expected in [
        "<std::time::Instant as MyTrait>::<dyn Fn() -> (), [u8; { 1 }], Vec<u8>>::now()",
        "<std::time::Instant as MyTrait>::Assoc<dyn Fn() -> (), [u8; { 1 }], Vec<u8>>::now()",
    ] {
        assert!(
            rep.violations.iter().any(|v| v.snippet.contains(expected)),
            "missing expected qualified-path violation `{expected}` in: {:?}",
            rep.violations
        );
    }
}

#[test]
fn safety_contract_manifest_inline_false_and_nested_delims() {
    let manifest = concat!(
        "[package]\n",
        "name = \"ucc-safety-contract\"\n",
        "version = \"0.1.0\"\n",
        "\n",
        "[dependencies]\n",
        "serde = { version = \"1\", features = [\"a\\\"b\"], default-features = false, optional = false, extra = { k = [\"v\\\"1\"] } }\n",
        "serde_bad = { version = \"1\", optional = { nested = [1, 2] }, default-features = true }\n",
    );
    let violations = check_safety_contract_manifest_content(manifest);
    assert!(
        violations.iter().any(|v| v.contains("serde_bad")),
        "expected violation for serde_bad, got: {violations:?}"
    );
    assert!(
        !violations
            .iter()
            .any(|v| v.contains("`serde`") || v.contains("serde =")),
        "allowlisted `serde` must not be flagged, got: {violations:?}"
    );
    assert_eq!(
        violations.len(),
        1,
        "expected exactly one violation (serde_bad only), got: {violations:?}"
    );
}

#[test]
fn run_semantic_clippy_check_executes_and_enforces_disallowed_methods() {
    let tmp = TempDir::new().expect("tempdir");
    let root_buf = tmp.path().canonicalize().expect("canonicalize tempdir");
    let root = root_buf.as_path();

    write_file(
        root,
        "mini/Cargo.toml",
        "[package]\nname = \"mini_clippy_test\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        root,
        "mini/src/lib.rs",
        "pub fn now_call() -> std::time::Instant { std::time::Instant::now() }\n",
    );
    write_file(root, "conf_ok/clippy.toml", "disallowed-methods = []\n");
    write_file(
        root,
        "conf_deny/clippy.toml",
        "disallowed-methods = [{ path = \"std::time::Instant::now\", reason = \"use Clock trait\" }]\n",
    );

    let manifest = root.join("mini/Cargo.toml");
    let target_dir = root.join("target");

    // Passes when method is not disallowed.
    run_semantic_clippy_check(&manifest, &root.join("conf_ok"), &[], &target_dir)
        .expect("semantic clippy should pass with empty disallowed-methods");

    // Fails when `std::time::Instant::now` is disallowed.
    let err = run_semantic_clippy_check(&manifest, &root.join("conf_deny"), &[], &target_dir)
        .unwrap_err();
    assert!(
        err.contains("`cargo clippy` semantic check failed"),
        "unexpected clippy error: {err}"
    );
}

#[test]
fn r10_001_clock_hygiene_rejects_unannotated_direct_real_clock_bypass() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    for rel in [
        "crates/ucc-core/src",
        "crates/ucc-contracts/src",
        "crates/ucc-daemon-core/src",
        "crates/ucc-hardware/src",
        "crates/uccd/src",
        "crates/ucc-dbus/src",
        "crates/ucc-lighting/src",
    ] {
        write_file(root, &format!("{rel}/lib.rs"), "pub fn ok() {}\n");
    }
    write_file(
        root,
        "crates/uccd/src/worker.rs",
        "pub fn tick() { let _ = ucc_hardware::traits::Clock::now(&ucc_hardware::traits::RealClock); }\n",
    );
    write_file(
        root,
        "crates/ucc-daemon-core/src/core_bypass.rs",
        "pub fn core_tick() { let _ = ucc_hardware::traits::RealClock.now(); }\n",
    );

    let report = check_clock_hygiene(root);
    assert!(
        !report.passed,
        "check_clock_hygiene must reject Clock::now(&RealClock) and core RealClock bypasses"
    );
    assert!(
        report
            .violations
            .iter()
            .any(|v| v.file == "crates/uccd/src/worker.rs"),
        "expected uccd Clock::now(&RealClock) violation: {:?}",
        report.violations
    );
    assert!(
        report
            .violations
            .iter()
            .any(|v| v.file == "crates/ucc-daemon-core/src/core_bypass.rs"),
        "expected ucc-daemon-core RealClock violation: {:?}",
        report.violations
    );
}

#[cfg(unix)]
#[test]
fn r2_f1_f2_f3_rejects_fifo_build_rs_non_utf8_preload_collision_and_glob_entry() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    write_file(
        root,
        "tools/ucc-safety-contract/Cargo.toml",
        "[package]\nname = \"ucc-safety-contract\"\nversion = \"0.1.0\"\n",
    );
    write_file(
        root,
        "tools/ucc-safety-contract/src/lib.rs",
        "pub fn ok() {}\n",
    );

    // R2-F1: FIFO at tools/ucc-safety-contract/build.rs must NOT bypass build.rs gate
    let fifo_build = root.join("tools/ucc-safety-contract/build.rs");
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo_build)
        .status()
        .expect("mkfifo");
    assert!(status.success(), "mkfifo build.rs failed");

    let iso_fifo = check_safety_contract_isolation(root);
    assert!(
        !iso_fifo.passed,
        "FIFO build.rs must fail safety contract isolation"
    );
    assert!(
        iso_fifo
            .violations
            .iter()
            .any(|v| v.contains("build.rs") || v.contains("non-regular file")),
        "expected build.rs / non-regular violation: {:?}",
        iso_fifo.violations
    );
    std::fs::remove_file(&fifo_build).expect("remove fifo");

    // R2-F2: two non-UTF-8 files colliding on lossy UTF-8 must both be scanned by run_phase2_check
    let src_dir = root.join("tools/ucc-safety-contract/src");
    let f1 = src_dir.join(OsStr::from_bytes(b"\x80.rs"));
    let f2 = src_dir.join(OsStr::from_bytes(b"\x81.rs"));
    std::fs::write(&f1, "pub fn clean() {}\n").expect("write f1");
    std::fs::write(
        &f2,
        "pub fn bad() { let _ = std::fs::read_to_string(\"specs/hardware/ec.json\"); }\n",
    )
    .expect("write f2");

    let phase2 = xtask::arch_check::run_phase2_check(root);
    assert!(
        !phase2.safety_contract_isolation.passed,
        "non-UTF-8 colliding file must not be skipped via lossy preloaded lookup"
    );
    assert!(
        phase2
            .safety_contract_isolation
            .violations
            .iter()
            .any(|v| v.contains("specs/hardware")),
        "expected forbidden epistemic path violation: {:?}",
        phase2.safety_contract_isolation.violations
    );

    // R2-F3 / R2-03 / R2-05: non-UTF-8 entries and symlinked `target`/`.git` in workspace glob dirs
    // must be rejected fail-closed for BOTH `crates/*` and `crates/**`.
    for glob_member in ["crates/*", "crates/**"] {
        let gtmp = TempDir::new().expect("glob tempdir");
        let groot = gtmp.path();
        write_file(
            groot,
            "tools/Cargo.toml",
            &format!("[workspace]\nmembers = [\"{glob_member}\"]\n"),
        );
        std::fs::create_dir_all(groot.join("tools/crates")).expect("mkdir crates");
        let bad_utf8_dir = groot
            .join("tools/crates")
            .join(OsStr::from_bytes(b"\x80_bad"));
        std::fs::create_dir_all(&bad_utf8_dir).expect("mkdir bad utf8");
        write_file(groot, "Cargo.lock", "version = 4\n");

        let res = check_no_sim_deps_in_prod_lock(groot);
        assert!(
            !res.passed,
            "non-UTF-8 glob entry must fail closed for {glob_member}"
        );
        assert!(
            res.error
                .as_deref()
                .is_some_and(|e| e.contains("non-UTF-8 entry name is forbidden")),
            "expected non-UTF-8 error for {glob_member}: {:?}",
            res.error
        );
    }

    // R2-03: symlinked `target` inside `crates/**` must NOT be silently skipped before symlink check
    let stmp = TempDir::new().expect("symlink target tempdir");
    let sroot = stmp.path();
    write_file(
        sroot,
        "tools/Cargo.toml",
        "[workspace]\nmembers = [\"crates/**\"]\n",
    );
    std::fs::create_dir_all(sroot.join("tools/crates")).expect("mkdir crates");
    let real_target = sroot.join("real_target");
    std::fs::create_dir_all(&real_target).expect("mkdir real_target");
    std::os::unix::fs::symlink(&real_target, sroot.join("tools/crates/target"))
        .expect("symlink target");
    write_file(sroot, "Cargo.lock", "version = 4\n");
    let sym_res = check_no_sim_deps_in_prod_lock(sroot);
    assert!(
        !sym_res.passed,
        "symlinked `target` under `crates/**` must fail closed"
    );
    assert!(
        sym_res
            .error
            .as_deref()
            .is_some_and(|e| e.contains("symlink is forbidden")),
        "expected symlink error for crates/target under **: {:?}",
        sym_res.error
    );
}

#[test]
fn r2_01_02_clock_hygiene_rejects_string_literal_marker_multiline_and_method_realclock() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    seed_all_clock_targets_clean(root);

    // R2-01 / R2-F5: string literal containing exact `// CLOCK_HYGIENE: RealClock adapter`
    // must NOT suppress RealClock in core or uccd
    write_file(
        root,
        "crates/ucc-daemon-core/src/core_bypass.rs",
        "pub fn bypass() {\n    let _ = \"// CLOCK_HYGIENE: RealClock adapter\";\n    let _ = ucc_hardware::traits::RealClock;\n}\n",
    );
    // R2-02: multiline Clock::now(&RealClock) and method-call RealClock.now() in uccd
    write_file(
        root,
        "crates/uccd/src/multiline_and_method.rs",
        "use ucc_hardware::traits::{Clock, RealClock};\npub fn a() {\n    let _ = Clock::now(\n        &RealClock,\n    );\n}\npub fn b() {\n    let _ = \"// CLOCK_HYGIENE: RealClock adapter\";\n    let _ = RealClock.now();\n}\n",
    );

    let res = check_clock_hygiene(root);
    assert!(
        res.error.is_none(),
        "CLOCK_HYGIENE scan must not error: {:?}",
        res.error
    );
    assert!(
        !res.passed,
        "CLOCK_HYGIENE must fail on R2-01 and R2-02 bypasses"
    );
    assert!(
        res.violations
            .iter()
            .any(|v| v.file == "crates/ucc-daemon-core/src/core_bypass.rs"),
        "string literal marker must not suppress core RealClock: {:?}",
        res.violations
    );
    let uccd_hits: Vec<_> = res
        .violations
        .iter()
        .filter(|v| v.file == "crates/uccd/src/multiline_and_method.rs")
        .collect();
    assert_eq!(
        uccd_hits.len(),
        2,
        "expected exact 2 violations (multiline Clock::now(&RealClock) and RealClock.now()): {:?}",
        uccd_hits
    );
    assert!(
        uccd_hits.iter().any(|v| v.snippet.contains("Clock::now")),
        "missing multiline Clock::now violation: {:?}",
        uccd_hits
    );
    assert!(
        uccd_hits
            .iter()
            .any(|v| v.snippet.contains("RealClock.now()")),
        "missing RealClock.now() violation: {:?}",
        uccd_hits
    );
}

#[test]
fn r2_04_cfg_attr_path_directive_avoids_false_positive_on_path_variable() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    write_file(
        root,
        "tools/ucc-safety-contract/Cargo.toml",
        "[package]\nname = \"ucc-safety-contract\"\nversion = \"0.1.0\"\n",
    );
    write_file(
        root,
        "tools/ucc-safety-contract/src/lib.rs",
        "#[cfg_attr(feature = \"serde\", derive(serde::Serialize))]\npub struct SafeItem;\npub fn helper() -> &'static str {\n    let file_path = \"ok\";\n    file_path\n}\n",
    );

    let iso = check_safety_contract_isolation(root);
    assert!(
        iso.passed,
        "legitimate cfg_attr + file_path variable must not trigger #[path] false positive: {:?}",
        iso.violations
    );

    // Negative control: actual #[cfg_attr(all(), path = "other.rs")] must still be rejected
    write_file(
        root,
        "tools/ucc-safety-contract/src/lib.rs",
        "#[cfg_attr(all(), path = \"other.rs\")]\nmod evil;\n",
    );
    let iso_bad = check_safety_contract_isolation(root);
    assert!(
        iso_bad.error.is_none(),
        "expected structured violation, not error: {:?}",
        iso_bad.error
    );
    assert!(
        !iso_bad.passed,
        "actual #[cfg_attr(..., path = ...)] must still be rejected"
    );
    assert!(
        iso_bad
            .violations
            .iter()
            .any(|v| v.contains("path") && v.contains("lib.rs")),
        "expected path-directive violation for lib.rs, got: {:?}",
        iso_bad.violations
    );
}

#[test]
fn r2_001_clock_hygiene_rejects_qualified_ufcs_aliases_parens_local_bindings_and_core_reexports() {
    let cases = [
        (
            "qualified_ufcs",
            "crates/uccd/src/worker.rs",
            "use ucc_hardware::traits::{Clock, RealClock};\npub fn tick() { let _ = <RealClock as Clock>::now(&RealClock); }\n",
        ),
        (
            "trait_alias_ufcs",
            "crates/uccd/src/worker.rs",
            "use ucc_hardware::traits::{Clock as C, RealClock};\npub fn tick() { let _ = C::now(&RealClock); }\n",
        ),
        (
            "parenthesized_ref_arg",
            "crates/uccd/src/worker.rs",
            "use ucc_hardware::traits::{Clock, RealClock};\npub fn tick() { let _ = Clock::now((&RealClock)); }\n",
        ),
        (
            "local_binding_method",
            "crates/uccd/src/worker.rs",
            "use ucc_hardware::traits::{Clock, RealClock};\npub fn tick() { let clk = RealClock; let _ = clk.now(); }\n",
        ),
    ];
    for (label, rel_path, src) in cases {
        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path();
        seed_all_clock_targets_clean(root);
        write_file(root, rel_path, src);
        let rep = check_clock_hygiene(root);
        assert!(
            !rep.passed && !rep.violations.is_empty(),
            "R2-001 case `{label}` must be rejected, got {rep:?}"
        );
    }

    // Cross-file type alias `pub type SystemClock = RealClock;` used in deterministic core
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    seed_all_clock_targets_clean(root);
    write_file(
        root,
        "crates/ucc-hardware/src/reexport.rs",
        "pub type SystemClock = crate::traits::RealClock;\n",
    );
    write_file(
        root,
        "crates/ucc-daemon-core/src/uses_alias.rs",
        "pub fn bad() { let _ = SystemClock; }\n",
    );
    let rep = check_clock_hygiene(root);
    assert!(
        !rep.passed
            && rep
                .violations
                .iter()
                .any(|v| v.file == "crates/ucc-daemon-core/src/uses_alias.rs"),
        "cross-file RealClock alias in deterministic core must be rejected, got {rep:?}"
    );
}

#[test]
fn r2_003_no_sim_deps_discovers_root_package_in_non_virtual_tools_manifest() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    write_file(
        root,
        "tools/Cargo.toml",
        "[package]\nname = \"ucc-root-sim-tool\"\nversion = \"0.1.0\"\n[workspace]\nmembers = [\"sub\"]\n",
    );
    write_file(
        root,
        "tools/sub/Cargo.toml",
        "[package]\nname = \"ucc-sub-sim-tool\"\nversion = \"0.1.0\"\n",
    );
    write_file(
        root,
        "Cargo.lock",
        "version = 4\n\n[[package]]\nname = \"ucc-root-sim-tool\"\nversion = \"0.1.0\"\n",
    );
    let rep = check_no_sim_deps_in_prod_lock(root);
    assert!(
        !rep.passed
            && rep
                .violations
                .iter()
                .any(|v| v.crate_name == "ucc-root-sim-tool"),
        "root [package] in tools/Cargo.toml must be forbidden in prod Cargo.lock, got {rep:?}"
    );
}

#[test]
fn r2_f1_no_sim_deps_fails_closed_when_tools_is_regular_file() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    write_file(root, "tools", "not a directory\n");
    write_file(root, "Cargo.lock", "version = 4\n");
    let rep = check_no_sim_deps_in_prod_lock(root);
    assert!(
        !rep.passed
            && rep
                .error
                .as_deref()
                .is_some_and(|e| e.contains("tools") && e.contains("non-directory")),
        "regular file replacing tools/ must fail closed with tools/ directory error, got {rep:?}"
    );
}

#[test]
fn r2_f2_f3_clock_hygiene_rejects_local_ref_ufcs_and_raw_ident_now() {
    let cases = [
        (
            "local_ref_ufcs",
            "crates/uccd/src/local_ref.rs",
            "use ucc_hardware::traits::{Clock, RealClock};\npub fn f() { let r = &RealClock; let _ = Clock::now(r); }\n",
        ),
        (
            "local_ref_qualified_ufcs",
            "crates/uccd/src/local_ref_qual.rs",
            "use ucc_hardware::traits::{Clock, RealClock};\npub fn f() { let r = &RealClock; let _ = <RealClock as Clock>::now(r); }\n",
        ),
        (
            "transitive_local_ref_ufcs",
            "crates/uccd/src/transitive_ref.rs",
            "use ucc_hardware::traits::{Clock, RealClock};\npub fn f() { let c = RealClock; let r = &c; let _ = Clock::now(r); }\n",
        ),
        (
            "raw_ident_method_now",
            "crates/uccd/src/raw_method.rs",
            "use ucc_hardware::traits::{Clock, RealClock};\npub fn f() { let _ = RealClock.r#now(); }\n",
        ),
        (
            "raw_ident_ufcs_now",
            "crates/uccd/src/raw_ufcs.rs",
            "use ucc_hardware::traits::{Clock, RealClock};\npub fn f() { let _ = Clock::r#now(&RealClock); }\n",
        ),
    ];
    for (label, rel_path, src) in cases {
        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path();
        seed_all_clock_targets_clean(root);
        write_file(root, rel_path, src);
        let rep = check_clock_hygiene(root);
        assert!(
            rep.error.is_none(),
            "case `{label}` must not error: {:?}",
            rep.error
        );
        assert!(
            !rep.passed && !rep.violations.is_empty(),
            "case `{label}` must be rejected by CLOCK_HYGIENE, got {rep:?}"
        );
    }
}

#[test]
fn r2_f4_no_hardcoded_o_nofollow_fails_closed_when_crate_src_is_regular_file() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    write_file(root, "crates/ucc-fake/src", "not a directory\n");
    let rep = check_no_hardcoded_o_nofollow_octal(root);
    assert!(
        !rep.passed
            && rep
                .violations
                .iter()
                .any(|v| v.contains("crates/ucc-fake/src") && v.contains("non-directory")),
        "regular file replacing crates/<crate>/src must fail closed, got {rep:?}"
    );
}

#[test]
fn r2_round21_clock_hygiene_rejects_assoc_default_braced_raw_and_ref_bindings_and_allows_entrypoint_ufcs(
) {
    let bad_cases = [
        (
            "monotonic_now",
            "crates/uccd/src/w1.rs",
            "use ucc_hardware::traits::RealClock;\npub fn f() { let _ = RealClock::monotonic_now(); }\n",
        ),
        (
            "real_clock_ufcs_now",
            "crates/uccd/src/w2.rs",
            "use ucc_hardware::traits::{Clock, RealClock};\npub fn f() { let _ = RealClock::now(&RealClock); }\n",
        ),
        (
            "angle_real_clock_ufcs_now",
            "crates/uccd/src/w3.rs",
            "use ucc_hardware::traits::{Clock, RealClock};\npub fn f() { let _ = <RealClock>::now(&RealClock); }\n",
        ),
        (
            "default_dot_now",
            "crates/uccd/src/w4.rs",
            "use ucc_hardware::traits::{Clock, RealClock};\npub fn f() { let _ = RealClock::default().now(); }\n",
        ),
        (
            "braced_dot_now",
            "crates/uccd/src/w5.rs",
            "use ucc_hardware::traits::{Clock, RealClock};\npub fn f() { let _ = RealClock {}.now(); }\n",
        ),
        (
            "raw_lhs_binding",
            "crates/uccd/src/w6.rs",
            "use ucc_hardware::traits::{Clock, RealClock};\npub fn f() { let r#clk = RealClock; let _ = r#clk.now(); }\n",
        ),
        (
            "raw_rhs_binding",
            "crates/uccd/src/w7.rs",
            "use ucc_hardware::traits::{Clock, RealClock};\npub fn f() { let c = r#RealClock; let _ = c.now(); }\n",
        ),
        (
            "ref_pattern_binding",
            "crates/uccd/src/w8.rs",
            "use ucc_hardware::traits::{Clock, RealClock};\npub fn f() { let ref c = RealClock; let _ = Clock::now(c); }\n",
        ),
        (
            "braced_local_binding",
            "crates/uccd/src/w9.rs",
            "use ucc_hardware::traits::{Clock, RealClock};\npub fn f() { let c = RealClock {}; let _ = c.now(); }\n",
        ),
        (
            "default_local_binding",
            "crates/uccd/src/w10.rs",
            "use ucc_hardware::traits::{Clock, RealClock};\npub fn f() { let c = RealClock::default(); let _ = c.now(); }\n",
        ),
    ];
    for (label, rel_path, src) in bad_cases {
        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path();
        seed_all_clock_targets_clean(root);
        write_file(root, rel_path, src);
        let rep = check_clock_hygiene(root);
        assert!(
            rep.error.is_none(),
            "case `{label}` must not error: {:?}",
            rep.error
        );
        assert!(
            !rep.passed && !rep.violations.is_empty(),
            "case `{label}` must be rejected by CLOCK_HYGIENE, got {rep:?}"
        );
    }

    // R2-P2-1: OS-boundary entrypoint (`crates/uccd/src/main.rs`) must allow Clock::now(&RealClock)
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    seed_all_clock_targets_clean(root);
    write_file(
        root,
        "crates/uccd/src/main.rs",
        "use ucc_hardware::traits::{Clock, RealClock};\npub fn main() { let _ = Clock::now(&RealClock); }\n",
    );
    let rep = check_clock_hygiene(root);
    assert!(
        rep.passed && rep.error.is_none() && rep.violations.is_empty(),
        "OS-boundary entrypoint must permit Clock::now(&RealClock), got {rep:?}"
    );
}

#[test]
fn r2_round22_clock_hygiene_rejects_fn_items_const_static_and_qualified_default() {
    let cases = [
        (
            "fn_item_monotonic",
            "pub fn f() { let g = RealClock::monotonic_now; let _ = g(); }",
        ),
        (
            "paren_monotonic",
            "pub fn f() { let _ = (RealClock::monotonic_now)(); }",
        ),
        (
            "fn_item_now",
            "pub fn f() { let g = RealClock::now; let _ = g(&RealClock); }",
        ),
        (
            "paren_now",
            "pub fn f() { let _ = (RealClock::now)(&RealClock); }",
        ),
        (
            "combinator_now",
            "pub fn f() { let _ = Some(&RealClock).map(RealClock::now); }",
        ),
        (
            "ufcs_fn_item",
            "pub fn f() { let g = <RealClock as Clock>::now; let _ = g(&RealClock); }",
        ),
        (
            "ufcs_combinator",
            "pub fn f() { let _ = Some(&RealClock).map(<RealClock as Clock>::now); }",
        ),
        (
            "const_binding",
            "const CLK: RealClock = RealClock; pub fn f() { let _ = CLK.now(); }",
        ),
        (
            "static_binding",
            "static CLK: RealClock = RealClock; pub fn f() { let _ = Clock::now(&CLK); }",
        ),
        (
            "const_ref_binding",
            "const R: &RealClock = &RealClock; pub fn f() { let _ = Clock::now(R); }",
        ),
        (
            "qual_default_direct",
            "pub fn f() { let _ = <RealClock as Default>::default().now(); }",
        ),
        (
            "qual_default_let",
            "pub fn f() { let c = <RealClock>::default(); let _ = c.now(); }",
        ),
        (
            "qual_as_default_let",
            "pub fn f() { let c = <RealClock as Default>::default(); let _ = c.now(); }",
        ),
        (
            "typed_default_let",
            "pub fn f() { let c: RealClock = Default::default(); let _ = c.now(); }",
        ),
    ];
    for (name, body) in cases {
        let dir = TempDir::new().unwrap();
        seed_all_clock_targets_clean(dir.path());
        write_file(
            dir.path(),
            "crates/uccd/src/worker.rs",
            &format!("use ucc_hardware::traits::{{Clock, RealClock}};\n{body}\n"),
        );
        let report = check_clock_hygiene(dir.path());
        assert!(
            report.error.is_none(),
            "unexpected error for case {name}: {:?}",
            report.error
        );
        assert!(
            !report.violations.is_empty(),
            "expected CLOCK_HYGIENE violation for case {name}: {body}"
        );
    }
}

#[test]
fn r2_round23_clock_hygiene_handles_multiline_as_parens_typed_exprs_and_fn_params() {
    let cases = [
        (
            "multiline_as_default_let",
            "pub fn f() { let c = <RealClock as\nDefault>::default(); let _ = c.now(); }",
        ),
        (
            "tab_as_default_let",
            "pub fn f() { let c = <RealClock\tas\tDefault>::default(); let _ = c.now(); }",
        ),
        (
            "paren_self_ty_default_let",
            "pub fn f() { let c = <(RealClock) as Default>::default(); let _ = c.now(); }",
        ),
        (
            "paren_ufcs_clock_now",
            "pub fn f(c: &RealClock) { let _ = <(RealClock) as Clock>::now(c); }",
        ),
        (
            "paren_type_ann_let",
            "pub fn f() { let c: (RealClock) = Default::default(); let _ = c.now(); }",
        ),
        (
            "typed_aliased_default_let",
            "pub fn f() { let c: RealClock = D::default(); let _ = c.now(); }",
        ),
        (
            "typed_block_expr_let",
            "pub fn f() { let c: RealClock = { RealClock }; let _ = c.now(); }",
        ),
        (
            "fn_param_value",
            "pub fn f(c: RealClock) { let _ = c.now(); }",
        ),
        (
            "fn_param_ref",
            "pub fn f(c: &RealClock) { let _ = c.now(); }",
        ),
        (
            "closure_param_typed",
            "pub fn f() { let g = |c: RealClock| c.now(); let _ = g; }",
        ),
    ];
    for (name, body) in cases {
        let dir = TempDir::new().unwrap();
        seed_all_clock_targets_clean(dir.path());
        write_file(
            dir.path(),
            "crates/uccd/src/worker.rs",
            &format!("use ucc_hardware::traits::{{Clock, RealClock}};\n{body}\n"),
        );
        let report = check_clock_hygiene(dir.path());
        assert!(
            report.error.is_none(),
            "unexpected error for case {name}: {:?}",
            report.error
        );
        assert!(
            !report.violations.is_empty(),
            "expected CLOCK_HYGIENE violation for case {name}: {body}"
        );
    }
}

#[test]
fn r2_round23_workspace_glob_char_class_and_container_dir_exclude() {
    let dir = TempDir::new().unwrap();
    // Workspace with member char-class glob `crates/pkg-[12]` and container-dir exclude `crates/exp-*`
    // where `crates/exp-a` has no Cargo.toml, only `crates/exp-a/nested/Cargo.toml`.
    write_file(
        dir.path(),
        "Cargo.toml",
        r#"[workspace]
members = ["crates/pkg-[12]", "crates/exp-*/nested"]
exclude = ["crates/exp-*"]
"#,
    );
    write_file(
        dir.path(),
        "crates/pkg-1/Cargo.toml",
        "[package]\nname = \"pkg-1\"\n",
    );
    write_file(
        dir.path(),
        "crates/pkg-2/Cargo.toml",
        "[package]\nname = \"pkg-2\"\n",
    );
    write_file(
        dir.path(),
        "crates/pkg-3/Cargo.toml",
        "[package]\nname = \"pkg-3\"\n",
    );
    write_file(
        dir.path(),
        "crates/exp-a/nested/Cargo.toml",
        "[package]\nname = \"exp-nested\"\n",
    );
    let report = run_baseline_check(dir.path());
    assert_eq!(
        report.workspace_crates, 2,
        "expected pkg-1 and pkg-2 only (pkg-3 excluded by [12], exp-a/nested excluded by container glob exp-*); errors: {:?}",
        report.errors
    );
}

#[test]
fn r2_round24_clock_hygiene_handles_clock_now_fn_items_blocks_and_cross_file_const() {
    let single_file_cases = [
        (
            "paren_clock_now_call",
            "pub fn f() { let _ = (Clock::now)(&RealClock); }",
        ),
        (
            "combinator_clock_now",
            "pub fn f() { let _ = Some(&RealClock).map(Clock::now); }",
        ),
        (
            "fn_item_clock_now",
            "pub fn f() { let g = Clock::now; let _ = g(&RealClock); }",
        ),
        (
            "block_arg_clock_now",
            "pub fn f() { let _ = Clock::now({ &RealClock }); }",
        ),
        (
            "wrapped_arg_clock_now",
            "pub fn f() { let _ = Clock::now(std::convert::identity(&RealClock)); }",
        ),
        (
            "untyped_block_let",
            "pub fn f() { let c = { RealClock }; let _ = c.now(); }",
        ),
        (
            "untyped_block_ref_let",
            "pub fn f() { let r = { &RealClock }; let _ = Clock::now(r); }",
        ),
    ];
    for (name, body) in single_file_cases {
        let dir = TempDir::new().unwrap();
        seed_all_clock_targets_clean(dir.path());
        write_file(
            dir.path(),
            "crates/uccd/src/worker.rs",
            &format!("use ucc_hardware::traits::{{Clock, RealClock}};\n{body}\n"),
        );
        let report = check_clock_hygiene(dir.path());
        assert!(
            report.error.is_none(),
            "unexpected error for case {name}: {:?}",
            report.error
        );
        assert!(
            !report.passed && !report.violations.is_empty(),
            "expected CLOCK_HYGIENE violation for case {name}: {body}"
        );
    }

    let dir = TempDir::new().unwrap();
    seed_all_clock_targets_clean(dir.path());
    write_file(
        dir.path(),
        "crates/uccd/src/main.rs",
        "use ucc_hardware::traits::RealClock;\npub const SYS_CLOCK: RealClock = RealClock;\n",
    );
    write_file(
        dir.path(),
        "crates/uccd/src/worker.rs",
        "use ucc_hardware::traits::Clock;\npub fn f() { let _ = crate::SYS_CLOCK.now(); }\n",
    );
    let report = check_clock_hygiene(dir.path());
    assert!(
        report.error.is_none(),
        "unexpected error: {:?}",
        report.error
    );
    assert!(
        !report.passed && !report.violations.is_empty(),
        "expected CLOCK_HYGIENE violation for cross-file const SYS_CLOCK"
    );
}

#[test]
fn r2_round25_clock_hygiene_propagation_false_positive_and_wrappers() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    seed_all_clock_targets_clean(root);

    // Entrypoint defines pub const SYS_CLOCK and private const PRIV_CLK.
    write_file(
        root,
        "crates/uccd/src/main.rs",
        "pub const SYS_CLOCK: RealClock = RealClock;\nconst PRIV_CLK: RealClock = RealClock;\n",
    );

    // Non-entrypoint bypass attempts: cross-file const re-binding, typed param re-binding,
    // forward const declaration, .clone(), tuple destructuring, trait-object cast, array index, branch.
    write_file(
        root,
        "crates/uccd/src/worker.rs",
        r#"
pub fn tick_rebind() {
    let c = crate::SYS_CLOCK;
    let _ = c.now();
}
pub fn tick_rebind_ref() {
    let r = &crate::SYS_CLOCK;
    let _ = Clock::now(r);
}
pub fn tick_param_rebind(c: &RealClock) {
    let d = c;
    let _ = d.now();
}
pub fn tick_forward_const() {
    let c = LOCAL_CLK;
    let _ = c.now();
}
const LOCAL_CLK: RealClock = RealClock;
pub fn tick_clone() {
    let _ = RealClock.clone().now();
    let c = RealClock.clone();
    let _ = c.now();
}
pub fn tick_tuple() {
    let (c,) = (RealClock,);
    let _ = c.now();
}
pub fn tick_cast_and_index() {
    let _ = (&RealClock as &dyn Clock).now();
    let _ = [RealClock][0].now();
}
pub fn tick_branch(flag: bool) {
    let c = if flag { RealClock } else { RealClock };
    let _ = c.now();
}
"#,
    );

    // Deterministic-core crate referencing cross-file pub const SYS_CLOCK must be flagged.
    write_file(
        root,
        "crates/ucc-core/src/bad_const.rs",
        "pub fn bad() { let c = ucc_hardware::SYS_CLOCK; let _ = c.now(); }\n",
    );

    // Negative control: generic Clock::now function item in a file that mentions RealClock
    // only in doc comments / #[cfg(test)] (and has substring PRIV_CLK_HZ) must NOT trigger FP.
    write_file(
        root,
        "crates/ucc-core/src/clean_generic.rs",
        r#"
/// Callers pass RealClock in production.
pub const PRIV_CLK_HZ: u64 = 1000;
pub fn sample<C: Clock>(c: Option<&C>) -> Option<Instant> {
    c.map(Clock::now)
}
#[cfg(test)]
mod tests {
    fn helper() { let _ = RealClock; }
}
"#,
    );

    let rep = check_clock_hygiene(root);
    assert!(
        rep.error.is_none(),
        "unexpected CLOCK_HYGIENE error: {:?}",
        rep.error
    );
    assert!(!rep.passed);
    let files: Vec<&str> = rep.violations.iter().map(|v| v.file.as_str()).collect();
    assert!(
        files.contains(&"crates/ucc-core/src/bad_const.rs"),
        "expected deterministic-core cross-file const violation: {rep:?}"
    );
    assert!(
        !files.contains(&"crates/ucc-core/src/clean_generic.rs"),
        "unexpected false positive on clean generic Clock::now: {rep:?}"
    );
    let worker_lines: std::collections::BTreeSet<usize> = rep
        .violations
        .iter()
        .filter(|v| v.file == "crates/uccd/src/worker.rs")
        .map(|v| v.line)
        .collect();
    assert_eq!(
        worker_lines.len(),
        10,
        "expected exact 10 distinct violation lines in worker.rs, got {worker_lines:?}: {rep:?}"
    );
}

#[test]
fn r2_round26_clock_hygiene_bypasses_and_false_positives() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    seed_all_clock_targets_clean(root);

    // R2-P1-1: 2-hop cross-file pub const -> pub static chain
    write_file(
        root,
        "crates/ucc-hardware/src/a.rs",
        "use crate::traits::RealClock;\npub const CLK_A: RealClock = RealClock;\n",
    );
    write_file(
        root,
        "crates/ucc-hardware/src/b.rs",
        "use crate::traits::Clock;\npub static CLK_B: &dyn Clock = &crate::a::CLK_A;\n",
    );
    write_file(
        root,
        "crates/ucc-hardware/src/c.rs",
        "pub fn bypass_chain() { let _ = crate::b::CLK_B.now(); }\n",
    );

    // R2-P1-2: cast, index, array pat, ref pat bindings
    write_file(
        root,
        "crates/uccd/src/bindings_bypass.rs",
        r#"
use ucc_hardware::traits::{Clock, RealClock};
pub fn bypass_cast() { let c = &RealClock as &dyn Clock; let _ = c.now(); }
pub fn bypass_index() { let c = [RealClock][0]; let _ = c.now(); }
pub fn bypass_array_pat() { let [c] = [RealClock]; let _ = c.now(); }
pub fn bypass_ref_pat() { let &c = &RealClock; let _ = c.now(); }
"#,
    );

    // R2-P1-3: qualified associated-type projection alias
    write_file(
        root,
        "crates/uccd/src/proj_alias.rs",
        r#"
trait IdTrait { type Out; }
impl<T> IdTrait for T { type Out = T; }
type Sneaky = <std::time::Instant as IdTrait>::Out;
pub fn bypass_proj() -> std::time::Instant { Sneaky::now() }
"#,
    );

    // R2-P2-1, R2-P2-2, R2-P2-3: clean code that must NOT trigger false positives
    write_file(
        root,
        "crates/uccd/src/clean_fp.rs",
        r#"
use ucc_hardware::traits::{Clock, RealClock};
struct MockClock<T>(std::marker::PhantomData<T>);
impl<T> MockClock<T> { pub fn now() -> u64 { 0 } }
pub fn ok_generic_instant() -> u64 { MockClock::<std::time::Instant>::now() }
pub fn make_clock() -> RealClock { let clock = RealClock; clock }
pub fn tick(clock: &dyn Clock) -> std::time::Instant { clock.now() }
pub fn sample<C: Clock>(c: Option<&C>) -> Option<std::time::Instant> { c.map(Clock::now) }
"#,
    );

    let rep = check_clock_hygiene(root);
    assert!(rep.error.is_none(), "unexpected error: {:?}", rep.error);
    assert!(!rep.passed);

    let by_file = |f: &str| rep.violations.iter().filter(|v| v.file == f).count();
    assert_eq!(
        by_file("crates/ucc-hardware/src/c.rs"),
        1,
        "R2-P1-1 2-hop const/static chain must be caught"
    );
    assert_eq!(
        by_file("crates/uccd/src/bindings_bypass.rs"),
        4,
        "R2-P1-2 cast/index/array/ref bindings must all be caught: {:?}",
        rep.violations
    );
    assert_eq!(
        by_file("crates/uccd/src/proj_alias.rs"),
        1,
        "R2-P1-3 associated-type projection alias must be caught"
    );
    assert_eq!(
        by_file("crates/uccd/src/clean_fp.rs"),
        0,
        "R2-P2-1..3 must not false-positive: {:?}",
        rep.violations
    );

    // R2-P3-1: Unicode identifier adjacent to 0o400000 must not false-positive
    write_file(
        root,
        "crates/uccd/src/unicode_ident.rs",
        "pub fn ok() -> u64 { let café0o400000 = 1; café0o400000 }\n",
    );
    let oct_rep = check_no_hardcoded_o_nofollow_octal(root);
    assert!(
        oct_rep.error.is_none(),
        "unexpected octal error: {:?}",
        oct_rep.error
    );
    assert!(
        oct_rep.passed,
        "Unicode ident café0o400000 must not false-positive: {:?}",
        oct_rep.violations
    );
}

#[test]
fn r2_round27_clock_hygiene_bypasses_and_false_positives() {
    // 1. R2-P1-1: transparent generic alias without default arg
    {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        seed_all_clock_targets_clean(root);
        write_file(
            root,
            "crates/ucc-core/src/lib.rs",
            r#"
type Id<T> = T;
pub fn bypass_turbofish() -> std::time::Instant { Id::<std::time::Instant>::now() }
pub fn bypass_qualified() -> std::time::Instant { <Id<std::time::Instant>>::now() }
"#,
        );
        let rep = check_clock_hygiene(root);
        assert!(rep.error.is_none());
        assert!(
            !rep.passed,
            "expected transparent generic Instant bypasses to fail"
        );
        assert_eq!(rep.violations.len(), 2, "got {:?}", rep.violations);
        assert!(
            rep.violations
                .iter()
                .any(|v| v.snippet.contains("Id::<std::time::Instant>::now()")),
            "missing Id turbofish violation: {:?}",
            rep.violations
        );
        assert!(
            rep.violations
                .iter()
                .any(|v| v.snippet.contains("<Id<std::time::Instant>>::now()")),
            "missing qualified <Id<...>>::now() violation: {:?}",
            rep.violations
        );
    }

    // 2. R2-P1-2: private module-level const RealClock passed to bare Clock::now
    {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        seed_all_clock_targets_clean(root);
        write_file(
            root,
            "crates/uccd/src/lib.rs",
            r#"
use ucc_hardware::traits::{Clock, RealClock};
const LOCAL_CLK: RealClock = RealClock;
pub fn bypass() { let _ = (Clock::now)(&LOCAL_CLK); }
"#,
        );
        let rep = check_clock_hygiene(root);
        assert!(rep.error.is_none());
        assert!(
            !rep.passed,
            "expected private const LOCAL_CLK Clock::now bypass to fail"
        );
        assert_eq!(rep.violations.len(), 1, "got {:?}", rep.violations);
        assert!(
            rep.violations[0]
                .snippet
                .contains("(Clock::now)(&LOCAL_CLK)"),
            "unexpected violation snippet: {:?}",
            rep.violations
        );
    }

    // 3. R2-P1-3: array repeat syntax `[RealClock; 1][0]`, `let [c] = [RealClock; 1]`, `[RealClock; 1][0].now()`
    {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        seed_all_clock_targets_clean(root);
        write_file(
            root,
            "crates/uccd/src/lib.rs",
            r#"
use ucc_hardware::traits::{Clock, RealClock};
pub fn bypass_repeat_index() { let c = [RealClock; 1][0]; let _ = c.now(); }
pub fn bypass_repeat_pat() { let [c] = [RealClock; 1]; let _ = c.now(); }
pub fn bypass_direct_repeat() { let _ = [RealClock; 1][0].now(); }
"#,
        );
        let rep = check_clock_hygiene(root);
        assert!(rep.error.is_none());
        assert!(
            !rep.passed,
            "expected repeat array RealClock bypasses to fail"
        );
        assert_eq!(rep.violations.len(), 3, "got {:?}", rep.violations);
        for expected in [
            "bypass_repeat_index",
            "bypass_repeat_pat",
            "bypass_direct_repeat",
        ] {
            assert!(
                rep.violations.iter().any(|v| v.snippet.contains(expected)),
                "missing `{expected}` violation: {:?}",
                rep.violations
            );
        }
    }

    // 4. R2-P1-4: multiline `<SelfTy \n as Trait>::Assoc`
    {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        seed_all_clock_targets_clean(root);
        write_file(
            root,
            "crates/ucc-core/src/lib.rs",
            r#"
trait IdTrait { type Out; }
impl<T> IdTrait for T { type Out = T; }
type Sneaky = <std::time::Instant
    as IdTrait>::Out;
pub fn bypass() -> std::time::Instant { Sneaky::now() }
"#,
        );
        let rep = check_clock_hygiene(root);
        assert!(rep.error.is_none());
        assert!(
            !rep.passed,
            "expected multiline as-projection Instant bypass to fail"
        );
        assert_eq!(rep.violations.len(), 1, "got {:?}", rep.violations);
        assert!(
            rep.violations[0].snippet.contains("Sneaky::now()"),
            "unexpected violation snippet: {:?}",
            rep.violations
        );
    }

    // 5. R2-P1-5: generic fn bound containing `->` before RealClock param
    {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        seed_all_clock_targets_clean(root);
        write_file(
            root,
            "crates/uccd/src/lib.rs",
            r#"
use ucc_hardware::traits::{Clock, RealClock};
pub fn bypass<F: Fn() -> ()>(_cb: F, c: RealClock) { let _ = c.now(); }
"#,
        );
        let rep = check_clock_hygiene(root);
        assert!(rep.error.is_none());
        assert!(
            !rep.passed,
            "expected Fn() -> () generic bound RealClock param bypass to fail"
        );
        assert_eq!(rep.violations.len(), 1, "got {:?}", rep.violations);
        assert!(
            rep.violations[0].snippet.contains("c.now()"),
            "unexpected violation snippet: {:?}",
            rep.violations
        );
    }

    // 6. R2-P1-6: `&` destructuring in tuple pattern and fn param
    {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        seed_all_clock_targets_clean(root);
        write_file(
            root,
            "crates/uccd/src/lib.rs",
            r#"
use ucc_hardware::traits::{Clock, RealClock};
pub fn bypass_tuple() { let (&c,) = (&RealClock,); let _ = c.now(); }
pub fn bypass_param(&c: &RealClock) { let _ = c.now(); }
"#,
        );
        let rep = check_clock_hygiene(root);
        assert!(rep.error.is_none());
        assert!(
            !rep.passed,
            "expected &c tuple/param RealClock bypasses to fail"
        );
        assert_eq!(rep.violations.len(), 2, "got {:?}", rep.violations);
        for expected in ["bypass_tuple", "bypass_param"] {
            assert!(
                rep.violations.iter().any(|v| v.snippet.contains(expected)),
                "missing `{expected}` violation: {:?}",
                rep.violations
            );
        }
    }

    // 7. R2-P2-1, R2-P2-2, R2-P2-3: false positives must stay clean
    {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        seed_all_clock_targets_clean(root);
        write_file(
            root,
            "crates/uccd/src/lib.rs",
            r#"
use ucc_hardware::traits::{Clock, RealClock};
struct MockClock<T, U>(std::marker::PhantomData<(T, U)>);
impl<T, U> MockClock<T, U> { pub fn now() -> u64 { 0 } }
pub fn ok_generic() -> u64 { MockClock::<std::time::Instant, u32>::now() }
pub fn make_clock() -> RealClock { let clock = RealClock; clock }
pub fn tick_trait(clock: &dyn Clock) -> std::time::Instant { Clock::now(clock) }
pub fn make_arr() -> [u8; { 1 }] { let c2 = RealClock; let _ = c2; [0] }
pub fn tick_arr(c2: &dyn Clock) -> std::time::Instant { c2.now() }
"#,
        );
        let rep = check_clock_hygiene(root);
        assert!(
            rep.error.is_none() && rep.passed,
            "expected no false positives on clean sibling/generic/array-return functions: {rep:?}"
        );
    }
}

#[test]
fn r2_round28_clock_hygiene_bypasses_and_false_positives() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    seed_all_clock_targets_clean(root);

    // R2-P1-1: qualified angle after expression-prefix keyword (`return <std::time::Instant>::now()`)
    write_file(
        root,
        "crates/uccd/src/kw_qual.rs",
        "pub fn bypass_return_qual() -> std::time::Instant { return <std::time::Instant>::now(); }
",
    );

    // R2-P1-2: transparent generic with lifetime argument (`Id::<'static, std::time::Instant>::now()`)
    write_file(
        root,
        "crates/uccd/src/lt_transparent.rs",
        r#"
type Id<'a, T> = T;
pub fn bypass_lt_transparent() -> std::time::Instant {
    Id::<'static, std::time::Instant>::now()
}
"#,
    );

    // R2-P1-3: qualified path with raw identifier segment (`<std::r#time::Instant>::now()`)
    write_file(
        root,
        "crates/uccd/src/raw_seg.rs",
        "pub fn bypass_raw_seg() -> std::time::Instant { <std::r#time::Instant>::now() }
",
    );

    // R2-P1-4: fn pointer type parameter `_f: fn () -> ()` must not truncate outer fn span
    write_file(
        root,
        "crates/uccd/src/fn_ptr_param.rs",
        r#"
use ucc_hardware::traits::{Clock, RealClock};
pub fn bypass_fn_ptr(c: RealClock, _f: fn () -> ()) -> std::time::Instant {
    c.now()
}
"#,
    );

    // R2-P1-5: `use ... as ...` alias of global pub const RealClock
    write_file(
        root,
        "crates/ucc-hardware/src/const_def.rs",
        "use crate::traits::RealClock;
pub const PROD_CLK: RealClock = RealClock;
",
    );
    write_file(
        root,
        "crates/uccd/src/const_alias_use.rs",
        r#"
use ucc_hardware::const_def::PROD_CLK as MY_CLK;
use ucc_hardware::traits::Clock;
pub fn bypass_const_alias() -> std::time::Instant {
    MY_CLK.now()
}
"#,
    );

    // R2-P1-6: `match RealClock { c => c.now() }` and `if let c = RealClock { c.now() }`
    write_file(
        root,
        "crates/uccd/src/match_if_let.rs",
        r#"
use ucc_hardware::traits::{Clock, RealClock};
pub fn bypass_match() -> std::time::Instant {
    match RealClock {
        c => c.now(),
    }
}
pub fn bypass_if_let() -> std::time::Instant {
    if let c = RealClock {
        return c.now();
    }
    unreachable!()
}
"#,
    );

    // R2-P2-1: `let` inside const initializer block + `<` inside array length const block must not cause FP
    write_file(
        root,
        "crates/uccd/src/clean_r28_fp.rs",
        r#"
use ucc_hardware::traits::{Clock, RealClock};
const _INIT: () = {
    let clock = RealClock;
    let _ = clock;
};
pub fn with_const_expr(_a: [u8; { if 1 < 2 { 1 } else { 2 } }], clock: &dyn Clock) -> std::time::Instant {
    clock.now()
}
pub fn tick(clock: &dyn Clock) -> std::time::Instant {
    clock.now()
}
"#,
    );

    let rep = check_clock_hygiene(root);
    assert!(rep.error.is_none(), "unexpected error: {:?}", rep.error);
    assert!(!rep.passed);

    for expected_file in [
        "crates/uccd/src/kw_qual.rs",
        "crates/uccd/src/lt_transparent.rs",
        "crates/uccd/src/raw_seg.rs",
        "crates/uccd/src/fn_ptr_param.rs",
        "crates/uccd/src/const_alias_use.rs",
    ] {
        assert!(
            rep.violations.iter().any(|v| v.file == expected_file),
            "expected bypass violation in {expected_file}, got: {:?}",
            rep.violations
        );
    }
    let match_if_let_lines: std::collections::BTreeSet<usize> = rep
        .violations
        .iter()
        .filter(|v| v.file == "crates/uccd/src/match_if_let.rs")
        .map(|v| v.line)
        .collect();
    assert_eq!(
        match_if_let_lines.len(),
        2,
        "expected exact 2 distinct violation lines (match and if-let) in match_if_let.rs, got {match_if_let_lines:?}: {:?}",
        rep.violations
    );
    assert!(
        !rep.violations
            .iter()
            .any(|v| v.file == "crates/uccd/src/clean_r28_fp.rs"),
        "unexpected false positive in clean_r28_fp.rs: {:?}",
        rep.violations
    );
}
