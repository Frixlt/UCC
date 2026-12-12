// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use tempfile::TempDir;
use xtask::maintenance::{
    capture_gallery, prepare_deployment, CaptureGalleryArgs, CmdOutput, CommandRunner,
    DeploymentManager, DeploymentState, DesktopTransition, DesktopTransitionState,
    PrepareDeploymentArgs, UnitSnapshot,
};
use xtask::phase3_check::{
    check_uccd_facade_struct, run_phase3_check, run_tools_semantic_clippy_check, run_wiring_check,
};

#[cfg(unix)]
use std::os::unix::fs::{symlink, PermissionsExt};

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

// ============================================================================
// 1. crates/xtask/src/phase3_check.rs wave 3 coverage
// ============================================================================

#[test]
fn phase3_check_uccd_facade_struct_parser_edge_cases() {
    // 1. Raw identifier `r#as` in `use`, malformed `use <...>`, stray `}` and `(`/`=` in `use`,
    //    `type` with no ident, `type` with `->`, `()`, `[]` before `=`,
    //    nested `[` in field attribute, `where` clause, and `struct` without ident.
    let src_complex = r#"
use std::sync::{r#as, Mutex as RawAlias};
type Callback<F: Fn(u8) -> [u8; 2]> = RawAlias<F>;
pub struct UccdFacade<
    T: Trait<Vec<u8>, { 1 + 2 }> = std::sync::RwLock<u8>,
> where T: Send {
    #[cfg_attr(all(), doc = "a[b]")]
    valid: Callback<fn(u8) -> [u8; 2]>,
    lock_default: T,
}
"#;
    let violations = check_uccd_facade_struct("crates/uccd/src/complex.rs", src_complex)
        .expect("UccdFacade should be detected");
    assert_eq!(
        violations.len(),
        2,
        "expected exact 2 violations for Callback and T default, got: {violations:?}"
    );
    assert!(
        violations.iter().any(|v| v.contains("valid")),
        "expected `valid` (Callback/RawAlias) violation in: {violations:?}"
    );
    assert!(
        violations.iter().any(|v| v.contains("lock_default")),
        "expected `lock_default` (T default RwLock) violation in: {violations:?}"
    );

    // Invalid Rust syntax must fail closed with a syn parse diagnostic.
    let src_malformed = "use foo::bar }
type ;
struct UccdFacade {}
";
    let bad_violations = check_uccd_facade_struct("crates/uccd/src/bad.rs", src_malformed)
        .expect("malformed Rust must return fail-closed violation");
    assert!(
        bad_violations
            .iter()
            .any(|v| v.contains("failed parsing Rust source")),
        "expected fail-closed parse violation, got: {bad_violations:?}"
    );

    // 2. Named struct exercising `find_field_colon` with restricted visibility `pub(in ...::...)`
    //    containing `()` and `::` before the field's `:`, plus a non-lock callback field with `->` and `[]`.
    let src_field_colon = r#"
pub struct UccdFacade {
    pub(in crate::foo::bar) lock_field: std::sync::Mutex<u8>,
    pub(crate) callback: fn(u8) -> [u8; 2],
}
"#;
    let violations = check_uccd_facade_struct("crates/uccd/src/colon.rs", src_field_colon)
        .expect("UccdFacade should be detected");
    assert_eq!(
        violations.len(),
        1,
        "expected single Mutex violation, got: {violations:?}"
    );
    assert!(
        violations
            .iter()
            .all(|v| !v.contains("failed parsing Rust source")
                && !v.contains("failed to parse")
                && !v.contains("parse error")),
        "valid Rust fixture must not trigger a parse error, got: {violations:?}"
    );
    assert!(
        violations[0].contains("`UccdFacade` contains forbidden business lock field")
            && violations[0].contains("lock_field")
            && violations[0].contains("std::sync::Mutex<u8>"),
        "expected forbidden business lock field violation for lock_field, got: {violations:?}"
    );

    // 3. Tuple struct exercising `pub(in super)` restricted visibility in `strip_leading_visibility`.
    let src_tuple_vis = r#"
pub struct UccdFacade(
    pub(in super) std::sync::Mutex<u8>,
);
"#;
    let violations = check_uccd_facade_struct("crates/uccd/src/vis.rs", src_tuple_vis)
        .expect("tuple UccdFacade should be detected");
    assert_eq!(
        violations.len(),
        1,
        "expected single Mutex violation inside pub(in super), got: {violations:?}"
    );
    assert!(
        violations
            .iter()
            .all(|v| !v.contains("failed parsing Rust source")
                && !v.contains("failed to parse")
                && !v.contains("parse error")),
        "valid Rust fixture must not trigger a parse error, got: {violations:?}"
    );
    assert!(
        violations[0].contains("`UccdFacade` contains forbidden business lock field")
            && violations[0].contains("std::sync::Mutex<u8>"),
        "expected forbidden business lock field violation inside pub(in super), got: {violations:?}"
    );

    // Unclosed generic `<` on UccdFacade must fail closed with a syn parse violation.
    let src_unclosed_gen = "pub struct UccdFacade<T = u8 { x: T }\n";
    let unclosed_violations =
        check_uccd_facade_struct("crates/uccd/src/unclosed.rs", src_unclosed_gen)
            .expect("unclosed generic header must return fail-closed parse violation");
    assert!(
        unclosed_violations
            .iter()
            .any(|v| v.contains("failed parsing Rust source")),
        "expected fail-closed parse violation, got: {unclosed_violations:?}"
    );
}

#[test]
fn phase3_check_filesystem_errors_empty_dirs_and_unreadable_files() {
    // 1. Empty crates/ucc-daemon-core/src and crates/uccd/src with no UccdFacade definition.
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::write(root.join("Cargo.lock"), "version = 4\n").unwrap();
    fs::create_dir_all(root.join("crates/ucc-daemon-core/src")).unwrap();
    fs::create_dir_all(root.join("crates/uccd/src")).unwrap();
    fs::write(
        root.join("crates/uccd/src/lib.rs"),
        "pub fn no_facade() {}\n",
    )
    .unwrap();
    // Extra crate without `src/` exercises the `Ok(_) => {}` branch in dependency scan.
    fs::create_dir_all(root.join("crates/extra-no-src")).unwrap();

    let rep = run_phase3_check(root);
    assert!(!rep.daemon_core_file_loc_limit.passed);
    assert!(
        rep.daemon_core_file_loc_limit
            .violations
            .iter()
            .any(|v| v.contains("no .rs files found")),
        "{:?}",
        rep.daemon_core_file_loc_limit.violations
    );
    assert!(!rep.uccd_facade_complexity.passed);
    assert!(
        rep.uccd_facade_complexity
            .violations
            .iter()
            .any(|v| v.contains("`struct UccdFacade` not found")),
        "{:?}",
        rep.uccd_facade_complexity.violations
    );

    #[cfg(unix)]
    {
        // 2. Symlinked crates/ucc-daemon-core/src, symlinked crates/uccd/src, and symlinked
        //    dependency crate src dir.
        let sym_tmp = TempDir::new().unwrap();
        let sym_root = sym_tmp.path();
        let outside = TempDir::new().unwrap();
        fs::write(sym_root.join("Cargo.lock"), "version = 4\n").unwrap();
        fs::create_dir_all(sym_root.join("crates/ucc-daemon-core")).unwrap();
        fs::create_dir_all(sym_root.join("crates/uccd")).unwrap();
        fs::create_dir_all(sym_root.join("crates/extra-dep")).unwrap();
        symlink(outside.path(), sym_root.join("crates/ucc-daemon-core/src")).unwrap();
        symlink(outside.path(), sym_root.join("crates/uccd/src")).unwrap();
        symlink(outside.path(), sym_root.join("crates/extra-dep/src")).unwrap();

        let rep = run_phase3_check(sym_root);
        assert!(!rep.daemon_core_file_loc_limit.passed);
        assert!(
            rep.daemon_core_file_loc_limit
                .violations
                .iter()
                .any(|v| v.contains("symlink")),
            "{:?}",
            rep.daemon_core_file_loc_limit.violations
        );
        assert!(!rep.uccd_facade_complexity.passed);
        assert!(
            rep.uccd_facade_complexity
                .violations
                .iter()
                .any(|v| v.contains("crates/uccd/src:")),
            "{:?}",
            rep.uccd_facade_complexity.violations
        );
        assert!(
            rep.uccd_facade_complexity
                .violations
                .iter()
                .any(|v| v.contains("crates/extra-dep/src:")),
            "{:?}",
            rep.uccd_facade_complexity.violations
        );

        // Symlinked `crates/` directory itself.
        let sym_crates_tmp = TempDir::new().unwrap();
        fs::write(sym_crates_tmp.path().join("Cargo.lock"), "version = 4\n").unwrap();
        symlink(outside.path(), sym_crates_tmp.path().join("crates")).unwrap();
        let rep = run_phase3_check(sym_crates_tmp.path());
        assert!(
            rep.uccd_facade_complexity
                .violations
                .iter()
                .any(|v| v.contains("crates:")),
            "{:?}",
            rep.uccd_facade_complexity.violations
        );

        // 3. Unreadable `.rs` files in daemon-core, uccd, extra-dep, unreadable traceability,
        //    unreadable tools/clippy.toml, unreadable tools subdir, unreadable crate Cargo.toml,
        //    and unreadable tools crate .rs file.
        let perm_tmp = TempDir::new().unwrap();
        let pr = perm_tmp.path();
        fs::write(pr.join("Cargo.lock"), "version = 4\n").unwrap();
        fs::create_dir_all(pr.join("crates/ucc-daemon-core/src")).unwrap();
        fs::create_dir_all(pr.join("crates/uccd/src")).unwrap();
        fs::create_dir_all(pr.join("crates/extra-dep/src")).unwrap();
        fs::create_dir_all(pr.join("docs/architecture")).unwrap();
        fs::create_dir_all(pr.join("tools/locked_sub")).unwrap();
        fs::create_dir_all(pr.join("tools/c_unreadable_toml/src")).unwrap();
        fs::create_dir_all(pr.join("tools/c_unreadable_rs/src")).unwrap();

        let core_rs = pr.join("crates/ucc-daemon-core/src/lib.rs");
        let uccd_rs = pr.join("crates/uccd/src/lib.rs");
        let dep_rs = pr.join("crates/extra-dep/src/lib.rs");
        let trace_toml = pr.join("docs/architecture/REQUIREMENTS_TRACEABILITY.toml");
        let clippy_toml = pr.join("tools/clippy.toml");
        let locked_sub = pr.join("tools/locked_sub");
        let bad_crate_toml = pr.join("tools/c_unreadable_toml/Cargo.toml");
        let bad_crate_rs = pr.join("tools/c_unreadable_rs/src/lib.rs");

        fs::write(&core_rs, "pub fn a() {}\n").unwrap();
        fs::write(&uccd_rs, "pub struct UccdFacade { x: u8 }\n").unwrap();
        fs::write(&dep_rs, "pub type Alias = u8;\n").unwrap();
        fs::write(&trace_toml, "[[requirement]]\nid = \"R1\"\n").unwrap();
        fs::write(
            pr.join("tools/Cargo.toml"),
            "[workspace]\nmembers = [\"c_unreadable_toml\", \"c_unreadable_rs\"]\n[workspace.lints.clippy]\ndisallowed_types = \"deny\"\n",
        )
        .unwrap();
        fs::write(&clippy_toml, "disallowed-types = []\n").unwrap();
        fs::write(&bad_crate_toml, "[package]\nname = \"x\"\n").unwrap();
        fs::write(
            pr.join("tools/c_unreadable_toml/src/lib.rs"),
            "// SPDX-License-Identifier: GPL-3.0-or-later\n#![forbid(unsafe_code)]\n",
        )
        .unwrap();
        fs::write(
            pr.join("tools/c_unreadable_rs/Cargo.toml"),
            "[package]\nname = \"y\"\n[lints]\nworkspace = true\n",
        )
        .unwrap();
        fs::write(
            &bad_crate_rs,
            "// SPDX-License-Identifier: GPL-3.0-or-later\n#![forbid(unsafe_code)]\n",
        )
        .unwrap();

        if !require_non_root_or_skip("phase3_check/wiring_check unreadable fixture files") {
            return;
        }
        let mut _chmod_guards = Vec::new();
        for (p, restore_mode) in [
            (&core_rs, 0o600),
            (&uccd_rs, 0o600),
            (&dep_rs, 0o600),
            (&trace_toml, 0o600),
            (&clippy_toml, 0o600),
            (&locked_sub, 0o700),
            (&bad_crate_toml, 0o600),
            (&bad_crate_rs, 0o600),
        ] {
            fs::set_permissions(p, fs::Permissions::from_mode(0o000)).unwrap();
            _chmod_guards.push(ChmodGuard::new(p.clone(), restore_mode));
        }

        let rep = run_phase3_check(pr);
        let wire_rep = run_wiring_check(pr);
        drop(_chmod_guards);

        assert!(
            rep.daemon_core_file_loc_limit
                .violations
                .iter()
                .any(|v| v.contains("failed reading file")),
            "{:?}",
            rep.daemon_core_file_loc_limit.violations
        );
        assert!(
            rep.uccd_facade_complexity
                .violations
                .iter()
                .any(|v| v.contains("crates/uccd/src/lib.rs: failed reading file")),
            "{:?}",
            rep.uccd_facade_complexity.violations
        );
        assert!(
            rep.uccd_facade_complexity
                .violations
                .iter()
                .any(|v| v.contains("crates/extra-dep/src/lib.rs: failed reading file")),
            "{:?}",
            rep.uccd_facade_complexity.violations
        );
        assert!(
            rep.requirements_traceability_present
                .violations
                .iter()
                .any(|v| v.contains("failed reading file")),
            "{:?}",
            rep.requirements_traceability_present.violations
        );
        let tools_joined = rep.tools_workspace_hygiene.violations.join("\n");
        assert!(
            tools_joined.contains("tools/clippy.toml: failed reading file"),
            "{tools_joined}"
        );
        assert!(
            tools_joined.contains("failed reading directory for clippy config check"),
            "{tools_joined}"
        );
        assert!(
            tools_joined.contains("tools/c_unreadable_toml/Cargo.toml: failed reading file"),
            "{tools_joined}"
        );
        assert!(
            tools_joined.contains("tools/c_unreadable_rs/src/lib.rs: failed reading file"),
            "{tools_joined}"
        );
        assert!(!wire_rep.passed);
        assert!(wire_rep
            .error
            .as_deref()
            .unwrap_or("")
            .contains("crates/uccd/src/lib.rs: failed reading file"));
    }
}

#[test]
fn phase3_check_tools_attributes_toml_escapes_targets_and_traceability_subtables() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::write(root.join("Cargo.lock"), "version = 4\n").unwrap();
    fs::create_dir_all(root.join("crates/ucc-daemon-core/src")).unwrap();
    fs::write(
        root.join("crates/ucc-daemon-core/src/lib.rs"),
        "pub fn ok() {}\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("crates/uccd/src")).unwrap();
    fs::write(
        root.join("crates/uccd/src/lib.rs"),
        "pub struct UccdFacade { x: u8 }\n",
    )
    .unwrap();

    // Traceability TOML exercising:
    // - missing `id` on a v1.2.0 entry
    // - `[[requirement.sub]]` array subtable and `[requirement.meta]` subtable
    // - `[other_table]` after `[[requirement]]`
    // - unknown key inside `[[requirement]]`
    // - escaped strings in `acceptance_tests` (`\"`, `\\`, `\n`)
    // - malformed arrays (missing comma, unclosed `"`, unclosed `'`)
    fs::create_dir_all(root.join("docs/architecture")).unwrap();
    fs::write(
        root.join("docs/architecture/REQUIREMENTS_TRACEABILITY.toml"),
        concat!(
            "[[requirement]]\n",
            "release = \"1.2.0\"\n",
            "status = \"deferred\"\n",
            "component = \"uccd\"\n",
            "unknown_field = \"ignored\"\n",
            "acceptance_tests = [\"t\\\"1\", \"t\\\\2\", \"t\\n3\"]\n",
            "evidence = [\"ev1\", \"ev2\"]\n",
            "[[requirement.sub]]\n",
            "id = \"SUB-IGNORED\"\n",
            "[requirement.meta]\n",
            "id = \"META-IGNORED\"\n",
            "[other_table]\n",
            "foo = \"bar\"\n",
            "[[requirement]]\n",
            "id = \"REQ-UNCLOSED\"\n",
            "release = \"1.2.0\"\n",
            "status = \"open\"\n",
            "component = \"uccd\"\n",
            "acceptance_tests = [\"closed\"]\n",
            "evidence = ['closed_single']\n",
        ),
    )
    .unwrap();

    // Tools workspace exercising:
    // - `[workspace.lints.clippy]` with invalid disallowed_types priority, `style = { level = "warn", priority = 2 }`,
    //   `style.priority = 3`, and malformed inline table field without `=`.
    // - `tools/clippy.toml` with nested array `[[...]]`, string escapes `\"`, `\\`, `\n`, and unclosed array.
    // - Multiple crates covering:
    //   * `c_attrs`: outer attr before items, `#! not_bracket`, nested `[` in `#![...]`, unclosed `#![forbid(unsafe_code`,
    //     and `#[cfg_attr(all(), allow(clippy::disallowed_types))]` with nested `[` and `(`.
    //   * `c_valid`: clean crate with explicit `bin = { path = "src/custom_bin.rs" }`, inline `test = { name = "no_path" }`,
    //     bare line without `=` in Cargo.toml, and symlinked `.rs` in `src/bin/` (unix).
    let tools = root.join("tools");
    fs::create_dir_all(tools.join("c_attrs/src")).unwrap();
    fs::create_dir_all(tools.join("c_valid/src/bin")).unwrap();
    fs::write(
        tools.join("Cargo.toml"),
        concat!(
            "[workspace]\n",
            "members = [\"c_attrs\", \"c_valid\"]\n",
            "[workspace.lints.clippy]\n",
            "disallowed_types = { level = \"deny\", priority = \"bad_prio\" }\n",
            "style = { level = \"warn\", priority = 2 }\n",
            "all.priority = -1\n",
        ),
    )
    .unwrap();
    fs::write(
        tools.join("clippy.toml"),
        concat!(
            "disallowed-types = [\n",
            "  { path = \"std::collections::HashMap\", reason = \"a\\\"b\\\\c\\nd\" },\n",
            "  { path = \"std::collections::HashSet\", nested = [\"x\"] },\n",
            "]\n",
            "bad-non-array = \"nope\"\n",
        ),
    )
    .unwrap();

    fs::write(
        tools.join("c_attrs/Cargo.toml"),
        "[package]\nname = \"c_attrs\"\n[lints]\nworkspace = true\n",
    )
    .unwrap();
    fs::write(
        tools.join("c_attrs/src/lib.rs"),
        concat!(
            "// SPDX-License-Identifier: GPL-3.0-or-later\n",
            "#[allow(dead_code)]\n",
            "pub fn before_inner() {}\n",
        ),
    )
    .unwrap();
    fs::write(
        tools.join("c_attrs/src/main.rs"),
        concat!(
            "// SPDX-License-Identifier: GPL-3.0-or-later\n",
            "#![cfg_attr(all([x]), allow(dead_code))]\n",
            "#![forbid(unsafe_code)]\n",
            "#[cfg_attr(all((1)), allow(clippy::disallowed_types))]\n",
            "fn main() {}\n",
        ),
    )
    .unwrap();
    fs::write(
        tools.join("c_attrs/build.rs"),
        "// SPDX-License-Identifier: GPL-3.0-or-later\n#! not_a_bracket\nfn main() {}\n",
    )
    .unwrap();
    fs::write(
        tools.join("c_attrs/src/bin_unclosed.rs"),
        "// SPDX-License-Identifier: GPL-3.0-or-later\n#![forbid(unsafe_code\n",
    )
    .unwrap();

    fs::write(
        tools.join("c_valid/Cargo.toml"),
        concat!(
            "bin = { path = \"src/custom_bin.rs\" }\n",
            "test = { name = \"missing_path_field\" }\n",
            "[package]\n",
            "name = \"c_valid\"\n",
            "[lints]\n",
            "workspace = true\n",
        ),
    )
    .unwrap();
    fs::write(
        tools.join("c_valid/src/lib.rs"),
        "// SPDX-License-Identifier: GPL-3.0-or-later\n#![forbid(unsafe_code)]\npub fn ok() {}\n",
    )
    .unwrap();
    fs::write(
        tools.join("c_valid/src/custom_bin.rs"),
        "// SPDX-License-Identifier: GPL-3.0-or-later\n#![forbid(unsafe_code)]\nfn main() {}\n",
    )
    .unwrap();

    #[cfg(unix)]
    {
        symlink(
            tools.join("c_valid/src/custom_bin.rs"),
            tools.join("c_valid/src/bin/sym_bin.rs"),
        )
        .unwrap();
    }

    let rep = run_phase3_check(root);
    let trace_joined = rep.requirements_traceability_present.violations.join("\n");
    assert!(
        trace_joined.contains("missing non-empty `id`"),
        "{trace_joined}"
    );
    let tools_joined = rep.tools_workspace_hygiene.violations.join("\n");
    assert!(
        !rep.tools_workspace_hygiene
            .violations
            .iter()
            .any(|v| v.contains("c_valid/Cargo.toml") && v.contains("TOML parse error")),
        "c_valid/Cargo.toml must not trigger TOML parse error: {tools_joined}"
    );
    assert!(
        tools_joined.contains("`disallowed_types` has invalid integer `priority`"),
        "{tools_joined}"
    );
    #[cfg(unix)]
    assert!(
        tools_joined.contains("symlink is forbidden"),
        "{tools_joined}"
    );

    // Also exercise `parse_traceability_v1_2_0` in `run_wiring_check` for `status = "deferred"`
    // (`other += 1`) and `[other_table]` flushing `in_req`.
    let wire = run_wiring_check(root);
    assert_eq!(wire.traceability_v1_2_0.other, 1);
    assert_eq!(wire.traceability_v1_2_0.open, 1);
}

#[test]
fn phase3_check_wiring_inline_mods_escapes_and_semantic_clippy_dispatch() {
    let tmp = TempDir::new().unwrap();
    let root_buf = tmp.path().canonicalize().unwrap();
    let root = root_buf.as_path();
    let uccd_src = root.join("crates/uccd/src");
    fs::create_dir_all(uccd_src.join("outer")).unwrap();
    fs::create_dir_all(root.join("docs/architecture")).unwrap();

    // Exercise:
    // - `#[path = "..."]` with escapes (`\\`, `\"`, `\n`, `\r`, `\t`, `\x`) and invalid raw string
    // - `#[path = "./outer/../outer/inner.rs"]` (`CurDir` + `ParentDir` normalization)
    // - inline `mod outer { #[cfg(test)] #[path = "inner.rs"] mod inner; }`
    // - nested `[` in attr, unclosed `#[attr`, nested `(` and string in `pub(...)`, unclosed `pub(`
    // - char escape `'\x41'`, unclosed normal string, unclosed raw string
    fs::write(
        uccd_src.join("lib.rs"),
        r####"
pub mod prod;

mod outer {
    #[cfg(test)]
    #[path = "inner.rs"]
    mod inner;
}

#[cfg(test)]
#[path = "./outer/../outer/inner.rs"]
mod curdir_path;

const ESC_CHAR: char = '\x41';
"####,
    )
    .unwrap();
    fs::write(
        uccd_src.join("prod.rs"),
        "pub fn run() { ProfileTxEngine::execute(); controllers::fan(); HardwareArbiter::execute_sync(); }\n",
    )
    .unwrap();
    fs::write(
        uccd_src.join("main.rs"),
        "fn main() { let _ = NamedPipeServer; }\n",
    )
    .unwrap();
    fs::write(
        uccd_src.join("outer/inner.rs"),
        "fn decoy() { ProfileTxEngine::execute(); }\n",
    )
    .unwrap();
    fs::write(
        root.join("docs/architecture/REQUIREMENTS_TRACEABILITY.toml"),
        "[[requirement]]\nid = \"REQ-1\"\nrelease = \"1.2.0\"\nstatus = \"verified\"\n",
    )
    .unwrap();

    let wire = run_wiring_check(root);
    assert!(wire.passed, "expected WIRED, got: {wire:?}");

    // Unclosed raw string & unclosed normal string must fail closed with a parse error.
    let bad_tmp = TempDir::new().unwrap();
    let bad_src = bad_tmp.path().join("crates/uccd/src");
    fs::create_dir_all(&bad_src).unwrap();
    fs::write(bad_src.join("unclosed_raw.rs"), "const A: &str = r#\"eof").unwrap();
    fs::write(bad_src.join("unclosed_str.rs"), "const B: &str = \"eof").unwrap();
    let wire_bad = run_wiring_check(bad_tmp.path());
    assert!(!wire_bad.passed);
    assert!(
        wire_bad.error.as_deref().is_some_and(
            |e| e.contains("unclosed_raw.rs") && e.contains("failed parsing Rust source")
        ),
        "expected fail-closed parse error for unclosed string literals, got: {:?}",
        wire_bad.error
    );

    // Exercise `run_tools_semantic_clippy_check` dispatching into `run_semantic_clippy_check`
    // using an invalid synthetic `tools/Cargo.toml` so cargo exits immediately offline.
    fs::create_dir_all(root.join("tools")).unwrap();
    fs::write(root.join("tools/Cargo.toml"), "not valid toml ===\n").unwrap();
    fs::write(root.join("tools/clippy.toml"), "disallowed-types = []\n").unwrap();
    let target_dir = root.join("clippy_target");
    let err = run_tools_semantic_clippy_check(root, &["--offline"], &target_dir).unwrap_err();
    assert!(
        err.contains("`cargo metadata` failed"),
        "expected cargo clippy failure on invalid manifest, got: {err}"
    );
}

// ============================================================================
// 2. crates/xtask/src/maintenance.rs wave 3 coverage
// ============================================================================

fn build_minimal_tcc_asar() -> Vec<u8> {
    let payload = concat!(
        "export const defaultFanProfiles = [
",
        "  { name: \"Balanced\", tableCPU: [{ temp: 40, speed: 20 }, { temp: 80, speed: 80 }], tableGPU: [{ temp: 40, speed: 20 }, { temp: 80, speed: 80 }] }
",
        "];
",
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

struct DeploymentFixture {
    _tmp: TempDir,
    repo: PathBuf,
    args: PrepareDeploymentArgs,
}

fn create_prepare_deployment_fixture(
    cmake_lists: &str,
    pkgbuild: &str,
    with_ucc_install: bool,
    with_unresolved_profile: bool,
) -> DeploymentFixture {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    let repo = base.join("repo");
    let build_dir = base.join("build");
    let data_dir = base.join("data");
    let tcc_dir = base.join("tcc");
    let tcc_archive = base.join("app.asar");
    let normal_tests = base.join("normal.xml");
    let preview_tests = base.join("preview.xml");
    let sysfs_leds = base.join("leds");
    let output_dir = base.join("bundle_out");

    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&build_dir).unwrap();
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&tcc_dir).unwrap();
    fs::create_dir_all(sysfs_leds.join("rgb:kbd_backlight")).unwrap();

    fs::write(repo.join("CMakeLists.txt"), cmake_lists).unwrap();
    fs::write(repo.join("PKGBUILD"), pkgbuild).unwrap();
    if with_ucc_install {
        fs::write(repo.join("ucc.install"), "post_install() { :; }\n").unwrap();
    }

    fs::write(
        build_dir.join("CMakeCache.txt"),
        concat!(
            "UCC_READ_ONLY_PREVIEW:BOOL=OFF\n",
            "CMAKE_INSTALL_PREFIX:PATH=/usr\n",
            "BUILD_GUI:BOOL=ON\n",
            "UCC_PACKAGE_RUST_RUNTIME:BOOL=ON\n",
        ),
    )
    .unwrap();

    // Minimal valid JUnit XML reports.
    let junit = "<testsuite><testcase name=\"ok\"/></testsuite>\n";
    fs::write(&normal_tests, junit).unwrap();
    fs::write(&preview_tests, junit).unwrap();

    // Minimal sysfs RGB keyboard fixture.
    fs::write(
        sysfs_leds.join("rgb:kbd_backlight/multi_intensity"),
        "0 0 0\n",
    )
    .unwrap();
    fs::write(sysfs_leds.join("rgb:kbd_backlight/max_brightness"), "255\n").unwrap();
    fs::write(sysfs_leds.join("rgb:kbd_backlight/brightness"), "128\n").unwrap();

    // Minimal Data/*.json + tcc/{settings,profiles} + valid app.asar for run_import_offline.
    let profile_id = if with_unresolved_profile {
        "missing-profile-id"
    } else {
        "p1"
    };
    fs::write(
        data_dir.join("config.json"),
        serde_json::json!({
            "settings": {
                "ac": { "cpu_profile": "balanced", "tuxedo_profile_id": profile_id },
                "type_c": { "cpu_profile": "balanced", "tuxedo_profile_id": profile_id },
                "bat": { "cpu_profile": "power-saver", "tuxedo_profile_id": profile_id }
            }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        data_dir.join("keyboard_colors.json"),
        "{\"0\": [255, 255, 255]}
",
    )
    .unwrap();
    fs::write(
        data_dir.join("lightbar.json"),
        "{}
",
    )
    .unwrap();
    fs::write(
        data_dir.join("gui_settings.json"),
        "{}
",
    )
    .unwrap();
    fs::write(
        tcc_dir.join("settings"),
        "{}
",
    )
    .unwrap();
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
    fs::write(&tcc_archive, build_minimal_tcc_asar()).unwrap();

    let args = PrepareDeploymentArgs {
        build_dir,
        data_dir,
        tcc_dir,
        tcc_archive,
        normal_tests,
        preview_tests,
        sysfs_leds,
        allow_gui_audit_failure: false,
        output_dir,
    };

    DeploymentFixture {
        _tmp: tmp,
        repo,
        args,
    }
}

#[test]
fn maintenance_prepare_deployment_happy_path_and_validation_errors() {
    // 1. Missing build_dir after valid normal/preview tests hits build_dir canonicalize error.
    let mut fix_missing_build = create_prepare_deployment_fixture(
        "project(ucc VERSION 1.2.0)\n",
        "epoch=0\n",
        false,
        false,
    );
    fix_missing_build.args.build_dir = fix_missing_build.repo.join("no_such_build");
    let noop = ScriptedRunner::new(|_, _| Ok(CmdOutput::ok("")));
    let err = prepare_deployment(
        &fix_missing_build.args,
        &fix_missing_build.repo,
        &noop,
        true,
    )
    .unwrap_err();
    assert!(
        err.contains("Failed resolving build-dir path"),
        "unexpected error: {err}"
    );

    // 2. Full happy-path prepare_deployment with epoch=0, non-alnum prerelease, ucc.install,
    //    staged autostart desktop file, and bsdtar creating the synthetic .pkg.tar.zst.
    let fix_ok = create_prepare_deployment_fixture(
        "project(ucc VERSION 1.2.0)\nset(UCC_PRERELEASE \"---\")\n",
        "epoch=0\n",
        true,
        false,
    );
    let stage_out = fix_ok.args.output_dir.clone();
    let runner_ok = ScriptedRunner::new(move |prog, args| {
        if prog == "cmake" {
            let autostart_dir = stage_out.join("stage/etc/xdg/autostart");
            fs::create_dir_all(&autostart_dir).unwrap();
            fs::write(
                autostart_dir.join("ucc-desktop-tray.desktop"),
                "[Desktop Entry]\nName=UCC Tray\n",
            )
            .unwrap();
            return Ok(CmdOutput::ok("cmake installed\n"));
        }
        if prog == "git" && args.iter().any(|a| a == "rev-parse") {
            return Ok(CmdOutput::ok("abcdef1234567890\n"));
        }
        if prog == "git" && args.iter().any(|a| a == "rev-list") {
            return Ok(CmdOutput::ok("42\n"));
        }
        if prog == "bsdtar" {
            if let Some(idx) = args.iter().position(|a| a == "--file") {
                if let Some(pkg_path) = args.get(idx + 1) {
                    fs::write(pkg_path, b"synthetic-zst-package").unwrap();
                }
            }
            return Ok(CmdOutput::ok(""));
        }
        if prog == "pacman" {
            return Ok(CmdOutput::ok("Name : ucc-rusted\n"));
        }
        Ok(CmdOutput::ok(""))
    });
    let res = prepare_deployment(&fix_ok.args, &fix_ok.repo, &runner_ok, true)
        .expect("happy-path prepare_deployment must succeed");
    assert_eq!(res["tests"], serde_json::json!([1, 1]));
    let pkginfo = fs::read_to_string(fix_ok.args.output_dir.join("stage/.PKGINFO")).unwrap();
    assert!(
        pkginfo.contains("pkgver = 1.2.0.r42.gabcdef12-1"),
        "{pkginfo}"
    );
    assert!(
        pkginfo.contains("backup = etc/xdg/autostart/ucc-desktop-tray.desktop"),
        "{pkginfo}"
    );
    assert!(fix_ok.args.output_dir.join("stage/.INSTALL").is_file());

    // 3. Invalid CMakeLists.txt VERSION (`1.2.x`), unterminated single-quoted epoch, and
    //    overflowing epoch in PKGBUILD.
    let bad_cases = [
        (
            "project(ucc VERSION 1.2.x)\n",
            "epoch=1\n",
            "Invalid VERSION '1.2.x'",
        ),
        (
            "project(ucc VERSION 1.2.0)\n",
            "epoch='1\n",
            "Unterminated single-quoted epoch=",
        ),
        (
            "project(ucc VERSION 1.2.0)\n",
            "epoch=99999999999999999999999999999\n",
            "Invalid epoch= in PKGBUILD",
        ),
    ];
    for (cmake, pkgbuild, expected) in bad_cases {
        let fix = create_prepare_deployment_fixture(cmake, pkgbuild, false, false);
        let runner = ScriptedRunner::new(|prog, args| {
            if prog == "git" && args.iter().any(|a| a == "rev-parse") {
                return Ok(CmdOutput::ok("12345678\n"));
            }
            if prog == "git" && args.iter().any(|a| a == "rev-list") {
                return Ok(CmdOutput::ok("7\n"));
            }
            Ok(CmdOutput::ok(""))
        });
        let err = prepare_deployment(&fix.args, &fix.repo, &runner, true).unwrap_err();
        assert!(err.contains(expected), "expected '{expected}', got '{err}'");
    }

    // 4. Unresolved profiles in migration report aborts prepare_deployment.
    let fix_unresolved =
        create_prepare_deployment_fixture("project(ucc VERSION 1.2.0)\n", "epoch=1\n", false, true);
    let err =
        prepare_deployment(&fix_unresolved.args, &fix_unresolved.repo, &noop, true).unwrap_err();
    assert!(
        err.contains("Some original profiles remain unresolved"),
        "unexpected error: {err}"
    );
}

#[test]
fn maintenance_deployment_manager_sleep_mode_validation_and_rollback_failures() {
    let tmp = TempDir::new().unwrap();
    let bundle = tmp.path().join("bundle");
    fs::create_dir_all(&bundle).unwrap();
    let pkg_name = "ucc-rusted-1.2.0-1-x86_64.pkg.tar.zst";
    let pkg_bytes = b"pkg-bytes";
    let caps_bytes = b"{}";
    fs::write(bundle.join(pkg_name), pkg_bytes).unwrap();
    fs::write(bundle.join("capabilities.json"), caps_bytes).unwrap();
    fs::write(
        bundle.join("deployment.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "package": pkg_name,
            "packageSha256": xtask::sha256_hex(pkg_bytes),
            "capabilitiesSha256": xtask::sha256_hex(caps_bytes),
            "version": "1.2.0",
            "guiAuditPassed": true,
            "inputs": []
        }))
        .unwrap(),
    )
    .unwrap();

    // 1. ENOTDIR when `var/lib/ucc` is a regular file instead of a directory.
    let enotdir_root = tmp.path().join("enotdir_root");
    fs::create_dir_all(enotdir_root.join("var/lib")).unwrap();
    fs::write(enotdir_root.join("var/lib/ucc"), b"file").unwrap();
    let noop_runner = ScriptedRunner::new(|prog, args| {
        if prog == "pacman" && args.first().map(String::as_str) == Some("-Q") {
            return Ok(CmdOutput::fail(1, "not installed"));
        }
        Ok(CmdOutput::ok(""))
    });
    let mut mgr = DeploymentManager::new(&bundle, &enotdir_root, &noop_runner);
    let err = mgr.install().unwrap_err();
    assert!(err.contains("Failed inspecting"), "{err}");

    // 2. Invalid manual_mode before sleep (`{"current_mode":"ac","manual_mode":"bogus"}`).
    let root_pre = tmp.path().join("root_pre");
    fs::create_dir_all(&root_pre).unwrap();
    let pre_sleep_runner = ScriptedRunner::new(|prog, args| {
        if prog == "pacman" && args.first().map(String::as_str) == Some("-Q") {
            return Ok(CmdOutput::fail(1, "not installed"));
        }
        if prog == "busctl" {
            return Ok(CmdOutput::ok("b true\n"));
        }
        if prog == "ucc-cli" {
            return Ok(CmdOutput::ok(
                r#"{"current_mode":"ac","manual_mode":"bogus"}"#,
            ));
        }
        Ok(CmdOutput::ok("active\n"))
    });
    let mut mgr = DeploymentManager::new(&bundle, &root_pre, &pre_sleep_runner);
    let err = mgr.install().unwrap_err();
    assert!(
        err.contains("Invalid manual power mode before sleep"),
        "{err}"
    );

    // 3. Valid manual_mode before sleep, invalid manual_mode after resume.
    let root_post = tmp.path().join("root_post");
    fs::create_dir_all(&root_post).unwrap();
    let ucc_cli_calls = AtomicUsize::new(0);
    let post_sleep_runner = ScriptedRunner::new(move |prog, args| {
        if prog == "pacman" && args.first().map(String::as_str) == Some("-Q") {
            return Ok(CmdOutput::fail(1, "not installed"));
        }
        if prog == "busctl" {
            return Ok(CmdOutput::ok("b true\n"));
        }
        if prog == "ucc-cli" {
            let n = ucc_cli_calls.fetch_add(1, Ordering::SeqCst);
            // Call 0: first health(), Call 1: pre-sleep status, Call 2: post-resume health(),
            // Call 3: post-resume status (returns invalid manual_mode).
            if n < 3 {
                return Ok(CmdOutput::ok(
                    r#"{"current_mode":"ac","manual_mode":"auto"}"#,
                ));
            }
            return Ok(CmdOutput::ok(
                r#"{"current_mode":"ac","manual_mode":"invalid_after"}"#,
            ));
        }
        Ok(CmdOutput::ok("active\n"))
    });
    let mut mgr = DeploymentManager::new(&bundle, &root_post, &post_sleep_runner);
    let err = mgr.install().unwrap_err();
    assert!(
        err.contains("Invalid manual power mode after resume"),
        "{err}"
    );

    // 4. Rollback failure when `systemctl unmask` returns Err (services_touched = true).
    let root_rb = tmp.path().join("root_rb");
    let deployments = root_rb.join("var/lib/ucc/deployments");
    let b_unmask = deployments.join("b-unmask");
    fs::create_dir_all(&b_unmask).unwrap();
    let state = DeploymentState {
        phase: "installed".to_string(),
        package: pkg_name.to_string(),
        manifest: serde_json::json!({}),
        package_install_started: false,
        package_installed: false,
        services_touched: true,
        units: BTreeMap::<String, UnitSnapshot>::new(),
    };
    fs::write(
        b_unmask.join("state.json"),
        serde_json::to_string(&state).unwrap(),
    )
    .unwrap();
    let fail_unmask = ScriptedRunner::new(|prog, args| {
        if prog == "systemctl" && args.first().map(String::as_str) == Some("unmask") {
            return Ok(CmdOutput::fail(1, "unmask failed"));
        }
        Ok(CmdOutput::ok(""))
    });
    let mut mgr = DeploymentManager::from_backup(&b_unmask, &root_rb, &fail_unmask).unwrap();
    let err = mgr.rollback().unwrap_err();
    assert!(err.contains("unmask failed"), "{err}");
}

#[test]
fn maintenance_desktop_transition_symlink_escape_and_rollback_warnings() {
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("source");
    fs::create_dir_all(&source).unwrap();
    let ok_runner = ScriptedRunner::new(|prog, args| {
        if prog == "systemctl" && args.iter().any(|a| a == "list-units") {
            return Ok(CmdOutput::ok("[]"));
        }
        Ok(CmdOutput::ok(""))
    });

    // 1. `~/.config/autostart` is a regular file -> ENOTDIR when inspecting desktop file.
    let home_enotdir = tmp.path().join("home_enotdir");
    fs::create_dir_all(home_enotdir.join(".config")).unwrap();
    fs::write(home_enotdir.join(".config/autostart"), b"not a dir").unwrap();
    let dt = DesktopTransition::new(&tmp.path().join("st_enotdir"), &home_enotdir, &ok_runner);
    let err = dt.quiesce(&source).unwrap_err();
    assert!(err.contains("Failed inspecting"), "{err}");

    #[cfg(unix)]
    {
        // 2. `~/.config/autostart/control-center.desktop` is a symlink -> refused during quiesce.
        let home_sym_file = tmp.path().join("home_sym_file");
        fs::create_dir_all(home_sym_file.join(".config/autostart")).unwrap();
        let target = tmp.path().join("outside.desktop");
        fs::write(&target, b"[Desktop Entry]\n").unwrap();
        symlink(
            &target,
            home_sym_file.join(".config/autostart/control-center.desktop"),
        )
        .unwrap();
        let dt =
            DesktopTransition::new(&tmp.path().join("st_sym_file"), &home_sym_file, &ok_runner);
        let err = dt.quiesce(&source).unwrap_err();
        assert!(
            err.contains("Refusing to quiesce desktop file through symlink"),
            "{err}"
        );

        // 3. `activate` rollback warning when `prev_override_existed = true` and backup is missing,
        //    and when `prev_override_existed = false` and autostart dir is read-only.
        let prefs = tmp.path().join("prefs.json");
        fs::write(&prefs, b"{}").unwrap();

        if require_non_root_or_skip(
            "DesktopTransition::activate and capture_gallery read-only 0o500 checks",
        ) {
            // Case A: prev_override_existed = true, backup file deleted before save fails.
            let h_a = tmp.path().join("h_warn_a");
            let st_a = tmp.path().join("st_warn_a");
            fs::create_dir_all(h_a.join(".config/autostart")).unwrap();
            fs::write(
                h_a.join(".config/autostart/control-center.desktop"),
                b"[Desktop Entry]\nName=Old\n",
            )
            .unwrap();
            let dt_q = DesktopTransition::new(&st_a, &h_a, &ok_runner).without_user_unit_dir();
            dt_q.quiesce(&source).unwrap();
            // Remove the backed-up desktop file so rollback restore logs a warning.
            fs::remove_file(st_a.join("files/.config/autostart/control-center.desktop")).unwrap();
            let st_a_clone = st_a.clone();
            let lock_a = ScriptedRunner::new(move |prog, args| {
                if prog == "systemctl" && args.len() >= 2 && args[1] == "is-active" {
                    fs::set_permissions(&st_a_clone, fs::Permissions::from_mode(0o500)).unwrap();
                }
                Ok(CmdOutput::ok(""))
            });
            let _st_a_guard = ChmodGuard::new(st_a.clone(), 0o700);
            let dt_a = DesktopTransition::new(&st_a, &h_a, &lock_a).without_user_unit_dir();
            let err_a = dt_a
                .activate(&prefs)
                .expect_err("activate must fail when state_dir is read-only");
            drop(_st_a_guard);
            let err_a_low = err_a.to_ascii_lowercase();
            assert!(
                err_a_low.contains("state.json") && err_a_low.contains("permission denied"),
                "expected state.json permission error in Case A, got: {err_a}"
            );
            let calls_a = lock_a.recorded_calls();
            assert!(
                calls_a
                    .iter()
                    .any(|(p, a)| p == "systemctl" && a.iter().any(|s| s == "is-active")),
                "expected systemctl is-active in Case A: {calls_a:?}"
            );
            assert!(
                calls_a
                    .iter()
                    .any(|(p, a)| p == "systemctl" && a.iter().any(|s| s == "stop")),
                "expected rollback systemctl stop in Case A: {calls_a:?}"
            );

            // Case B: prev_override_existed = false, autostart dir locked read-only before save fails.
            let h_b = tmp.path().join("h_warn_b");
            let st_b = tmp.path().join("st_warn_b");
            let autostart_b = h_b.join(".config/autostart");
            fs::create_dir_all(&autostart_b).unwrap();
            let dt_qb = DesktopTransition::new(&st_b, &h_b, &ok_runner).without_user_unit_dir();
            dt_qb.quiesce(&source).unwrap();
            let st_b_clone = st_b.clone();
            let autostart_b_clone = autostart_b.clone();
            let lock_b = ScriptedRunner::new(move |prog, args| {
                if prog == "systemctl" && args.len() >= 2 && args[1] == "is-active" {
                    fs::set_permissions(&st_b_clone, fs::Permissions::from_mode(0o500)).unwrap();
                    fs::set_permissions(&autostart_b_clone, fs::Permissions::from_mode(0o500))
                        .unwrap();
                }
                Ok(CmdOutput::ok(""))
            });
            let _st_b_guard = ChmodGuard::new(st_b.clone(), 0o700);
            let _autostart_b_guard = ChmodGuard::new(autostart_b.clone(), 0o700);
            let dt_b = DesktopTransition::new(&st_b, &h_b, &lock_b).without_user_unit_dir();
            let err_b = dt_b
                .activate(&prefs)
                .expect_err("activate must fail when state_dir/autostart are read-only");
            drop(_autostart_b_guard);
            drop(_st_b_guard);
            let err_b_low = err_b.to_ascii_lowercase();
            assert!(
                err_b_low.contains("control-center.desktop")
                    && err_b_low.contains("permission denied"),
                "expected control-center.desktop permission error in Case B, got: {err_b}"
            );
            let calls_b = lock_b.recorded_calls();
            assert!(
                calls_b
                    .iter()
                    .any(|(p, a)| p == "systemctl" && a.iter().any(|s| s == "is-active")),
                "expected systemctl is-active in Case B: {calls_b:?}"
            );
            assert!(
                calls_b
                    .iter()
                    .any(|(p, a)| p == "systemctl" && a.iter().any(|s| s == "stop")),
                "expected rollback systemctl stop in Case B: {calls_b:?}"
            );

            // 4. `capture_gallery` fails cleanly when stale PNG cannot be removed (read-only theme dir).
            let g_repo = tmp.path().join("g_repo");
            let g_build = tmp.path().join("g_build");
            let g_out = tmp.path().join("g_out");
            fs::create_dir_all(&g_repo).unwrap();
            fs::create_dir_all(g_build.join("include")).unwrap();
            fs::write(
                g_build.join("include/version.h"),
                "#define UCC_VERSION_FULL \"1.2.0\"\n",
            )
            .unwrap();
            let light_dir = g_out.join("light");
            fs::create_dir_all(&light_dir).unwrap();
            fs::write(light_dir.join("stale.png"), b"png").unwrap();
            fs::set_permissions(&light_dir, fs::Permissions::from_mode(0o500)).unwrap();
            let _light_guard = ChmodGuard::new(light_dir.clone(), 0o700);
            let g_args = CaptureGalleryArgs {
                build_dir: g_build,
                output_dir: g_out,
            };
            let g_res = capture_gallery(&g_args, &g_repo, &ok_runner);
            drop(_light_guard);
            let g_err = g_res.unwrap_err();
            assert!(
                g_err.contains("Failed removing stale gallery file"),
                "{g_err}"
            );

            // 5. Verify recorded_calls helper is exercised when the non-root quiesce/capture paths ran.
            assert!(!ok_runner.recorded_calls().is_empty());
        }
    }

    // Validate DesktopTransitionState JSON serialization roundtrip.
    let sample = DesktopTransitionState {
        phase: "quiesced".to_string(),
        source: source.display().to_string(),
        old_units: Vec::new(),
        files: BTreeMap::new(),
    };
    let encoded = serde_json::to_string(&sample).unwrap();
    let decoded: DesktopTransitionState = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded.phase, "quiesced");
    assert_eq!(decoded.source, source.display().to_string());
    assert!(decoded.old_units.is_empty());
    assert!(decoded.files.is_empty());
}

