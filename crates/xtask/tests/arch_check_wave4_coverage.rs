// SPDX-License-Identifier: GPL-3.0-or-later

//! Wave 4 deterministic integration tests targeting remaining uncovered branches
//! in `crates/xtask/src/arch_check.rs`. All filesystem tests operate strictly
//! inside `tempfile::TempDir` with zero mutation of the real repository.

use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use xtask::arch_check::{
    check_clock_hygiene, check_kernel_validation_bounds, check_no_sim_deps_in_prod_lock,
    check_safety_contract_citations, check_safety_contract_isolation,
    check_safety_contract_manifest_content, load_workspace_inventory, run_baseline_check,
    run_semantic_clippy_check, validate_kernel_validation_content, KernelSafetyBounds,
    CLOCK_HYGIENE_TARGETS, KERNEL_VALIDATION_REL_PATH, PERF_BASELINE_SPEC_REL_PATH,
    SAFETY_CONTRACT_MANIFEST_REL_PATH, SAFETY_CONTRACT_SRC_REL_PATH, VALIDATION_GEN_REL_PATH,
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

fn scaffold_clock_hygiene_dirs(root: &Path) {
    for rel in CLOCK_HYGIENE_TARGETS {
        fs::create_dir_all(root.join(rel)).expect("create clock hygiene target dir");
    }
}

#[test]
fn clock_hygiene_preprocessor_generics_comments_and_closures() {
    let tmp = TempDir::new().expect("tempdir");
    scaffold_clock_hygiene_dirs(tmp.path());

    // 1. Leading closure at byte 0 hits `p == 0` in closure detection and flags Instant::now().
    write_file(
        tmp.path(),
        "crates/ucc-hardware/src/byte0_closure.rs",
        "|_x: ()| std::time::Instant::now();\n",
    );

    // 2. Preprocessor edge cases in non-masked code and directly `#[cfg(test)]`-annotated items:
    //    - raw string, byte string, c-string inside `<...>` generic lookahead
    //    - `=>` and `&&` / `||` inside `<...>` lookahead (both depth 0 and nested)
    //    - `//` line comment and nested `/* /* */ */` block comment after `>`
    //    - `->` and `as` after `>` in generic lookahead
    //    - vertical tab `\x0B` and comment between `#` and `[` in attributes
    //    - nested block comment after `else` in `#[cfg(test)] if ... else`
    //    - nested `[` `]` inside attribute before closure `|`
    //    - closure param parser: escaped quote `\"`, unmatched `]`, unmatched `>`, unclosed `|`
    let complex_src = concat!(
        "use std::time::Instant;\n",
        "#\x0C[allow(dead_code)]\n",
        "# /* comment */ [allow(unused)]\n",
        "#[cfg(test)]\n",
        "const A: Foo<{ r#\"hello\"# }, { b\"xy\" }, { c\"z\" }> // line comment\n",
        "    /* outer /* inner */ */ -> () = ();\n",
        "pub fn prod_generics_and_cfg_items() {\n",
        "    let _ = match 1 {\n",
        "        _ if a < b => c > d,\n",
        "        _ => 0,\n",
        "    };\n",
        "    #[cfg(test)] const _B1: bool = a < b && c > d;\n",
        "    #[cfg(test)] const _B2: bool = match 1 { _ if a < b => c > d, _ => false };\n",
        "    #[cfg(test)] const _B3: usize = (x < T > as usize);\n",
        "    #[cfg(test)] const _B4: Foo<{ match x { _ => 1 } }> = ();\n",
        "    let _ = a < b || c > d;\n",
        "    let _ = Foo<{ match x { _ => 1 } }> as usize;\n",
        "    let _ = x < T > as usize;\n",
        "    let _ = Foo<Bar> // trailing line comment\n",
        "        /* outer /* inner */ */ -> ();\n",
        "    #[cfg(test)]\n",
        "    if true {\n",
        "        let _ = Instant::now();\n",
        "    } /* outer /* inner */ */ else {\n",
        "        let _ = Instant::now();\n",
        "    }\n",
        "    let _c1 = #[cfg(all(foo[bar]))] |#[doc = \"a\\\"b\"] x: i32| x;\n",
        "    let _c2 = a | b ];\n",
        "    let _c3 = a | b >;\n",
        "    let _ch = '\\n;\n",
        "    let _ = Instant::now();\n",
        "}\n",
    );
    write_file(
        tmp.path(),
        "crates/ucc-hardware/src/complex.rs",
        complex_src,
    );

    // 3. Unclosed `|` at EOF to hit the fallthrough `false` in `has_matching_closure_pipe_params`.
    write_file(
        tmp.path(),
        "crates/ucc-hardware/src/unclosed_pipe.rs",
        "fn f() { let _ = a | b",
    );

    let report = check_clock_hygiene(tmp.path());
    assert!(!report.passed, "expected Instant::now() violations");
    assert!(
        report.error.is_none(),
        "unexpected error: {:?}",
        report.error
    );
    assert!(
        report
            .violations
            .iter()
            .any(|v| v.file.ends_with("byte0_closure.rs")),
        "expected byte0_closure.rs violation: {:?}",
        report.violations
    );
    let complex_violations: Vec<_> = report
        .violations
        .iter()
        .filter(|v| v.file.ends_with("complex.rs"))
        .collect();
    assert_eq!(
        complex_violations.len(),
        1,
        "expected exactly 1 production violation in complex.rs (0 from #[cfg(test)]): {:?}",
        complex_violations
    );
    assert_eq!(
        complex_violations[0].line, 31,
        "expected production Instant::now() on line 31 of complex.rs: {:?}",
        complex_violations[0]
    );
}

#[test]
fn clock_hygiene_qualified_turbofish_aliases_and_fs_errors() {
    // Part A: Qualified turbofish `<Instant as Trait>::sub::<...>::now()`, deep generic alias
    // chains, missing generic args, default-arg merging, and raw-ident / malformed type/use items.
    let tmp = TempDir::new().expect("tempdir");
    scaffold_clock_hygiene_dirs(tmp.path());

    let alias_src = r#"
use std::time::Instant;
use std::time::r#Instant as RawAlias;
use <invalid_use_tree>;
type ();

// Deep transparent generic chain (>16 levels) to exercise depth guard in finalize_generic_alias_apps.
type G0<T> = G1<T>;
type G1<T> = G2<T>;
type G2<T> = G3<T>;
type G3<T> = G4<T>;
type G4<T> = G5<T>;
type G5<T> = G6<T>;
type G6<T> = G7<T>;
type G7<T> = G8<T>;
type G8<T> = G9<T>;
type G9<T> = G10<T>;
type G10<T> = G11<T>;
type G11<T> = G12<T>;
type G12<T> = G13<T>;
type G13<T> = G14<T>;
type G14<T> = G15<T>;
type G15<T> = G16<T>;
type G16<T> = G17<T>;
type G17<T> = G18<T>;
type G18<T> = T;
type DeepInstant = G0<Instant>;
type DeepDefault<T = G0<Instant>> = T;

// Two same-name aliases where the second supplies a default type.
type SameName<T> = T;
type SameName<T = Instant> = T;
type WrapSame<T> = SameName<T>;
type WrapSame<T = Instant> = SameName<T>;

// Missing generic argument & unparseable default type.
type PairSecond<A, B> = B;
type MissingArg = PairSecond<Instant>;
type BadDefault<T = ()> = T;

pub fn turbofish_hits() {
    let _ = <Instant as Trait>::sub::<fn() -> (), [u8; 1], { 1 }, Foo<Bar>>::now();
    let _ = <Instant as Trait>::sub::<)>::now();
    let _ = <Instant as Trait>::sub::<]>::now();
    let _ = <Instant as Trait>::sub::<}>::now();
    let _ = <Instant as Trait>::sub::<;>::now();
    let _ = RawAlias::now();
}
"#;
    write_file(tmp.path(), "crates/ucc-hardware/src/aliases.rs", alias_src);

    let report = check_clock_hygiene(tmp.path());
    assert!(!report.passed);
    assert!(
        report.error.is_none(),
        "unexpected error: {:?}",
        report.error
    );
    assert!(
        report.violations.iter().any(|v| {
            v.snippet
                .contains("<Instant as Trait>::sub::<fn() -> (), [u8; 1], { 1 }, Foo<Bar>>::now()")
        }),
        "expected qualified turbofish violation, got: {:?}",
        report.violations
    );
    assert!(
        report
            .violations
            .iter()
            .any(|v| v.snippet.contains("RawAlias::now()")),
        "expected RawAlias::now() violation, got: {:?}",
        report.violations
    );

    // Part B: 0 Rust files under existing target directories fails closed.
    let empty_tmp = TempDir::new().expect("tempdir");
    scaffold_clock_hygiene_dirs(empty_tmp.path());
    let empty_report = check_clock_hygiene(empty_tmp.path());
    assert!(!empty_report.passed);
    assert!(
        empty_report
            .error
            .as_deref()
            .is_some_and(|e| e.contains("scanned 0 Rust files")),
        "expected 0 Rust files error, got: {:?}",
        empty_report.error
    );

    // Part C: Parent directory exists (`crates/ucc-hardware`) but final `src` segment is missing.
    let missing_final = TempDir::new().expect("tempdir");
    scaffold_clock_hygiene_dirs(missing_final.path());
    fs::remove_dir_all(missing_final.path().join("crates/ucc-hardware/src")).expect("remove src");
    let missing_report = check_clock_hygiene(missing_final.path());
    assert!(!missing_report.passed);
    assert!(
        missing_report
            .error
            .as_deref()
            .is_some_and(|e| e.contains("target path missing")),
        "expected target path missing error, got: {:?}",
        missing_report.error
    );

    // Part D: Unreadable `.rs` file and unreadable intermediate directory (Unix non-root).
    #[cfg(unix)]
    if require_non_root_or_skip("arch_check_wave4_coverage chmod 0o000") {
        let perm_tmp = TempDir::new().expect("tempdir");
        scaffold_clock_hygiene_dirs(perm_tmp.path());
        let unreadable_rs = perm_tmp.path().join("crates/ucc-hardware/src/secret.rs");
        fs::write(&unreadable_rs, "pub fn ok() {}\n").expect("write secret.rs");
        {
            let _guard = ChmodGuard::set(&unreadable_rs, 0o000);
            let r = check_clock_hygiene(perm_tmp.path());
            assert!(!r.passed);
            assert!(
                r.error.as_deref().is_some_and(|e| e.contains("secret.rs")),
                "expected unreadable rs error, got: {:?}",
                r.error
            );
        }

        // Unreadable intermediate directory (`crates`) hits intermediate `symlink_metadata` Err.
        let crates_dir = perm_tmp.path().join("crates");
        {
            let _guard = ChmodGuard::set(&crates_dir, 0o000);
            let r = check_clock_hygiene(perm_tmp.path());
            assert!(!r.passed);
            assert!(
                r.error.as_deref().is_some_and(|e| {
                    e.contains("symlink_metadata failed") || e.contains("Permission denied")
                }),
                "expected intermediate symlink_metadata error, got: {:?}",
                r.error
            );
        }
    }
}

#[test]
fn sim_deps_and_baseline_toml_escapes_globs_and_fs_errors() {
    let tmp = TempDir::new().expect("tempdir");

    // 1. Inline workspace table with escaped quote & nested braces, unknown array escape,
    //    trailing `*` glob, missing glob bases, multiline basic/literal strings, and invalid
    //    unicode escapes `\uD800` and `\U00110000`.
    write_file(
        tmp.path(),
        "Cargo.toml",
        concat!(
            "workspace = { extra = { a = \"b\\\"c\" }, members = [\"crates/foo*\", \"crates/\\a\", \"missing_dir/*\", \"missing_deep/**\"], exclude = [\"/\"] }\n",
            "[package]\n",
            "name = \"root\"\n",
            "desc1 = \"\"\"line1\\n\\t\\uD800\\U00110000\"\"\"\"\n",
            "desc2 = '''raw\\backslash'''\n",
        ),
    );
    write_file(
        tmp.path(),
        "crates/foo/Cargo.toml",
        "[package]\nname = \"foo\"\nversion = \"0.1.0\"\n",
    );
    write_file(
        tmp.path(),
        "Cargo.lock",
        "[[package]]\nname = \"foo\"\nversion = \"0.1.0\"\n",
    );
    write_file(
        tmp.path(),
        "tools/custom-tool/Cargo.toml",
        "[package]\nname = \"tool\\a\"\nversion = \"0.1.0\"\n",
    );

    let sim_report = check_no_sim_deps_in_prod_lock(tmp.path());
    assert!(
        sim_report.passed,
        "clean lock with custom tool should pass: {:?}",
        sim_report
    );

    // 2. `specs` as a regular file instead of a directory hits intermediate non-dir in
    //    `check_path_no_symlinks` during `run_baseline_check`.
    write_file(tmp.path(), "specs", "not a directory\n");
    let base_report = run_baseline_check(tmp.path());
    assert!(!base_report.passed);
    assert!(
        base_report
            .errors
            .iter()
            .any(|e| e.contains("specs") || e.contains("perf_baseline")),
        "expected specs/perf_baseline error, got: {:?}",
        base_report.errors
    );

    // 3. Symlinked `tools/Cargo.toml` rejected by `discover_tools_package_names`.
    #[cfg(unix)]
    {
        let sym_tmp = TempDir::new().expect("tempdir");
        write_file(
            sym_tmp.path(),
            "Cargo.lock",
            "[[package]]\nname = \"foo\"\nversion = \"0.1.0\"\n",
        );
        let real_manifest = sym_tmp.path().join("real_tools.toml");
        fs::write(&real_manifest, "[workspace]\nmembers = []\n").expect("write real manifest");
        make_symlink(&real_manifest, &sym_tmp.path().join("tools/Cargo.toml"));

        let r = check_no_sim_deps_in_prod_lock(sym_tmp.path());
        assert!(!r.passed);
        assert!(
            r.error
                .as_deref()
                .is_some_and(|e| e.contains("symlink is forbidden")),
            "expected symlink forbidden error, got: {:?}",
            r.error
        );
    }

    // 4. Unreadable directories for `tools`, `specs`, `debian`, and glob base dirs (Unix non-root).
    #[cfg(unix)]
    if require_non_root_or_skip("arch_check_wave4_coverage chmod 0o000") {
        let perm_tmp = TempDir::new().expect("tempdir");
        write_file(
            perm_tmp.path(),
            "Cargo.lock",
            "[[package]]\nname = \"foo\"\nversion = \"0.1.0\"\n",
        );
        fs::create_dir_all(perm_tmp.path().join("tools")).expect("create tools");
        {
            let _guard = ChmodGuard::set(&perm_tmp.path().join("tools"), 0o000);
            let r = check_no_sim_deps_in_prod_lock(perm_tmp.path());
            assert!(!r.passed);
            assert!(
                r.error.as_deref().is_some_and(|e| {
                    e.contains("symlink_metadata failed") || e.contains("Permission denied")
                }),
                "expected tools permission error, got: {:?}",
                r.error
            );
        }

        // Unreadable `specs` and `debian` during `run_baseline_check`.
        write_file(
            perm_tmp.path(),
            "Cargo.toml",
            "[workspace]\nmembers = [\"locked_star/*\", \"locked_deep/**\"]\n",
        );
        fs::create_dir_all(perm_tmp.path().join("locked_star")).expect("create locked_star");
        fs::create_dir_all(perm_tmp.path().join("locked_deep")).expect("create locked_deep");
        write_file(perm_tmp.path(), PERF_BASELINE_SPEC_REL_PATH, "{}\n");
        write_file(
            perm_tmp.path(),
            "debian/changelog",
            "ucc (1.0.0-1) unstable;\n",
        );

        {
            let _g1 = ChmodGuard::set(&perm_tmp.path().join("specs"), 0o000);
            let _g2 = ChmodGuard::set(&perm_tmp.path().join("debian"), 0o000);
            let _g4 = ChmodGuard::set(&perm_tmp.path().join("locked_deep"), 0o000);
            {
                let _g3 = ChmodGuard::set(&perm_tmp.path().join("locked_star"), 0o000);
                let r = run_baseline_check(perm_tmp.path());
                assert!(!r.passed);
                for expected_path in ["specs", "debian", "locked_star"] {
                    assert!(
                        r.errors.iter().any(|e| {
                            e.contains(expected_path)
                                && (e.contains("Permission denied")
                                    || e.contains("read_dir")
                                    || e.contains("symlink_metadata"))
                        }),
                        "expected permission error for `{expected_path}`, got: {:?}",
                        r.errors
                    );
                }
            }
            // With `locked_star` readable again, `locked_deep/**` must now hit PermissionDenied.
            let r_deep = run_baseline_check(perm_tmp.path());
            assert!(!r_deep.passed);
            assert!(
                r_deep.errors.iter().any(|e| {
                    e.contains("locked_deep")
                        && (e.contains("Permission denied")
                            || e.contains("read_dir")
                            || e.contains("symlink_metadata"))
                }),
                "expected permission error for `locked_deep`, got: {:?}",
                r_deep.errors
            );
        }
    }
}

