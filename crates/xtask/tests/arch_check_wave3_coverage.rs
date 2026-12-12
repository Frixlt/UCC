// SPDX-License-Identifier: GPL-3.0-or-later

//! Wave 3 deterministic integration tests targeting remaining uncovered branches
//! in `crates/xtask/src/arch_check.rs`. All filesystem tests operate strictly
//! inside `tempfile::TempDir` with zero mutation of the real repository.

use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use xtask::arch_check::{
    check_clock_hygiene, check_kernel_validation_bounds, check_no_hardcoded_o_nofollow_octal,
    check_no_sim_deps_in_prod_lock, check_safety_contract_citations,
    check_safety_contract_isolation, check_safety_contract_manifest_content,
    load_workspace_inventory, run_baseline_check, run_phase2_check, run_semantic_clippy_check,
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

#[cfg(unix)]
fn make_symlink(target: &Path, link: &Path) {
    if let Some(parent) = link.parent() {
        fs::create_dir_all(parent).expect("create symlink parent");
    }
    std::os::unix::fs::symlink(target, link).expect("create symlink");
}

#[cfg(unix)]
struct ChmodGuard {
    path: PathBuf,
    orig_mode: u32,
}

#[cfg(unix)]
impl ChmodGuard {
    fn set(path: &Path, mode: u32) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let orig_mode = fs::metadata(path)
            .expect("read original metadata")
            .permissions()
            .mode();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("set permissions");
        Self {
            path: path.to_path_buf(),
            orig_mode,
        }
    }
}

#[cfg(unix)]
impl Drop for ChmodGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.orig_mode));
    }
}

#[cfg(unix)]
fn is_root() -> bool {
    xtask::maintenance::current_euid_is_root()
}

#[cfg(unix)]
fn env_is_truthy(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .map(|v| {
            let trimmed = v.trim();
            !trimmed.is_empty()
                && !trimmed.eq_ignore_ascii_case("0")
                && !trimmed.eq_ignore_ascii_case("false")
        })
        .unwrap_or(false)
}

#[cfg(unix)]
fn require_non_root_or_skip(context: &str) -> bool {
    if is_root() {
        if env_is_truthy("CI") || env_is_truthy("UCC_REQUIRE_NON_ROOT_TESTS") {
            panic!(
                "{context}: non-root permission tests are required in CI / UCC_REQUIRE_NON_ROOT_TESTS=1"
            );
        }
        eprintln!("skipping {context}: running as root (DAC 0o000 bypass)");
        false
    } else {
        true
    }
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
// 1. Semantic clippy & ancestor symlink validation edge cases
// ============================================================================

#[test]
fn semantic_clippy_and_ancestor_validation_edge_cases() {
    let tmp = TempDir::new().expect("tempdir");
    let root_buf = tmp.path().canonicalize().expect("canonicalize tempdir");
    let root = root_buf.as_path();

    write_file(
        root,
        "good/Cargo.toml",
        "[package]\nname = \"mini_w3\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(root, "good/src/lib.rs", "pub fn ping() -> u8 { 1 }\n");
    write_file(root, "conf/clippy.toml", "disallowed-methods = []\n");

    // Path with explicit CurDir (`.`) component is accepted by ancestor walk.
    let curdir_manifest = PathBuf::from(format!("{}/good/./Cargo.toml", root.display()));
    let inv = load_workspace_inventory(&curdir_manifest).expect("curdir manifest succeeds");
    assert_eq!(inv.packages.len(), 1);
    assert_eq!(inv.packages[0].name, "mini_w3");

    // Nested missing path under non-existent directory hits `saw_not_found` continuation.
    let deep_missing = root.join("no_a").join("no_b").join("Cargo.toml");
    let err = load_workspace_inventory(&deep_missing).unwrap_err();
    assert!(err.contains("does not exist"), "unexpected err: {err}");

    #[cfg(unix)]
    {
        let manifest = root.join("good/Cargo.toml");
        let conf = root.join("conf");

        // Symlinked target_dir is rejected.
        let real_target = root.join("real_target");
        fs::create_dir_all(&real_target).expect("mkdir real_target");
        let link_target = root.join("link_target");
        make_symlink(&real_target, &link_target);
        let err = run_semantic_clippy_check(&manifest, &conf, &[], &link_target).unwrap_err();
        assert!(
            err.contains("target_dir symlink is forbidden"),
            "unexpected err: {err}"
        );

        // Unreadable parent directory triggers `symlink_metadata failed` for target_dir.
        if require_non_root_or_skip("wave3 semantic_clippy locked_parent") {
            let locked_dir = root.join("locked_parent");
            fs::create_dir_all(&locked_dir).expect("mkdir locked_parent");
            let _guard = ChmodGuard::set(&locked_dir, 0o000);
            let err = run_semantic_clippy_check(&manifest, &conf, &[], &locked_dir.join("sub"))
                .unwrap_err();
            assert!(
                err.contains("symlink_metadata failed"),
                "unexpected err: {err}"
            );
        }
    }
}

// ============================================================================
// 2. Hardcoded O_NOFOLLOW octal edge cases & filesystem errors
// ============================================================================

#[test]
fn hardcoded_o_nofollow_octal_non_matching_and_fs_errors() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();

    // Non-matching octal literals: different value, overflow, and invalid digits after 0o.
    write_file(
        root,
        "crates/demo/src/lib.rs",
        r#"
pub fn safe_octals() -> (u32, u64) {
    let a = 0o755u32;
    let b = 0o400_001u64;
    let c = 0o777777777777777777777777777777u64;
    let _ = 0o89;
    let _ = x0o400000;
    (a, b.wrapping_add(c))
}
"#,
    );
    let report = check_no_hardcoded_o_nofollow_octal(root);
    assert!(
        report.passed && report.violations.is_empty(),
        "non-matching octals should pass: {report:?}"
    );

    #[cfg(unix)]
    {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        // Symlinked subdirectory inside crates/demo/src triggers collect_prod_rs_files error.
        let outside = root.join("outside_dir");
        fs::create_dir_all(&outside).expect("mkdir outside");
        make_symlink(&outside, &root.join("crates/demo/src/bad_link"));
        let report = check_no_hardcoded_o_nofollow_octal(root);
        assert!(!report.passed);
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.contains("crates/demo/src")),
            "expected symlink violation: {:?}",
            report.violations
        );
        fs::remove_file(root.join("crates/demo/src/bad_link")).expect("remove bad_link");

        // Non-UTF-8 entry inside crates/ is reported as a violation.
        let non_utf8_name = OsString::from_vec(vec![b'b', b'a', b'd', 0xff]);
        let non_utf8_path = root.join("crates").join(non_utf8_name);
        fs::create_dir_all(&non_utf8_path).expect("mkdir non-utf8");
        let report = check_no_hardcoded_o_nofollow_octal(root);
        assert!(!report.passed);
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.contains("non-UTF-8 directory entry is forbidden")),
            "expected non-utf8 violation: {:?}",
            report.violations
        );
        fs::remove_dir_all(&non_utf8_path).expect("remove non-utf8");

        // Unreadable crates/ directory hits read_dir failure branch.
        if require_non_root_or_skip("wave3 no_hardcoded_o_nofollow crates read_dir") {
            let crates_dir = root.join("crates");
            let _guard = ChmodGuard::set(&crates_dir, 0o000);
            let report = check_no_hardcoded_o_nofollow_octal(root);
            assert!(!report.passed);
            assert!(
                report
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("crates: read_dir failed")),
                "expected read_dir error: {report:?}"
            );
        }
    }
}