// ============================================================================
// 3. crates/xtask/src/main.rs CLI dispatch coverage via CARGO_BIN_EXE_xtask
// ============================================================================

#[test]
fn xtask_cli_wiring_enforce_unexpected_arg_parser_check_and_capture_gallery_default_out() {
    // 1. `wiring-check` unexpected positional argument.
    let out = Command::new(xtask_bin())
        .args(["wiring-check", "unexpected_pos"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("wiring-check received unexpected argument"),
        "{stderr}"
    );

    // 2. `wiring-check --enforce` exercises the enforce branch on the live repo (read-only)
    //    without a tautological `if passed` oracle: all 4 targets must be wired, and because
    //    REQUIREMENTS_TRACEABILITY.toml still has open v1.2.0 requirements, `--enforce` must fail.
    let out = Command::new(xtask_bin())
        .args(["wiring-check", "--enforce"])
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "wiring-check --enforce must exit non-zero while v1.2.0 requirements remain open"
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let targets = json["targets"]
        .as_array()
        .expect("wiring-check --enforce JSON must include `targets` array");
    assert_eq!(targets.len(), 4, "expected 4 targets in {json}");
    assert!(
        targets.iter().all(|t| t["wired"].as_bool() == Some(true)),
        "all 4 live-repo integration targets must be wired: {json}"
    );
    assert_eq!(
        json["passed"],
        serde_json::Value::Bool(false),
        "wiring-check --enforce JSON must have passed=false on open v1.2.0 traceability: {json}"
    );
    assert_eq!(
        json["status"],
        serde_json::Value::String("INTEGRATION_BLOCKED".to_string()),
        "wiring-check --enforce status must be INTEGRATION_BLOCKED: {json}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("wiring-check --enforce failed (status=INTEGRATION_BLOCKED)"),
        "{stderr}"
    );

    // 3. `parser-check` read-only subcommand succeeds and prints JSON.
    let out = Command::new(xtask_bin())
        .arg("parser-check")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "parser-check failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        json["versions_matched"].as_u64().is_some_and(|n| n > 0),
        "expected positive versions_matched in parser-check JSON: {json}"
    );
    assert!(
        json["json_files_checked"].as_u64().is_some_and(|n| n > 0),
        "expected positive json_files_checked in parser-check JSON: {json}"
    );
    assert!(
        json["sbom_components"].as_u64().is_some_and(|n| n > 0),
        "expected positive sbom_components in parser-check JSON: {json}"
    );

    // 4. `capture-gallery --build <missing>` without `--output` exercises default output_dir
    //    computation and exits cleanly before creating or writing anything.
    let tmp = TempDir::new().unwrap();
    let missing_build = tmp.path().join("no_such_build");
    let out = Command::new(xtask_bin())
        .args([
            "capture-gallery",
            "--build",
            missing_build.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr_gal = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr_gal.contains("no_such_build"),
        "expected missing-build path error in stderr, got: {stderr_gal}"
    );
}

#[test]
fn xtask_cli_install_runtime_and_dist_metadata_with_gui_and_sbom_rollback() {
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
        fs::write(&p, format!("#!/bin/sh\n# dummy {name}\n")).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    }

    // 1. `install-runtime <dest> <bins>` installs all 7 binaries into TempDir.
    let runtime_dest = tmp.path().join("runtime_dest");
    let out = Command::new(xtask_bin())
        .args([
            "install-runtime",
            runtime_dest.to_str().unwrap(),
            bins.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "install-runtime failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(runtime_dest.join(format!("bin/uccd{exe_suffix}")).is_file());
    assert!(runtime_dest
        .join(format!("lib/ucc/ucc-sleep{exe_suffix}"))
        .is_file());
    for rel in [
        "share/man/man1/ucc-cli.1",
        "share/bash-completion/completions/ucc-cli",
        "share/zsh/site-functions/_ucc-cli",
        "share/fish/vendor_completions.d/ucc-cli.fish",
    ] {
        let p = runtime_dest.join(rel);
        assert!(p.is_file(), "install-runtime must stage {rel}");
        assert!(
            fs::metadata(&p).unwrap().len() > 0,
            "install-runtime staged empty {rel}"
        );
    }

    // 2. `dist <dest> <bins>` with `UCC_BUILD_COMMIT` env var and pre-staged `bin/ucc-gui`
    //    exercises `current_git_short_sha_with_env` env branch and `includes_gui = true`.
    let dist_gui = tmp.path().join("dist_gui");
    fs::create_dir_all(dist_gui.join("bin")).unwrap();
    let gui_bin = dist_gui.join(format!("bin/ucc-gui{exe_suffix}"));
    fs::write(&gui_bin, b"dummy-gui-binary").unwrap();
    let out = Command::new(xtask_bin())
        .env("UCC_BUILD_COMMIT", "deadbeef")
        .args(["dist", dist_gui.to_str().unwrap(), bins.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "dist with ucc-gui failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let manifest_raw =
        fs::read_to_string(dist_gui.join("share/doc/ucc/RELEASE_MANIFEST.json")).unwrap();
    let manifest: serde_json::Value = serde_json::from_str(&manifest_raw).unwrap();
    assert_eq!(manifest["commit"], "deadbeef");
    assert_eq!(manifest["artifacts_scope"], "rust-runtime+qt6-gui");

    // 3. `dist <dest> <bins>` rollback when SBOM.json is a directory and no previous manifest exists.
    let dist_rb_new = tmp.path().join("dist_rb_new");
    fs::create_dir_all(dist_rb_new.join("share/doc/ucc/SBOM.json")).unwrap();
    fs::write(dist_rb_new.join("share/doc/ucc/SBOM.json/keep"), b"x").unwrap();
    let out = Command::new(xtask_bin())
        .env("UCC_BUILD_COMMIT", "cafebabe")
        .args([
            "dist",
            dist_rb_new.to_str().unwrap(),
            bins.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "dist must fail when SBOM.json is a non-empty directory"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Is a directory")
            || stderr.contains("Directory not empty")
            || stderr.contains("not a regular file"),
        "expected directory error in stderr, got: {stderr}"
    );
    assert!(
        !dist_rb_new
            .join("share/doc/ucc/RELEASE_MANIFEST.json")
            .exists(),
        "newly written RELEASE_MANIFEST.json must be removed on SBOM rollback"
    );

    // 4. `dist <dest> <bins>` rollback when SBOM.json is a directory and previous manifest exists.
    let dist_rb_prev = tmp.path().join("dist_rb_prev");
    fs::create_dir_all(dist_rb_prev.join("share/doc/ucc/SBOM.json")).unwrap();
    fs::write(dist_rb_prev.join("share/doc/ucc/SBOM.json/keep"), b"x").unwrap();
    let prev_manifest_path = dist_rb_prev.join("share/doc/ucc/RELEASE_MANIFEST.json");
    fs::write(&prev_manifest_path, "{\"previous\":true}\n").unwrap();
    let out = Command::new(xtask_bin())
        .env("UCC_BUILD_COMMIT", "cafebabe")
        .args([
            "dist",
            dist_rb_prev.to_str().unwrap(),
            bins.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "dist must fail when SBOM.json is a non-empty directory"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Is a directory")
            || stderr.contains("Directory not empty")
            || stderr.contains("not a regular file"),
        "expected directory error in stderr, got: {stderr}"
    );
    assert_eq!(
        fs::read_to_string(&prev_manifest_path).unwrap(),
        "{\"previous\":true}\n",
        "previous RELEASE_MANIFEST.json must be restored on SBOM rollback"
    );
}