#[test]
fn safety_contract_isolation_manifest_and_fs_errors() {
    // 1. Missing `tools/ucc-safety-contract/Cargo.toml` fails closed.
    let missing_tmp = TempDir::new().expect("tempdir");
    let r_missing = check_safety_contract_isolation(missing_tmp.path());
    assert!(!r_missing.passed);
    assert!(
        r_missing
            .error
            .as_deref()
            .is_some_and(|e| e.contains("Missing or unreadable")),
        "expected missing manifest error, got: {:?}",
        r_missing.error
    );

    // 2. Clean isolation with `target/` skip_dir, multibyte UTF-8 before `/../` in include_str!,
    //    `include_str!` at EOF, and partial-ident prefix before forbidden ident.
    let tmp = TempDir::new().expect("tempdir");
    write_file(
        tmp.path(),
        SAFETY_CONTRACT_MANIFEST_REL_PATH,
        "[package]\nname = \"ucc-safety-contract\"\nversion = \"0.1.0\"\n",
    );
    write_file(
        tmp.path(),
        "tools/ucc-safety-contract/target/ignored.rs",
        "pub fn ignored() { use std::fs; }\n",
    );
    write_file(
        tmp.path(),
        "tools/ucc-safety-contract/src/lib.rs",
        "pub const A: &str = include_str!(\"абв/../Cargo.toml\");\npub const my_std_foo: u32 = 1;\n// include_str!\n",
    );
    write_file(
        tmp.path(),
        "tools/ucc-safety-contract/tests/eof_include.rs",
        "pub const B: &str = include_str!",
    );
    let r_eof = check_safety_contract_isolation(tmp.path());
    assert!(
        !r_eof.passed,
        "expected include_str! at EOF violation: {:?}",
        r_eof
    );
    assert!(
        r_eof.error.is_none(),
        "unexpected top-level error: {:?}",
        r_eof.error
    );
    assert!(
        r_eof
            .violations
            .iter()
            .any(|v| v.contains("eof_include.rs")),
        "expected tests/eof_include.rs violation, got: {:?}",
        r_eof.violations
    );
    assert!(
        !r_eof
            .violations
            .iter()
            .any(|v| v.contains("target/ignored.rs")),
        "target/ignored.rs must be skipped, got: {:?}",
        r_eof.violations
    );

    // 3. `check_safety_contract_manifest_content` edge cases:
    //    - bare `dependencies = "scalar"` (hits L6520 inline dependency table fallback)
    //    - inline table `dependencies = { serde = "1" }`
    //    - `toml_inline_has_key` / `toml_inline_key_values_all_false` nested `{}` / `[]`,
    //      escaped quotes `\"`, dotted key `build.sub = false`, trailing whitespace EOF
    let manifest_cases = concat!(
        "dependencies = \"scalar\"\n",
        "[package]\n",
        "name = \"ucc-safety-contract\"\n",
        "dependencies = { serde = \"1\" }\n",
        "package = { empty = {}, arr = [], nested = { a = \"x\\\"y\", b = [1, 2] }, build = { k = \"v\\\"q\", z = [1] } }\n",
        "package = { build = false, extra = [ { k = 1 } ] }\n",
        "package = { build.sub = false }\n",
        "package = { build = false, ",
    );
    let manifest_violations = check_safety_contract_manifest_content(manifest_cases);
    let inline_dep_hits: Vec<_> = manifest_violations
        .iter()
        .filter(|v| v.contains("inline dependency table"))
        .collect();
    assert_eq!(
        inline_dep_hits.len(),
        2,
        "expected exactly 2 inline dependency table violations: {:?}",
        manifest_violations
    );
    assert!(
        inline_dep_hits
            .iter()
            .any(|v| v.contains(":1:") && v.contains("dependencies = \"scalar\"")),
        "missing line 1 scalar dependencies violation: {:?}",
        inline_dep_hits
    );
    assert!(
        inline_dep_hits
            .iter()
            .any(|v| v.contains(":4:") && v.contains("dependencies = { serde = \"1\" }")),
        "missing line 4 inline table dependencies violation: {:?}",
        inline_dep_hits
    );

    // 4. Symlinked `tools/ucc-safety-contract/src` hits `check_path_no_symlinks` Err branch.
    #[cfg(unix)]
    {
        let sym_tmp = TempDir::new().expect("tempdir");
        write_file(
            sym_tmp.path(),
            SAFETY_CONTRACT_MANIFEST_REL_PATH,
            "[package]\nname = \"ucc-safety-contract\"\nversion = \"0.1.0\"\n",
        );
        let real_src = sym_tmp.path().join("real_src");
        fs::create_dir_all(&real_src).expect("create real_src");
        make_symlink(
            &real_src,
            &sym_tmp.path().join(SAFETY_CONTRACT_SRC_REL_PATH),
        );

        let r = check_safety_contract_isolation(sym_tmp.path());
        assert!(!r.passed);
        assert!(
            r.error
                .as_deref()
                .is_some_and(|e| e.contains(SAFETY_CONTRACT_SRC_REL_PATH)),
            "expected symlinked src error, got: {:?}",
            r.error
        );
    }

    // 5. Unreadable manifest, unreadable `src`, and unreadable `tools/Cargo.toml` (Unix non-root).
    #[cfg(unix)]
    if require_non_root_or_skip("arch_check_wave4_coverage chmod 0o000") {
        let perm_tmp = TempDir::new().expect("tempdir");
        write_file(
            perm_tmp.path(),
            SAFETY_CONTRACT_MANIFEST_REL_PATH,
            "[package]\nname = \"ucc-safety-contract\"\nversion = \"0.1.0\"\n",
        );
        write_file(
            perm_tmp.path(),
            "tools/ucc-safety-contract/src/lib.rs",
            "pub const X: u32 = 1;\n",
        );
        write_file(
            perm_tmp.path(),
            "tools/Cargo.toml",
            "[workspace]\nmembers = [\"ucc-safety-contract\"]\n",
        );

        // Unreadable existing `tools/ucc-safety-contract/Cargo.toml` hits `read_to_string` Err.
        {
            let _guard = ChmodGuard::set(
                &perm_tmp.path().join(SAFETY_CONTRACT_MANIFEST_REL_PATH),
                0o000,
            );
            let r = check_safety_contract_isolation(perm_tmp.path());
            assert!(!r.passed);
            assert!(
                r.error
                    .as_deref()
                    .is_some_and(|e| e.contains("Missing or unreadable")),
                "expected unreadable manifest error, got: {:?}",
                r.error
            );
        }

        {
            let _guard =
                ChmodGuard::set(&perm_tmp.path().join(SAFETY_CONTRACT_SRC_REL_PATH), 0o000);
            let r = check_safety_contract_isolation(perm_tmp.path());
            assert!(!r.passed);
            assert!(
                r.error
                    .as_deref()
                    .is_some_and(|e| e.contains("Permission denied")),
                "expected unreadable src error, got: {:?}",
                r.error
            );
        }

        {
            let _guard = ChmodGuard::set(&perm_tmp.path().join("tools/Cargo.toml"), 0o000);
            let r = check_safety_contract_isolation(perm_tmp.path());
            assert!(!r.passed);
            assert!(
                r.error
                    .as_deref()
                    .is_some_and(|e| e.contains("Failed reading tools/Cargo.toml")),
                "expected unreadable tools/Cargo.toml error, got: {:?}",
                r.error
            );
        }
    }
}