// ============================================================================
// 3. Clock hygiene: filesystem errors & adapter elapsed() allow marker
// ============================================================================

#[test]
fn clock_hygiene_missing_targets_unreadable_dirs_and_adapter_elapsed_marker() {
    // Missing target directories trigger `target path missing`.
    let tmp_missing = TempDir::new().expect("tempdir");
    let report = check_clock_hygiene(tmp_missing.path());
    assert!(!report.passed);
    assert!(
        report
            .error
            .as_deref()
            .is_some_and(|e| e.contains("target path missing")),
        "expected missing target error: {report:?}"
    );

    // Adapter file using `.elapsed()` with CLOCK_HYGIENE_ALLOW_MARKER is permitted.
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    seed_all_clock_targets_clean(root);
    write_file(
        root,
        CLOCK_BOUNDARY_ADAPTER_REL,
        &format!(
            "use std::time::Instant;\npub fn adapter_elapsed(t: Instant) -> u64 {{\n    {CLOCK_HYGIENE_ALLOW_MARKER}\n    t.elapsed().as_secs()\n}}\n"
        ),
    );
    let report = check_clock_hygiene(root);
    assert!(
        report.passed && report.violations.is_empty(),
        "adapter elapsed with allow marker should pass: {report:?}"
    );

    #[cfg(unix)]
    {
        // Unreadable target directory triggers collect_prod_rs_files error.
        let target_dir = root.join(CLOCK_HYGIENE_TARGETS[0]);
        if require_non_root_or_skip("wave3 clock_hygiene target_dir") {
            let _guard = ChmodGuard::set(&target_dir, 0o000);
            let report = check_clock_hygiene(root);
            assert!(!report.passed);
            assert!(
                report
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("read_dir failed")),
                "expected read_dir error: {report:?}"
            );
        }

        // Unreadable parent directory triggers segment symlink_metadata error.
        let parent_dir = target_dir.parent().expect("target parent");
        if require_non_root_or_skip("wave3 clock_hygiene parent_dir") {
            let _guard = ChmodGuard::set(parent_dir, 0o000);
            let report = check_clock_hygiene(root);
            assert!(!report.passed);
            assert!(
                report
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("symlink_metadata failed")),
                "expected symlink_metadata error: {report:?}"
            );
        }
    }
}

// ============================================================================
// 4. Clock hygiene: generic alias chains, defaults, turbofish & depth cap
// ============================================================================

#[test]
fn clock_hygiene_generic_alias_chains_defaults_and_depth_limit() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    seed_all_clock_targets_clean(root);

    write_file(
        root,
        &format!("{}/generic_chains.rs", CLOCK_HYGIENE_TARGETS[0]),
        r#"
use std::time::Instant as r#RawClock;
use foo::{Bar as Baz, (invalid)};
use qux = something;
use unclosed }

// Complex generic parameter bounds & defaults with nested <>, (), [], {}
type Complex<T: Trait<Vec<[u8; { 1 + 1 }]>> = (std::time::Instant)> = T;
type Unclosed<T = Instant;
type EmptyRhs = ();
type BadTurbo = <Foo as Bar> Baz;
type NonIdentRhs = 123;
type WithTurbo = Id::<std::time::Instant>;

// Transparent generic aliases with default propagation and nested Applied targets
type Id<T> = T;
type IdWithDef<T = std::time::Instant> = T;
type IdAlias = Id;
type IdAliasWithDef = IdWithDef;

// Re-declaring same transparent alias to trigger default upgrade branch
type Upgrade<T> = T;
type Upgrade<T = std::time::Instant> = T;

