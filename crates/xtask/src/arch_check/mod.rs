// SPDX-License-Identifier: GPL-3.0-or-later

//! Architecture guardrails (`arch-check`), performance/workspace baseline
//! verification (`baseline-check`), and Phase 2 safety gates (`phase2-check`).

mod baseline;
mod clock_hygiene;
mod manifests;
mod phase2;
mod rust_ast;
mod safety_contract;

use serde::Serialize;
use std::fs;
use std::path::{Component, Path, PathBuf};

pub use baseline::{run_baseline_check, validate_perf_baseline_schema};
pub use manifests::{
    check_no_sim_deps_in_lock_content, check_no_sim_deps_in_prod_lock, load_workspace_inventory,
    run_semantic_clippy_check,
};
pub(crate) use manifests::{
    expand_workspace_member_pattern, run_semantic_clippy_check_with_preloaded_inventory,
};

pub use clock_hygiene::check_clock_hygiene;
pub use phase2::{
    check_kernel_validation_bounds, check_validation_gen_zero_diff,
    validate_kernel_validation_content, KernelSafetyBounds,
};
pub use rust_ast::check_no_hardcoded_o_nofollow_octal;
#[allow(unused_imports)]
pub(crate) use rust_ast::{
    collect_cfg_test_only_files, compute_line_starts, expr_attrs, expr_is_cfg_test,
    has_cfg_test_attr, impl_item_attrs, item_attrs, meta_is_cfg_test, normalize_lexical_path,
    path_is_unraw_ident, preprocess_rust_source, span_bytes, stmt_is_cfg_test,
    token_stream_byte_range, trait_item_attrs, unraw_ident, CfgAttrArgs,
};
pub use safety_contract::{
    check_safety_contract_citations, check_safety_contract_isolation,
    check_safety_contract_manifest_content,
};

/// Production source targets scanned by `CLOCK_HYGIENE`.
pub const CLOCK_HYGIENE_TARGETS: &[&str] = &[
    "crates/ucc-core/src",
    "crates/ucc-contracts/src",
    "crates/ucc-daemon-core/src",
    "crates/ucc-hardware/src",
    "crates/uccd/src",
    "crates/ucc-dbus/src",
    "crates/ucc-lighting/src",
];

/// Inline/preceding-line marker that explicitly permits a `RealClock` adapter call.
pub const CLOCK_HYGIENE_ALLOW_MARKER: &str = "// CLOCK_HYGIENE: RealClock adapter";

/// Explicit clock boundary adapter module containing `RealClock`.
pub const CLOCK_BOUNDARY_ADAPTER_REL: &str = "crates/ucc-hardware/src/traits.rs";

/// Simulation-only crates forbidden from appearing in the root production `Cargo.lock`.
pub const FORBIDDEN_SIM_CRATES: &[&str] = &[
    "proptest",
    "stateright",
    "loom",
    "libm",
    "ratatui",
    "crossterm",
    "egui",
    "eframe",
    "slint",
    "ucc-sim-runtime",
    "ucc-sim-verify",
    "ucc-sim-cal",
    "ucc-sim-periph",
    "ucc-cleanroom-sim",
    "ucc-spec-gen",
    "ucc-safety-contract",
    "ucc-stand-ui",
    "ucc-e6-registry",
];

/// Relative path of the v1.0 performance baseline specification.
pub const PERF_BASELINE_SPEC_REL_PATH: &str = "specs/perf-baseline-v1.0.json";

/// Minimum required workspace crate count invariant.
pub const MIN_WORKSPACE_CRATES: usize = 10;

/// Canonical versioned manifest paths tracked by `xtask check-versions` and `baseline-check`.
pub const VERSIONED_MANIFEST_REL_PATHS: &[&str] = &[
    "Cargo.toml",
    "tools/Cargo.toml",
    "CMakeLists.txt",
    "libucc-dbus/CMakeLists.txt",
    "PKGBUILD",
    "ucc.spec",
    "package.nix",
    "debian/changelog",
    "kernel/uwcc-rs/dkms.conf",
    "kernel/uwcc-rs/packaging/arch/PKGBUILD",
];