#[test]
fn safety_contract_citations_escapes_shorthand_and_types() {
    let tmp = TempDir::new().expect("tempdir");

    // 1. `use core::include;` at the very beginning of the file (no preceding `;` or `}`).
    write_file(
        tmp.path(),
        "tools/ucc-safety-contract/src/a_include_import.rs",
        "use core::include;\npub const X: u32 = 1;\n",
    );

    // 2. Escapes, unclosed strings, invalid terminators, type annotations, struct shorthand contexts.
    let citations_src = r#"
# /* comment */ [allow(unused)]
pub enum SafetySource { PhysicalLimit }
pub struct Inv { pub source: SafetySource, pub citation: &'static str }

pub fn decl_sites(
    citation: String,
    citation: std::string::String,
    citation: Cow<'static, str>,
    citation: std::borrow::Cow<'static, str>,
    citation: Cow<'static,
) {
    let _ = [citation,];
    for x in Inv { source: SafetySource::PhysicalLimit, citation } {}
    let _ = match 1 {
        a if (x([1], { 2 })) && Inv { source: SafetySource::PhysicalLimit, citation } => 0,
        _ => 1,
    };
    let _ = bar([1], (a => b), Inv { source: SafetySource::PhysicalLimit, citation });
    let _bad_escapes = Inv {
        source: SafetySource::PhysicalLimit,
        citation: "\xZZ\u{110000}\u{123",
    };
    let _bad_term = Inv {
        source: SafetySource::PhysicalLimit,
        citation: String::from("ok") + "extra",
    };
    let _unclosed_str = Inv {
        source: SafetySource::PhysicalLimit,
        citation: "unclosed
    };
}
"#;
    write_file(
        tmp.path(),
        "tools/ucc-safety-contract/src/b_citations.rs",
        citations_src,
    );

    // 3. Unclosed raw string, malformed attribute before citation, top-level citation, and citation at EOF.
    write_file(
        tmp.path(),
        "tools/ucc-safety-contract/src/c_eof.rs",
        "citation: &str;\nlet _ = [citation: &str];\n#[attr citation: r#\"unclosed\ncitation",
    );

    let report = check_safety_contract_citations(tmp.path());
    assert!(!report.passed);
    assert!(
        report.error.is_none(),
        "unexpected error: {:?}",
        report.error
    );
    assert!(
        report.violations.iter().any(|v| v.contains("include")),
        "expected include import violation: {:?}",
        report.violations
    );
    assert!(
        report
            .violations
            .iter()
            .any(|v| v.contains("b_citations.rs")),
        "expected b_citations.rs violation: {:?}",
        report.violations
    );
    assert!(
        report.violations.iter().any(|v| v.contains("c_eof.rs")),
        "expected c_eof.rs violation: {:?}",
        report.violations
    );
}

#[test]
fn kernel_validation_bounds_and_source_edge_cases() {
    let bounds = KernelSafetyBounds::default();

    // 1. Struct literal edge cases (`enclosing_open_brace`, `trailing_ident_before`,
    //    `parse_all_rust_field_u64`), malformed `ec_write_clear_mask` body,
    //    3x duplicate const (`ConstScanState::Err`), and `UWCC_DEADMAN_DEFAULT_MS` out of bounds.
    let src = concat!(
        "pub const UWCC_FAN_DUTY_MAX_RAW: u64 = 100;\n",
        "pub const UWCC_FAN_DUTY_MAX_RAW: u64 = 100;\n",
        "pub const UWCC_FAN_DUTY_MAX_RAW: u64 = 100;\n",
        "pub const UWCC_DEADMAN_MIN_MS: u64 = 5000;\n",
        "pub const UWCC_DEADMAN_MAX_MS: u64 = 30000;\n",
        "pub const UWCC_DEADMAN_DEFAULT_MS: u64 = 500;\n",
        "pub fn ec_write_clear_mask(reg: u8) -> u8 { match reg }\n",
        "pub fn no_parens { }\n",
        "pub fn unclosed() {\n",
    );
    let violations = validate_kernel_validation_content(src, bounds);
    assert!(
        violations
            .iter()
            .any(|v| v.contains("UWCC_DEADMAN_DEFAULT_MS") && v.contains("outside")),
        "expected UWCC_DEADMAN_DEFAULT_MS out-of-range violation: {:?}",
        violations
    );
    assert!(
        violations.iter().any(|v| v.contains("ec_write_clear_mask")),
        "expected ec_write_clear_mask violation: {:?}",
        violations
    );
    assert!(
        violations
            .iter()
            .any(|v| v.contains("UWCC_FAN_DUTY_MAX_RAW")),
        "expected duplicate UWCC_FAN_DUTY_MAX_RAW violation: {:?}",
        violations
    );

    // 2. Re-exported `UWCC_DEADMAN_DEFAULT_MS` from `validation_gen.rs` outside `[min..=max]`.
    let reexport_tmp = TempDir::new().expect("tempdir");
    write_file(
        reexport_tmp.path(),
        VALIDATION_GEN_REL_PATH,
        concat!(
            "pub const UWCC_SMRW_MAX_LEN: u64 = 64;\n",
            "pub const UWCC_SMRW_TABLE_LIMIT: u64 = 256;\n",
            "pub const UWCC_PWUP_MAX_LEVEL: u64 = 7;\n",
            "pub const UWCC_PWBT_MAX_WATTS: u64 = 300;\n",
            "pub const UWCC_PWDB_MAX_WATTS: u64 = 100;\n",
            "pub const UWCC_FAN_DUTY_MAX_RAW: u64 = 200;\n",
            "pub const UWCC_DEADMAN_MIN_MS: u64 = 5000;\n",
            "pub const UWCC_DEADMAN_MAX_MS: u64 = 30000;\n",
            "pub const UWCC_DEADMAN_DEFAULT_MS: u64 = 500;\n",
            "pub const UWCC_DEADMAN_MAX_GEN_JUMP: u64 = 1_000_000;\n",
            "pub const EC_READ_ADDR_MIN: u64 = 0x0400;\n",
            "pub const EC_READ_ADDR_MAX: u64 = 0x18FF;\n",
            "pub const UWCC_MUX_MODE_MIN: u64 = 0;\n",
            "pub const UWCC_MUX_MODE_MAX: u64 = 1;\n",
        ),
    );
    write_file(
        reexport_tmp.path(),
        KERNEL_VALIDATION_REL_PATH,
        concat!(
            "pub use super::validation_gen::{\n",
            "    UWCC_SMRW_MAX_LEN, UWCC_SMRW_TABLE_LIMIT, UWCC_PWUP_MAX_LEVEL,\n",
            "    UWCC_PWBT_MAX_WATTS, UWCC_PWDB_MAX_WATTS, UWCC_FAN_DUTY_MAX_RAW,\n",
            "    UWCC_DEADMAN_MIN_MS, UWCC_DEADMAN_MAX_MS, UWCC_DEADMAN_DEFAULT_MS,\n",
            "    UWCC_DEADMAN_MAX_GEN_JUMP, EC_READ_ADDR_MIN, EC_READ_ADDR_MAX,\n",
            "    UWCC_MUX_MODE_MIN, UWCC_MUX_MODE_MAX,\n",
            "};\n",
        ),
    );
    write_file(
        reexport_tmp.path(),
        "tools/ucc-safety-contract/src/lib.rs",
        "pub const PLACEHOLDER: u64 = 1;\n",
    );
    let r_reexport = check_kernel_validation_bounds(reexport_tmp.path());
    assert!(!r_reexport.passed);
    assert!(
        r_reexport
            .violations
            .iter()
            .any(|v| v.contains("UWCC_DEADMAN_DEFAULT_MS") && v.contains("outside")),
        "expected re-exported UWCC_DEADMAN_DEFAULT_MS out-of-range violation: {:?}",
        r_reexport.violations
    );

    // 3. Unreadable `validation_gen.rs` and unreadable `tools/ucc-safety-contract/src`
    //    in `check_kernel_validation_bounds` (Unix non-root).
    // Symlinked `validation_gen.rs` and `tools/ucc-safety-contract/src` hit Err branches (runs even as root).
    #[cfg(unix)]
    {
        let sym_tmp = TempDir::new().expect("tempdir");
        write_file(
            sym_tmp.path(),
            KERNEL_VALIDATION_REL_PATH,
            "pub const X: u64 = 1;\n",
        );
        let real_gen = sym_tmp.path().join("real_gen.rs");
        fs::write(&real_gen, "pub const X: u64 = 1;\n").expect("write real_gen");
        make_symlink(&real_gen, &sym_tmp.path().join(VALIDATION_GEN_REL_PATH));
        let r = check_kernel_validation_bounds(sym_tmp.path());
        assert!(!r.passed);
        assert!(
            r.error
                .as_deref()
                .is_some_and(|e| e.contains(VALIDATION_GEN_REL_PATH)),
            "expected symlinked validation_gen.rs error, got: {:?}",
            r.error
        );

        let sym_tmp2 = TempDir::new().expect("tempdir");
        write_file(
            sym_tmp2.path(),
            KERNEL_VALIDATION_REL_PATH,
            "pub const X: u64 = 1;\n",
        );
        write_file(
            sym_tmp2.path(),
            VALIDATION_GEN_REL_PATH,
            "pub const X: u64 = 1;\n",
        );
        let real_src = sym_tmp2.path().join("real_sc_src");
        fs::create_dir_all(&real_src).expect("create real_sc_src");
        make_symlink(
            &real_src,
            &sym_tmp2.path().join(SAFETY_CONTRACT_SRC_REL_PATH),
        );
        let r2 = check_kernel_validation_bounds(sym_tmp2.path());
        assert!(!r2.passed);
        assert!(
            r2.error
                .as_deref()
                .is_some_and(|e| e.contains(SAFETY_CONTRACT_SRC_REL_PATH)),
            "expected symlinked safety-contract src error, got: {:?}",
            r2.error
        );
    }

    #[cfg(unix)]
    if require_non_root_or_skip("check_kernel_validation_bounds permission errors") {
        let tmp = TempDir::new().expect("tempdir");
        write_file(
            tmp.path(),
            VALIDATION_GEN_REL_PATH,
            "pub const X: u64 = 1;\n",
        );
        write_file(
            tmp.path(),
            KERNEL_VALIDATION_REL_PATH,
            "pub const X: u64 = 1;\n",
        );
        write_file(
            tmp.path(),
            "tools/ucc-safety-contract/src/lib.rs",
            "pub const X: u64 = 1;\n",
        );

        {
            let _guard = ChmodGuard::set(&tmp.path().join(VALIDATION_GEN_REL_PATH), 0o000);
            let r = check_kernel_validation_bounds(tmp.path());
            assert!(!r.passed);
            assert!(
                r.error
                    .as_deref()
                    .is_some_and(|e| e.contains(VALIDATION_GEN_REL_PATH)),
                "expected validation_gen.rs error, got: {:?}",
                r.error
            );
        }

        {
            let _guard = ChmodGuard::set(&tmp.path().join(SAFETY_CONTRACT_SRC_REL_PATH), 0o000);
            let r = check_kernel_validation_bounds(tmp.path());
            assert!(!r.passed);
            assert!(
                r.error
                    .as_deref()
                    .is_some_and(|e| e.contains("Permission denied")),
                "expected safety-contract src error, got: {:?}",
                r.error
            );
        }
    }
}

#[test]
fn workspace_inventory_and_semantic_clippy_edge_cases() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path().canonicalize().expect("canonicalize tempdir");

    // 1. Workspace with member outside workspace root (`../outside_crate`).
    let ws_root = root.join("ws");
    write_file(
        &ws_root,
        "Cargo.toml",
        "[workspace]\nresolver = \"2\"\nmembers = [\"../outside_crate\"]\n",
    );
    write_file(
        &root,
        "outside_crate/Cargo.toml",
        "[package]\nname = \"outside-crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(&root, "outside_crate/src/lib.rs", "pub fn hi() {}\n");

    let inv_err = load_workspace_inventory(&ws_root.join("Cargo.toml"))
        .expect_err("workspace member outside workspace_root must fail");
    assert!(
        inv_err.contains("outside workspace root") || inv_err.contains("not hierarchically below"),
        "unexpected inventory error: {inv_err}"
    );

    // 2. `run_semantic_clippy_check` edge cases:
    //    - `Component::CurDir` (`.`) in `clippy_conf_dir`
    //    - symlinked `target_dir`
    //    - `target_dir` under an unreadable parent directory (Unix non-root)
    let clippy_ws = root.join("clippy_ws");
    write_file(
        &clippy_ws,
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(&clippy_ws, "src/lib.rs", "pub fn ok() {}\n");
    write_file(&clippy_ws, "clippy.toml", "disallowed-types = []\n");

    #[cfg(unix)]
    {
        let real_target = root.join("real_target");
        fs::create_dir_all(&real_target).expect("create real_target");
        let sym_target = root.join("sym_target");
        make_symlink(&real_target, &sym_target);

        let err = run_semantic_clippy_check(
            &clippy_ws.join("Cargo.toml"),
            &clippy_ws.join("."),
            &[],
            &sym_target,
        )
        .expect_err("symlinked target_dir must fail");
        assert!(
            err.contains("target_dir symlink is forbidden"),
            "unexpected symlink target_dir error: {err}"
        );

        if require_non_root_or_skip("arch_check_wave4_coverage chmod 0o000") {
            let locked_parent = root.join("locked_parent");
            fs::create_dir_all(&locked_parent).expect("create locked_parent");
            let _guard = ChmodGuard::set(&locked_parent, 0o000);
            let err = run_semantic_clippy_check(
                &clippy_ws.join("Cargo.toml"),
                &clippy_ws,
                &[],
                &locked_parent.join("target"),
            )
            .expect_err("target_dir under unreadable parent must fail");
            assert!(
                err.contains("symlink_metadata failed for target_dir"),
                "unexpected unreadable target_dir error: {err}"
            );
        }
    }
}

#[test]
fn round47_clock_hygiene_and_multiline_toml_workspace_members() {
    use xtask::arch_check::{check_clock_hygiene, check_no_sim_deps_in_prod_lock};

    // R2-47-P2-1..5 & R2-47-P3-1..2: clock hygiene bypasses & non-FP cases
    let tmp = TempDir::new().expect("tempdir");
    for rel in CLOCK_HYGIENE_TARGETS {
        fs::create_dir_all(tmp.path().join(rel)).expect("create clock hygiene target dir");
    }
    write_file(
        tmp.path(),
        "crates/ucc-core/src/lib.rs",
        r#"
use ucc_contracts::RealClock;
pub fn bypasses() {
    // R2-47-P2-1 (FN): turbofish const generic `<` before `;`, then binary `>` before tuple
    let _ = helper::<{ 1 < 2 }>();
    let _ = deadline > (RealClock, 0).0.now();
    // R2-47-P2-2: unary `!` before tuple projection
    let _ = !(RealClock, 0).0.now().elapsed().is_zero();
    // R2-47-P2-3: UFCS smart-pointer constructors
    let _ = <Box<_> as From<_>>::from((RealClock, 0)).0.now();
    let _ = <Box<(RealClock, i32)>>::new((RealClock, 0)).0.now();
    // R2-47-P2-4: Pin::from
    let _ = std::pin::Pin::from(Box::new((RealClock, 0))).0.now();
    // R2-47-P2-5: loop/block label before UFCS Instant::now
    let _ = 'blk: { break 'blk <std::time::Instant>::now(); };
    // R2-47-P3-1: raw label before tuple projection
    let _ = 'r#blk: { break 'r#blk (RealClock, 0).0.now(); };
    // R2-47-P3-2: Unicode idents adjacent to `if` / `mut`
    match &RealClock {
        &mutα if true => { let _ = mutα.now(); }
    }
    let αif = RealClock;
    let _ = match αif {
        αif if true => αif.now(),
    };
    let Some(c_le) = Some(αif) else { return; };
    let _ = c_le.now();
}
pub fn clean_turbofish_call(c: &RealClock) {
    // R2-47-P2-1 (FP guard): turbofish const generic `>` inside `{}` is still a call, not tuple
    let _ = helper::<{ 2 > 1 }>(c, 2).0.now();
}
"#,
    );
    let report = check_clock_hygiene(tmp.path());
    assert!(
        report.error.is_none(),
        "unexpected clock hygiene error: {:?}",
        report.error
    );
    assert!(!report.passed, "expected clock hygiene violations");
    for expected_snippet in [
        "deadline > (RealClock, 0).0.now()",
        "!(RealClock, 0).0.now()",
        "<Box<_> as From<_>>::from((RealClock, 0)).0.now()",
        "<Box<(RealClock, i32)>>::new((RealClock, 0)).0.now()",
        "std::pin::Pin::from(Box::new((RealClock, 0))).0.now()",
        "<std::time::Instant>::now()",
        "break 'r#blk (RealClock, 0).0.now()",
        "mutα.now()",
        "αif.now()",
        "c_le.now()",
    ] {
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.snippet.contains(expected_snippet)),
            "missing Round 47 violation for `{expected_snippet}`: {:?}",
            report.violations
        );
    }
    // Verify clean_turbofish_call did NOT trigger a false positive even with RealClock arg
    assert!(
        !report
            .violations
            .iter()
            .any(|v| v.snippet.contains("helper::<{ 2 > 1 }>")),
        "unexpected FP on turbofish call: {:?}",
        report.violations
    );

    // R3-47-P2-1: multiline TOML 1.1 `workspace = { \n members = [...] \n }`
    let toml_tmp = TempDir::new().expect("tempdir");
    write_file(
        toml_tmp.path(),
        "Cargo.lock",
        "[[package]]\nname = \"secret-tool\"\nversion = \"0.1.0\"\n",
    );
    write_file(
        toml_tmp.path(),
        "tools/Cargo.toml",
        "workspace = {\n  members = [\"secret-tool\"]\n}\n",
    );
    write_file(
        toml_tmp.path(),
        "tools/secret-tool/Cargo.toml",
        "[package]\nname = \"secret-tool\"\nversion = \"0.1.0\"\n",
    );
    let sim_report = check_no_sim_deps_in_prod_lock(toml_tmp.path());
    assert!(
        !sim_report.passed,
        "multiline TOML 1.1 workspace table in tools/Cargo.toml must discover secret-tool: {:?}",
        sim_report
    );
    assert!(
        sim_report
            .violations
            .iter()
            .any(|v| v.crate_name == "secret-tool"),
        "expected secret-tool violation, got: {:?}",
        sim_report
    );
}

#[test]
fn round48_clock_hygiene_ws_free_keywords_const_generics_unicode_and_r_in() {
    let tmp = TempDir::new().expect("tempdir");
    for rel in CLOCK_HYGIENE_TARGETS {
        fs::create_dir_all(tmp.path().join(rel)).expect("create clock hygiene target dir");
    }
    write_file(
        tmp.path(),
        "crates/ucc-core/src/lib.rs",
        r#"
use ucc_contracts::RealClock;
pub fn r48_bypasses() {
    // R2-48-P2-1: whitespace-free let/match/for before `(`
    let(a, _) = (RealClock, 0);
    let _ = a.now();
    let _ = match(RealClock) { b => b.now() };
    for(c)in [RealClock] { let _ = c.now(); }
    // R2-48-P2-2: const generic `<` inside Box::<...>::new
    let _ = Box::<{ 1 < 2 }>::new((RealClock, 0)).0.now();
    // R2-48-P2-3: whitespace-free `else{` in let-else
    let Some(d) = Some(RealClock) else{ return; };
    let _ = d.now();
    // R2-48-P2-4: let-chain `&&` after Unicode identifier
    if let Some(α) = Some(RealClock) && let Some(e) = Some(α) {
        let _ = e.now();
    }
    // R2-48-P3-1: `for r#in in ...`
    for r#in in [RealClock] {
        let _ = r#in.now();
    }
    // R2-48-P3-2: raw keyword identifier before Instant::now()
    let _ = r#as(std::time::Instant::now());
}
"#,
    );
    let report = check_clock_hygiene(tmp.path());
    assert!(
        report.error.is_none(),
        "unexpected clock hygiene error: {:?}",
        report.error
    );
    assert!(!report.passed, "expected Round 48 clock hygiene violations");
    for expected_snippet in [
        "a.now()",
        "b.now()",
        "c.now()",
        "Box::<{ 1 < 2 }>::new((RealClock, 0)).0.now()",
        "d.now()",
        "e.now()",
        "r#in.now()",
        "r#as(std::time::Instant::now())",
    ] {
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.snippet.contains(expected_snippet)),
            "missing Round 48 violation for `{expected_snippet}`: {:?}",
            report.violations
        );
    }
}