// Nested Applied inside generic alias & default Applied
type Wrap<T> = Id<Id<T>>;
type Wrap2<T> = Wrap<Id<T>>;
type WrapDef<T = Id<std::time::Instant>> = Wrap<T>;
type MissingArg<T> = Id<>;
type NonIdentArg<T> = Id<123>;
type Concrete = Wrap2<std::time::Instant>;
type FromDef = WrapDef;

// Deep cyclic generic alias to exercise depth >= 16 cutoff
type Cyc<T> = Cyc<Cyc<T>>;
type CycDef<T = Cyc<std::time::Instant>> = Cyc<T>;
type UseCyc = Cyc<std::time::Instant>;

pub fn trigger_all() {
    let _ = r#RawClock::now();
    let _ = WithTurbo::now();
    let _ = Concrete::now();
    let _ = FromDef::now();
    let _ = Complex::now();
}
"#,
    );

    let report = check_clock_hygiene(root);
    assert!(!report.passed);
    assert!(
        report.error.is_none(),
        "unexpected error: {:?}",
        report.error
    );
    assert_eq!(
        report.violations.len(),
        5,
        "expected exact 5 violations from alias chains: {:?}",
        report.violations
    );
    for expected in [
        "r#RawClock::now()",
        "WithTurbo::now()",
        "Concrete::now()",
        "FromDef::now()",
        "Complex::now()",
    ] {
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.snippet.contains(expected)),
            "missing expected alias-chain violation `{expected}` in: {:?}",
            report.violations
        );
    }
}

// ============================================================================
// 5. Clock hygiene: impl headers, comments/literals, and turbofish calls
// ============================================================================

#[test]
fn clock_hygiene_impl_headers_and_turbofish_method_calls() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    seed_all_clock_targets_clean(root);

    write_file(
        root,
        &format!("{}/impl_and_turbo.rs", CLOCK_HYGIENE_TARGETS[0]),
        r#"
use std::time::Instant;

// impl header with line comment, nested block comment, escaped string, char literals,
// comparison/shift operators, and raw identifier.
impl<
    // line comment in impl header
    /* outer /* nested */ comment */
    const A: bool = (1 <= 2 && 2 >= 1 && (1 << 2) > 0 && (4 >> 1) > 0),
    const S: &str = "quoted \"string\"",
    const C1: char = '\n',
    const C2: char = 'x',
    const C3: char = 'é',
> Trait for r#Instant {
    fn f() {
        let _ = Self::now();
    }
}

// Malformed impl terminated by `;` before `{`
impl Orphan;

// Qualified turbofish with ->, (), [], {}, nested <> and unmatched delimiters
pub fn turbofish_cases(t: Instant) {
    let _ = Instant::<fn() -> [u8; { 1 }], Option<u8>>::now();
    let _ = Instant::<)>::now();
    let _ = Instant::<]>::now();
    let _ = Instant::<}>::now();
    let _ = t.elapsed::<fn() -> [u8; 1], Option<u8>>();
    let _ = t.elapsed::<)>();
    let _ = t.elapsed::<]>();
    let _ = t.elapsed::<{>();
}
"#,
    );

    let report = check_clock_hygiene(root);
    assert!(!report.passed);
    assert!(
        report.error.is_none(),
        "unexpected error: {:?}",
        report.error
    );
    assert!(
        report
            .violations
            .iter()
            .any(|v| v.snippet.contains("Self::now()")),
        "expected impl Self::now() violation: {:?}",
        report.violations
    );
    assert!(
        report.violations.iter().any(|v| v
            .snippet
            .contains("Instant::<fn() -> [u8; { 1 }], Option<u8>>::now()")),
        "expected turbofish Instant::now() violation: {:?}",
        report.violations
    );
    assert!(
        report.violations.iter().any(|v| v
            .snippet
            .contains("t.elapsed::<fn() -> [u8; 1], Option<u8>>()")),
        "expected turbofish elapsed() violation: {:?}",
        report.violations
    );
}

// ============================================================================
// 6. Clock hygiene: Rust preprocessor (closures, angles, attributes, cfg(test))
// ============================================================================