/// Crates/identifiers strictly forbidden from `tools/ucc-safety-contract` (Contract C11 / B6).
pub const FORBIDDEN_SAFETY_CONTRACT_DEPS: &[&str] = &[
    "ucc-hardware",
    "ucc_hardware",
    "uwcc-rs",
    "uwcc_rs",
    "ucc-spec-gen",
    "ucc_spec_gen",
    "hardware-spec",
    "hardware_spec",
    "HardwareSpec",
];

/// Relative path to the safety contract Cargo manifest.
pub const SAFETY_CONTRACT_MANIFEST_REL_PATH: &str = "tools/ucc-safety-contract/Cargo.toml";
/// Relative path to the safety contract source directory.
pub const SAFETY_CONTRACT_SRC_REL_PATH: &str = "tools/ucc-safety-contract/src";
/// Relative path to the SSOT spec generator manifest.
pub const SPEC_GEN_MANIFEST_REL_PATH: &str = "tools/ucc-spec-gen/Cargo.toml";
/// Relative path to the generated kernel validation file.
pub const VALIDATION_GEN_REL_PATH: &str = "kernel/uwcc-rs/src/validation_gen.rs";
/// Relative path to the hand-written kernel validation file.
pub const KERNEL_VALIDATION_REL_PATH: &str = "kernel/uwcc-rs/src/validation.rs";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClockViolation {
    pub file: String,
    pub line: usize,
    pub snippet: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClockHygieneReport {
    pub rule: &'static str,
    pub passed: bool,
    pub files_scanned: usize,
    pub violations: Vec<ClockViolation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SimDepViolation {
    pub crate_name: String,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SimDepsLockReport {
    pub rule: &'static str,
    pub passed: bool,
    pub packages_scanned: usize,
    pub violations: Vec<SimDepViolation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NoHardcodedONofollowReport {
    pub rule: &'static str,
    pub passed: bool,
    pub files_scanned: usize,
    pub violations: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArchCheckReport {
    pub passed: bool,
    pub clock_hygiene: ClockHygieneReport,
    pub no_sim_deps_in_prod_lock: SimDepsLockReport,
    pub no_hardcoded_o_nofollow_octal: NoHardcodedONofollowReport,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BaselineCheckReport {
    pub passed: bool,
    pub spec_path: String,
    pub workspace_crates: usize,
    pub versioned_manifests: usize,
    pub kernel_uwcc_rs_present: bool,
    pub spec_valid: bool,
    pub errors: Vec<String>,
}

/// Cargo target metadata discovered via `cargo metadata --no-deps`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TargetInventory {
    pub name: String,
    pub kinds: Vec<String>,
    pub src_path: PathBuf,
}

/// Cargo workspace package metadata discovered via `cargo metadata --no-deps`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PackageInventory {
    pub name: String,
    pub manifest_path: PathBuf,
    pub crate_root: PathBuf,
    pub features: Vec<String>,
    pub targets: Vec<TargetInventory>,
}

/// Single source-of-truth workspace inventory loaded from `cargo metadata`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkspaceInventory {
    pub workspace_root: PathBuf,
    pub packages: Vec<PackageInventory>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Phase2GateReport {
    pub rule: &'static str,
    pub passed: bool,
    pub violations: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Phase2GateReport {
    pub(crate) fn err(rule: &'static str, msg: impl Into<String>) -> Self {
        Self {
            rule,
            passed: false,
            violations: Vec::new(),
            error: Some(msg.into()),
        }
    }
    pub(crate) fn from_violations(rule: &'static str, violations: Vec<String>) -> Self {
        Self {
            rule,
            passed: violations.is_empty(),
            violations,
            error: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Phase2CheckReport {
    pub passed: bool,
    pub safety_contract_isolation: Phase2GateReport,
    pub safety_contract_citations: Phase2GateReport,
    pub validation_gen_zero_diff: Phase2GateReport,
    pub kernel_validation_bounds: Phase2GateReport,
}

/// Runs all `arch-check` rules against `repo_root`.
pub fn run_arch_check(repo_root: &Path) -> ArchCheckReport {
    let (clock_hygiene, no_sim_deps_in_prod_lock, no_hardcoded_o_nofollow_octal) =
        std::thread::scope(|s| {
            let clk = s.spawn(|| check_clock_hygiene(repo_root));
            let oct = s.spawn(|| check_no_hardcoded_o_nofollow_octal(repo_root));
            let lock = check_no_sim_deps_in_prod_lock(repo_root);
            (
                clk.join().unwrap_or_else(|p| std::panic::resume_unwind(p)),
                lock,
                oct.join().unwrap_or_else(|p| std::panic::resume_unwind(p)),
            )
        });
    let passed = clock_hygiene.passed
        && no_sim_deps_in_prod_lock.passed
        && no_hardcoded_o_nofollow_octal.passed;
    ArchCheckReport {
        passed,
        clock_hygiene,
        no_sim_deps_in_prod_lock,
        no_hardcoded_o_nofollow_octal,
    }
}

/// Runs all 4 fail-closed Phase 2 CI gates against `repo_root`.
pub fn run_phase2_check(repo_root: &Path) -> Phase2CheckReport {
    let (
        safety_contract_isolation,
        safety_contract_citations,
        validation_gen_zero_diff,
        kernel_validation_bounds,
    ) = std::thread::scope(|s| {
        let gen_h = s.spawn(|| check_validation_gen_zero_diff(repo_root));
        let iso = check_safety_contract_isolation(repo_root);
        let cit = check_safety_contract_citations(repo_root);
        let bnd = check_kernel_validation_bounds(repo_root);
        (
            iso,
            cit,
            gen_h
                .join()
                .unwrap_or_else(|p| std::panic::resume_unwind(p)),
            bnd,
        )
    });
    let passed = safety_contract_isolation.passed
        && safety_contract_citations.passed
        && validation_gen_zero_diff.passed
        && kernel_validation_bounds.passed;
    Phase2CheckReport {
        passed,
        safety_contract_isolation,
        safety_contract_citations,
        validation_gen_zero_diff,
        kernel_validation_bounds,
    }
}

/// Returns `true` if `ch` is a valid Rust identifier character.
pub fn is_rust_ident_char(ch: char) -> bool {
    ch == '_' || ch.is_alphanumeric()
}

fn check_entry_not_symlink(p: &Path, want_dir: bool) -> Result<bool, String> {
    match fs::symlink_metadata(p) {
        Ok(m) if m.file_type().is_symlink() => {
            Err(format!("symlink is forbidden: {}", p.display()))
        }
        Ok(m) => Ok(if want_dir { m.is_dir() } else { m.is_file() }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("failed inspecting {}: {e}", p.display())),
    }
}

pub(crate) fn check_dir_not_symlink(p: &Path) -> Result<bool, String> {
    check_entry_not_symlink(p, true)
}

pub(crate) fn check_file_not_symlink(p: &Path) -> Result<bool, String> {
    check_entry_not_symlink(p, false)
}

pub(crate) fn check_path_no_symlinks(
    root: &Path,
    rel: &str,
) -> Result<Option<fs::Metadata>, String> {
    let mut cur = root.to_path_buf();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(seg) => {
                cur.push(seg);
                match fs::symlink_metadata(&cur) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        return Err(format!("symlink is forbidden: {}", cur.display()));
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                    Err(e) => return Err(format!("failed inspecting {}: {e}", cur.display())),
                }
            }
            Component::CurDir => {}
            _ => return Err(format!("invalid relative path component in `{rel}`")),
        }
    }
    match fs::symlink_metadata(&cur) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(format!("symlink is forbidden: {}", cur.display()))
        }
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("failed inspecting {}: {e}", cur.display())),
    }
}

pub(crate) fn check_existing_ancestors_no_symlinks(path: &Path, label: &str) -> Result<(), String> {
    let (mut cur, mut saw_missing) = (PathBuf::new(), false);
    for comp in path.components() {
        match comp {
            Component::ParentDir if saw_missing => {
                return Err(format!(
                    "{label} contains `..` after missing component: {}",
                    path.display()
                ));
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                cur.push(comp.as_os_str())
            }
            Component::CurDir => {}
            Component::Normal(seg) => {
                cur.push(seg);
                if saw_missing {
                    continue;
                }
                match fs::symlink_metadata(&cur) {
                    Ok(m) if m.file_type().is_symlink() => {
                        return Err(format!(
                            "{label} ancestor symlink forbidden: {}",
                            cur.display()
                        ));
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => saw_missing = true,
                    Err(e) => {
                        return Err(format!("symlink_metadata {label} {}: {e}", cur.display()))
                    }
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn collect_all_rs_files(
    dir: &Path,
    skip_top_dir: Option<&str>,
    out: &mut Vec<PathBuf>,
) -> Result<(), String> {
    if !check_dir_not_symlink(dir)? {
        return Ok(());
    }
    collect_all_rs_files_inner(dir, skip_top_dir, 0, out)?;
    out.sort();
    Ok(())
}

fn collect_all_rs_files_inner(
    dir: &Path,
    skip_top_dir: Option<&str>,
    depth: usize,
    out: &mut Vec<PathBuf>,
) -> Result<(), String> {
    if depth > 32 {
        return Err(format!(
            "directory nesting too deep under {}",
            dir.display()
        ));
    }
    let entries = fs::read_dir(dir).map_err(|e| format!("read_dir {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("dir entry in {}: {e}", dir.display()))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("symlink_metadata {}: {e}", path.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!("symlink is forbidden: {}", path.display()));
        }
        let name = entry.file_name();
        if depth == 0 && skip_top_dir.is_some_and(|skip| name == skip) {
            continue;
        }
        if meta.is_dir() {
            collect_all_rs_files_inner(&path, None, depth + 1, out)?;
        } else if meta.is_file() && path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
    Ok(())
}

enum GlobToken<'a> {
    Star,
    Any,
    Literal(char),
    Class { neg: bool, chars: &'a [char] },
}

fn class_matches(neg: bool, mut rem: &[char], tc: char) -> bool {
    let mut matched = false;
    while let Some(&c) = rem.first() {
        if rem.get(1) == Some(&'-') && rem.len() >= 3 {
            matched |= tc >= c && tc <= rem[2];
            rem = &rem[3..];
        } else {
            matched |= tc == c;
            rem = &rem[1..];
        }
    }
    matched != neg
}

pub(crate) fn glob_segment_matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let mut tokens = Vec::with_capacity(p.len());
    let mut idx = 0usize;
    while idx < p.len() {
        match p[idx] {
            '*' => {
                tokens.push(GlobToken::Star);
                idx += 1;
            }
            '?' => {
                tokens.push(GlobToken::Any);
                idx += 1;
            }
            '[' => {
                let mut cur = idx + 1;
                if cur >= p.len() {
                    return false;
                }
                let neg = matches!(p[cur], '!' | '^');
                if neg {
                    cur += 1;
                }
                let class_start = cur;
                // POSIX bracket expressions: a leading `]` immediately after `[`,
                // `[!`, or `[^` is a literal member of the class, not the closing `]`.
                let search_start = if p.get(cur) == Some(&']') {
                    cur + 1
                } else {
                    cur
                };
                if search_start >= p.len() {
                    return false;
                }
                let Some(rel_close) = p[search_start..].iter().position(|&c| c == ']') else {
                    return false;
                };
                let close_idx = search_start + rel_close;
                let chars = &p[class_start..close_idx];
                tokens.push(GlobToken::Class { neg, chars });
                idx = close_idx + 1;
            }
            ch => {
                tokens.push(GlobToken::Literal(ch));
                idx += 1;
            }
        }
    }

    let n = t.len();
    let mut dp = vec![false; n + 1];
    dp[0] = true;
    for tok in tokens {
        match tok {
            GlobToken::Star => {
                for j in 1..=n {
                    dp[j] |= dp[j - 1];
                }
            }
            GlobToken::Any => {
                for j in (1..=n).rev() {
                    dp[j] = dp[j - 1];
                }
                dp[0] = false;
            }
            GlobToken::Literal(pc) => {
                for j in (1..=n).rev() {
                    dp[j] = dp[j - 1] && t[j - 1] == pc;
                }
                dp[0] = false;
            }
            GlobToken::Class { neg, chars } => {
                for j in (1..=n).rev() {
                    dp[j] = dp[j - 1] && class_matches(neg, chars, t[j - 1]);
                }
                dp[0] = false;
            }
        }
    }
    dp[n]
}

#[cfg(test)]
mod glob_tests {
    use super::glob_segment_matches;

    #[test]
    fn posix_bracket_expressions_handle_leading_right_bracket() {
        // Unclosed bracket expressions must not match.
        assert!(!glob_segment_matches("[]", "a"));
        assert!(!glob_segment_matches("[!]", "a"));
        assert!(!glob_segment_matches("[^]", "a"));
        assert!(!glob_segment_matches("[!]", "]"));

        // Literal `]` immediately after `[` or `[!`/`[^`.
        assert!(glob_segment_matches("[]]", "]"));
        assert!(!glob_segment_matches("[]]", "a"));
        assert!(glob_segment_matches("[!]]", "a"));
        assert!(!glob_segment_matches("[!]]", "]"));

        assert!(glob_segment_matches("[]a]", "]"));
        assert!(glob_segment_matches("[]a]", "a"));
        assert!(!glob_segment_matches("[]a]", "b"));

        assert!(glob_segment_matches("[!]a]", "b"));
        assert!(!glob_segment_matches("[!]a]", "]"));
        assert!(!glob_segment_matches("[!]a]", "a"));

        assert!(glob_segment_matches("[^]a]", "b"));
        assert!(!glob_segment_matches("[^]a]", "]"));
        assert!(!glob_segment_matches("[^]a]", "a"));
    }

    #[test]
    fn r1_04_glob_segment_matches_wildcards_ranges_and_negation() {
        assert!(glob_segment_matches("*", ""));
        assert!(glob_segment_matches("*", "anything"));
        assert!(glob_segment_matches("a?c", "abc"));
        assert!(!glob_segment_matches("a?c", "ac"));
        assert!(glob_segment_matches("ucc-*", "ucc-core"));
        assert!(!glob_segment_matches("ucc-*", "xtask"));
        assert!(glob_segment_matches("v[0-9].?", "v3.x"));
        assert!(!glob_segment_matches("v[0-9].?", "va.x"));
        assert!(glob_segment_matches("[!0-9]foo", "afoo"));
        assert!(!glob_segment_matches("[!0-9]foo", "5foo"));
        assert!(glob_segment_matches("[^a-c]*", "d123"));
        assert!(!glob_segment_matches("[^a-c]*", "b123"));
        assert!(!glob_segment_matches("unclosed[abc", "uncloseda"));
    }

    #[test]
    fn r1_04_check_path_and_ancestors_no_symlinks_and_collect_all_rs_files() {
        use super::{
            check_existing_ancestors_no_symlinks, check_path_no_symlinks, collect_all_rs_files,
        };
        use std::fs;
        use tempfile::TempDir;

        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::create_dir_all(root.join("skip_me")).unwrap();
        fs::write(root.join("a/b/z.rs"), "pub fn z() {}\n").unwrap();
        fs::write(root.join("a/a.rs"), "pub fn a() {}\n").unwrap();
        fs::write(root.join("a/notes.txt"), "ignore\n").unwrap();
        fs::write(root.join("skip_me/ignored.rs"), "pub fn i() {}\n").unwrap();

        // check_path_no_symlinks
        assert!(check_path_no_symlinks(root, "a/b/z.rs")
            .unwrap()
            .is_some_and(|m| m.is_file()));
        assert!(check_path_no_symlinks(root, "a/missing.rs")
            .unwrap()
            .is_none());
        assert!(check_path_no_symlinks(root, "../escape").is_err());

        // check_existing_ancestors_no_symlinks
        assert!(
            check_existing_ancestors_no_symlinks(&root.join("a/b/future/file.rs"), "dst").is_ok()
        );
        assert!(
            check_existing_ancestors_no_symlinks(&root.join("a/missing/../other"), "dst").is_err()
        );

        // collect_all_rs_files
        let mut files = Vec::new();
        collect_all_rs_files(root, Some("skip_me"), &mut files).unwrap();
        assert_eq!(files, vec![root.join("a/a.rs"), root.join("a/b/z.rs")]);

        let mut missing_out = Vec::new();
        collect_all_rs_files(&root.join("does_not_exist"), None, &mut missing_out).unwrap();
        assert!(missing_out.is_empty());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link_dir = root.join("a/link_dir");
            symlink(root.join("a/b"), &link_dir).unwrap();
            assert!(check_path_no_symlinks(root, "a/link_dir/z.rs").is_err());
            assert!(check_existing_ancestors_no_symlinks(&link_dir.join("new.rs"), "dst").is_err());
            let mut sym_files = Vec::new();
            assert!(collect_all_rs_files(root, Some("skip_me"), &mut sym_files).is_err());
        }
    }
}