#[test]
fn round49_clock_hygiene_raw_let_chain_unicode_mut_ws_free_ops_and_cfg_test_turbofish() {
    let tmp = TempDir::new().expect("tempdir");
    for rel in CLOCK_HYGIENE_TARGETS {
        fs::create_dir_all(tmp.path().join(rel)).expect("create clock hygiene target dir");
    }
    write_file(
        tmp.path(),
        "crates/ucc-dbus/src/lib.rs",
        r#"
use ucc_contracts::{Clock, RealClock};
pub fn r49_bypasses(flag: bool, r: RealClock, mutα: RealClock) {
    // R2-49-P2-1: raw keyword identifier before `&&` in let-chain
    let r#in = Some(r);
    if let Some(x) = r#in && let Some(y) = Some(x) {
        let _ = y.now();
    }
    // R2-49-P2-2: Unicode ident starting with `mut` after `&`
    let c_mut = &mutα;
    let _ = c_mut.now();
    let (c_tup, _) = (&mutα, 0);
    let _ = c_tup.now();
    // R2-49-P2-3: whitespace-free `as`, `if`, `match`
    let c1 = &r as&dyn Clock;
    let _ = c1.now();
    let _ = (&r as&dyn Clock).now();
    let f = <RealClock as::ucc_contracts::Clock>::now;
    let _ = f(&r);
    let c2 = if!flag { r } else { r };
    let _ = c2.now();
    let c3 = match&r { z => z };
    let _ = c3.now();
}
#[cfg(test)]
fn helper<const N: usize>(_: std::time::Instant) {}
pub fn r49_clean_cfg_test_turbofish() {
    // R2-49-P2-4: #[cfg(test)] statement with const-generic turbofish block must stay masked
    #[cfg(test)]
    helper::<{ 1 + 2 }>(std::time::Instant::now());
}
"#,
    );
    let report = check_clock_hygiene(tmp.path());
    assert!(
        report.error.is_none(),
        "unexpected clock hygiene error: {:?}",
        report.error
    );
    assert!(!report.passed, "expected Round 49 clock hygiene violations");
    for expected_snippet in [
        "y.now()",
        "c_mut.now()",
        "c_tup.now()",
        "c1.now()",
        "(&r as&dyn Clock).now()",
        "<RealClock as::ucc_contracts::Clock>::now",
        "c2.now()",
        "c3.now()",
    ] {
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.snippet.contains(expected_snippet)),
            "missing Round 49 violation for `{expected_snippet}`: {:?}",
            report.violations
        );
    }
    assert!(
        !report
            .violations
            .iter()
            .any(|v| v.snippet.contains("helper::<{ 1 + 2 }>")),
        "unexpected FP on #[cfg(test)] const-generic turbofish call: {:?}",
        report.violations
    );
}

#[test]
fn round50_clock_hygiene_and_safety_contract_systemic_regressions() {
    let tmp = TempDir::new().expect("tempdir");
    for rel in CLOCK_HYGIENE_TARGETS {
        fs::create_dir_all(tmp.path().join(rel)).expect("create clock hygiene target dir");
    }
    write_file(
        tmp.path(),
        "crates/ucc-dbus/src/lib.rs",
        r#"
use ucc_contracts::{Clock, RealClock};
pub struct Wrap { pub c: RealClock }
pub struct IdTraitHelper;
pub trait IdTrait { type Out; }
impl<T> IdTrait for T { type Out = T; }
pub fn r50_bypasses(r: RealClock, w: Wrap) {
    // R2-50-P1-1: closure with struct pattern param `{ .. }` and RealClock param
    let f_struct = |Wrap { .. }: Wrap, c: RealClock| c.now();
    let _ = f_struct(w, r);
    // R2-50-P1-1: #[cfg(test)] closure with struct pattern param must NOT mask following prod code
    #[cfg(test)]
    let _ = |Wrap { .. }: Wrap| ();
    let _ = std::time::Instant::now();
    // R2-50-P2-1: UFCS `<... as::Trait>` where self-type contains `as` inside ident
    type AliasAs = <std::time::Instant as::core::convert::Into<std::time::Instant>>::Output;
    let _ = AliasAs::now();
    // R2-50-P2-2: if-let / match / for header with block expression before outer `{`
    if let Some(x) = { Some(r) } {
        let _ = x.now();
    }
    for y in { [r] } {
        let _ = y.now();
    }
    // R2-50-P2-3: whitespace between `#` and `[` in leading attribute
    # [allow(unused)]
    let a = r;
    let _ = a.now();
}
// R2-50-P2-4 & R2-50-P3-1: #[cfg(test)] on turbofish const-generic `{ ... }` and if-block condition
pub fn r50_clean_cfg_test_cond_block(flag: bool) {
    #[cfg(test)]
    if { flag } {
        let _ = std::time::Instant::elapsed(&std::time::Instant::now());
    }
    #[cfg(test)]
    let _ = core::mem::size_of::<[u8; { 1 + 1 }]>();
}
"#,
    );
    let report = check_clock_hygiene(tmp.path());
    assert!(
        report.error.is_none(),
        "unexpected clock hygiene error: {:?}",
        report.error
    );
    assert!(!report.passed, "expected Round 50 clock hygiene violations");
    for expected_snippet in [
        "c.now()",
        "let _ = std::time::Instant::now();",
        "AliasAs::now()",
        "x.now()",
        "y.now()",
        "a.now()",
    ] {
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.snippet.contains(expected_snippet)),
            "missing Round 50 violation for `{expected_snippet}`: {:?}",
            report.violations
        );
    }
    assert!(
        !report
            .violations
            .iter()
            .any(|v| v.snippet.contains("std::time::Instant::elapsed")),
        "unexpected FP on #[cfg(test)] if-block condition: {:?}",
        report.violations
    );

    // R3-50-P1-1: `#[allow(unused)] pub(crate) use core::include_str;` in safety_contract_isolation
    let tmp_sc = TempDir::new().expect("tempdir");
    write_file(
        tmp_sc.path(),
        "tools/Cargo.toml",
        "[workspace]\nmembers = [\"ucc-safety-contract\"]\n",
    );
    write_file(
        tmp_sc.path(),
        "tools/ucc-safety-contract/Cargo.toml",
        "[package]\nname = \"ucc-safety-contract\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        tmp_sc.path(),
        "tools/ucc-safety-contract/src/lib.rs",
        "#[allow(unused)]\npub(crate)\nuse core::include_str;\n",
    );
    let iso = check_safety_contract_isolation(tmp_sc.path());
    assert!(
        !iso.passed && iso.error.is_none(),
        "expected attr + pub(crate) use include_str violation: {iso:?}"
    );
    assert!(
        iso.violations
            .iter()
            .any(|v| v.contains("include_str") || v.contains("include")),
        "expected include_str diagnostic: {:?}",
        iso.violations
    );
}

#[test]
fn round51_cfg_test_cond_bleed_header_expr_closure_raw_str_raw_as_and_citation_mutations() {
    let tmp = TempDir::new().expect("tempdir");
    for rel in CLOCK_HYGIENE_TARGETS {
        fs::create_dir_all(tmp.path().join(rel)).expect("create clock hygiene target dir");
    }
    write_file(
        tmp.path(),
        "crates/ucc-core/src/lib.rs",
        r##"
use std::time::Instant;
use ucc_contracts::RealClock;

// R2-51-P0-1: cfg(test) must NOT bleed into following prod code via `||` or adjacent block
#[cfg(test)]
fn helper() {}
pub fn after_cfg_fn() {
    let _ = false || { let _ = Instant::now(); true };
}

pub fn cfg_if_adjacent_block() {
    #[cfg(test)]
    if true {}
    {
        let _ = Instant::now();
    }
}

// R2-51-P0-1 paired FP: cfg(test) if with block condition + method call must stay fully masked
pub fn cfg_if_block_cond_method_fp() {
    #[cfg(test)]
    if { Some(1) }.is_some() {
        let _ = Instant::now();
    }
}

// R2-51-P1-1: match/for/if-let header with nested `if flag && true` and `if { true }`
pub fn header_expr_nested_if(flag: bool) {
    match if flag && true { RealClock } else { RealClock } {
        c_match => { let _ = c_match.now(); }
    }
    for c_for in if flag && true { [RealClock] } else { [RealClock] } {
        let _ = c_for.now();
    }
    if let Some(c_blk) = if { true } { Some(RealClock) } else { None } {
        let _ = c_blk.now();
    }
}

// R2-51-P1-2: raw string inside closure param attr must not let cfg(test) bleed into body
pub fn closure_raw_str_param() {
    let _f = |#[cfg(test)] #[doc = r#"\"#] _x: i32| {
        let _ = Instant::now();
    };
}

// R2-51-P2-1: raw identifier `r#as` in qualified self type
pub fn qualified_raw_as_self() {
    let _ = <r#as::RealClock as Default>::default().now();
}
"##,
    );

    let report = check_clock_hygiene(tmp.path());
    assert!(
        report.error.is_none(),
        "unexpected error: {:?}",
        report.error
    );
    assert!(!report.passed, "expected Round 51 clock hygiene violations");

    for expected in [
        "let _ = false || { let _ = Instant::now(); true };",
        "let _ = Instant::now();",
        "c_match.now()",
        "c_for.now()",
        "c_blk.now()",
        "<r#as::RealClock as Default>::default().now()",
    ] {
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.snippet.contains(expected)),
            "missing Round 51 violation `{expected}` in: {:?}",
            report.violations
        );
    }
    // R8-52-P2-1: Verify cfg_if_adjacent_block specifically caught Instant::now() on lines 12..=18
    assert!(
        report
            .violations
            .iter()
            .any(|v| v.line >= 12 && v.line <= 18 && v.snippet.contains("Instant::now()")),
        "missing violation for cfg_if_adjacent_block (lines 12..=18): {:?}",
        report.violations
    );
    // Verify cfg_if_block_cond_method_fp produced NO false positive (line 20-27)
    assert!(
        !report
            .violations
            .iter()
            .any(|v| v.line >= 20 && v.line <= 27),
        "unexpected FP in cfg_if_block_cond_method_fp: {:?}",
        report.violations
    );
    // Verify closure_raw_str_param caught Instant::now() (not masked by trailing param cfg(test))
    assert!(
        report
            .violations
            .iter()
            .any(|v| v.line >= 40 && v.line <= 46 && v.snippet.contains("Instant::now()")),
        "missing violation for closure_raw_str_param: {:?}",
        report.violations
    );

    // R3-51-P1-1, P1-2, P1-3: safety contract citation checks
    let sc_tmp = TempDir::new().expect("tempdir");
    write_file(
        sc_tmp.path(),
        "tools/ucc-safety-contract/src/lib.rs",
        r#"
pub enum SafetySource { Manual }
pub struct SafetyInvariant { pub source: SafetySource, pub citation: String }

pub fn r51_citation_bypasses(mut inv: SafetyInvariant, citation: String) {
    // R3-51-P1-1: struct literal shorthand inside match arm tuple
    let _ = match true {
        true => (0, SafetyInvariant { source: SafetySource::Manual, citation }).1,
        false => inv,
    };
    // R3-51-P1-2: borrow_mut / deref_mut / as_mut on .citation
    let _ = inv.citation.borrow_mut();
    let _ = inv.citation.deref_mut();
    let _ = inv.citation.as_mut();
    // R3-51-P1-3: parenthesized place mutating method
    (inv.citation).clear();
    ((inv.citation)).borrow_mut();
}
"#,
    );
    let sc_rep = check_safety_contract_citations(sc_tmp.path());
    assert!(
        sc_rep.error.is_none(),
        "unexpected error: {:?}",
        sc_rep.error
    );
    assert!(
        !sc_rep.passed,
        "expected Round 51 safety contract citation violations"
    );
    // R8-52-P3-1: assert exact count (6) and distinct line numbers for all 6 bypasses
    assert_eq!(
        sc_rep.violations.len(),
        6,
        "expected exactly 6 Round 51 citation violations, got: {:?}",
        sc_rep.violations
    );
    for (line_marker, needle) in [
        (":8:", "shorthand"),
        (":12:", ".borrow_mut()"),
        (":13:", ".deref_mut()"),
        (":14:", ".as_mut()"),
        (":16:", ".clear()"),
        (":17:", ".borrow_mut()"),
    ] {
        assert!(
            sc_rep
                .violations
                .iter()
                .any(|v| v.contains(line_marker) && v.contains(needle)),
            "missing Round 51 citation violation `{line_marker}` + `{needle}` in: {:?}",
            sc_rep.violations
        );
    }
}

#[test]
fn round52_turbofish_cfg_test_header_for_ref_depth_and_citation_edge_cases() {
    let tmp = TempDir::new().expect("tempdir");
    for rel in CLOCK_HYGIENE_TARGETS {
        fs::create_dir_all(tmp.path().join(rel)).expect("create clock hygiene target dir");
    }
    write_file(
        tmp.path(),
        "crates/ucc-core/src/lib.rs",
        r#"
use std::time::Instant;
use ucc_contracts::RealClock;

// R2-52-P1-1: #[cfg(test)] if cond::<T>() must NOT bleed into following block
pub fn cfg_test_turbofish_if() {
    #[cfg(test)]
    if foo::<u32>() {}
    {
        let _ = Instant::now();
    }
}

// R2-52-P1-2: match/if-let header with turbofish const generic block inside condition
pub fn header_turbofish_const_generic() {
    match if foo::<{ 1 }>() { RealClock } else { RealClock } {
        c_tf => { let _ = c_tf.now(); }
    }
    if let Some(c_tf_if) = if foo::<{ 1 }>() { Some(RealClock) } else { None } {
        let _ = c_tf_if.now();
    }
}

// R2-52-P2-1: #[cfg(test)] if let Struct { x } = .. and range `..` in condition
pub fn cfg_test_if_let_struct_pat_and_range() {
    #[cfg(test)]
    if let Foo { x: 1 } = get_foo() {
        let _ = Instant::now();
    }
    #[cfg(test)]
    for _ in 0..({ 10 }) {
        let _ = Instant::now();
    }
}

// R2-52-P2-2: for loop with &ref pattern binding on RealClock variable
pub fn for_ref_depth_real_clock(cond: bool) {
    let clk = RealClock;
    for &c_ref in &(if cond { [clk] } else { [clk] }) {
        let _ = c_ref.now();
    }
}
"#,
    );
    let report = check_clock_hygiene(tmp.path());
    assert!(
        report.error.is_none(),
        "unexpected error: {:?}",
        report.error
    );
    assert!(!report.passed, "expected Round 52 clock hygiene violations");

    // R2-52-P1-1: Instant::now() in prod block after #[cfg(test)] if foo::<u32>() {}
    assert!(
        report
            .violations
            .iter()
            .any(|v| v.line >= 8 && v.line <= 12 && v.snippet.contains("Instant::now()")),
        "missing R2-52-P1-1 violation: {:?}",
        report.violations
    );
    // R2-52-P1-2 & R2-52-P2-2: c_tf.now(), c_tf_if.now(), and c_ref.now()
    for expected in ["c_tf.now()", "c_tf_if.now()", "c_ref.now()"] {
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.snippet.contains(expected)),
            "missing Round 52 violation `{expected}` in: {:?}",
            report.violations
        );
    }
    // R2-52-P2-1: NO false positives inside cfg_test_if_let_struct_pat_and_range (lines 25..=34)
    assert!(
        !report
            .violations
            .iter()
            .any(|v| v.line >= 25 && v.line <= 34),
        "unexpected FP in cfg_test_if_let_struct_pat_and_range: {:?}",
        report.violations
    );

    // R3-52-P1-1, P2-1, P2-2, P2-3: safety contract citation checks
    let sc_tmp = TempDir::new().expect("tempdir");
    write_file(
        sc_tmp.path(),
        "tools/ucc-safety-contract/src/lib.rs",
        r#"
pub enum SafetySource { Manual }
pub struct SafetyInvariant { pub source: SafetySource, pub citation: String }
pub struct Outer { pub inner: SafetyInvariant }

pub fn r52_citation_checks(mut inv: SafetyInvariant, citation: String, opt: Option<Outer>, x: &i32) {
    // R3-52-P1-1: struct literal shorthand inside match arm array
    let _ = match true {
        true => [SafetyInvariant { source: SafetySource::Manual, citation }],
        false => [inv],
    };
    // R3-52-P2-1: comma-less block match arm followed by `&` ref pattern (NOT shorthand!)
    let _ = match x {
        &1 => { 0 }
        &SafetyInvariant { citation, .. } => 1,
    };
    // R3-52-P2-2: nested struct pattern `Outer { inner: SafetyInvariant { citation, .. } }` (NOT shorthand!)
    if let Some(Outer { inner: SafetyInvariant { citation, .. } }) = opt {
        let _ = citation;
    }
    // R3-52-P2-3: non-place parenthesized expressions with .clear() must NOT FP
    let _ = foo!(inv.citation).clear();
    let _ = (prefix + inv.citation).clear();
}
"#,
    );
    let sc_rep = check_safety_contract_citations(sc_tmp.path());
    assert!(
        sc_rep.error.is_none(),
        "unexpected error: {:?}",
        sc_rep.error
    );
    assert!(!sc_rep.passed, "expected R3-52-P1-1 shorthand violation");
    assert_eq!(
        sc_rep.violations.len(),
        1,
        "expected ONLY the match-arm array shorthand violation (no FPs for R3-52-P2-1/P2-2/P2-3), got: {:?}",
        sc_rep.violations
    );
    assert!(
        sc_rep.violations[0].contains(":9:") && sc_rep.violations[0].contains("shorthand"),
        "expected line 9 shorthand violation, got: {:?}",
        sc_rep.violations
    );
}