#[test]
fn clock_hygiene_preprocessor_closures_angles_and_attributes() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    seed_all_clock_targets_clean(root);

    // Leading pipe at byte 0 of file + nested attribute brackets before closure + index bitwise or
    write_file(
        root,
        &format!("{}/leading_pipe.rs", CLOCK_HYGIENE_TARGETS[0]),
        "|x: u32| x;\nfn f(a: [u32; 1]) -> u32 {\n    let _ = #[allow(dead_code, cfg(any([a])))] |y: u32| y;\n    a[0] | 1\n}\n",
    );

    // Preprocessor stress: backward nested block comments, closure pipe lookahead,
    // angle-bracket lookahead, attributes with comments & escapes, trailing cfg(test) in array.
    write_file(
        root,
        &format!("{}/preproc_stress.rs", CLOCK_HYGIENE_TARGETS[0]),
        concat!(
            "use std::time::Instant;\n",
            "pub fn preproc_cases(x: usize, y: usize) {\n",
            "    // Backward nested block comment before < and |\n",
            "    let _ = Vec /* outer /* inner */ */ ::<u8>::new();\n",
            "    let _ = x /* outer /* inner */ */ | y;\n",
            "    // Closure pipe params with line comment, nested block comment, escaped string\n",
            "    let _c1 = |a // line comment\n",
            "        /* outer /* nested */ */, b: &str| { let _ = \"a\\\"b\"; (a, b) };\n",
            "    // Non-closure pipes hitting ||, |=, <=, <<, unmatched ], >, and EOF-like\n",
            "    let _ = (x | y || false);\n",
            "    let mut z = 1usize; let _ = (x | z |= 1);\n",
            "    let _ = (x | y <= 2);\n",
            "    let _ = (x | y << 1);\n",
            "    let _ = [x | y];\n",
            "    let _ = (x | y > 0);\n",
            "    // Angle-bracket lookahead with comments, raw/byte/c strings, char, =>, &&, ||, <=, <<, ->, as\n",
            "    let _ = Foo<\n",
            "        // angle line comment\n",
            "        /* angle /* nested */ comment */\n",
            "        r#\"raw\"#, b\"byte\\\"str\", c\"c\\\"str\", 'a',\n",
            "        fn() -> u8,\n",
            "        { (1 <= 2) && (1 << 1 > 0) || false }\n",
            "    > /* after /* nested */ */ // after line\n",
            "        as usize;\n",
            "    let _ = Foo<u8> -> u8;\n",
            "    let _ = x < y => 1;\n",
            "    let _ = x < y && y > 0;\n",
            "    let _ = x < y || y > 0;\n",
            "    let _ = { x < y };\n",
            "    // Attributes with comments, escapes, vertical tab, and gap comments\n",
            "    #[ // attr line\n",
            "       /* attr /* nested */ */\n",
            "       doc = \"escaped \\\"quote\\\"\"\n",
            "    ]\n",
            "    let _v = 1;\n",
            "    # /* gap */ [cfg(test)]\n",
            "    /* nested /* comment */ before item */\n",
            "    fn only_test() { let _ = Instant::now(); }\n",
            "    // cfg(test) on trailing array element closed by `]`\n",
            "    let _arr = [1, #[cfg(test)] Instant::now()];\n",
            "    // Trigger one real prod violation so we verify preprocessing kept prod intact\n",
            "    let _ = Instant::now();\n",
            "}\n",
        ),
    );

    // Unterminated raw string & malformed char escape at EOF
    write_file(
        root,
        &format!("{}/unterminated.rs", CLOCK_HYGIENE_TARGETS[0]),
        "pub fn broken() { let _ = '\\x; let _ = r#\"unterminated",
    );

    let report = check_clock_hygiene(root);
    assert!(!report.passed);
    assert_eq!(
        report.violations.len(),
        1,
        "only the real prod Instant::now should be flagged: {:?}",
        report.violations
    );
}

// ============================================================================
// 7. Sim-deps prod lock & tools/Cargo.toml TOML/glob/symlink edge cases
// ============================================================================

#[test]
fn sim_deps_prod_lock_tools_manifest_toml_and_fs_edge_cases() {
    // Case A: tools/Cargo.toml with escaped member strings, trailing `*` glob,
    // inline workspace table with nested `{}` and escaped quotes, `[[bin]]` section,
    // and single-quoted `'name'` with escape in member Cargo.toml.
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    write_file(
        root,
        "Cargo.lock",
        "[[package]]\nname = \"ucc-core\"\nversion = \"0.1.0\"\n",
    );
    write_file(
        root,
        "tools/Cargo.toml",
        concat!(
            "[workspace]\n",
            "members = [\"tool-\\\"esc\\\"\\\\x\\t\", \"missing_dir/*\", \"pkg*\"]\n",
            "workspace = { extra = { k = \"v\\\"1\" }, members = [\"pkg_a\"] }\n",
        ),
    );
    write_file(
        root,
        "tools/pkg_a/Cargo.toml",
        concat!(
            "[[bin]]\n",
            "name = \"ignored_bin\"\n",
            "[package]\n",
            "'name' = \"tool\\talpha\"\n",
            "version = \"0.1.0\"\n",
        ),
    );
    let report = check_no_sim_deps_in_prod_lock(root);
    assert!(
        report.passed && report.error.is_none(),
        "valid tools workspace should pass: {report:?}"
    );

    // Case B: tools/Cargo.toml is a directory -> rejected fail-closed (R2-F1).
    let tmp_dir_manifest = TempDir::new().expect("tempdir");
    write_file(
        tmp_dir_manifest.path(),
        "Cargo.lock",
        "[[package]]\nname = \"ucc-core\"\nversion = \"0.1.0\"\n",
    );
    fs::create_dir_all(tmp_dir_manifest.path().join("tools/Cargo.toml"))
        .expect("mkdir tools/Cargo.toml");
    let report = check_no_sim_deps_in_prod_lock(tmp_dir_manifest.path());
    assert!(
        !report.passed
            && report
                .error
                .as_deref()
                .is_some_and(|e| e.contains("non-regular file is forbidden")),
        "directory at tools/Cargo.toml must fail closed (R2-F1): {report:?}"
    );

    #[cfg(unix)]
    {
        // Case C: tools/Cargo.toml is a symlink -> rejected.
        let tmp_sym = TempDir::new().expect("tempdir");
        write_file(
            tmp_sym.path(),
            "Cargo.lock",
            "[[package]]\nname = \"ucc-core\"\nversion = \"0.1.0\"\n",
        );
        write_file(tmp_sym.path(), "real_tools.toml", "[workspace]\n");
        make_symlink(
            &tmp_sym.path().join("real_tools.toml"),
            &tmp_sym.path().join("tools/Cargo.toml"),
        );
        let report = check_no_sim_deps_in_prod_lock(tmp_sym.path());
        assert!(!report.passed);
        assert!(
            report
                .error
                .as_deref()
                .is_some_and(|e| e.contains("symlink is forbidden")),
            "expected symlink error: {report:?}"
        );

        // Case D: unreadable tools/ directory triggers symlink_metadata failed.
        let tmp_unreadable = TempDir::new().expect("tempdir");
        write_file(
            tmp_unreadable.path(),
            "Cargo.lock",
            "[[package]]\nname = \"ucc-core\"\nversion = \"0.1.0\"\n",
        );
        if require_non_root_or_skip("wave3 no_sim_deps tools_dir") {
            let tools_dir = tmp_unreadable.path().join("tools");
            fs::create_dir_all(&tools_dir).expect("mkdir tools");
            let _guard = ChmodGuard::set(&tools_dir, 0o000);
            let report = check_no_sim_deps_in_prod_lock(tmp_unreadable.path());
            assert!(!report.passed);
            assert!(
                report
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("Permission denied")
                        || e.contains("symlink_metadata failed")),
                "expected unreadable tools error: {report:?}"
            );
        }
    }
}

