// SPDX-License-Identifier: GPL-3.0-or-later

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;

use tempfile::TempDir;
use xtask::maintenance::{
    capture_gallery, parse_junit_xml, prepare_deployment, CaptureGalleryArgs, CmdOutput,
    CommandRunner, DeploymentManager, DesktopTransition, PrepareDeploymentArgs,
};
use xtask::phase3_check::{check_uccd_facade_struct, run_phase3_check, run_wiring_check};

#[cfg(unix)]
use std::os::unix::fs::{symlink, PermissionsExt};

fn xtask_bin() -> &'static str {
    env!("CARGO_BIN_EXE_xtask")
}

type RunnerFn = Box<dyn Fn(&str, &[String]) -> Result<CmdOutput, String> + Send + Sync>;

struct ScriptedRunner {
    calls: Mutex<Vec<(String, Vec<String>)>>,
    handler: RunnerFn,
}

impl ScriptedRunner {
    fn new<F>(f: F) -> Self
    where
        F: Fn(&str, &[String]) -> Result<CmdOutput, String> + Send + Sync + 'static,
    {
        Self {
            calls: Mutex::new(Vec::new()),
            handler: Box::new(f),
        }
    }

    fn recorded_calls(&self) -> Vec<(String, Vec<String>)> {
        self.calls.lock().unwrap().clone()
    }
}

impl CommandRunner for ScriptedRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<CmdOutput, String> {
        self.calls
            .lock()
            .unwrap()
            .push((program.to_string(), args.to_vec()));
        (self.handler)(program, args)
    }

    fn run_with_env(
        &self,
        program: &str,
        args: &[String],
        _env: &[(&str, &str)],
    ) -> Result<CmdOutput, String> {
        self.run(program, args)
    }
}

/// Restores directory permissions on drop so `TempDir` cleanup always succeeds.
#[cfg(unix)]
struct ChmodGuard {
    path: PathBuf,
    mode: u32,
}

#[cfg(unix)]
impl ChmodGuard {
    fn new(path: PathBuf, mode: u32) -> Self {
        Self { path, mode }
    }
}

#[cfg(unix)]
impl Drop for ChmodGuard {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.mode));
    }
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
    if xtask::maintenance::current_euid_is_root() {
        if env_is_truthy("CI") {
            panic!("{context}: non-root permission tests cannot be skipped in CI");
        }
        if !env_is_truthy("UCC_ALLOW_SKIP_ROOT_TESTS") {
            panic!(
                "{context}: running as root bypasses DAC permission checks; run as non-root or set UCC_ALLOW_SKIP_ROOT_TESTS=1 to explicitly allow skipping"
            );
        }
        eprintln!("skipping {context}: running as root (UCC_ALLOW_SKIP_ROOT_TESTS=1)");
        false
    } else {
        true
    }
}