#[test]
fn round53_clock_hygiene_and_safety_contract_regressions() {
    // R2-53-P1-1..P1-5 & R2-53-P2-1: clock hygiene
    let tmp = TempDir::new().expect("tempdir");
    for d in [
        "crates/ucc-core/src",
        "crates/ucc-contracts/src",
        "crates/ucc-hardware/src",
        "crates/ucc-daemon-core/src",
        "crates/uccd/src",
        "crates/ucc-dbus/src",
        "crates/ucc-lighting/src",
    ] {
        std::fs::create_dir_all(tmp.path().join(d)).expect("mkdir");
    }
    write_file(
        tmp.path(),
        "crates/ucc-daemon-core/src/r53.rs",
        r#"use std::time::Instant;
struct RealClock;
impl RealClock { fn now(&self) {} }

// R2-53-P1-1 / R8-54-P2-1: valid Rust `0..({ 10 })` and `0.. { ... }` / `match .. { ... }`
#[cfg(test)]
pub fn r53_range_open_test() {
    #[cfg(test)]
    for _ in 0..({ 10 }) {
        let _ = Instant::now();
        break;
    }
}
pub fn r53_after_range_for() {
    #[cfg(test)]
    for _ in 0.. {
        let _ = Instant::now();
        break;
    }
    let _ = Instant::now(); // MUST be caught (line 20)
}
pub fn r53_after_range_match() {
    #[cfg(test)]
    match .. {
        _ => { let _ = Instant::now(); }
    }
    let _ = Instant::now(); // MUST be caught (line 27)
}

// R2-53-P1-2: non-ASCII ident in #[cfg(test)] if α { ... } must NOT bleed into prod
pub fn r53_unicode_if_cond(α: bool) {
    #[cfg(test)]
    if α {
        let _ = Instant::now();
    }
    let _ = Instant::now(); // MUST be caught (line 36)
}

// R2-53-P1-3 / R8-54-P1-1: `#[cfg(test)]` + comparison `>` after turbofish exercises header end
pub fn r53_gt_after_turbofish(a: u32) {
    #[cfg(test)]
    if foo::<u32>() > { a } {
        let _ = Instant::now();
    }
    let _ = Instant::now(); // MUST be caught (line 45)
}

// R2-53-P1-4 / R8-54-P1-1: `#[cfg(test)]` + nested `if let RealClock {} = ...` exercises header end
pub fn r53_nested_if_let_struct_pat(cond: bool) {
    #[cfg(test)]
    if if let RealClock {} = RealClock { cond } else { false } {
        let _ = Instant::now();
    }
    let _ = Instant::now(); // MUST be caught (line 54)
}

// R2-53-P1-5: struct pattern in `let` and `for` binding RealClock
pub fn r53_struct_pat_real_clock() {
    let c_let_pat @ RealClock {} = RealClock;
    let _ = c_let_pat.now();
    for c_for_pat @ RealClock {} in [RealClock] {
        let _ = c_for_pat.now();
    }
}

// R2-53-P2-1: `match` expression as `for` iterator
pub fn r53_for_match_iter(flag: bool) {
    let clk = RealClock;
    for c_match_iter in match flag {
        true => [clk],
        false => [RealClock],
    } {
        let _ = c_match_iter.now();
    }
}
"#,
    );
    let rep = check_clock_hygiene(tmp.path());
    assert!(rep.error.is_none(), "unexpected error: {:?}", rep.error);
    assert!(!rep.passed, "expected Round 53 clock hygiene violations");

    for line in [20usize, 27, 36, 45, 54] {
        assert!(
            rep.violations
                .iter()
                .any(|v| v.line == line && v.snippet.contains("Instant::now()")),
            "missing Instant::now() violation on line {line}, got: {:?}",
            rep.violations
        );
    }
    for expected in ["c_let_pat.now()", "c_for_pat.now()", "c_match_iter.now()"] {
        assert!(
            rep.violations.iter().any(|v| v.snippet.contains(expected)),
            "missing violation `{expected}`, got: {:?}",
            rep.violations
        );
    }
    // R8-54-P2-1: assert exact violation count (5 Instant::now() + 3 .now() + 6 RealClock mentions = 14)
    // and that none of the #[cfg(test)]-guarded Instant::now() lines were flagged.
    let instant_now_lines: Vec<usize> = rep
        .violations
        .iter()
        .filter(|v| v.snippet.contains("Instant::now()"))
        .map(|v| v.line)
        .collect();
    assert_eq!(
        instant_now_lines,
        vec![20, 27, 36, 45, 54],
        "unexpected Instant::now() lines (cfg(test) FP?): {:?}",
        rep.violations
    );
    assert_eq!(
        rep.violations.len(),
        14,
        "expected exactly 14 prod violations (no #[cfg(test)] false positives), got: {:?}",
        rep.violations
    );

    // R3-53-P1-1..P1-4 & R3-53-P2-1..P2-2: safety contract citations
    let sc_tmp = TempDir::new().expect("tempdir");
    write_file(
        sc_tmp.path(),
        "tools/ucc-safety-contract/src/lib.rs",
        r#"
pub enum SafetySource { Manual }
pub struct SafetyInvariant { pub source: SafetySource, pub citation: String }

pub fn r53_sc_checks(
    mut inv: SafetyInvariant,
    mut invs: [SafetyInvariant; 2],
    citation: String,
    cond: bool,
    x: i32,
) {
    // R3-53-P1-1: struct literal shorthand after `as fn()` in call args MUST be caught (line 13)
    let _ = sink(f as fn(), SafetyInvariant { source: SafetySource::Manual, citation });
    // R3-53-P1-2: `(inv.citation).clear()` after `=>` match arrow MUST be caught (line 16)
    match x {
        _ => (inv.citation).clear(),
    }
    // R3-53-P1-3: turbofish, UFCS, and receiver-macro place parens MUST be caught (lines 19-21)
    (get_inv::<u8>(&mut inv).citation).clear();
    (<T as Trait>::get(&mut inv).citation).clear();
    (wrap_inv!(inv).citation).clear();
    // R3-53-P1-4: array-literal indexing with comma inside parens MUST be caught (line 23)
    ([invs[0], invs[1]][0].citation).clear();

    // R3-53-P2-1: comma-less block arm followed by `[SafetyInvariant { citation }] =>` must NOT FP
    match [inv] {
        _ if false => { 0 }
        [SafetyInvariant { citation, .. }] => { let _ = citation; 1 }
    };
    // R3-53-P2-2: comma-less `if cond { ... }` arm followed by struct pattern must NOT FP
    match inv {
        _ if false => if cond { 0 } else { 1 }
        SafetyInvariant { citation, .. } => { let _ = citation; 2 }
    };
}
"#,
    );
    let sc_rep = check_safety_contract_citations(sc_tmp.path());
    assert!(
        sc_rep.error.is_none(),
        "unexpected error: {:?}",
        sc_rep.error
    );
    assert!(!sc_rep.passed, "expected Round 53 citation violations");
    for expected_line in [":13:", ":16:", ":19:", ":20:", ":21:", ":23:"] {
        assert!(
            sc_rep.violations.iter().any(|v| v.contains(expected_line)),
            "missing expected citation violation on {expected_line}, got: {:?}",
            sc_rep.violations
        );
    }
    assert_eq!(
        sc_rep.violations.len(),
        6,
        "expected exactly 6 Round 53 citation violations (no FPs for R3-53-P2-1/P2-2), got: {:?}",
        sc_rep.violations
    );
}

#[test]
fn round54_clock_and_safety_contract_regressions() {
    let tmp = TempDir::new().expect("tempdir");
    for dir in [
        "crates/ucc-core/src",
        "crates/ucc-contracts/src",
        "crates/ucc-hardware/src",
        "crates/ucc-daemon-core/src",
        "crates/uccd/src",
        "crates/ucc-dbus/src",
        "crates/ucc-lighting/src",
    ] {
        std::fs::create_dir_all(tmp.path().join(dir)).expect("mkdir");
    }
    write_file(
        tmp.path(),
        "crates/ucc-daemon-core/src/round54_clock.rs",
        r#"use std::time::Instant;
struct RealClock;
impl RealClock { fn now(&self) {} }
struct FakeClock;
impl FakeClock { fn now(&self) {} }
struct Caller;
impl Caller { fn call(&self, _x: usize) -> [RealClock; 1] { [RealClock] } }

// R2-54-P1-1: #[cfg(test)] for _ in 0.. { ... } followed immediately by `{ prod }`
pub fn r54_range_open_followed_by_block() {
    #[cfg(test)]
    for _ in 0.. {
        let _ = Instant::now();
        break;
    }
    {
        let _ = Instant::now(); // MUST be caught (line 17)
    }
}

// R2-54-P1-2 / R8-55-P1-1: unparenthesized depth-0 HRTB `for<'a>` inside `#[cfg(test)] if` header
pub fn r54_hrtb_in_if_header(f: fn(&u8) -> bool, g: for<'a> fn(&'a u8) -> bool) {
    #[cfg(test)]
    if f as for<'a> fn(&'a u8) -> bool == g {
        let _ = Instant::now();
    }
    let _ = Instant::now(); // MUST be caught (line 27)
}

// R2-54-P1-3: non-ASCII prefix `αif` / `αloop` in `if` header must NOT treat `{` as inner block
pub fn r54_unicode_prefix_kw(αif: bool, αloop: bool) {
    let c_unicode = if αif { RealClock } else { FakeClock };
    let _ = c_unicode.now(); // MUST be caught (line 33)
    let c_unicode2 = if αloop { RealClock } else { FakeClock };
    let _ = c_unicode2.now(); // MUST be caught (line 35)
}

// R2-54-P1-4 & P1-5 / R8-55-P1-2: depth-0 inner block in `if` arm (no comma) and `Caller {}` call
pub fn r54_match_arms(flag: bool, x: i32) {
    let c_arm_if = match x {
        1 => if !{ false } { FakeClock } else { FakeClock }
        2 => RealClock,
        _ => FakeClock,
    };
    let _ = c_arm_if.now(); // MUST be caught (line 45)
    for c_for_arm in match flag {
        true => if !{ false } { [FakeClock] } else { [FakeClock] }
        false => [RealClock],
    } {
        let _ = c_for_arm.now(); // MUST be caught (line 50)
    }
    match RealClock {
        _ if false => Caller {}.call(1),
        c_after_struct_call => {
            let _ = c_after_struct_call.now(); // MUST be caught (line 55)
        }
    }
}

// R2-54-P2-2: `if check(&{ RealClock }) { FakeClock } else { FakeClock }` must NOT be flagged
pub fn r54_if_cond_block_no_fp() {
    let safe_clk = if check(&{ RealClock }) { FakeClock } else { FakeClock };
    let _ = safe_clk.now(); // MUST NOT be flagged
}
"#,
    );
    let rep = check_clock_hygiene(tmp.path());
    assert!(rep.error.is_none(), "unexpected error: {:?}", rep.error);
    assert!(!rep.passed, "expected Round 54 clock hygiene violations");

    for line in [17usize, 27] {
        assert!(
            rep.violations
                .iter()
                .any(|v| v.line == line && v.snippet.contains("Instant::now()")),
            "missing Instant::now() violation on line {line}, got: {:?}",
            rep.violations
        );
    }
    for expected in [
        "c_unicode.now()",
        "c_unicode2.now()",
        "c_arm_if.now()",
        "c_for_arm.now()",
        "c_after_struct_call.now()",
    ] {
        assert!(
            rep.violations.iter().any(|v| v.snippet.contains(expected)),
            "missing violation `{expected}`, got: {:?}",
            rep.violations
        );
    }
    assert!(
        !rep.violations
            .iter()
            .any(|v| v.snippet.contains("safe_clk.now()")),
        "R2-54-P2-2 false positive on safe_clk.now(): {:?}",
        rep.violations
    );
    let instant_now_lines: Vec<usize> = rep
        .violations
        .iter()
        .filter(|v| v.snippet.contains("Instant::now()"))
        .map(|v| v.line)
        .collect();
    assert_eq!(
        instant_now_lines,
        vec![17, 27],
        "expected Instant::now() ONLY on prod lines 17 and 27: {:?}",
        rep.violations
    );

    // R3-54-P1-1..P1-3, P2-1, P2-2: safety contract citations
    let sc_tmp = TempDir::new().expect("tempdir");
    write_file(
        sc_tmp.path(),
        "tools/ucc-safety-contract/src/lib.rs",
        r#"
pub enum SafetySource { Manual }
pub struct SafetyInvariant { pub source: SafetySource, pub citation: String }
struct Caller;

pub fn r54_sc_checks(
    mut inv: SafetyInvariant,
    mut inv2: SafetyInvariant,
    citation: String,
    a: i32,
    b: i32,
) -> String {
    // R3-54-P1-1 / R8-55-P1-2: depth-0 inner block in comma-less `if` arm then next arm pattern MUST NOT FP
    match inv {
        _ if a == 1 => Caller {}.do_it(1),
        _ if a == 0 => if !{ false } { () } else { () }
        SafetyInvariant { citation, .. } => { let _ = citation; }
    }
    // R3-54-P1-1 / R8-55-P1-2: shorthand inside arm body after depth-0 header block MUST be caught
    let _sh = match a {
        0 => if !{ false } {
            SafetyInvariant { source: SafetySource::Manual, citation }
        } else {
            SafetyInvariant { source: SafetySource::Manual, citation: "SPEC-1".to_string() }
        }
        _ => SafetyInvariant { source: SafetySource::Manual, citation: "SPEC-2".to_string() },
    };
    // R3-54-P1-2: `.citation.clone_from(...)` MUST be caught
    inv.citation.clone_from(&citation);
    // R3-54-P1-3: `(if a == b { inv } else { inv2 }.citation).truncate(4)` MUST be caught
    (if a == b { inv } else { inv2 }.citation).truncate(4);
    // R3-54-P1-3: `&mut if a == b { inv } else { inv2 }.citation` MUST be caught
    let _m = &mut if a == b { inv } else { inv2 }.citation;
    // R3-54-P2-1: block `{ citation }` and closure `|SafetyInvariant { citation }: SafetyInvariant|` MUST NOT FP
    let _f = |SafetyInvariant { citation }: SafetyInvariant| citation;
    // R3-54-P2-2: `foo::<[u8; 4]>(inv.citation).truncate(4)` MUST NOT FP (call paren, not place expr)
    foo::<[u8; 4]>(inv.citation).truncate(4);
    { citation }
}
"#,
    );
    let sc_rep = check_safety_contract_citations(sc_tmp.path());
    assert!(
        sc_rep.error.is_none(),
        "unexpected sc error: {:?}",
        sc_rep.error
    );
    assert!(
        !sc_rep.passed,
        "expected Round 54 safety contract violations"
    );
    assert!(
        sc_rep.violations.iter().any(|v| v.contains("clone_from")),
        "R3-54-P1-2: missing clone_from violation: {:?}",
        sc_rep.violations
    );
    assert!(
        sc_rep.violations.iter().any(|v| v.contains("truncate")),
        "R3-54-P1-3: missing parenthesized if-receiver truncate violation: {:?}",
        sc_rep.violations
    );
    assert!(
        sc_rep.violations.iter().any(|v| v.contains("&mut")),
        "R3-54-P1-3: missing &mut if-receiver violation: {:?}",
        sc_rep.violations
    );
    assert!(
        sc_rep
            .violations
            .iter()
            .any(|v| v.contains("non-literal field-init shorthand")),
        "R3-54-P1-1 / R8-55-P1-2: missing shorthand violation in arm body: {:?}",
        sc_rep.violations
    );
    assert_eq!(
        sc_rep.violations.len(),
        4,
        "expected exactly 4 safety contract violations (no FPs from R3-54-P1-1/P2-1/P2-2), got: {:?}",
        sc_rep.violations
    );
}