// ============================================================================
// 8. Baseline check & perf baseline schema edge cases
// ============================================================================

#[test]
fn baseline_check_mismatch_and_unreadable_spec_paths() {
    // Perf baseline schema: negative/non-number budget check and valid crates map.
    let mut bad_budget = valid_perf_baseline_json();
    bad_budget["metrics"]["rss_kib"] = json!(0.0);
    bad_budget["budgets"]["max_rss_kib"] = json!(-1.0);
    let errs = validate_perf_baseline_schema(&bad_budget);
    assert!(
        errs.iter().any(
            |e| e.contains("Missing or invalid non-negative numeric field")
                && e.contains("budgets.max_rss_kib")
        ),
        "expected negative budget schema error: {errs:?}"
    );

    // run_baseline_check with matching workspace & mismatched spec counts.
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    let mut member_entries = Vec::new();
    for i in 0..MIN_WORKSPACE_CRATES {
        let m = format!("crates/c{i}");
        write_file(
            root,
            &format!("{m}/Cargo.toml"),
            &format!("[package]\nname = \"c{i}\"\nversion = \"0.1.0\"\n"),
        );
        member_entries.push(format!("\"{m}\""));
    }
    write_file(
        root,
        "Cargo.toml",
        &format!("[workspace]\nmembers = [{}]\n", member_entries.join(", ")),
    );
    for rel in VERSIONED_MANIFEST_REL_PATHS {
        if !root.join(rel).exists() {
            write_file(root, rel, "# manifest\n");
        }
    }

    let mut spec = valid_perf_baseline_json();
    spec["workspace_counts"]["workspace_crates"] = json!(MIN_WORKSPACE_CRATES + 5);
    spec["workspace_counts"]["versioned_manifests"] = json!(VERSIONED_MANIFEST_REL_PATHS.len() + 3);
    write_file(root, PERF_BASELINE_SPEC_REL_PATH, &spec.to_string());

    let report = run_baseline_check(root);
    assert!(!report.passed);
    assert!(
        report.errors.iter().any(|e| e.contains("workspace_crates")),
        "expected workspace_crates mismatch: {:?}",
        report.errors
    );
    assert!(
        report
            .errors
            .iter()
            .any(|e| e.contains("versioned_manifests")),
        "expected versioned_manifests mismatch: {:?}",
        report.errors
    );

    #[cfg(unix)]
    if require_non_root_or_skip("wave3 baseline_check spec_path") {
        // Unreadable perf baseline spec file hits read_to_string error branch.
        let spec_path = root.join(PERF_BASELINE_SPEC_REL_PATH);
        let _guard = ChmodGuard::set(&spec_path, 0o000);
        let report = run_baseline_check(root);
        assert!(!report.passed);
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.contains("Missing or unreadable")),
            "expected unreadable spec error: {:?}",
            report.errors
        );
    }
}

// ============================================================================
// 9. Safety contract manifest & epistemic isolation edge cases
// ============================================================================

#[test]
fn safety_contract_manifest_and_isolation_edge_cases() {
    // Manifest content: inline dependency table without workspace=true, nested {} and [],
    // escaped quotes, and dotted inline keys.
    let manifest = concat!(
        "[package]\n",
        "name = \"ucc-safety-contract\"\n",
        "version = \"0.1.0\"\n",
        "dependencies = { foo = { version = \"1.0\", note = \"a\\\"b\", arr = [1, 2], nested = { k = false } }, optional = false }\n",
        "dev-dependencies = { bar = { optional.sub = false, items = [{ a = 1 }] } }\n",
    );
    let violations = check_safety_contract_manifest_content(manifest);
    assert!(
        violations
            .iter()
            .any(|v| v.contains("inline dependency table")),
        "expected inline dependency table violation: {violations:?}"
    );

    // Isolation on empty repo -> missing Cargo.toml.
    let tmp_empty = TempDir::new().expect("tempdir");
    let report = check_safety_contract_isolation(tmp_empty.path());
    assert!(!report.passed);
    assert!(
        report
            .error
            .as_deref()
            .is_some_and(|e| e.contains("Missing or unreadable")),
        "expected missing manifest error: {report:?}"
    );

    // Isolation with non-ASCII before `../`, bare `include_str!` at EOF, and partial ident prefix.
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    write_file(
        root,
        SAFETY_CONTRACT_MANIFEST_REL_PATH,
        "[package]\nname = \"ucc-safety-contract\"\nversion = \"0.1.0\"\n",
    );
    write_file(
        root,
        &format!("{SAFETY_CONTRACT_SRC_REL_PATH}/lib.rs"),
        concat!(
            "pub const NOTE: &str = \"éé../Cargo.toml\";\n",
            "pub fn partial_ident() { let _ = my_std_name; }\n",
        ),
    );
    write_file(
        root,
        "tools/ucc-safety-contract/tests/bare_include.rs",
        "pub fn bare_include() { include_str! }\n",
    );
    let report = check_safety_contract_isolation(root);
    assert!(!report.passed);
    assert!(
        report.error.is_none(),
        "unexpected top-level error: {:?}",
        report.error
    );
    assert!(
        report
            .violations
            .iter()
            .any(|v| v.contains("bare_include.rs") && v.contains("include_str")),
        "expected tests/bare_include.rs include_str! violation: {:?}",
        report.violations
    );

    #[cfg(unix)]
    {
        // Symlinked subdir inside tools/ucc-safety-contract -> forbidden.
        let outside = root.join("outside_sc");
        fs::create_dir_all(&outside).expect("mkdir outside_sc");
        make_symlink(&outside, &root.join("tools/ucc-safety-contract/sub_link"));
        let report = check_safety_contract_isolation(root);
        assert!(!report.passed);
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.contains("symlinks are forbidden")),
            "expected symlink violation: {:?}",
            report.violations
        );
        fs::remove_file(root.join("tools/ucc-safety-contract/sub_link")).expect("rm link");

        // Unreadable tools/Cargo.toml hits read error branch.
        write_file(root, "tools/Cargo.toml", "[workspace]\n");
        if require_non_root_or_skip("wave3 safety_contract_isolation tools/Cargo.toml") {
            let _guard = ChmodGuard::set(&root.join("tools/Cargo.toml"), 0o000);
            let report = check_safety_contract_isolation(root);
            assert!(!report.passed);
            assert!(
                report
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("Failed reading tools/Cargo.toml")),
                "expected tools/Cargo.toml read error: {report:?}"
            );
        }

        // Unreadable tools/ucc-safety-contract/src hits scan error branch.
        if require_non_root_or_skip("wave3 safety_contract_isolation src") {
            let _guard = ChmodGuard::set(&root.join(SAFETY_CONTRACT_SRC_REL_PATH), 0o000);
            let report = check_safety_contract_isolation(root);
            assert!(!report.passed);
            assert!(
                report.error.as_deref().is_some_and(
                    |e| e.contains("ucc-safety-contract") || e.contains("Failed reading")
                ),
                "expected safety contract src scan error: {report:?}"
            );
        }
    }
}