fn build_minimal_tcc_asar() -> Vec<u8> {
    let payload = concat!(
        "export const defaultFanProfiles = [\n",
        "  { name: \"Balanced\", tableCPU: [{ temp: 40, speed: 20 }, { temp: 80, speed: 80 }], tableGPU: [{ temp: 40, speed: 20 }, { temp: 80, speed: 80 }] }\n",
        "];\n",
    )
    .as_bytes();
    let header_json = serde_json::json!({
        "files": {
            "dist": {
                "files": {
                    "tuxedo-control-center": {
                        "files": {
                            "service-app": {
                                "files": {
                                    "common": {
                                        "files": {
                                            "models": {
                                                "files": {
                                                    "TccFanTable.js": {
                                                        "size": payload.len(),
                                                        "offset": "0"
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    })
    .to_string();
    let json_bytes = header_json.as_bytes();
    let json_size = json_bytes.len() as u32;
    let header_size = json_size + 8;
    let mut out = Vec::with_capacity(16 + json_bytes.len() + payload.len());
    out.extend_from_slice(&4u32.to_le_bytes());
    out.extend_from_slice(&header_size.to_le_bytes());
    out.extend_from_slice(&(json_size + 4).to_le_bytes());
    out.extend_from_slice(&json_size.to_le_bytes());
    out.extend_from_slice(json_bytes);
    out.extend_from_slice(payload);
    out
}

// ============================================================================
// 1. crates/xtask/src/phase3_check.rs wave 4 coverage
// ============================================================================

#[test]
fn phase3_check_uccd_facade_alias_visibility_and_attr_edge_cases() {
    // Exercise:
    // - `use` alias skipping `self as ...`, `... as _`, and non-ident after `as`
    // - `extract_default_type_params` with unclosed `<` and non-ident generic param
    // - `type` alias missing trailing `;` at EOF
    // - `strip_leading_attributes` with unclosed `#[`
    // - `strip_leading_visibility` with unclosed `pub(` and bare `pub`
    let src_valid_aliases = r#"
use std::sync::{self as my_sync, Mutex as _};

type WeirdParams<T = std::sync::Mutex<u32>> = T;

pub struct UccdFacade {
    b: WeirdParams,
    pub(crate) a: u8,
    #[allow(dead_code)]
    c: u8,
}
"#;
    let violations = check_uccd_facade_struct("crates/uccd/src/facade.rs", src_valid_aliases)
        .expect("UccdFacade should be detected");
    assert!(
        violations.iter().any(|v| v.contains("WeirdParams")),
        "expected defaulted lock alias violation, got: {violations:?}"
    );

    // Malformed Rust syntax must fail closed with a parse diagnostic.
    let src_malformed_aliases = "use std::sync::Mutex as 123;
pub struct UccdFacade { pub(crate a: u8 }
";
    let bad_violations = check_uccd_facade_struct("crates/uccd/src/bad.rs", src_malformed_aliases)
        .expect("malformed Rust must return fail-closed violation");
    assert!(
        bad_violations
            .iter()
            .any(|v| v.contains("failed parsing Rust source")),
        "expected fail-closed parse violation, got: {bad_violations:?}"
    );

    // Exercise `struct UccdFacade` with `where` clause containing nested delimiters and
    // multiple fields to exercise header scanning and clean pass.
    let src_clean_where = r#"
pub struct UccdFacade<T>
where
    T: Fn(u8) -> [u8; 1],
{
    pub(crate) a: T,
    pub b: u32,
}
"#;
    let clean = check_uccd_facade_struct("crates/uccd/src/clean.rs", src_clean_where)
        .expect("UccdFacade should be detected");
    assert!(clean.is_empty(), "expected clean facade, got: {clean:?}");
}

#[test]
fn phase3_check_wiring_check_lexical_paths_escapes_attrs_and_fs_errors() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let uccd_src = root.join("crates/uccd/src");
    fs::create_dir_all(&uccd_src).unwrap();

    // Exercise:
    // - `normalize_lexical_path` with `./sub.rs` (CurDir) and `../outside.rs` (leading ParentDir)
    // - `skip_rust_string_or_char` with multi-char escape `'\x41'`, `'\u{41}'`, `'static` lifetime,
    //   and unterminated char escape
    // - `find_matching_paren` skipping string literal containing `)` inside `#[cfg(...)]`
    // - `parse_rust_string_literal` with non-string `#[path = 123]`, mismatched raw string `r#"a"`,
    //   and trailing backslash
    // - inner `#![cfg(test)]` inside a nested block (brace_depth != top.0 + 1) and unclosed `#![` / `#[`
    fs::write(
        uccd_src.join("lib.rs"),
        r#"
#[cfg(feature = "a)b")]
#[path = "./cur_sub.rs"]
#[cfg(test)]
mod cur_sub;

#[path = "../outside_escape.rs"]
#[cfg(test)]
mod escaped_sub;

#[path = 123]
#[cfg(test)]
mod bad_path_num;

#[cfg_attr(all(feature = "a)b"), cfg(test))]
#[path = "./cur_sub.rs"]
mod cfg_attr_sub;

pub fn chars_and_lifetimes<'static_like>(x: &'static str) -> (char, char, &'static str) {
    let a = '\x41';
    let b = '\u{41}';
    {
        #![allow(dead_code)]
        let _ = (a, b, x);
    }
    (a, b, x)
}

#[cfg(test)]
mod inline_tests {
    pub fn helper() {
        {
            #![cfg(test)]
        }
    }
}
"#,
    )
    .unwrap();
    fs::write(uccd_src.join("cur_sub.rs"), "pub fn sub_fn() {}\n").unwrap();
    // Separate file with unclosed `#![` and `#[` and unterminated char escape at EOF
    fs::write(
        uccd_src.join("edge_unclosed.rs"),
        "#![allow(x\n#[cfg(test\nlet c = '\\",
    )
    .unwrap();

    let report = run_wiring_check(root);
    assert!(!report.passed);
    assert!(
        report.error.as_deref().is_some_and(
            |e| e.contains("edge_unclosed.rs") && e.contains("failed parsing Rust source")
        ),
        "unclosed attrs/escapes in edge_unclosed.rs must fail closed with a Rust parse error: {:?}",
        report.error
    );
    assert!(
        !report.targets.is_empty() && !report.blockers.is_empty(),
        "run_wiring_check must populate targets and blockers diagnostics: {report:?}"
    );

    // Exercise `crates/uccd/src` being a symlink -> `check_path_no_symlinks` error.
    #[cfg(unix)]
    {
        let tmp_sym = TempDir::new().unwrap();
        let sym_root = tmp_sym.path();
        fs::create_dir_all(sym_root.join("crates/uccd")).unwrap();
        let real_dir = sym_root.join("real_src");
        fs::create_dir_all(&real_dir).unwrap();
        symlink(&real_dir, sym_root.join("crates/uccd/src")).unwrap();
        let sym_report = run_wiring_check(sym_root);
        assert!(!sym_report.passed);
        assert!(
            sym_report
                .error
                .as_deref()
                .is_some_and(|e| e.contains("crates/uccd/src") && e.contains("symlink")),
            "expected symlink error for crates/uccd/src, got: {:?}",
            sym_report.error
        );

        // Exercise unreadable subdirectory inside `crates/uccd/src` -> `collect_rs_files` error.
        if require_non_root_or_skip("run_wiring_check unreadable crates/uccd/src/locked") {
            let tmp_unreadable = TempDir::new().unwrap();
            let ur_root = tmp_unreadable.path();
            let locked_sub = ur_root.join("crates/uccd/src/locked");
            fs::create_dir_all(&locked_sub).unwrap();
            fs::set_permissions(&locked_sub, fs::Permissions::from_mode(0o000)).unwrap();
            let _guard = ChmodGuard::new(locked_sub, 0o755);
            let ur_report = run_wiring_check(ur_root);
            assert!(!ur_report.passed);
            assert!(
                ur_report
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("crates/uccd/src")),
                "expected read_dir error for crates/uccd/src, got: {:?}",
                ur_report.error
            );
        }
    }
}

#[test]
fn phase3_check_tools_workspace_toml_escapes_lints_targets_and_traceability() {
    // Fixture 1: top-level inline `workspace.lints.clippy` with invalid `disallowed_types` priority,
    // `style` inline table with priority, `style.priority`, `workspace.lints.rust` inline table,
    // malformed inline table entry without `=`, unclosed array in `tools/clippy.toml`,
    // member `Cargo.toml` with single inline table `bin = { path = ... }`, `lib = { name = "x" }`,
    // `lints = { foo = "bar", workspace = false }`, malformed statement without `=`,
    // nested `#[allow(...)]` parens, `#![forbid(missing_docs)]`, `#![forbid(unsafe_code` unclosed,
    // and traceability unknown key.
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();

    fs::create_dir_all(root.join("crates/ucc-daemon-core/src")).unwrap();
    fs::write(
        root.join("crates/ucc-daemon-core/src/lib.rs"),
        "pub fn ok() {}\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("crates/uccd/src")).unwrap();
    fs::write(
        root.join("crates/uccd/src/lib.rs"),
        "pub struct UccdFacade { a: u8 }\n",
    )
    .unwrap();
    fs::write(
        root.join("Cargo.lock"),
        "version = 3\n[[package]]\nname = \"uccd\"\nversion = \"1.0.0\"\n",
    )
    .unwrap();

    // Traceability with unknown key inside `[[requirement]]`
    fs::create_dir_all(root.join("docs/architecture")).unwrap();
    fs::write(
        root.join("docs/architecture/REQUIREMENTS_TRACEABILITY.toml"),
        r#"
schema_version = 1
[[requirement]]
id = "REQ-1"
release = "1.2.0"
status = "verified"
verification_refs = ["test_a"]
extra_unknown_field = "ignored_gracefully"
"#,
    )
    .unwrap();

    // `tools/Cargo.toml` with syntactically valid inline `lints.clippy` and `lints.rust` under `[workspace]`
    fs::create_dir_all(root.join("tools/member_a/src")).unwrap();
    fs::create_dir_all(root.join("tools/member_b/src")).unwrap();
    fs::write(
        root.join("tools/Cargo.toml"),
        r#"
[workspace]
members = ["member_a", "member_b"]
lints.clippy = { disallowed_types = { level = "deny", priority = "bad_int" }, style = { level = "warn", priority = -1 }, other = "warn" }
lints.rust = { unsafe_code = "forbid", unused = "warn" }
"#,
    )
    .unwrap();

    // Syntactically valid `tools/clippy.toml` (missing HashSet triggers semantic check without TOML parse error)
    fs::write(
        root.join("tools/clippy.toml"),
        "disallowed-types = [ { path = \"std::collections::HashMap\" } ]\n",
    )
    .unwrap();

    // `tools/member_a/Cargo.toml`: syntactically valid top-level inline `lints`, `lib`, and `bin`.
    fs::write(
        root.join("tools/member_a/Cargo.toml"),
        r#"
lints = { foo = "bar", workspace = false }
lib = { name = "member_a" }
bin = { name = "custom_bin", path = "src/custom_bin.rs" }

[package]
name = "member_a"
version = "0.1.0"
"#,
    )
    .unwrap();
    fs::write(
        root.join("tools/member_a/src/lib.rs"),
        r#"// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(missing_docs)]
#[cfg_attr(all(feature = "a", not(feature = "b")), allow(clippy::disallowed_types))]
#[allow(dead_code)]
#[allow(foo(bar))]
#[warn(clippy::style)]
#[derive(Debug)]
pub struct Demo;
"#,
    )
    .unwrap();
    fs::write(
        root.join("tools/member_a/src/custom_bin.rs"),
        "// SPDX-License-Identifier: GPL-3.0-or-later\n#![forbid(unsafe_code\nfn main() {}\n",
    )
    .unwrap();

    fs::write(
        root.join("tools/member_b/Cargo.toml"),
        "[package]\nname = \"member_b\"\nversion = \"0.1.0\"\n[lints]\nworkspace = true\n",
    )
    .unwrap();
    fs::write(
        root.join("tools/member_b/src/lib.rs"),
        "// SPDX-License-Identifier: GPL-3.0-or-later\n#![forbid(unsafe_code)]\npub fn b() {}\n",
    )
    .unwrap();

    let report = run_phase3_check(root);
    assert!(!report.passed);
    assert!(
        !report
            .tools_workspace_hygiene
            .violations
            .iter()
            .any(|v| v.contains("TOML parse error")),
        "Fixture 1 must not trigger TOML parse errors, got: {:?}",
        report.tools_workspace_hygiene.violations
    );
    assert!(
        report
            .tools_workspace_hygiene
            .violations
            .iter()
            .any(|v| v.contains("`disallowed_types` has invalid integer `priority`")),
        "expected exact invalid disallowed_types priority semantic violation, got: {:?}",
        report.tools_workspace_hygiene.violations
    );
    assert!(
        report
            .tools_workspace_hygiene
            .violations
            .iter()
            .any(|v| v.contains("custom_bin.rs") && v.contains("failed parsing Rust source")),
        "expected fail-closed Rust parse error on unclosed attr in custom_bin.rs, got: {:?}",
        report.tools_workspace_hygiene.violations
    );

    // Explicit negative fixture (R9-01): malformed TOML must fail closed with `TOML parse error`.
    let tmp_malformed = TempDir::new().unwrap();
    let root_malformed = tmp_malformed.path();
    fs::create_dir_all(root_malformed.join("tools/member_a/src")).unwrap();
    fs::write(
        root_malformed.join("tools/Cargo.toml"),
        r#"
workspace.lints.clippy = { disallowed_types = { level = "deny", stray_no_eq } }

[workspace]
members = ["member_a"]
"#,
    )
    .unwrap();
    fs::write(
        root_malformed.join("tools/clippy.toml"),
        "disallowed-types = [ { path = \"std::collections::HashMap\" }\n",
    )
    .unwrap();
    fs::write(
        root_malformed.join("tools/member_a/Cargo.toml"),
        "[package]\nname = \"member_a\"\nmalformed_line_without_equals\n",
    )
    .unwrap();
    let report_malformed = run_phase3_check(root_malformed);
    assert!(!report_malformed.tools_workspace_hygiene.passed);
    assert!(
        report_malformed
            .tools_workspace_hygiene
            .violations
            .iter()
            .any(|v| v.contains("TOML parse error")),
        "expected TOML parse error on malformed TOML fixture, got: {:?}",
        report_malformed.tools_workspace_hygiene.violations
    );

    // Fixture 2: `parse_toml_string_literal` escape branches (`\"`, `\\`, `\n`) and
    // `parse_toml_string_array` escape + unclosed double/single quote branches,
    // plus `tools/clippy.toml` entry missing `path` and `[workspace.lints.clippy]` `style.level = "warn"`.
    let tmp2 = TempDir::new().unwrap();
    let root2 = tmp2.path();
    fs::create_dir_all(root2.join("tools")).unwrap();
    fs::write(
        root2.join("tools/Cargo.toml"),
        r#"
[workspace]
members = ["esc\\x"]

[workspace.lints.clippy]
disallowed_types = "deny"
style.level = "warn"
"#,
    )
    .unwrap();
    fs::write(
        root2.join("tools/clippy.toml"),
        "disallowed-types = [ { reason = \"no_path\" }, { path = \"a\\\"b\\\\c\\nd\" } ]\n",
    )
    .unwrap();
    let report2 = run_phase3_check(root2);
    assert!(!report2.passed);
    assert!(!report2.tools_workspace_hygiene.passed);
    assert!(
        report2
            .tools_workspace_hygiene
            .violations
            .iter()
            .any(|v| v.contains("style") && v.contains("non-deny")),
        "expected style non-deny violation in Fixture 2, got: {:?}",
        report2.tools_workspace_hygiene.violations
    );
    assert!(
        report2
            .tools_workspace_hygiene
            .violations
            .iter()
            .any(|v| v.contains("tools/clippy.toml") && v.contains("std::collections::HashMap")),
        "expected missing HashMap ban violation in Fixture 2, got: {:?}",
        report2.tools_workspace_hygiene.violations
    );

    // Fixture 3: unclosed single-quoted string in `members` array.
    let tmp3 = TempDir::new().unwrap();
    let root3 = tmp3.path();
    fs::create_dir_all(root3.join("tools")).unwrap();
    fs::write(
        root3.join("tools/Cargo.toml"),
        "[workspace]\nmembers = ['unclosed_sq]\n",
    )
    .unwrap();
    let report3 = run_phase3_check(root3);
    assert!(!report3.tools_workspace_hygiene.passed);
    assert!(
        report3
            .tools_workspace_hygiene
            .violations
            .iter()
            .any(|v| v.contains("tools/: no workspace crates found")),
        "expected missing/invalid members violation in Fixture 3, got: {:?}",
        report3.tools_workspace_hygiene.violations
    );

    // Fixture 4 (R1-P1-1): conflicting `disallowed_types = "deny"` and `disallowed-types = "allow"`.
    let tmp4 = TempDir::new().unwrap();
    let root4 = tmp4.path();
    fs::create_dir_all(root4.join("tools")).unwrap();
    fs::write(
        root4.join("tools/Cargo.toml"),
        r#"
[workspace]
members = []

[workspace.lints.clippy]
disallowed_types = "deny"
disallowed-types = "allow"
"#,
    )
    .unwrap();
    let report4 = run_phase3_check(root4);
    assert!(!report4.tools_workspace_hygiene.passed);
    assert!(
        report4
            .tools_workspace_hygiene
            .violations
            .iter()
            .any(|v| v.contains("disallowed_types") && v.contains("non-deny")),
        "expected conflicting disallowed_types non-deny violation in Fixture 4, got: {:?}",
        report4.tools_workspace_hygiene.violations
    );
}

#[cfg(unix)]
#[test]
fn phase3_check_fs_errors_in_daemon_core_uccd_and_member_crates() {
    if !require_non_root_or_skip("phase3_check_fs_errors_in_daemon_core_uccd_and_member_crates") {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();

    // 1. Unreadable subdir under `crates/ucc-daemon-core/src` -> `collect_rs_files` error
    let core_locked = root.join("crates/ucc-daemon-core/src/locked");
    fs::create_dir_all(&core_locked).unwrap();
    fs::set_permissions(&core_locked, fs::Permissions::from_mode(0o000)).unwrap();
    let _g1 = ChmodGuard::new(core_locked, 0o755);

    // 2. Unreadable subdir under `crates/uccd/src` -> `collect_rs_files` error
    let uccd_locked = root.join("crates/uccd/src/locked");
    fs::create_dir_all(&uccd_locked).unwrap();
    fs::set_permissions(&uccd_locked, fs::Permissions::from_mode(0o000)).unwrap();
    let _g2 = ChmodGuard::new(uccd_locked, 0o755);

    // 3. Unreadable subdir under a sibling crate `crates/other-crate/src` -> cross-crate error
    let other_locked = root.join("crates/other-crate/src/locked");
    fs::create_dir_all(&other_locked).unwrap();
    fs::set_permissions(&other_locked, fs::Permissions::from_mode(0o000)).unwrap();
    let _g3 = ChmodGuard::new(other_locked, 0o755);

    // 4. `tools/Cargo.toml` with glob `members = ["crates/*"]` where `tools/crates` is unreadable
    //    AND `tools/member_locked/src` is unreadable so `check_file_not_symlink` returns Err.
    // Seed valid files in each parent dir so empty-dir diagnostics cannot mask PermissionDenied.
    fs::write(
        root.join("crates/ucc-daemon-core/src/lib.rs"),
        "pub fn ok() {}\n",
    )
    .unwrap();
    fs::write(
        root.join("crates/uccd/src/lib.rs"),
        "pub struct UccdFacade { pub a: u8 }\n",
    )
    .unwrap();

    let tools_crates_locked = root.join("tools/crates");
    fs::create_dir_all(tools_crates_locked.join("c1/src")).unwrap();
    fs::write(
        tools_crates_locked.join("c1/Cargo.toml"),
        "[package]\nname = \"c1\"\nversion = \"0.1.0\"\n[lints]\nworkspace = true\n",
    )
    .unwrap();
    fs::write(
        tools_crates_locked.join("c1/src/lib.rs"),
        "#![forbid(unsafe_code)]\npub fn ok() {}\n",
    )
    .unwrap();
    fs::set_permissions(&tools_crates_locked, fs::Permissions::from_mode(0o000)).unwrap();
    let _g4 = ChmodGuard::new(tools_crates_locked, 0o755);

    let member_src_locked = root.join("tools/member_locked/src");
    fs::create_dir_all(&member_src_locked).unwrap();
    fs::write(
        root.join("tools/member_locked/Cargo.toml"),
        "[package]\nname = \"member_locked\"\nversion = \"0.1.0\"\n[lints]\nworkspace = true\n",
    )
    .unwrap();
    fs::set_permissions(&member_src_locked, fs::Permissions::from_mode(0o000)).unwrap();
    let _g5 = ChmodGuard::new(member_src_locked, 0o755);

    fs::write(
        root.join("tools/Cargo.toml"),
        r#"
[workspace]
members = ["crates/*", "member_locked"]
[workspace.lints.clippy]
disallowed_types = "deny"
[workspace.lints.rust]
unsafe_code = "forbid"
"#,
    )
    .unwrap();

    let is_fs_perm_err = |v: &str| v.contains("Permission denied");
    let report = run_phase3_check(root);
    assert!(!report.passed);
    assert!(
        report
            .daemon_core_file_loc_limit
            .violations
            .iter()
            .any(|v| v.contains("crates/ucc-daemon-core/src") && is_fs_perm_err(v)),
        "expected daemon_core_file_loc_limit permission error, got: {:?}",
        report.daemon_core_file_loc_limit.violations
    );
    assert!(
        report
            .uccd_facade_complexity
            .violations
            .iter()
            .any(|v| v.contains("crates/uccd/src") && is_fs_perm_err(v)),
        "expected uccd_facade_complexity permission error, got: {:?}",
        report.uccd_facade_complexity.violations
    );
    assert!(
        report
            .uccd_facade_complexity
            .violations
            .iter()
            .any(|v| v.contains("crates/other-crate/src") && is_fs_perm_err(v)),
        "expected sibling crate permission error, got: {:?}",
        report.uccd_facade_complexity.violations
    );
    assert!(
        report
            .tools_workspace_hygiene
            .violations
            .iter()
            .any(|v| v.contains("tools/Cargo.toml") && is_fs_perm_err(v)),
        "expected tools glob expansion permission error, got: {:?}",
        report.tools_workspace_hygiene.violations
    );
    assert!(
        report
            .tools_workspace_hygiene
            .violations
            .iter()
            .any(|v| v.contains("member_locked") && is_fs_perm_err(v)),
        "expected member_locked permission error, got: {:?}",
        report.tools_workspace_hygiene.violations
    );
}

// ============================================================================
// 2. crates/xtask/src/maintenance.rs wave 4 coverage
// ============================================================================

#[test]
fn maintenance_parse_junit_xml_unterminated_sections_and_malformed_attrs() {
    let tmp = TempDir::new().unwrap();

    // 1. Missing `</testcase>` closing tag -> `find_close_tag_skipping_special` returns `Ok(None)`.
    let missing_close = tmp.path().join("missing_close.xml");
    fs::write(
        &missing_close,
        "<testsuite><testcase name=\"t1\"><failure/></testsuite>",
    )
    .unwrap();
    let err = parse_junit_xml(&missing_close).unwrap_err();
    assert!(err.contains("Missing </testcase>"), "{err}");

    // 2. Tag with no attributes (`<testcase/>`), attribute with `=` at tag end,
    //    and valid CDATA inside testcase body.
    let attr_edges = tmp.path().join("attr_edges.xml");
    fs::write(
        &attr_edges,
        "<testsuite>\
         <testcase/>\
         <testcase name=\"ok\" trailing=/>\
         <testcase name=\"pass_with_cdata\"><![CDATA[x]]></testcase>\
         </testsuite>",
    )
    .unwrap();
    let summary = parse_junit_xml(&attr_edges).unwrap();
    assert_eq!(summary.total, 3);
    assert!(summary.failed_names.is_empty());

    // 3. Unterminated CDATA inside testcase body.
    let unterm_cdata = tmp.path().join("unterm_cdata.xml");
    fs::write(
        &unterm_cdata,
        "<testsuite><testcase name=\"t_cdata\"><![CDATA[unclosed</testcase></testsuite>",
    )
    .unwrap();
    let err = parse_junit_xml(&unterm_cdata).unwrap_err();
    assert!(err.contains("Unterminated CDATA"), "{err}");

    // 4. Unterminated XML comment inside testcase body.
    let unterm_comment = tmp.path().join("unterm_comment.xml");
    fs::write(
        &unterm_comment,
        "<testsuite><testcase name=\"t_comment\"><!-- unclosed</testcase></testsuite>",
    )
    .unwrap();
    let err = parse_junit_xml(&unterm_comment).unwrap_err();
    assert!(err.contains("Unterminated XML comment"), "{err}");
}

#[test]
fn maintenance_prepare_deployment_release_import_check_install_script_and_cmd_failures() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let build = tmp.path().join("build");
    let data = tmp.path().join("data");
    let tcc_dir = tmp.path().join("tcc");
    let tcc_archive = tmp.path().join("app.asar");
    let sysfs_leds = tmp.path().join("sysfs_leds");

    fs::create_dir_all(repo.join("target/release")).unwrap();
    fs::create_dir_all(build.join("Testing")).unwrap();
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&tcc_dir).unwrap();
    fs::create_dir_all(sysfs_leds.join("rgb:kbd_backlight")).unwrap();

    fs::write(repo.join("CMakeLists.txt"), "project(ucc VERSION 1.2.0)\n").unwrap();
    fs::write(repo.join("PKGBUILD"), "epoch=0\n").unwrap();
    // Present `ucc.install` exercises `.INSTALL` staging in `prepare_deployment`.
    fs::write(repo.join("ucc.install"), "post_install() { :; }\n").unwrap();
    // Place `ucc-import-check` in `target/release` (no C++ binary) to exercise release fallback.
    fs::write(repo.join("target/release/ucc-import-check"), b"stub").unwrap();
    fs::write(
        build.join("CMakeCache.txt"),
        concat!(
            "UCC_READ_ONLY_PREVIEW:BOOL=OFF\n",
            "CMAKE_INSTALL_PREFIX:PATH=/usr\n",
            "BUILD_GUI:BOOL=ON\n",
            "UCC_PACKAGE_RUST_RUNTIME:BOOL=ON\n",
        ),
    )
    .unwrap();
    fs::write(
        sysfs_leds.join("rgb:kbd_backlight/multi_intensity"),
        "0 0 0\n",
    )
    .unwrap();
    fs::write(sysfs_leds.join("rgb:kbd_backlight/max_brightness"), "255\n").unwrap();
    fs::write(sysfs_leds.join("rgb:kbd_backlight/brightness"), "128\n").unwrap();

    fs::write(
        data.join("config.json"),
        serde_json::json!({
            "settings": {
                "ac": { "cpu_profile": "balanced", "tuxedo_profile_id": "p1" },
                "type_c": { "cpu_profile": "balanced", "tuxedo_profile_id": "p1" },
                "bat": { "cpu_profile": "power-saver", "tuxedo_profile_id": "p1" }
            }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        data.join("keyboard_colors.json"),
        "{\"0\": [255, 255, 255]}\n",
    )
    .unwrap();
    fs::write(data.join("lightbar.json"), "{}\n").unwrap();
    fs::write(data.join("gui_settings.json"), "{}\n").unwrap();
    fs::write(&tcc_archive, build_minimal_tcc_asar()).unwrap();
    fs::write(tcc_dir.join("settings"), "{}\n").unwrap();
    fs::write(
        tcc_dir.join("profiles"),
        serde_json::json!([
            {
                "id": "p1",
                "name": "Balanced",
                "fan": { "fanProfile": "Balanced", "useControl": true }
            }
        ])
        .to_string(),
    )
    .unwrap();

    let normal_xml = build.join("Testing/normal.xml");
    let preview_xml = build.join("Testing/preview.xml");
    let junit = "<testsuite><testcase name=\"smoke\"/></testsuite>";
    fs::write(&normal_xml, junit).unwrap();
    fs::write(&preview_xml, junit).unwrap();

    let make_args = |output: PathBuf| PrepareDeploymentArgs {
        build_dir: build.clone(),
        data_dir: data.clone(),
        tcc_dir: tcc_dir.clone(),
        tcc_archive: tcc_archive.clone(),
        normal_tests: normal_xml.clone(),
        preview_tests: preview_xml.clone(),
        sysfs_leds: sysfs_leds.clone(),
        allow_gui_audit_failure: false,
        output_dir: output,
    };

    // 1. Happy path with `ucc-import-check` in `target/release` and `ucc.install` present.
    let out_ok = tmp.path().join("bundle_ok");
    let ok_runner = ScriptedRunner::new(|prog, args| {
        if prog == "bsdtar" {
            if let Some(pkg) = args.iter().find(|a| a.ends_with(".pkg.tar.zst")) {
                fs::write(pkg, b"fake-zst-package").unwrap();
            }
            return Ok(CmdOutput::ok(""));
        }
        if prog == "git" && args.iter().any(|a| a == "rev-parse") {
            return Ok(CmdOutput::ok("abcdef1234567890\n"));
        }
        if prog == "git" && args.iter().any(|a| a == "rev-list") {
            return Ok(CmdOutput::ok("42\n"));
        }
        Ok(CmdOutput::ok("ok\n"))
    });
    let manifest = prepare_deployment(&make_args(out_ok.clone()), &repo, &ok_runner, true)
        .expect("prepare_deployment happy path should succeed");
    assert!(out_ok.join("stage/.INSTALL").is_file());
    let pkg_name = manifest["package"]
        .as_str()
        .expect("manifest must include string `package`");
    assert!(
        pkg_name.ends_with(".pkg.tar.zst"),
        "expected .pkg.tar.zst package name, got: {pkg_name}"
    );
    assert!(
        out_ok.join(pkg_name).is_file(),
        "expected package artifact `{pkg_name}` in bundle dir"
    );
    assert!(ok_runner
        .recorded_calls()
        .iter()
        .any(|(p, _)| p.ends_with("release/ucc-import-check")));

    // 2. Failure in `ucc-import-check` command.
    let out_fail_ic = tmp.path().join("bundle_fail_ic");
    let fail_ic_runner = ScriptedRunner::new(|prog, _| {
        if prog.ends_with("ucc-import-check") {
            return Ok(CmdOutput::fail(1, "import check rejected"));
        }
        Ok(CmdOutput::ok("ok\n"))
    });
    let err =
        prepare_deployment(&make_args(out_fail_ic), &repo, &fail_ic_runner, true).unwrap_err();
    assert!(err.contains("import check rejected"), "{err}");

    // 3. Failure in `xtask install-runtime` command.
    let out_fail_rt = tmp.path().join("bundle_fail_rt");
    let fail_rt_runner = ScriptedRunner::new(|_prog, args| {
        if args.iter().any(|a| a == "install-runtime") {
            return Ok(CmdOutput::fail(1, "install-runtime failed"));
        }
        Ok(CmdOutput::ok("ok\n"))
    });
    let err =
        prepare_deployment(&make_args(out_fail_rt), &repo, &fail_rt_runner, true).unwrap_err();
    assert!(err.contains("install-runtime failed"), "{err}");

    // 4. Failure in `git rev-list --count HEAD` command.
    let out_fail_git = tmp.path().join("bundle_fail_git");
    let fail_git_runner = ScriptedRunner::new(|prog, args| {
        if prog == "git" && args.iter().any(|a| a == "rev-list") {
            return Ok(CmdOutput::fail(128, "not a git repo"));
        }
        if prog == "git" && args.iter().any(|a| a == "rev-parse") {
            return Ok(CmdOutput::ok("abcdef1234567890\n"));
        }
        Ok(CmdOutput::ok("ok\n"))
    });
    let err =
        prepare_deployment(&make_args(out_fail_git), &repo, &fail_git_runner, true).unwrap_err();
    assert!(err.contains("not a git repo"), "{err}");
}

#[cfg(unix)]
#[test]
fn maintenance_deployment_manager_and_copy_dir_fs_error_paths() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sysroot");
    let bundle = tmp.path().join("bundle");
    fs::create_dir_all(root.join("var/lib/ucc")).unwrap();
    fs::create_dir_all(&bundle).unwrap();

    // Build a minimal valid bundle so `install` reaches the deployments directory inspection.
    let pkg_name = "ucc-rusted-1.2.0-x86_64.pkg.tar.zst";
    let pkg_path = bundle.join(pkg_name);
    fs::write(&pkg_path, b"pkg-bytes").unwrap();
    let pkg_sha = xtask::sha256_hex(b"pkg-bytes");
    let caps_body = serde_json::json!({
        "version": 1,
        "hasFanControl": false,
        "hasKeyboardBacklight": false,
        "hasTdpControl": false,
        "hasChargingControl": false
    })
    .to_string();
    let caps_sha = xtask::sha256_hex(caps_body.as_bytes());
    fs::write(bundle.join("capabilities.json"), &caps_body).unwrap();
    fs::write(
        bundle.join("deployment.json"),
        serde_json::json!({
            "package": pkg_name,
            "packageSha256": pkg_sha,
            "capabilities": "capabilities.json",
            "capabilitiesSha256": caps_sha,
            "inputs": []
        })
        .to_string(),
    )
    .unwrap();

    if !require_non_root_or_skip("DeploymentManager::install unreadable var/lib/ucc") {
        return;
    }
    // Make `var/lib/ucc` unreadable/unsearchable (0o000) so `symlink_metadata(deployments_root)`
    // returns `PermissionDenied` (non-NotFound error branch in `DeploymentManager::install`).
    let var_lib_ucc = root.join("var/lib/ucc");
    fs::set_permissions(&var_lib_ucc, fs::Permissions::from_mode(0o000)).unwrap();
    let _guard = ChmodGuard::new(var_lib_ucc, 0o755);

    let runner = ScriptedRunner::new(|prog, args| {
        if prog == "pacman" && args.first().map(String::as_str) == Some("-Q") {
            return Ok(CmdOutput::fail(1, "package not found"));
        }
        Ok(CmdOutput::ok(""))
    });
    let mut mgr = DeploymentManager::new(&bundle, &root, &runner);
    let err = mgr.install().unwrap_err();
    assert!(
        err.contains("Failed inspecting") && err.contains("deployments"),
        "expected PermissionDenied inspecting deployments_root, got: {err}"
    );
}

#[cfg(unix)]
#[test]
fn maintenance_desktop_transition_activate_save_failure_removes_override_and_rolls_back() {
    // During `activate`, `desktop_override` did not previously exist; `activate` creates it,
    // then `self.save(&state)` fails because `state` dir was made read-only (0o555), triggering
    // rollback removal of `desktop_override` and stopping started units.
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");
    let source = tmp.path().join("source");
    let prefs = tmp.path().join("prefs.json");
    let autostart = home.join(".config/autostart");
    fs::create_dir_all(&autostart).unwrap();
    fs::create_dir_all(&source).unwrap();
    fs::write(&prefs, "{}\n").unwrap();

    let ok_runner = ScriptedRunner::new(|prog, args| {
        if prog == "systemctl" && args.iter().any(|a| a == "list-units") {
            return Ok(CmdOutput::ok("[]"));
        }
        Ok(CmdOutput::ok(""))
    });
    let dt_q = DesktopTransition::new(&state, &home, &ok_runner).without_user_unit_dir();
    dt_q.quiesce(&source).expect("quiesce should succeed");

    if !require_non_root_or_skip("DesktopTransition::activate read-only state dir") {
        return;
    }
    // Make `state` directory read-only so `self.save(&state)` fails inside `activate`.
    fs::set_permissions(&state, fs::Permissions::from_mode(0o555)).unwrap();
    let _guard = ChmodGuard::new(state.clone(), 0o755);

    let dt_a = DesktopTransition::new(&state, &home, &ok_runner).without_user_unit_dir();
    let err = dt_a.activate(&prefs).unwrap_err();
    assert!(
        err.contains("state.json") && err.to_ascii_lowercase().contains("permission denied"),
        "expected state.json permission failure, got: {err}"
    );
    // Override created during activate must be cleaned up on rollback.
    assert!(!autostart.join("control-center.desktop").exists());
    // Rollback must stop the newly started user units.
    assert!(
        ok_runner
            .recorded_calls()
            .iter()
            .any(|(prog, args)| prog == "systemctl" && args.iter().any(|a| a == "stop")),
        "expected rollback systemctl stop calls, got: {:?}",
        ok_runner.recorded_calls()
    );
}

#[test]
fn maintenance_capture_gallery_stale_png_dir_and_non_png_entries() {
    let tmp = TempDir::new().unwrap();
    let build = tmp.path().join("build");
    let output = tmp.path().join("gallery");
    fs::create_dir_all(build.join("bin")).unwrap();
    fs::create_dir_all(build.join("include")).unwrap();
    fs::write(build.join("bin/test_gui_audit"), b"stub").unwrap();
    fs::write(
        build.join("include/version.h"),
        "#define UCC_VERSION_FULL \"1.2.0\"\n",
    )
    .unwrap();
    fs::write(
        tmp.path().join("CMakeLists.txt"),
        "project(ucc VERSION 1.2.0)\n",
    )
    .unwrap();

    // Place a non-png file (skipped) AND a directory named `stale.png` (so `remove_file` fails).
    let light_dir = output.join("light");
    fs::create_dir_all(light_dir.join("stale.png")).unwrap();
    fs::write(light_dir.join("keep.txt"), b"keep").unwrap();

    let runner = ScriptedRunner::new(|_, _| Ok(CmdOutput::ok("")));
    let args = CaptureGalleryArgs {
        build_dir: build,
        output_dir: output,
    };
    let err = capture_gallery(&args, tmp.path(), &runner).unwrap_err();
    assert!(
        err.contains("Refusing to remove symlinked or non-regular gallery entry"),
        "expected stale gallery remove error, got: {err}"
    );
    assert!(light_dir.join("keep.txt").is_file());
}

// ============================================================================
// 3. crates/xtask/src/main.rs CLI wave 4 coverage (zero repo mutation / host I/O)
// ============================================================================

#[cfg(unix)]
#[test]
fn xtask_cli_semantic_check_rejects_symlink_target_dir_without_running_clippy() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let real_target = root.join("real_target");
    fs::create_dir_all(&real_target).unwrap();
    let symlink_target = root.join("sym_target");
    symlink(&real_target, &symlink_target).unwrap();

    // Invoking `semantic-check` without `--inventory-only` exercises the non-inventory-only
    // branch in `main.rs`, while `CARGO_TARGET_DIR` pointing at a TempDir symlink causes
    // `run_tools_semantic_clippy_check` to fail fast before spawning `cargo clippy`.
    let out = Command::new(xtask_bin())
        .arg("semantic-check")
        .env("CARGO_TARGET_DIR", &symlink_target)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "semantic-check must fail on symlinked CARGO_TARGET_DIR"
    );
    let summary: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(summary["passed"], serde_json::Value::Bool(false));
    assert_eq!(summary["clippy_checked"], serde_json::Value::Bool(true));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("symlink"), "{stderr}");
}

#[test]
fn xtask_cli_desktop_transition_missing_required_flags_and_missing_restore_state() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let home = tmp.path().join("home");
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&home).unwrap();

    // 1. `quiesce` without `--source` (and without `--preferences`)
    let out_q = Command::new(xtask_bin())
        .args([
            "maintenance",
            "desktop-transition",
            "quiesce",
            state_dir.to_str().unwrap(),
            "--home",
            home.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!out_q.status.success());
    let stderr_q = String::from_utf8_lossy(&out_q.stderr);
    assert!(
        stderr_q.contains("--source is required for quiesce"),
        "{stderr_q}"
    );

    // 2. `activate` without `--preferences` (and without `--source`)
    let out_a = Command::new(xtask_bin())
        .args([
            "maintenance",
            "desktop-transition",
            "activate",
            state_dir.to_str().unwrap(),
            "--home",
            home.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!out_a.status.success());
    let stderr_a = String::from_utf8_lossy(&out_a.stderr);
    assert!(
        stderr_a.contains("--preferences is required for activate"),
        "{stderr_a}"
    );

    // 3. `restore` with neither `--source` nor `--preferences` fails immediately on missing state.json
    let out_r = Command::new(xtask_bin())
        .args([
            "maintenance",
            "desktop-transition",
            "restore",
            state_dir.to_str().unwrap(),
            "--home",
            home.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!out_r.status.success());
    let stderr_r = String::from_utf8_lossy(&out_r.stderr);
    assert!(
        stderr_r.contains("state.json") && stderr_r.contains("No such file"),
        "expected missing restore state.json error in stderr, got: {stderr_r}"
    );
}

#[test]
fn xtask_cli_dist_rejects_non_regular_gui_binary_in_tempdir() {
    let tmp = TempDir::new().unwrap();
    let bins = tmp.path().join("bins");
    fs::create_dir_all(&bins).unwrap();
    let exe_suffix = std::env::consts::EXE_SUFFIX;
    for name in [
        "uccd",
        "ucc-cli",
        "ucc-desktop-tray",
        "ucc-session-agent",
        "ucc-hardware",
        "ucc-sleep",
        "ucc-import-check",
    ] {
        let p = bins.join(format!("{name}{exe_suffix}"));
        fs::write(&p, b"stub-bin").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    // Create `bin/ucc-gui` as a directory so `gui_path.exists()` is true and
    // `open_regular_file_nonblock` rejects it as a non-regular file.
    let dist_dir = tmp.path().join("dist_bad_gui");
    fs::create_dir_all(dist_dir.join(format!("bin/ucc-gui{exe_suffix}"))).unwrap();

    let out = Command::new(xtask_bin())
        .env("UCC_BUILD_COMMIT", "deadbeef")
        .args(["dist", dist_dir.to_str().unwrap(), bins.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "dist must fail when bin/ucc-gui is a directory"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("not a regular file"),
        "expected non-regular file rejection for bin/ucc-gui, got: {stderr}"
    );
}