#[test]
fn round55_clock_and_safety_contract_regressions() {
    let tmp = TempDir::new().expect("tempdir");
    for rel in [
        "crates/ucc-core/src/lib.rs",
        "crates/ucc-contracts/src/lib.rs",
        "crates/uccd/src/lib.rs",
        "crates/ucc-daemon-core/src/lib.rs",
        "crates/ucc-dbus/src/lib.rs",
        "crates/ucc-lighting/src/lib.rs",
    ] {
        write_file(
            tmp.path(),
            rel,
            "pub fn ok() {}
",
        );
    }
    write_file(
        tmp.path(),
        "crates/ucc-hardware/src/r55.rs",
        r#"
use std::time::Instant;
trait Clock { fn now(&self); }
struct RealClock;
struct FakeClock;
impl Clock for RealClock { fn now(&self) {} }
impl Clock for FakeClock { fn now(&self) {} }
struct S { a: i32 }
fn noop() {}

// R2-55-P1-1: comma-less block arm followed by `-1 =>` and `&&ref c =>`
pub fn r55_neg_and_ref_arms(x: i32, cond: bool, fake: &dyn Clock) {
    let c_neg: &dyn Clock = match x {
        0 => { fake }
        -1 => &RealClock,
        _ => fake,
    };
    let _ = c_neg.now();
    match &&RealClock {
        &&_ if cond => { noop() }
        &&ref c_ref => { let _ = c_ref.now(); }
    }
}

// R2-55-P1-2: `as` cast inside `if`/`match` header must NOT truncate header
pub fn r55_as_in_headers(x: u16) {
    let c_if_as = if x as u8 == 0 { RealClock } else { RealClock };
    let _ = c_if_as.now();
    let c_match_as = match x as u8 {
        0 => RealClock,
        _ => RealClock,
    };
    let _ = c_match_as.now();
}

// R2-55-P1-3: non-ASCII keyword-prefixed idents `ifα` / `whereα` must NOT leak `#[cfg(test)]`
pub fn r55_unicode_kw_right_boundary(ifα: bool, whereα: i32) {
    #[cfg(test)]
    if ifα {
        let _ = Instant::now();
    }
    let _ = Instant::now(); // MUST be caught (line 42)
    let _ = (
        #[cfg(test)]
        whereα,
        Instant::now(), // MUST be caught (line 46)
    );
}

// R2-55-P2-1 & P2-2: Unicode/raw block labels and `for S { a: _ } in ...` arm
pub fn r55_labels_and_for_pat_arms(cond: bool) {
    match RealClock {
        _ if cond => 'α: { noop() }
        c_uni_lbl => { let _ = c_uni_lbl.now(); }
    }
    match RealClock {
        _ if cond => 'r#loop: { noop() }
        c_raw_lbl => { let _ = c_raw_lbl.now(); }
    }
    match RealClock {
        _ if cond => for S { a: _ } in [S { a: 1 }] {}
        c_for_pat => { let _ = c_for_pat.now(); }
    }
}

// R2-55-P2-3: comment between `for` and `<'a>` in HRTB
pub fn r55_hrtb_comment(g: for<'a> fn(&'a u8)) {
    #[cfg(test)]
    match g as for /* c */ <'a> fn(&'a u8) {
        _ => { let _ = Instant::now(); }
    }
    let _ = Instant::now(); // MUST be caught (line 72)
}

// R2-55-P2-4: `const { ... }`, `unsafe { ... }`, and `'a: { ... }` blocks
pub fn r55_block_modifiers() {
    let c_const = const { RealClock };
    let _ = c_const.now();
    let c_unsafe = unsafe { RealClock };
    let _ = c_unsafe.now();
    let c_labeled = 'a: { RealClock };
    let _ = c_labeled.now();
}
"#,
    );
    let rep = check_clock_hygiene(tmp.path());
    assert!(rep.error.is_none(), "unexpected error: {:?}", rep.error);
    assert!(!rep.passed, "expected Round 55 clock hygiene violations");
    for expected in [
        "c_neg.now()",
        "c_ref.now()",
        "c_if_as.now()",
        "c_match_as.now()",
        "c_uni_lbl.now()",
        "c_raw_lbl.now()",
        "c_for_pat.now()",
        "c_const.now()",
        "c_unsafe.now()",
        "c_labeled.now()",
    ] {
        assert!(
            rep.violations.iter().any(|v| v.snippet.contains(expected)),
            "missing Round 55 violation `{expected}`, got: {:?}",
            rep.violations
        );
    }
    let instant_now_lines: Vec<usize> = rep
        .violations
        .iter()
        .filter(|v| v.snippet.contains("Instant::now()"))
        .map(|v| v.line)
        .collect();
    assert_eq!(
        instant_now_lines,
        vec![42, 46, 72],
        "expected Instant::now() ONLY on prod lines 42, 46, 72: {:?}",
        rep.violations
    );

    // R3-55-P1-1..P1-4, P2-1..P2-2: safety contract citations
    let sc_tmp = TempDir::new().expect("tempdir");
    write_file(
        sc_tmp.path(),
        "tools/ucc-safety-contract/src/lib.rs",
        r#"
pub enum SafetySource { Manual }
#[derive(PartialEq, Eq)]
pub struct SafetyInvariant { pub source: SafetySource, pub citation: String }
pub struct S { pub a: usize }
pub trait HasConst { const C: SafetyInvariant; }
pub struct Holder;

// R3-55-P1-1: `if a == b { citation }`, `if a > b { citation }`, `if let Some(_) = opt { citation }` MUST NOT FP
pub fn r55_no_fp_if_blocks(a: usize, b: usize, opt: Option<u8>, citation: &'static str) -> &'static str {
    let _1 = if a == b { citation } else { "SPEC-1" };
    let _2 = if a > b { citation } else { "SPEC-2" };
    if let Some(_) = opt { citation } else { "SPEC-3" }
}

// R3-55-P1-2: struct-literal shorthand inside a `match` arm guard MUST be caught
pub fn r55_fn_match_guard(inv: &SafetyInvariant, citation: String) -> bool {
    match inv {
        _ if SafetyInvariant { source: SafetySource::Manual, citation } == *inv => true,
        _ => false,
    }
}

// R3-55-P1-3: `&mut if let &mut true = flag` MUST be caught; `&match &mut *x` MUST NOT FP
pub fn r55_mut_header_checks<'a>(
    flag: &mut bool,
    x: &mut u8,
    a: &'a mut SafetyInvariant,
    b: &'a mut SafetyInvariant,
    ro: &'a SafetyInvariant,
) -> (&'a mut String, &'a String) {
    let m = &mut if let &mut true = flag { a } else { b }.citation;
    let r = &match &mut *x { _ => ro }.citation;
    (m, r)
}

// R3-55-P1-4: `for S { a } in ...` arm shorthand MUST be caught; next arm pattern MUST NOT FP
pub fn r55_for_arm_checks(x: u8, inv: SafetyInvariant, flag: bool, citation: String) {
    match x {
        0 => for S { a } in make(SafetyInvariant { source: SafetySource::Manual, citation }) {
            let _ = a;
        }
        _ => {}
    }
    match inv {
        SafetyInvariant { citation: "a", .. } => for S { a } in if flag { [S { a: 1 }] } else { [S { a: 2 }] } {
            let _ = a;
        }
        SafetyInvariant { citation, .. } => { let _ = citation; }
    }
}

// R3-55-P2-1: UFCS `<Holder as HasConst>::C` after comma-less block arm MUST NOT FP
pub fn r55_ufcs_arm_no_fp(inv: SafetyInvariant) {
    match inv {
        SafetyInvariant { citation: "a", .. } => { let _ = 1; }
        <Holder as HasConst>::C => { let _ = 2; }
        SafetyInvariant { citation, .. } => { let _ = citation; }
    }
}

// R3-55-P2-2: tuple/array/tuple-struct closure parameter patterns MUST NOT FP
pub fn r55_closure_tuple_pat_no_fp() {
    let _f = |(SafetyInvariant { citation, .. },): (SafetyInvariant,)| {
        let _ = citation;
    };
}
"#,
    );
    let sc_rep = check_safety_contract_citations(sc_tmp.path());
    assert!(
        sc_rep.error.is_none(),
        "unexpected sc error: {:?}",
        sc_rep.error
    );
    assert!(
        !sc_rep.passed,
        "expected Round 55 safety contract violations"
    );
    // Expected exactly 3 violations:
    // 1. r55_fn_match_guard (line 19): non-literal field-init shorthand
    // 2. r55_mut_header_checks (line 32): `&mut if let &mut true`
    // 3. r55_for_arm_checks (line 40): shorthand inside `for` iterator
    assert_eq!(
        sc_rep.violations.len(),
        3,
        "expected exactly 3 Round 55 safety contract violations (no FPs, no FNs): {:?}",
        sc_rep.violations
    );
    for expected_line in [":19:", ":32:", ":40:"] {
        assert!(
            sc_rep.violations.iter().any(|v| v.contains(expected_line)),
            "missing Round 55 safety contract violation at `{expected_line}`, got: {:?}",
            sc_rep.violations
        );
    }
}

#[test]
fn round56_clock_and_safety_contract_regressions() {
    // R2-56-P2-1, R2-56-P2-2, R2-56-P2-3: block modifiers in structured bindings, `.await`/`?`,
    // and labeled block `break 'label RealClock;`.
    let tmp = TempDir::new().expect("tempdir");
    for rel in [
        "crates/ucc-core/src/lib.rs",
        "crates/ucc-contracts/src/lib.rs",
        "crates/ucc-daemon-core/src/lib.rs",
        "crates/ucc-hardware/src/lib.rs",
        "crates/uccd/src/lib.rs",
        "crates/ucc-dbus/src/lib.rs",
        "crates/ucc-lighting/src/lib.rs",
    ] {
        write_file(
            tmp.path(),
            rel,
            "pub fn ok() {}
",
        );
    }
    write_file(
        tmp.path(),
        "crates/uccd/src/r56_clock.rs",
        r#"
struct RealClock;
impl RealClock { fn now(&self) {} }
struct FakeClock;
impl FakeClock { fn now(&self) {} }

pub fn r56_block_mod_structured() {
    let (c_tuple, _) = unsafe { (RealClock, 0) };
    let _ = c_tuple.now();
    let c_proj = const { (RealClock, 0) }.0;
    let _ = c_proj.now();
    let c_idx = unsafe { [RealClock] }[0];
    let _ = c_idx.now();
    let [c_arr] = const { [RealClock] };
    let _ = c_arr.now();
    for c_for in const { [RealClock] } {
        let _ = c_for.now();
    }
}

pub async fn r56_async_try_and_labeled_break(cond: bool) -> Result<(), ()> {
    let c_async = async { RealClock }.await;
    let _ = c_async.now();
    let c_async_move = async move { RealClock }.await;
    let _ = c_async_move.now();
    let c_try = try { RealClock }?;
    let _ = c_try.now();
    let c_lbl = 'a: {
        break 'a RealClock;
    };
    let _ = c_lbl.now();
    let c_lbl_cond = 'b: {
        if cond {
            break 'b RealClock;
        }
        FakeClock
    };
    let _ = c_lbl_cond.now();
    Ok(())
}
"#,
    );
    let rep = check_clock_hygiene(tmp.path());
    assert!(rep.error.is_none(), "unexpected error: {:?}", rep.error);
    assert!(!rep.passed, "expected Round 56 clock hygiene violations");
    for expected in [
        "c_tuple.now()",
        "c_proj.now()",
        "c_idx.now()",
        "c_arr.now()",
        "c_for.now()",
        "c_async.now()",
        "c_async_move.now()",
        "c_try.now()",
        "c_lbl.now()",
        "c_lbl_cond.now()",
    ] {
        assert!(
            rep.violations.iter().any(|v| v.snippet.contains(expected)),
            "Round 56 missing clock violation `{expected}`: {:?}",
            rep.violations
        );
    }

    // R3-56-P1-1..P1-6, R3-56-P2-1..P2-2, R8-56-P2-3: safety contract citations & epistemic hygiene
    let sc_tmp = TempDir::new().expect("tempdir");
    write_file(
        sc_tmp.path(),
        "tools/ucc-safety-contract/Cargo.toml",
        "[package]\nname = \"ucc-safety-contract\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        sc_tmp.path(),
        "tools/ucc-safety-contract/src/lib.rs",
        r#"
pub enum SafetySource { Manual }
pub struct SafetyInvariant { pub source: SafetySource, pub citation: String }
pub struct Foo { pub a: u8 }

// R3-56-P1-1 FN: match scrutinee with `==` + shorthand in guard MUST be caught
pub fn bypass_guard(a: usize, b: usize, inv: &SafetyInvariant, citation: String) -> bool {
    match a == b {
        true if SafetyInvariant { source: SafetySource::Manual, citation } == *inv => true,
        _ => false,
    }
}

// R3-56-P1-1 FP: match scrutinee ending with block + destructuring arm pattern MUST NOT FP
pub fn fp_match_arm(flag: bool, a: SafetyInvariant, b: SafetyInvariant) {
    match if flag { a } else { b } {
        SafetyInvariant { citation, .. } => { let _ = citation; }
    }
}

// R3-56-P1-2 FP: `if let` struct pattern returning `citation` MUST NOT FP
pub fn fp_if_let_struct_pat(x: Foo, citation: &'static str) -> &'static str {
    if let Foo { a: 1 } = x { citation } else { "SPEC-1" }
}

// R3-56-P1-3 FN: leading `|` on match arm + bitwise `|` in guard MUST be caught
pub fn bypass_leading_pipe_guard(inv: &SafetyInvariant, citation: String) -> bool {
    match inv {
        | _ if SafetyInvariant { source: SafetySource::Manual, citation }.citation.len() | 1 != 0 => true,
        _ => false,
    }
}

// R3-56-P1-4 FN: nested `else` inside `if` header under `&mut` MUST be caught
pub fn bypass_nested_else_mut<'a>(
    c1: bool,
    c2: bool,
    flag: bool,
    a: &'a mut SafetyInvariant,
    b: &'a mut SafetyInvariant,
) -> &'a mut String {
    &mut if if c1 { c2 } else { false } && flag { a } else { b }.citation
}