// ============================================================================
// 10. Safety contract citations: escapes, type annotations, borrows & shorthand
// ============================================================================

#[test]
fn safety_contract_citations_escapes_annotations_borrows_and_shorthand() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();

    write_file(
        root,
        &format!("{SAFETY_CONTRACT_SRC_REL_PATH}/lib.rs"),
        concat!(
            "pub(crate) use core::include_str;\n",
            "pub enum SafetySource { PhysicalLimit }\n",
            "pub struct SafetyInvariant {\n",
            "    pub source: SafetySource,\n",
            "    pub citation: &'static mut str,\n",
            "}\n",
            "pub struct WithString { pub citation: String }\n",
            "pub struct WithStdString { pub citation: std::string::String }\n",
            "pub struct WithCow<'a> { pub citation: Cow<'a, str> }\n",
            "pub struct WithStdCow<'a> { pub citation: std::borrow::Cow<'a, str> }\n",
            "pub struct BadLifetimes { pub citation: &' str }\n",
            "pub struct BadLifetimeNoWs { pub citation: &'a+str }\n",
            "pub struct UnclosedCow { pub citation: Cow<'static }\n",
            "pub fn mk_escapes(v: Option<SafetyInvariant>, arr: &mut [SafetyInvariant; 1]) {\n",
            "    // All escape sequences: \\r, \\0, \\\\, \\', \\x41, \\u{41}, \\u invalid, line continuation, unknown \\q\n",
            "    let _a = SafetyInvariant {\n",
            "        source: SafetySource::PhysicalLimit,\n",
            "        citation: \"\\r\\0\\\\\\'\\x41\\u{41}\\u\\q\\\n",
            "            continued\".into(),\n",
            "    };\n",
            "    let _b = WithString { citation: String::from(\"spec-doc\").to_owned() };\n",
            "    let _c = WithString { citation: r#\"raw-spec\"#.to_string() };\n",
            "    // Empty citation via escapes only (whitespace/empty) -> triggers violation\n",
            "    let _empty = SafetyInvariant {\n",
            "        source: SafetySource::PhysicalLimit,\n",
            "        citation: \"\\r\\t\\\n",
            "            \",\n",
            "    };\n",
            "    // addr_of_mut! on indexed receiver\n",
            "    let _p = core::ptr::addr_of_mut!(arr[0] . citation);\n",
            "    // Struct literal shorthand contexts: array, for-in, match guard with (), [], {}, comma\n",
            "    let citation = \"\";\n",
            "    let _arr = [citation];\n",
            "    for _x in [0] {\n",
            "        let _ = SafetyInvariant { source: SafetySource::PhysicalLimit, citation };\n",
            "    }\n",
            "    match v {\n",
            "        Some(_s) if { let _ = [()]; true } && check(SafetyInvariant { source: SafetySource::PhysicalLimit, citation }) => {},\n",
            "        Some(SafetyInvariant { citation, .. }) => { let _ = citation; },\n",
            "        None => {},\n",
            "    }\n",
            "}\n",
        ),
    );

    let report = check_safety_contract_citations(root);
    assert!(!report.passed);
    assert!(
        report.error.is_none(),
        "unexpected top-level citation error: {:?}",
        report.error
    );
    assert!(
        report
            .violations
            .iter()
            .any(|v| v.contains("empty `citation` string literal")),
        "expected empty-citation escape violation, got: {:?}",
        report.violations
    );
    assert!(
        report
            .violations
            .iter()
            .any(|v| v.contains("raw-mut borrow of `.citation`")),
        "expected addr_of_mut! citation violation, got: {:?}",
        report.violations
    );
    assert!(
        report
            .violations
            .iter()
            .any(|v| v.contains("non-literal field-init shorthand for `citation`")),
        "expected struct-literal shorthand citation violation, got: {:?}",
        report.violations
    );
    assert!(
        report
            .violations
            .iter()
            .any(|v| v.contains("non-literal or empty `citation` value")),
        "expected malformed citation type-annotation violation, got: {:?}",
        report.violations
    );

    #[cfg(unix)]
    if require_non_root_or_skip("wave3 safety_contract_citations src") {
        // Unreadable safety contract src directory triggers scan error.
        let _guard = ChmodGuard::set(&root.join(SAFETY_CONTRACT_SRC_REL_PATH), 0o000);
        let report = check_safety_contract_citations(root);
        assert!(!report.passed);
        assert!(
            report
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Failed scanning")),
            "expected scan error: {report:?}"
        );
    }
}