// R3-56-P1-5 FN: labeled block receiver `&mut 'blk: { a }.citation` MUST be caught
pub fn bypass_labeled_block_mut<'a>(a: &'a mut SafetyInvariant) -> &'a mut String {
    &mut 'blk: { a }.citation
}

// R3-56-P2-1 FP: nested `if` inside match guard returning `citation` MUST NOT FP
pub fn fp_nested_if_in_guard(x: u8, cond: bool, citation: &'static str, s: &str) -> bool {
    match x {
        _ if if cond { citation } else { "SPEC-1" } == s => true,
        _ => false,
    }
}

// R3-56-P2-2 FP: closure parameter destructuring after `fn() -> ()` param MUST NOT FP
pub fn fp_closure_after_fn_ptr() {
    let _f = |cb: fn() -> (), (SafetyInvariant { citation, .. },): (SafetyInvariant,)| {
        let _ = (cb, citation);
    };
}

// R3-56-P1-6 FN: raw `r"\u{"` must NOT swallow subsequent `"crates/ucc-hardware"`
pub fn hide_epistemic_path() -> &'static str {
    let _ = r"\u{";
    "crates/ucc-hardware"
}
"#,
    );
    let sc_rep = check_safety_contract_citations(sc_tmp.path());
    assert!(
        sc_rep.error.is_none(),
        "unexpected error: {:?}",
        sc_rep.error
    );
    assert_eq!(
        sc_rep.violations.len(),
        4,
        "Round 56 expected exactly 4 safety contract violations (no FPs): {:?}",
        sc_rep.violations
    );
    for expected_line in [":9:", ":29:", ":42:", ":47:"] {
        assert!(
            sc_rep.violations.iter().any(|v| v.contains(expected_line)),
            "Round 56 missing safety contract violation on line {expected_line}: {:?}",
            sc_rep.violations
        );
    }

    let ep_rep = check_safety_contract_isolation(sc_tmp.path());
    assert!(
        ep_rep.error.is_none(),
        "unexpected isolation error: {:?}",
        ep_rep.error
    );
    assert!(
        !ep_rep.passed
            && ep_rep
                .violations
                .iter()
                .any(|v| v.contains("crates/ucc-hardware")),
        "R3-56-P1-6: raw `\\u{{` must not hide `crates/ucc-hardware`: {:?}",
        ep_rep.violations
    );
    // R8-57-P1-1: verify signed hex escapes in an isolated fixture with ZERO literal forbidden paths
    let signed_tmp = TempDir::new().expect("tempdir");
    write_file(
        signed_tmp.path(),
        "tools/ucc-safety-contract/Cargo.toml",
        "[package]\nname = \"ucc-safety-contract\"\nversion = \"1.2.0\"\n",
    );
    write_file(
        signed_tmp.path(),
        "tools/ucc-safety-contract/src/lib.rs",
        r#"pub fn signed_hex_no_decode() -> &'static str { "\u{+63}rates/ucc-hardware" }"#,
    );
    let signed_ep = check_safety_contract_isolation(signed_tmp.path());
    assert!(
        signed_ep.passed && signed_ep.violations.is_empty(),
        "R8-57-P1-1: signed hex escapes must not decode to crates/ucc-hardware in isolated fixture: {:?}",
        signed_ep.violations
    );

    // R10-56-P2-1 & R8-56-P2-3: TOML 1.0 multiline/escaped sim-dep detection & signed-hex rejection
    let lock_tmp = TempDir::new().expect("tempdir");
    write_file(
        lock_tmp.path(),
        "Cargo.lock",
        concat!(
            "[[package]]\n",
            "name = \"\"\"proptest\"\"\"\n",
            "version = \"1.0.0\"\n",
            "[[package]]\n",
            "name = \"\\u0070roptest\"\n",
            "version = \"1.0.1\"\n",
            "[[package]]\n",
            "name = \"\\u+070roptest\"\n",
            "version = \"1.0.2\"\n",
        ),
    );
    let lock_rep = check_no_sim_deps_in_prod_lock(lock_tmp.path());
    assert!(
        !lock_rep.passed && lock_rep.violations.len() == 2,
        "R10-56-P2-1 / R8-56-P2-3: multiline and \\u0070 proptest must be caught (2 hits), \\u+070 rejected: {:?}",
        lock_rep.violations
    );
}

#[test]
fn round57_clock_safety_contract_and_epistemic_regressions() {
    // R2-57-P1-1, P1-2, P2-1, P2-2, P2-3: multi-branch labeled blocks, label shadowing,
    // nested breaks, raw/non-raw label equivalence, and `loop` / `'lbl: loop`.
    let tmp = TempDir::new().expect("tempdir");
    for rel in [
        "crates/ucc-core/src/lib.rs",
        "crates/ucc-contracts/src/lib.rs",
        "crates/ucc-hardware/src/lib.rs",
        "crates/ucc-daemon-core/src/lib.rs",
        "crates/ucc-dbus/src/lib.rs",
        "crates/ucc-lighting/src/lib.rs",
    ] {
        write_file(
            tmp.path(),
            rel,
            "pub fn ok() {}
",
        );
    }
    write_file(
        tmp.path(),
        "crates/uccd/src/r57_clock.rs",
        r#"
struct RealClock;
impl RealClock { fn now(&self) {} }
struct FakeClock;
impl FakeClock { fn now(&self) {} }

pub fn r57_clock_checks(cond: bool) {
    // R2-57-P1-1: multi-branch labeled block in tuple destructuring MUST be caught (line 6)
    let (c_tup, _) = 'blk: { if cond { break 'blk (RealClock, 1); } (FakeClock, 2) };
    let _ = c_tup.now();

    // R2-57-P1-1: multi-branch labeled block in tuple projection `.0` MUST be caught (line 10)
    let c_proj = ('blk: { if cond { break 'blk (RealClock, 1); } (FakeClock, 2) }).0;
    let _ = c_proj.now();

    // R2-57-P1-1: multi-branch labeled block in array indexing `[0]` MUST be caught (line 14)
    let c_idx = ('blk: { if cond { break 'blk [RealClock]; } [FakeClock] })[0];
    let _ = c_idx.now();

    // R2-57-P1-1: multi-branch labeled block in `for` iterator MUST be caught (line 18)
    for c_for in 'blk: { if cond { break 'blk [RealClock]; } [FakeClock] } {
        let _ = c_for.now();
    }

    // R2-57-P1-2: shadowed inner `'blk:` label MUST NOT FP
    let c_shadow = 'blk: {
        let _inner = 'blk: { break 'blk RealClock; };
        FakeClock
    };
    let _ = c_shadow.now();

    // R2-57-P2-1: nested `break 'blk` inside a break expression MUST be caught (line 30)
    let c_nested = 'blk: { break 'blk Some(break 'blk RealClock); };
    let _ = c_nested.now();

    // R2-57-P2-2: raw vs non-raw label equivalence (`'r#blk` vs `'blk`) MUST be caught (line 34, 38)
    let c_raw1 = 'r#blk: { break 'blk RealClock; };
    let _ = c_raw1.now();
    let c_raw2 = 'blk: { break 'r#blk RealClock; };
    let _ = c_raw2.now();

    // R2-57-P2-3: `loop { break RealClock; }` and `'lp: loop { break 'lp RealClock; }` MUST be caught
    let c_loop = loop { break RealClock; };
    let _ = c_loop.now();
    let c_lbl_loop = 'lp: loop { break 'lp RealClock; };
    let _ = c_lbl_loop.now();

    // R2-57-P2-3: nested unlabeled `loop` break MUST NOT leak to outer `loop`
    let c_nested_loop_safe = loop {
        let _inner = loop { break RealClock; };
        break FakeClock;
    };
    let _ = c_nested_loop_safe.now();
}
"#,
    );
    let rep = check_clock_hygiene(tmp.path());
    assert!(rep.error.is_none(), "unexpected error: {:?}", rep.error);
    assert_eq!(
        rep.violations.len(),
        9,
        "Round 57 expected exactly 9 clock hygiene violations (no FPs): {:?}",
        rep.violations
    );
    for expected in [
        "c_tup.now()",
        "c_proj.now()",
        "c_idx.now()",
        "c_for.now()",
        "c_nested.now()",
        "c_raw1.now()",
        "c_raw2.now()",
        "c_loop.now()",
        "c_lbl_loop.now()",
    ] {
        assert!(
            rep.violations.iter().any(|v| v.snippet.contains(expected)),
            "Round 57 missing clock hygiene violation `{expected}`: {:?}",
            rep.violations
        );
    }

    // R3-57-P1-1, P1-2, P1-3, P2-1, P2-2: raw string epistemic isolation + safety contract context
    let sc_tmp = TempDir::new().expect("tempdir");
    write_file(
        sc_tmp.path(),
        "tools/ucc-safety-contract/Cargo.toml",
        "[package]\nname = \"ucc-safety-contract\"\nversion = \"1.2.0\"\n",
    );
    write_file(
        sc_tmp.path(),
        "tools/ucc-safety-contract/src/lib.rs",
        r#"
pub enum SafetySource { Manual }
pub struct SafetyInvariant { pub source: SafetySource, pub citation: String }

// R3-57-P2-1: const-generic `{ 1 + 2 }` block in struct decl MUST NOT FP
pub struct GenericConst<const N: usize = { 1 + 2 }> {
    pub citation: String,
}

pub fn r57_sc_checks(opt: Option<SafetyInvariant>, inv: SafetyInvariant, citation: String, n: usize) {
    // R3-57-P1-2: shorthand after block-terminated `fn` item MUST be caught (line 13)
    fn helper() {}
    let _ = SafetyInvariant { source: SafetySource::Manual, citation };

    // R3-57-P1-3: `match` with `if let` scrutinee — guard shorthand MUST be caught (line 17), arm pattern MUST NOT FP
    match if let Some(x) = opt { x } else { inv } {
        _ if SafetyInvariant { source: SafetySource::Manual, citation } == inv => {}
        SafetyInvariant { citation, .. } => { let _ = citation; }
    }

    // R3-57-P2-2: `for _ in 0..n >> 1 { citation }` MUST NOT FP
    for _ in 0..n >> 1 {
        citation
    }
}

// R3-57-P1-1: raw Windows-style strings MUST be preserved and caught by epistemic isolation
pub fn raw_win_paths() -> (&'static str, &'static str) {
    (r"specs\hardware", r"..\tools/ucc-spec-gen")
}
"#,
    );
    let sc_rep = check_safety_contract_citations(sc_tmp.path());
    assert!(
        sc_rep.error.is_none(),
        "unexpected error: {:?}",
        sc_rep.error
    );
    assert_eq!(
        sc_rep.violations.len(),
        2,
        "Round 57 expected exactly 2 safety contract violations (no FPs): {:?}",
        sc_rep.violations
    );
    for expected in [":13:", ":17:"] {
        assert!(
            sc_rep.violations.iter().any(|v| v.contains(expected)),
            "Round 57 missing safety contract violation at {expected}: {:?}",
            sc_rep.violations
        );
    }

    let ep_rep = check_safety_contract_isolation(sc_tmp.path());
    assert!(
        ep_rep.error.is_none(),
        "unexpected error: {:?}",
        ep_rep.error
    );
    assert!(
        ep_rep
            .violations
            .iter()
            .any(|v| v.contains("specs/hardware"))
            && ep_rep
                .violations
                .iter()
                .any(|v| v.contains("tools/ucc-spec-gen")),
        "R3-57-P1-1: raw Windows-style paths must be caught by epistemic isolation: {:?}",
        ep_rep.violations
    );

    // R8 OBS-2 / R8-58-P2-2: verify `\U+0000070` in Cargo.lock does not decode to `proptest`
    // and assert exact `packages_scanned` count so dropped entries cannot mask a pass.
    let lock_tmp = TempDir::new().expect("tempdir");
    write_file(
        lock_tmp.path(),
        "Cargo.lock",
        "[[package]]\nname = \"\\U+0000070roptest\"\nversion = \"1.0.0\"\n",
    );
    let lock_rep = check_no_sim_deps_in_prod_lock(lock_tmp.path());
    assert!(
        lock_rep.passed && lock_rep.violations.is_empty() && lock_rep.packages_scanned == 1,
        "R8-58-P2-2: malformed signed \\U+0000070 escape must not decode to proptest (scanned={}): {:?}",
        lock_rep.packages_scanned,
        lock_rep.violations
    );
}

#[test]
fn round58_clock_safety_contract_and_epistemic_regressions() {
    // 1. Clock hygiene Round 58 R2 regressions (P1-1, P1-2, P1-3, P2-1, P2-2, P2-3)
    let tmp = TempDir::new().expect("tempdir");
    for rel in [
        "crates/ucc-contracts/src/lib.rs",
        "crates/ucc-core/src/lib.rs",
        "crates/ucc-hardware/src/lib.rs",
        "crates/ucc-daemon-core/src/lib.rs",
        "crates/ucc-dbus/src/lib.rs",
        "crates/ucc-lighting/src/lib.rs",
    ] {
        write_file(tmp.path(), rel, "pub fn ok() {}\n");
    }
    write_file(
        tmp.path(),
        "crates/uccd/src/r58_clock.rs",
        r#"struct RealClock;

pub fn r58_p1_1_unlabeled_break_in_labeled_loop() {
    let c = 'lbl: loop {
        break RealClock;
    };
    let _ = c.now();
}

pub fn r58_p1_2_match_multibranch_tuple(cond: bool, fake_clock: u32) {
    match 'blk: {
        if cond {
            break 'blk (RealClock, 0);
        }
        (fake_clock, 1)
    } {
        (c, _) => {
            let _ = c.now();
        }
    }
}

pub fn r58_p1_3_inline_block_tuple_proj(cond: bool, fake_clock: u32) {
    let _ = ('blk: {
        let _x = 1;
        if cond {
            break 'blk (RealClock, 0);
        }
        (fake_clock, 1)
    }).0.now();
}

pub fn r58_p2_1_hrtb_for_in_loop() {
    let c = loop {
        let _f: for<'a> fn(&'a u8) = |_| ();
        if true {}
        {
            break RealClock;
        }
    };
    let _ = c.now();
}

pub fn r58_p2_2_shadowed_labeled_for_iter(fake_clock: u32) {
    let c = 'lbl: {
        'lbl: for _ in {
            break 'lbl RealClock;
            0..1
        } {
            break 'lbl;
        }
        fake_clock
    };
    let _ = c.now();
}

pub fn r58_p2_3_break_in_if_and_match_header() {
    let c1 = loop {
        if break RealClock {
            let _ = 1;
        }
    };
    let _ = c1.now();
    let c2 = 'lbl: {
        match break 'lbl RealClock {
            _ => {}
        }
    };
    let _ = c2.now();
}
"#,
    );
    let rep = check_clock_hygiene(tmp.path());
    assert!(
        !rep.passed && rep.violations.len() == 7,
        "R2-58: expected exactly 7 clock violations, got {}: {:?}",
        rep.violations.len(),
        rep.violations
    );

    // 2. Safety contract isolation R3-58-P1-1: char/byte-char literal `'"'` must not invert string parity
    let iso_tmp = TempDir::new().expect("tempdir");
    write_file(
        iso_tmp.path(),
        "tools/ucc-safety-contract/Cargo.toml",
        "[package]\nname = \"ucc-safety-contract\"\nversion = \"1.2.0\"\n",
    );
    write_file(
        iso_tmp.path(),
        "tools/ucc-safety-contract/src/lib.rs",
        "pub const Q: char = '\"';\npub const P: &str = \"specs\\x2fhardware\";\n",
    );
    write_file(
        iso_tmp.path(),
        "tools/ucc-safety-contract/src/byte_q.rs",
        "pub const BQ: u8 = b'\"';\npub const P2: &str = \"specs\\x2fhardware\";\n",
    );
    let iso_rep = check_safety_contract_isolation(iso_tmp.path());
    let hw_hits = iso_rep
        .violations
        .iter()
        .filter(|v| v.contains("specs/hardware"))
        .count();
    assert!(
        !iso_rep.passed && hw_hits == 2,
        "R3-58-P1-1 / R8-60-P2-1: separate char `'\"'` and byte `b'\"'` files must both catch escaped specs/hardware (got {hw_hits}): {:?}",
        iso_rep.violations
    );

    // 3. Safety contract citations R3-58-P2-1 (HRTB for<'a>), R3-58-P2-2 (const-generic `<`),
    //    R3-58-P3-1 (macro invocation `id! { () }` in where-predicate) — zero false positives
    let cit_tmp = TempDir::new().expect("tempdir");
    write_file(
        cit_tmp.path(),
        "tools/ucc-safety-contract/src/lib.rs",
        r#"
pub enum SafetySource { KernelDoc }
pub struct SafetyInvariant { pub citation: &'static str }
pub const INV: SafetyInvariant = SafetyInvariant { citation: "DOC-1" };
pub fn f_hrtb(citation: &str) -> Foo<Item = for<'a> fn(&'a str)> { citation }
pub struct S_hrtb<T: Trait<Item = for<'a> fn(&'a str)>> { citation: &'static str, _t: T }
pub fn f_const_lt(citation: &str) -> Foo<{ 1 }, { 1 < 2 }> { citation }
pub struct S_const_lt<const A: bool = { 1 < 2 }> { citation: String }
pub fn f_pat_const_lt(x: Out, y: Foo<{ 1 < 2 }>) {
    let <T as Trait<Assoc = [u8; (1 < 2 && 3 < 4) as usize]>>::Out { citation } = x;
    let Foo<{ 1 < 2 }> { citation } = y;
    let _ = citation;
}
pub fn f_where_macro(citation: &str) -> &str where id! { () }: Copy { citation }
"#,
    );
    let cit_rep = check_safety_contract_citations(cit_tmp.path());
    assert!(
        cit_rep.passed && cit_rep.violations.is_empty(),
        "R3-58-P2-1/P2-2/P3-1: valid HRTB, const-generic `<`, and macro in where must not false-positive: {:?}",
        cit_rep.violations
    );
}

#[test]
fn round59_clock_safety_contract_and_toml_regressions() {
    // 1. Clock hygiene R2-59-P1-1, P1-2, P1-3, P2-1, P2-2 (7 violations) + P1-4 (0 FP)
    let tmp = TempDir::new().expect("tempdir");
    write_file(
        tmp.path(),
        "crates/uccd/src/r59_clock.rs",
        r#"
use std::time::Instant;

struct S { f: () }
trait T {}
impl T for S {}

pub fn r59_p1_1_break_if_and_match(flag: bool) {
    let c1 = loop {
        break if flag { RealClock } else { RealClock };
    };
    let _ = c1.now();
    let c2 = 'blk: {
        break 'blk match flag {
            true => RealClock,
            false => RealClock,
        };
    };
    let _ = c2.now();
}

pub fn r59_p1_2_for_macro_and_and_header(a: bool, b: bool) {
    let c = loop {
        let _ = stringify!(for x in y);
        let _ = S { f: break RealClock };
    };
    let _ = c.now();
}

pub fn r59_p1_2_while_and_and_non_empty_break_benign(a: bool, b: bool, mock: MockClock) {
    // R8-60-P2-4: discriminative cond_let=false check; if `while a && b` fails to skip its body,
    // the inner `break RealClock` would leak into the outer loop and cause a false positive.
    let c = loop {
        while a && b {
            break RealClock;
        }
        break mock;
    };
    let _ = c.now();
}

pub fn r59_p1_3_impl_for_inside_loop() {
    let c = loop {
        trait LocalT {}
        struct LocalS { f: () }
        impl LocalT for LocalS {}
        let _ = LocalS { f: break RealClock };
    };
    let _ = c.now();
}

pub fn r59_p2_1_labeled_break_in_for_iter() {
    let c = 'a: loop {
        for _ in 0..break 'a RealClock::default() {
            let _ = 0;
        }
    };
    let _ = c.now();
    // R8-60-P3-1: shadowed label on inner `for` loop still evaluates iterator in outer `'a` scope.
    let c_shadow = 'a: loop {
        'a: for _ in 0..break 'a RealClock::default() {
            let _ = 0;
        }
    };
    let _ = c_shadow.now();
}

pub fn r59_p2_2_if_tuple_destructure(flag: bool) {
    match if flag { (RealClock, 0) } else { (RealClock, 1) } {
        (c, _) => {
            let _ = c.now();
        }
    }
    let (c2, _) = if flag { (RealClock, 0) } else { (RealClock, 1) };
    let _ = c2.now();
}

pub fn r59_p1_4_benign_discarded_real_clock_in_block_tuple(mock: MockClock) {
    ({
        let _ = RealClock;
        mock
    }, 0)
        .0
        .now();
}
"#,
    );
    let rep = check_clock_hygiene(tmp.path());
    assert!(
        !rep.passed && rep.violations.len() == 8,
        "R2-59: expected exactly 8 clock violations (0 FP on P1-4 and while a && b), got {}: {:?}",
        rep.violations.len(),
        rep.violations
    );

    // 2. Safety contract R3-59-P1-1 (HRTB bypass caught), P2-1 (sibling struct pattern 0 FP),
    //    P2-2 (Option<&str> private field & 2nd param 0 FP), P3-1 (macro in struct where 0 FP)
    let cit_tmp = TempDir::new().expect("tempdir");
    write_file(
        cit_tmp.path(),
        "tools/ucc-safety-contract/src/lib.rs",
        r#"
pub enum SafetySource { Datasheet }
pub struct SafetyInvariant {
    pub source: SafetySource,
    pub citation: &'static str,
}
pub const OK_INV: SafetyInvariant = SafetyInvariant {
    source: SafetySource::Datasheet,
    citation: "DOC-59",
};
pub struct Outer { pub a: u8 }
struct Helper {
    citation: Option<&'static str>,
}
fn log_entry(id: u32, citation: Option<&str>) {
    let _ = (id, citation);
}
struct WithMacroWhere<T>
where
    my_ty! { T }: Sized,
{
    citation: String,
    _t: T,
}
pub fn destructure_pair(outer: Outer, inv: SafetyInvariant) -> &'static str {
    let (Outer { a: _ }, SafetyInvariant { citation }) = (outer, inv);
    citation
}
fn take_with_hrtb(_: for<'a> fn(&'a str), inv: SafetyInvariant) -> SafetyInvariant {
    inv
}
pub fn bypass_hrtb(citation: &'static str) -> SafetyInvariant {
    take_with_hrtb(
        (|_| {}) as for<'a> fn(&'a str),
        SafetyInvariant { source: SafetySource::Datasheet, citation },
    )
}
"#,
    );
    let cit_rep = check_safety_contract_citations(cit_tmp.path());
    assert!(
        !cit_rep.passed && cit_rep.violations.len() == 1,
        "R3-59: expected exactly 1 violation (bypass_hrtb) and 0 FPs, got {}: {:?}",
        cit_rep.violations.len(),
        cit_rep.violations
    );

    // 3. R4-59-P3-4: malformed header / empty LHS in safety-contract manifest checkers must not FP
    let ws_tmp = TempDir::new().expect("tempdir");
    write_file(
        ws_tmp.path(),
        "tools/Cargo.toml",
        "[workspace]\nmembers = [\"ucc-safety-contract\"]\n[workspace.dependencies]\n= \"x\"\n[]\nworkspace.dependencies = \"y\"\n",
    );
    write_file(
        ws_tmp.path(),
        "tools/ucc-safety-contract/Cargo.toml",
        "[package]\nname = \"ucc-safety-contract\"\nversion = \"1.2.0\"\n[dependencies]\n= \"x\"\n",
    );
    write_file(
        ws_tmp.path(),
        "tools/ucc-safety-contract/src/lib.rs",
        "pub fn ok() {}\n",
    );
    let ws_rep = check_safety_contract_isolation(ws_tmp.path());
    assert!(
        ws_rep.passed && ws_rep.violations.is_empty(),
        "R4-59-P3-4: malformed header/empty LHS in workspace/safety-contract manifests must not FP: {:?}",
        ws_rep.violations
    );
    let sc_v = check_safety_contract_manifest_content("[dependencies]\n= \"x\"\n");
    assert!(
        sc_v.is_empty(),
        "R4-59-P3-4: malformed empty LHS under [dependencies] must not FP: {sc_v:?}"
    );
}

#[test]
fn round60_clock_hygiene_and_safety_contract_regressions() {
    // 1. Clock hygiene R2-60-P1-1, P1-2, P1-3, P1-4, P2-1, P2-2
    let tmp = TempDir::new().expect("tempdir");
    write_file(
        tmp.path(),
        "crates/uccd/src/r60_clock.rs",
        r#"
use std::time::Instant;

struct Wrap<T>(T);
fn wrap<T>(x: T) -> Wrap<T> { Wrap(x) }

// R2-60-P1-1: `if`/`match` prefix followed by another statement/suffix must NOT unwrap as whole expr (0 FP)
pub fn r60_p1_1_benign_prefix_if_and_match(flag: bool, mock: MockClock) {
    let c1 = {
        if flag { RealClock } else { RealClock };
        mock
    };
    let _ = c1.now();
    let c2 = {
        match flag { true => RealClock, false => RealClock };
        mock
    };
    let _ = c2.now();
    // R2-60-P2-1: ExprWithBlock statement without semicolon followed by benign tail (0 FP)
    let c3 = {
        if flag { let _ = RealClock; }
        mock
    };
    let _ = c3.now();
}

// R2-60-P1-2: non-transparent call wrapping RealClock inside projected tuple must NOT FP (0 FP)
pub fn r60_p1_2_benign_wrapped_in_tuple() {
    let _ = (wrap(RealClock), 0).0.now();
}

// R2-60-P1-3: `as Option<u8>` in `if`/`match` header (violation #1) + `as usize < y` (violation #2)
pub fn r60_p1_3_as_generic_and_lt_header(x: u8, y: usize) {
    let c1 = match x as Option<u8> {
        _ => RealClock,
    };
    let _ = c1.now();
    let c2 = if (x as usize) < y { RealClock } else { RealClock };
    let _ = c2.now();
}

// R2-60-P1-4: `break` inside match guard stops at `=>` (violation #3)
pub fn r60_p1_4_break_in_match_guard(v: Option<u8>) {
    let c = loop {
        match v {
            Some(_) if { break RealClock; true } => (),
            _ => (),
        }
    };
    let _ = c.now();
}

// R2-60-P2-1: ExprWithBlock without semicolon followed by RealClock tail (violation #4)
pub fn r60_p2_1_block_tail_after_if(flag: bool) {
    let c = {
        if flag { let _ = 1; }
        RealClock
    };
    let _ = c.now();
}

// R2-60-P2-2: direct `.now()` on block, `if`, `match`, and `if`-tuple projection (violations #5..#8)
pub fn r60_p2_2_direct_block_and_ctrl_now(flag: bool, x: u8) {
    let _ = { RealClock }.now();
    let _ = if flag { RealClock } else { FakeClock }.now();
    let _ = match x { _ => RealClock }.now();
    let _ = if flag { (RealClock, 0) } else { (FakeClock, 0) }.0.now();
}
"#,
    );
    let rep = check_clock_hygiene(tmp.path());
    assert!(
        !rep.passed && rep.violations.len() == 8,
        "R2-60: expected exactly 8 clock violations (0 FPs on P1-1/P1-2/P2-1 benign), got {}: {:?}",
        rep.violations.len(),
        rep.violations
    );

    // 2. Safety contract R3-60-P1-1, P1-2, P2-1, P2-2, P3-1, OBS-1, OBS-2, R8-60-P3-3
    let cit_tmp = TempDir::new().expect("tempdir");
    write_file(
        cit_tmp.path(),
        "tools/ucc-safety-contract/src/lib.rs",
        r#"
pub enum SafetySource { Datasheet }
pub struct SafetyInvariant {
    pub source: SafetySource,
    pub citation: &'static str,
}
pub const OK_INV: SafetyInvariant = SafetyInvariant {
    source: SafetySource::Datasheet,
    citation: "DOC-60",
};
pub struct Other { pub a: u8 }
pub union UnionDoc {
    citation: &'static str,
    raw: usize,
}
pub struct StdOptField {
    citation: std::option::Option<&'static str>,
}
pub struct CoreOptField {
    citation: core::option::Option<&&'static str>,
}
pub fn r3_60_p2_2_closure_param_type() {
    let f = |citation: &'static str| citation.len();
    let g = |citation: &&'static str| citation.len();
    let _ = (f("a"), g(&"b"));
}
pub fn r3_60_p2_1_or_pattern(x: Result<Other, SafetyInvariant>) {
    if let Ok(Other { a: _ }) | Err(SafetyInvariant { citation }) = x {
        let _ = citation;
    }
}
pub fn r3_60_p3_1_fn_ptr_option(citation: Option<fn() -> &'static str>) {
    let _ = citation;
}
pub fn r8_60_p3_3_match_arm_arrow_not_angle(flag: bool, citation: &'static str) -> SafetyInvariant {
    // Discriminative test for has_matching_lt_backward returning false on `=>`:
    // `=>` before `SafetyInvariant { citation }` must not be misread as closing `>` of a generic.
    match flag {
        true => SafetyInvariant { source: SafetySource::Datasheet, citation },
        false => OK_INV,
    }
}
pub fn r3_60_p1_1_fn_return_then_tuple_bypass(citation: &'static str) -> (u8, SafetyInvariant) {
    // R3-60-P1-1: `->` before comma must NOT cause early return false when comma was seen.
    (0, SafetyInvariant { source: SafetySource::Datasheet, citation })
}
pub fn r3_60_p1_2_never_type_fn_not_macro(citation: &'static str) -> ! {
    loop {
        let _ = SafetyInvariant { source: SafetySource::Datasheet, citation };
    }
}
"#,
    );
    let cit_rep = check_safety_contract_citations(cit_tmp.path());
    assert!(
        !cit_rep.passed && cit_rep.violations.len() == 3,
        "R3-60: expected exactly 3 violations (r8_60_p3_3, r3_60_p1_1, r3_60_p1_2) and 0 FPs, got {}: {:?}",
        cit_rep.violations.len(),
        cit_rep.violations
    );
}