// ============================================================================
// 11. Kernel validation bounds & content parser edge cases
// ============================================================================

#[test]
fn kernel_validation_content_and_bounds_edge_cases() {
    let bounds = KernelSafetyBounds::default();

    // 1. UWCC_DEADMAN_DEFAULT_MS outside [min..=max], whitespace before `:`,
    //    duplicate consts, `#![macro_export]`, `mod r#extra;`, `as r#alias`,
    //    trait method `;` before `{`, malformed `match addr` (no `{`),
    //    and deadman struct literal field edge cases.
    let bad_src = concat!(
        "#![macro_export]\n",
        "mod r#extra;\n",
        "use crate::validation_gen::UWCC_SMRW_MAX_LEN as r#smrw_alias;\n",
        "pub const UWCC_SMRW_MAX_LEN : usize = 64;\n",
        "pub const UWCC_SMRW_MAX_LEN : usize = 64;\n",
        "pub const UWCC_SMRW_TABLE_LIMIT: u16 = 0x0100;\n",
        "pub const UWCC_PWUP_MAX_LEVEL: u8 = 7;\n",
        "pub const UWCC_PWBT_MAX_WATTS: u16 = 2400;\n",
        "pub const UWCC_PWDB_MAX_WATTS: u16 = 800;\n",
        "pub const UWCC_FAN_DUTY_MAX_RAW: u8 = 200;\n",
        "pub const UWCC_DEADMAN_MIN_MS: u32 = 5_000;\n",
        "pub const UWCC_DEADMAN_MAX_MS: u32 = 30_000;\n",
        "pub const UWCC_DEADMAN_DEFAULT_MS: u32 = 1_000;\n",
        "pub const UWCC_DEADMAN_MAX_GEN_JUMP: u64 = 1_000_000;\n",
        "pub const EC_READ_ADDR_MIN: u16 = 0x0400;\n",
        "pub const EC_READ_ADDR_MAX: u16 = 0x18FF;\n",
        "pub const UWCC_MUX_MODE_MIN: u8 = 1;\n",
        "pub const UWCC_MUX_MODE_MAX: u8 = 4;\n",
        "pub trait T { fn ec_write_clear_mask(addr: u16) -> u8; }\n",
        "pub const fn ec_write_clear_mask(addr: u16) -> u8 { match addr }\n",
    );
    let violations = validate_kernel_validation_content(bad_src, bounds);
    assert!(
        violations
            .iter()
            .any(|v| v.contains("UWCC_DEADMAN_DEFAULT_MS") && v.contains("outside")),
        "expected default_ms out-of-range violation: {violations:?}"
    );

    // R2-02: Verify deadman struct literal field tightening actually reaches parse_all_rust_field_u64
    // via check_kernel_validation_bounds (ignoring unrelated structs like Other, tightening SafetyLimits).
    let tmp_dm = tempfile::tempdir().unwrap();
    let dm_root = tmp_dm.path();
    write_file(
        dm_root,
        "tools/ucc-safety-contract/src/lib.rs",
        concat!(
            "pub struct Other { pub deadman_max_ms: u64 }
",
            "pub struct SafetyLimits { pub deadman_min_ms: u64, pub deadman_max_ms: u64 }
",
            "pub const NOISE: Other = Other { deadman_max_ms: 1 };
",
            "pub const LIMITS: SafetyLimits = SafetyLimits { deadman_min_ms: 6_000, deadman_max_ms: 20_000 };
",
        ),
    );
    write_file(
        dm_root,
        "kernel/uwcc-rs/src/validation.rs",
        concat!(
            "pub const UWCC_SMRW_MAX_LEN: usize = 64;
",
            "pub const UWCC_SMRW_TABLE_LIMIT: u16 = 0x0100;
",
            "pub const UWCC_PWUP_MAX_LEVEL: u8 = 7;
",
            "pub const UWCC_PWBT_MAX_WATTS: u16 = 2400;
",
            "pub const UWCC_PWDB_MAX_WATTS: u16 = 800;
",
            "pub const UWCC_FAN_DUTY_MAX_RAW: u8 = 200;
",
            "pub const UWCC_DEADMAN_MIN_MS: u32 = 6_000;
",
            "pub const UWCC_DEADMAN_MAX_MS: u32 = 25_000;
",
            "pub const UWCC_DEADMAN_DEFAULT_MS: u32 = 10_000;
",
            "pub const UWCC_DEADMAN_MAX_GEN_JUMP: u64 = 1_000_000;
",
            "pub const EC_READ_ADDR_MIN: u16 = 0x0400;
",
            "pub const EC_READ_ADDR_MAX: u16 = 0x18FF;
",
            "pub const UWCC_MUX_MODE_MIN: u8 = 1;
",
            "pub const UWCC_MUX_MODE_MAX: u8 = 4;
",
            "pub const fn ec_write_clear_mask(addr: u16) -> u8 { match addr { 0x07C5 => 0x10, 0x07B9 => 0x80, _ => 0 } }
",
        ),
    );
    write_file(dm_root, "kernel/uwcc-rs/src/validation_gen.rs", "");
    let dm_rep = check_kernel_validation_bounds(dm_root);
    assert!(
        !dm_rep.passed,
        "tightened SafetyLimits deadman_max_ms=20000 must reject 25000"
    );
    assert!(
        dm_rep
            .violations
            .iter()
            .any(|v| v.contains("UWCC_DEADMAN_MAX_MS") && v.contains("20000")),
        "expected tightened bound 20000 (not noise 1): {dm_rep:?}"
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("must be a direct `match <param>`")),
        "expected direct match violation: {violations:?}"
    );
    assert!(
        violations.iter().any(|v| v.contains("UWCC_SMRW_MAX_LEN")),
        "expected duplicate UWCC_SMRW_MAX_LEN violation: {violations:?}"
    );

    // 2. Duplicate UWCC_DEADMAN_DEFAULT_MS hits Err arm of deadman default check.
    let dup_default = format!(
        "{}\npub const UWCC_DEADMAN_DEFAULT_MS: u32 = 12_000;\n",
        valid_kernel_validation_source()
    );
    let violations = validate_kernel_validation_content(&dup_default, bounds);
    assert!(
        violations
            .iter()
            .any(|v| v.contains("UWCC_DEADMAN_DEFAULT_MS")),
        "expected duplicate UWCC_DEADMAN_DEFAULT_MS violation: {violations:?}"
    );

    // 3. check_kernel_validation_bounds with duplicate const in safety contract + unreadable files.
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    write_file(
        root,
        KERNEL_VALIDATION_REL_PATH,
        valid_kernel_validation_source(),
    );
    write_file(root, VALIDATION_GEN_REL_PATH, "// generated\n");
    write_file(
        root,
        &format!("{SAFETY_CONTRACT_SRC_REL_PATH}/lib.rs"),
        "pub const MAX_PWUP_LEVEL: u8 = 5;\npub const MAX_PWUP_LEVEL: u8 = 6;\n",
    );
    let report = check_kernel_validation_bounds(root);
    assert!(!report.passed);
    assert!(
        report
            .violations
            .iter()
            .any(|v| v.contains("MAX_PWUP_LEVEL")),
        "expected duplicate safety contract const violation: {:?}",
        report.violations
    );

    #[cfg(unix)]
    {
        // Unreadable validation_gen.rs hits error branch.
        if require_non_root_or_skip("wave3 kernel_validation_bounds validation_gen") {
            let _guard = ChmodGuard::set(&root.join(VALIDATION_GEN_REL_PATH), 0o000);
            let report = check_kernel_validation_bounds(root);
            assert!(!report.passed);
            assert!(
                report
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains(VALIDATION_GEN_REL_PATH)),
                "expected validation_gen error: {report:?}"
            );
        }

        // Unreadable safety contract src dir hits scan error branch.
        if require_non_root_or_skip("wave3 kernel_validation_bounds safety_contract_src") {
            let _guard = ChmodGuard::set(&root.join(SAFETY_CONTRACT_SRC_REL_PATH), 0o000);
            let report = check_kernel_validation_bounds(root);
            assert!(!report.passed);
            assert!(
                report
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("Failed scanning")),
                "expected safety contract scan error: {report:?}"
            );
        }
    }
}

// ============================================================================
// 12. Phase 2 aggregate check with empty/unreadable safety contract preload
// ============================================================================

#[test]
fn phase2_check_handles_empty_and_unreadable_safety_contract_preload() {
    // Empty repo -> preload returns None, all gates fail cleanly without panic.
    let tmp_empty = TempDir::new().expect("tempdir");
    let report = run_phase2_check(tmp_empty.path());
    assert!(!report.passed);
    assert!(
        !report.safety_contract_isolation.passed
            && report
                .safety_contract_isolation
                .error
                .as_deref()
                .is_some_and(|e| e.contains("tools/ucc-safety-contract/Cargo.toml")),
        "expected safety_contract_isolation tools/Cargo.toml error on empty repo: {:?}",
        report.safety_contract_isolation
    );
    assert!(
        !report.safety_contract_citations.passed
            && report
                .safety_contract_citations
                .error
                .as_deref()
                .is_some_and(|e| e.contains("safety contract") || e.contains("ucc-safety-contract")),
        "expected safety_contract_citations missing contract error on empty repo: {:?}",
        report.safety_contract_citations
    );
    assert!(
        !report.kernel_validation_bounds.passed
            && report
                .kernel_validation_bounds
                .error
                .as_deref()
                .is_some_and(|e| e.contains("kernel/uwcc-rs/src/validation.rs")),
        "expected kernel_validation_bounds missing validation.rs error on empty repo: {:?}",
        report.kernel_validation_bounds
    );

    #[cfg(unix)]
    {
        // Unreadable safety contract file -> preload returns None on read_to_string error.
        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path();
        write_file(
            root,
            &format!("{SAFETY_CONTRACT_SRC_REL_PATH}/lib.rs"),
            "pub const X: u8 = 1;\n",
        );
        if require_non_root_or_skip("wave3 run_phase2_check safety_contract lib.rs") {
            let _guard = ChmodGuard::set(
                &root.join(format!("{SAFETY_CONTRACT_SRC_REL_PATH}/lib.rs")),
                0o000,
            );
            let report = run_phase2_check(root);
            assert!(!report.passed);
            assert!(
                report
                    .safety_contract_citations
                    .error
                    .as_deref()
                    .unwrap_or("")
                    .contains("Failed reading"),
                "expected unreadable safety contract error: {:?}",
                report.safety_contract_citations
            );
        }
    }
}
