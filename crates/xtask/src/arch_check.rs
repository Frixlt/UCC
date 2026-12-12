// SPDX-License-Identifier: GPL-3.0-or-later

//! Architecture guardrails (`arch-check`) and performance/workspace baseline
//! verification (`baseline-check`) for Phase 0a-Clock (`P4`).

use serde::Serialize;
use serde_json::Value;
use std::fs;
use std::path::{Component, Path, PathBuf};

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

/// Relative path of the `RealClock` trait implementation module.
const REAL_CLOCK_TRAITS_REL_PATH: &str = CLOCK_BOUNDARY_ADAPTER_REL;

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

fn parse_workspace_inventory_json(root: &Value) -> Result<WorkspaceInventory, String> {
    let root_obj = root
        .as_object()
        .ok_or_else(|| "cargo metadata root JSON must be an object".to_string())?;

    let workspace_root_str = root_obj
        .get("workspace_root")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "cargo metadata missing non-empty string `workspace_root`".to_string())?;
    let workspace_root = PathBuf::from(workspace_root_str);

    let member_filter: Option<std::collections::BTreeSet<&str>> =
        match root_obj.get("workspace_members") {
            Some(val) => {
                let arr = val.as_array().ok_or_else(|| {
                    "cargo metadata `workspace_members` must be an array".to_string()
                })?;
                let mut set = std::collections::BTreeSet::new();
                for item in arr {
                    let id = item.as_str().filter(|s| !s.is_empty()).ok_or_else(|| {
                        "cargo metadata `workspace_members` entries must be non-empty strings"
                            .to_string()
                    })?;
                    set.insert(id);
                }
                Some(set)
            }
            None => None,
        };

    let raw_packages = root_obj
        .get("packages")
        .and_then(Value::as_array)
        .ok_or_else(|| "cargo metadata missing array `packages`".to_string())?;

    let mut packages = Vec::new();
    for raw_pkg in raw_packages {
        let pkg_obj = raw_pkg
            .as_object()
            .ok_or_else(|| "cargo metadata package entry must be an object".to_string())?;

        if let Some(ref members) = member_filter {
            let pkg_id = pkg_obj
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    "cargo metadata package entry missing non-empty string `id`".to_string()
                })?;
            if !members.contains(pkg_id) {
                continue;
            }
        }

        let name = pkg_obj
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                "cargo metadata package entry missing non-empty string `name`".to_string()
            })?
            .to_string();

        let manifest_path_str = pkg_obj
            .get("manifest_path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                format!("cargo metadata package `{name}` missing non-empty `manifest_path`")
            })?;
        let manifest_path = PathBuf::from(manifest_path_str);
        let crate_root = manifest_path
            .parent()
            .ok_or_else(|| {
                format!(
                    "cargo metadata package `{name}` manifest_path has no parent directory: {}",
                    manifest_path.display()
                )
            })?
            .to_path_buf();

        let features_obj = pkg_obj
            .get("features")
            .and_then(Value::as_object)
            .ok_or_else(|| format!("cargo metadata package `{name}` missing object `features`"))?;
        let mut features: Vec<String> = features_obj.keys().cloned().collect();
        features.sort();

        let raw_targets = pkg_obj
            .get("targets")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("cargo metadata package `{name}` missing array `targets`"))?;
        let mut targets = Vec::with_capacity(raw_targets.len());
        for raw_target in raw_targets {
            let target_obj = raw_target.as_object().ok_or_else(|| {
                format!("cargo metadata package `{name}` target entry must be an object")
            })?;
            let target_name = target_obj
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    format!("cargo metadata package `{name}` target missing non-empty `name`")
                })?
                .to_string();
            let raw_kinds = target_obj
                .get("kind")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    format!("cargo metadata package `{name}` target `{target_name}` missing array `kind`")
                })?;
            let mut kinds = Vec::with_capacity(raw_kinds.len());
            for raw_kind in raw_kinds {
                let kind = raw_kind
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        format!(
                            "cargo metadata package `{name}` target `{target_name}` has invalid `kind` entry"
                        )
                    })?
                    .to_string();
                kinds.push(kind);
            }
            if kinds.is_empty() {
                return Err(format!(
                    "cargo metadata package `{name}` target `{target_name}` has empty `kind` array"
                ));
            }
            let src_path_str = target_obj
                .get("src_path")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    format!(
                        "cargo metadata package `{name}` target `{target_name}` missing non-empty `src_path`"
                    )
                })?;
            targets.push(TargetInventory {
                name: target_name,
                kinds,
                src_path: PathBuf::from(src_path_str),
            });
        }

        packages.push(PackageInventory {
            name,
            manifest_path,
            crate_root,
            features,
            targets,
        });
    }

    if packages.is_empty() {
        return Err("cargo metadata returned zero workspace member packages".to_string());
    }

    packages.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then_with(|| a.manifest_path.cmp(&b.manifest_path))
    });

    Ok(WorkspaceInventory {
        workspace_root,
        packages,
    })
}

/// Loads the canonical targets and features inventory for a Cargo workspace or package
/// using `cargo metadata --format-version 1 --no-deps --manifest-path <manifest_path>`.
///
/// Fails closed if `cargo metadata` exits non-zero or emits malformed JSON.
pub fn load_workspace_inventory(manifest_path: &Path) -> Result<WorkspaceInventory, String> {
    check_existing_ancestors_no_symlinks(manifest_path, "manifest_path")?;
    if !check_file_not_symlink(manifest_path)? {
        return Err(format!(
            "manifest path does not exist or is not a file: {}",
            manifest_path.display()
        ));
    }

    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| std::ffi::OsString::from("cargo"));
    let output = std::process::Command::new(&cargo)
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--manifest-path",
        ])
        .arg(manifest_path)
        .output()
        .map_err(|err| {
            format!(
                "failed to execute `cargo metadata` for {}: {err}",
                manifest_path.display()
            )
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(format!(
            "`cargo metadata` failed for {} ({}):
stdout: {}
stderr: {}",
            manifest_path.display(),
            output.status,
            stdout.trim(),
            stderr.trim()
        ));
    }

    let stdout = String::from_utf8(output.stdout).map_err(|err| {
        format!(
            "`cargo metadata` emitted non-UTF-8 output for {}: {err}",
            manifest_path.display()
        )
    })?;
    let json: Value = serde_json::from_str(&stdout).map_err(|err| {
        format!(
            "`cargo metadata` emitted malformed JSON for {}: {err}",
            manifest_path.display()
        )
    })?;

    let inventory = parse_workspace_inventory_json(&json)?;
    validate_workspace_inventory(&inventory)?;

    Ok(inventory)
}

pub(crate) fn validate_workspace_inventory(inventory: &WorkspaceInventory) -> Result<(), String> {
    check_existing_ancestors_no_symlinks(&inventory.workspace_root, "workspace_root")?;
    if !check_dir_not_symlink(&inventory.workspace_root)? {
        return Err(format!(
            "workspace root does not exist or is not a directory: {}",
            inventory.workspace_root.display()
        ));
    }
    for pkg in &inventory.packages {
        validate_workspace_member_path(
            &inventory.workspace_root,
            &pkg.manifest_path,
            &format!("package `{}` manifest_path", pkg.name),
        )?;
        if !check_file_not_symlink(&pkg.manifest_path)? {
            return Err(format!(
                "package `{}` manifest_path does not exist or is not a file: {}",
                pkg.name,
                pkg.manifest_path.display()
            ));
        }
        validate_workspace_member_path(
            &inventory.workspace_root,
            &pkg.crate_root,
            &format!("package `{}` crate_root", pkg.name),
        )?;
        if !check_dir_not_symlink(&pkg.crate_root)? {
            return Err(format!(
                "package `{}` crate_root does not exist or is not a directory: {}",
                pkg.name,
                pkg.crate_root.display()
            ));
        }
        for target in &pkg.targets {
            validate_workspace_member_path(
                &inventory.workspace_root,
                &target.src_path,
                &format!("package `{}` target `{}` src_path", pkg.name, target.name),
            )?;
            if !check_file_not_symlink(&target.src_path)? {
                return Err(format!(
                    "package `{}` target `{}` src_path does not exist or is not a file: {}",
                    pkg.name,
                    target.name,
                    target.src_path.display()
                ));
            }
        }
    }
    Ok(())
}

fn validate_workspace_member_path(
    workspace_root: &Path,
    path: &Path,
    label: &str,
) -> Result<(), String> {
    let rel = path.strip_prefix(workspace_root).map_err(|_| {
        format!(
            "{label} is outside workspace root {}: {}",
            workspace_root.display(),
            path.display()
        )
    })?;
    if rel.components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return Err(format!(
            "{label} contains disallowed path traversal relative to workspace root {}: {}",
            workspace_root.display(),
            path.display()
        ));
    }
    let rel_str = rel
        .to_str()
        .ok_or_else(|| format!("{label} is not valid UTF-8: {}", path.display()))?;
    if !rel_str.is_empty() {
        let _ = check_path_no_symlinks(workspace_root, rel_str)?;
    }
    Ok(())
}

fn check_existing_ancestors_no_symlinks(path: &Path, label: &str) -> Result<(), String> {
    let mut cur = PathBuf::new();
    let mut saw_non_parent = false;
    let mut saw_not_found = false;
    for comp in path.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir => {
                saw_non_parent = true;
                cur.push(comp);
                continue;
            }
            Component::CurDir => {
                cur.push(comp);
                continue;
            }
            Component::ParentDir => {
                if saw_not_found || saw_non_parent {
                    return Err(format!(
                        "{label} contains disallowed parent-dir traversal (`..`): {}",
                        path.display()
                    ));
                }
                cur.push(comp);
            }
            Component::Normal(_) => {
                saw_non_parent = true;
                cur.push(comp);
            }
        }
        if saw_not_found {
            continue;
        }
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(format!("{label} symlink is forbidden: {}", cur.display()));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                saw_not_found = true;
            }
            Err(err) => {
                return Err(format!(
                    "symlink_metadata failed for {label} {}: {err}",
                    cur.display()
                ));
            }
        }
    }
    Ok(())
}

/// Runs compiler/Clippy semantic lint enforcement (`clippy::disallowed_types` and
/// `clippy::disallowed_methods`) against `manifest_path` using `clippy_conf_dir`
/// (`CLIPPY_CONF_DIR`) and an isolated `CARGO_TARGET_DIR`.
pub fn run_semantic_clippy_check(
    manifest_path: &Path,
    clippy_conf_dir: &Path,
    extra_args: &[&str],
    target_dir: &Path,
) -> Result<(), String> {
    run_semantic_clippy_check_impl(manifest_path, clippy_conf_dir, extra_args, target_dir, None)
}

pub(crate) fn run_semantic_clippy_check_with_preloaded_inventory(
    manifest_path: &Path,
    clippy_conf_dir: &Path,
    inventory: &WorkspaceInventory,
    extra_args: &[&str],
    target_dir: &Path,
) -> Result<(), String> {
    run_semantic_clippy_check_impl(
        manifest_path,
        clippy_conf_dir,
        extra_args,
        target_dir,
        Some(inventory),
    )
}

fn run_semantic_clippy_check_impl(
    manifest_path: &Path,
    clippy_conf_dir: &Path,
    extra_args: &[&str],
    target_dir: &Path,
    preloaded_inventory: Option<&WorkspaceInventory>,
) -> Result<(), String> {
    check_existing_ancestors_no_symlinks(manifest_path, "manifest_path")?;
    if !check_file_not_symlink(manifest_path)? {
        return Err(format!(
            "manifest path does not exist or is not a file: {}",
            manifest_path.display()
        ));
    }
    check_existing_ancestors_no_symlinks(clippy_conf_dir, "clippy_conf_dir")?;
    if !check_dir_not_symlink(clippy_conf_dir)? {
        return Err(format!(
            "clippy config directory does not exist or is not a directory: {}",
            clippy_conf_dir.display()
        ));
    }
    let has_clippy_toml = check_file_not_symlink(&clippy_conf_dir.join("clippy.toml"))?;
    let has_dot_clippy_toml = check_file_not_symlink(&clippy_conf_dir.join(".clippy.toml"))?;
    if !(has_clippy_toml || has_dot_clippy_toml) {
        return Err(format!(
            "clippy config directory must contain a non-symlink `clippy.toml` or `.clippy.toml`: {}",
            clippy_conf_dir.display()
        ));
    }
    let abs_clippy_conf_dir = fs::canonicalize(clippy_conf_dir).map_err(|err| {
        format!(
            "failed to canonicalize clippy_conf_dir {}: {err}",
            clippy_conf_dir.display()
        )
    })?;
    check_existing_ancestors_no_symlinks(target_dir, "target_dir")?;
    match fs::symlink_metadata(target_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "target_dir symlink is forbidden: {}",
                    target_dir.display()
                ));
            }
            if !meta.is_dir() {
                return Err(format!(
                    "target_dir exists but is not a directory: {}",
                    target_dir.display()
                ));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(format!(
                "symlink_metadata failed for target_dir {}: {err}",
                target_dir.display()
            ));
        }
    }
    if let Some(inventory) = preloaded_inventory {
        validate_workspace_inventory(inventory)?;
        if inventory.packages.is_empty() {
            return Err(format!(
                "preloaded workspace inventory for {} has no packages",
                manifest_path.display()
            ));
        }
        let manifest_dir = manifest_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let expected_root = fs::canonicalize(manifest_dir).map_err(|err| {
            format!(
                "failed to canonicalize manifest directory {}: {err}",
                manifest_dir.display()
            )
        })?;
        let actual_root = fs::canonicalize(&inventory.workspace_root).map_err(|err| {
            format!(
                "failed to canonicalize preloaded workspace_root {}: {err}",
                inventory.workspace_root.display()
            )
        })?;
        if actual_root != expected_root {
            return Err(format!(
                "preloaded workspace inventory root {} does not match manifest directory {}",
                actual_root.display(),
                expected_root.display()
            ));
        }
    } else {
        let _inventory = load_workspace_inventory(manifest_path)?;
    }

    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| std::ffi::OsString::from("cargo"));
    let mut cmd = std::process::Command::new(&cargo);
    cmd.arg("clippy")
        .arg("--manifest-path")
        .arg(manifest_path)
        .arg("--offline")
        .args(extra_args)
        .args([
            "--",
            "-D",
            "clippy::disallowed_types",
            "-D",
            "clippy::disallowed_methods",
        ])
        .env("CLIPPY_CONF_DIR", &abs_clippy_conf_dir)
        .env("CARGO_TARGET_DIR", target_dir);
    if std::env::var_os("CARGO_INCREMENTAL").is_none() {
        cmd.env("CARGO_INCREMENTAL", "0");
    }
    if std::env::var_os("RUSTFLAGS").is_none() {
        cmd.env("RUSTFLAGS", "-C debuginfo=0");
    }

    let output = cmd.output().map_err(|err| {
        format!(
            "failed to execute `cargo clippy` for {}: {err}",
            manifest_path.display()
        )
    })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(format!(
            "`cargo clippy` semantic check failed for {} ({}):
stdout:
{}
stderr:
{}",
            manifest_path.display(),
            output.status,
            stdout.trim(),
            stderr.trim()
        ));
    }

    Ok(())
}

/// Runs all `arch-check` rules against `repo_root`.
pub fn run_arch_check(repo_root: &Path) -> ArchCheckReport {
    let (clock_hygiene, no_sim_deps_in_prod_lock, no_hardcoded_o_nofollow_octal) =
        std::thread::scope(|s| {
            let clock_handle = s.spawn(|| check_clock_hygiene(repo_root));
            let octal_handle = s.spawn(|| check_no_hardcoded_o_nofollow_octal(repo_root));
            let lock_report = check_no_sim_deps_in_prod_lock(repo_root);
            let clock_report = match clock_handle.join() {
                Ok(report) => report,
                Err(payload) => std::panic::resume_unwind(payload),
            };
            let octal_report = match octal_handle.join() {
                Ok(report) => report,
                Err(payload) => std::panic::resume_unwind(payload),
            };
            (clock_report, lock_report, octal_report)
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

/// Scans production Rust sources under `crates/*/src` for hardcoded x86_64 octal
/// `O_NOFOLLOW` literals (`0o400000`, `0o400_000`, etc.) instead of `libc::O_NOFOLLOW`
/// or `nix::fcntl::OFlag::O_NOFOLLOW` (Hard Invariant #8 / F-52).
pub fn check_no_hardcoded_o_nofollow_octal(repo_root: &Path) -> NoHardcodedONofollowReport {
    const RULE: &str = "NO_HARDCODED_O_NOFOLLOW_OCTAL";
    let crates_dir = repo_root.join("crates");
    let mut rs_files = Vec::new();
    let mut violations = Vec::new();

    match check_path_no_symlinks(repo_root, "crates") {
        Ok(Some(meta)) if meta.is_dir() => match fs::read_dir(&crates_dir) {
            Ok(entries) => {
                let mut dirs = Vec::new();
                for entry in entries {
                    match entry {
                        Ok(entry) => match entry.file_name().into_string() {
                            Ok(name) => dirs.push(name),
                            Err(raw) => violations.push(format!(
                                "crates: non-UTF-8 directory entry is forbidden: {}",
                                raw.to_string_lossy()
                            )),
                        },
                        Err(err) => violations.push(format!("crates: dir entry error: {err}")),
                    }
                }
                dirs.sort();
                for name in dirs {
                    let rel_src = format!("crates/{name}/src");
                    let abs_src = repo_root.join(&rel_src);
                    match check_path_no_symlinks(repo_root, &rel_src) {
                        Ok(Some(m)) if m.is_dir() => {
                            if let Err(err) = collect_prod_rs_files(&abs_src, &mut rs_files) {
                                violations.push(format!("{rel_src}: {err}"));
                            }
                        }
                        Ok(Some(_)) => {
                            violations.push(format!(
                                "{rel_src}: expected directory, found non-directory"
                            ));
                        }
                        Ok(None) => {}
                        Err(err) => violations.push(format!("{rel_src}: {err}")),
                    }
                }
            }
            Err(err) => {
                return NoHardcodedONofollowReport {
                    rule: RULE,
                    passed: false,
                    files_scanned: 0,
                    violations,
                    error: Some(format!("crates: read_dir failed: {err}")),
                };
            }
        },
        Ok(_) => {
            return NoHardcodedONofollowReport {
                rule: RULE,
                passed: false,
                files_scanned: 0,
                violations,
                error: Some("crates: directory missing".to_string()),
            };
        }
        Err(err) => {
            return NoHardcodedONofollowReport {
                rule: RULE,
                passed: false,
                files_scanned: 0,
                violations,
                error: Some(format!("crates: {err}")),
            };
        }
    }

    rs_files.sort();
    for file in &rs_files {
        let rel = file
            .strip_prefix(repo_root)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/");
        match crate::read_regular_to_string_nofollow(file) {
            Ok(content) => {
                if !content.contains("0o") && !content.contains("0O") {
                    continue;
                }
                let cleaned = preprocess_rust_source(&content, true, true);
                for (idx, line) in cleaned.lines().enumerate() {
                    if line_contains_hardcoded_o_nofollow_octal(line) {
                        violations.push(format!(
                            "{rel}:{}: hardcoded x86_64 octal `0o400000` is forbidden in `crates/`; use `libc::O_NOFOLLOW` or `nix::fcntl::OFlag::O_NOFOLLOW`",
                            idx + 1
                        ));
                    }
                }
            }
            Err(err) => violations.push(format!("{rel}: failed reading file: {err}")),
        }
    }

    if rs_files.is_empty() {
        return NoHardcodedONofollowReport {
            rule: RULE,
            passed: false,
            files_scanned: 0,
            violations,
            error: Some(
                "NO_HARDCODED_O_NOFOLLOW_OCTAL scanned 0 Rust files under crates/*/src".to_string(),
            ),
        };
    }

    NoHardcodedONofollowReport {
        rule: RULE,
        passed: violations.is_empty(),
        files_scanned: rs_files.len(),
        violations,
        error: None,
    }
}

fn line_contains_hardcoded_o_nofollow_octal(line: &str) -> bool {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i + 2 < len {
        if bytes[i] == b'0' && matches!(bytes[i + 1], b'o' | b'O') {
            let left_ok = line[..i]
                .chars()
                .next_back()
                .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
            if left_ok {
                let mut j = i + 2;
                let mut digits = String::new();
                while j < len && (matches!(bytes[j], b'0'..=b'7' | b'_')) {
                    if bytes[j] != b'_' {
                        digits.push(bytes[j] as char);
                    }
                    j += 1;
                }
                let mut end = j;
                if end < len && matches!(bytes[end], b'i' | b'u') {
                    while end < len && is_ident_continue(bytes[end]) {
                        end += 1;
                    }
                }
                let right_ok = line[end..]
                    .chars()
                    .next()
                    .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
                if right_ok && !digits.is_empty() {
                    if let Ok(val) = u64::from_str_radix(&digits, 8) {
                        if val == 0x20000 {
                            return true;
                        }
                    }
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }
    false
}

/// Scans production code in [`CLOCK_HYGIENE_TARGETS`] for direct `Instant::now`
/// calls outside `RealClock` and explicit `// CLOCK_HYGIENE: RealClock adapter`
/// annotations.
pub fn check_clock_hygiene(repo_root: &Path) -> ClockHygieneReport {
    let mut rs_files = Vec::new();
    let mut io_errors = Vec::new();
    for rel in CLOCK_HYGIENE_TARGETS {
        let mut cur = repo_root.to_path_buf();
        let mut seg_err: Option<String> = None;
        let components: Vec<_> = Path::new(rel).components().collect();
        for comp in components.iter().take(components.len().saturating_sub(1)) {
            cur.push(comp);
            match fs::symlink_metadata(&cur) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    seg_err = Some(format!("{rel}: symlink is forbidden: {}", cur.display()));
                    break;
                }
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => {
                    seg_err = Some(format!("{rel}: target path missing"));
                    break;
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    seg_err = Some(format!("{rel}: target path missing"));
                    break;
                }
                Err(err) => {
                    seg_err = Some(format!("{rel}: symlink_metadata failed: {err}"));
                    break;
                }
            }
        }
        if let Some(err) = seg_err {
            io_errors.push(err);
            continue;
        }
        let target = repo_root.join(rel);
        match fs::symlink_metadata(&target) {
            Ok(meta) if meta.file_type().is_symlink() => {
                io_errors.push(format!("{rel}: symlink is forbidden: {}", target.display()));
            }
            Ok(meta) if meta.is_file() => {
                if target.extension().and_then(|e| e.to_str()) == Some("rs") {
                    rs_files.push(target);
                } else {
                    io_errors.push(format!("{rel}: expected directory, found regular file"));
                }
            }
            Ok(meta) if meta.is_dir() => {
                if let Err(err) = collect_prod_rs_files(&target, &mut rs_files) {
                    io_errors.push(format!("{rel}: {err}"));
                }
            }
            Ok(_) => {
                io_errors.push(format!("{rel}: target path missing"));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                io_errors.push(format!("{rel}: target path missing"));
            }
            Err(err) => {
                io_errors.push(format!("{rel}: symlink_metadata failed: {err}"));
            }
        }
    }
    rs_files.sort();
    rs_files.dedup();

    // First pass: load files and collect all `Instant` aliases across all production files.
    let mut loaded_files: Vec<(String, String, Option<String>)> =
        Vec::with_capacity(rs_files.len());
    let mut alias_pairs: Vec<(String, String)> = Vec::new();
    let mut transparent_generics: std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<usize, Option<String>>,
    > = std::collections::BTreeMap::new();
    let mut generic_apps: Vec<GenericAliasApp> = Vec::new();
    for path in &rs_files {
        let rel_str = path
            .strip_prefix(repo_root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        match crate::read_regular_to_string_nofollow(path) {
            Ok(content) => {
                let preprocessed = if content.contains("type") || content.contains("use") {
                    let p = preprocess_rust_source(&content, true, true);
                    collect_instant_alias_info(
                        &p,
                        &mut alias_pairs,
                        &mut transparent_generics,
                        &mut generic_apps,
                    );
                    Some(p)
                } else {
                    None
                };
                loaded_files.push((rel_str, content, preprocessed));
            }
            Err(err) => io_errors.push(format!("{rel_str}: {err}")),
        }
    }
    finalize_generic_alias_apps(&mut alias_pairs, &mut transparent_generics, &generic_apps);
    let global_instant_aliases = resolve_instant_aliases(&alias_pairs);
    let mut real_clock_names = resolve_named_aliases(&alias_pairs, "RealClock");
    real_clock_names.insert("RealClock".to_string());
    let mut clock_trait_names = resolve_named_aliases(&alias_pairs, "Clock");
    clock_trait_names.insert("Clock".to_string());

    let mut global_const_real_clocks: std::collections::BTreeSet<String> =
        std::collections::BTreeSet::new();
    let mut global_const_ref_real_clocks: std::collections::BTreeSet<String> =
        std::collections::BTreeSet::new();
    loop {
        let prev_counts = (
            global_const_real_clocks.len(),
            global_const_ref_real_clocks.len(),
        );
        for (_, content, preprocessed) in &loaded_files {
            if !(content.contains("const") || content.contains("static")) {
                continue;
            }
            let mentions_seed = real_clock_names
                .iter()
                .any(|rc| content.contains(rc.as_str()))
                || global_const_real_clocks
                    .iter()
                    .any(|rc| content.contains(rc.as_str()))
                || global_const_ref_real_clocks
                    .iter()
                    .any(|rc| content.contains(rc.as_str()));
            if !mentions_seed {
                continue;
            }
            let owned_pre;
            let pre_code = if let Some(p) = preprocessed.as_deref() {
                p
            } else {
                owned_pre = preprocess_rust_source(content, true, true);
                &owned_pre
            };
            let (file_cv, file_crv) = collect_real_clock_bindings(
                pre_code,
                &real_clock_names,
                &global_const_real_clocks,
                &global_const_ref_real_clocks,
                RealClockBindingScope::FileConstStatic,
            );
            let mut seeded_cv = global_const_real_clocks.clone();
            seeded_cv.extend(file_cv);
            let mut seeded_crv = global_const_ref_real_clocks.clone();
            seeded_crv.extend(file_crv);
            let (cv, crv) = collect_real_clock_bindings(
                pre_code,
                &real_clock_names,
                &seeded_cv,
                &seeded_crv,
                RealClockBindingScope::PubConstStatic,
            );
            global_const_real_clocks.extend(cv);
            global_const_ref_real_clocks.extend(crv);
        }
        for (alias, target) in &alias_pairs {
            let target_last = target
                .rsplit("::")
                .next()
                .unwrap_or(target)
                .trim()
                .trim_start_matches("r#");
            if global_const_real_clocks.contains(target_last) {
                global_const_real_clocks.insert(alias.clone());
            }
            if global_const_ref_real_clocks.contains(target_last) {
                global_const_ref_real_clocks.insert(alias.clone());
            }
        }
        if (
            global_const_real_clocks.len(),
            global_const_ref_real_clocks.len(),
        ) == prev_counts
        {
            break;
        }
    }

    let mut violations = Vec::new();
    for (rel_str, content, preprocessed) in &loaded_files {
        scan_rust_source_for_instant_now_with_generics(
            rel_str,
            content,
            preprocessed.as_deref(),
            &global_instant_aliases,
            &transparent_generics,
            &mut violations,
        );
        scan_rust_source_for_direct_real_clock(
            rel_str,
            content,
            preprocessed.as_deref(),
            &real_clock_names,
            &clock_trait_names,
            &global_const_real_clocks,
            &global_const_ref_real_clocks,
            &mut violations,
        );
    }

    let error = if !io_errors.is_empty() {
        Some(format!("CLOCK_HYGIENE I/O error: {}", io_errors.join("; ")))
    } else if rs_files.is_empty() {
        Some("CLOCK_HYGIENE scanned 0 Rust files under target paths".to_string())
    } else {
        None
    };

    ClockHygieneReport {
        rule: "CLOCK_HYGIENE",
        passed: error.is_none() && violations.is_empty(),
        files_scanned: rs_files.len(),
        violations,
        error,
    }
}

const MAX_DIR_DEPTH: usize = 64;
const MAX_CFG_DEPTH: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
enum RealClockBindingScope {
    AllLocal,
    FileConstStatic,
    PubConstStatic,
}

fn collect_local_real_clock_vars(
    code: &str,
    real_clock_names: &std::collections::BTreeSet<String>,
    seed_vars: &std::collections::BTreeSet<String>,
    seed_ref_vars: &std::collections::BTreeSet<String>,
) -> (
    std::collections::BTreeSet<String>,
    std::collections::BTreeSet<String>,
) {
    collect_real_clock_bindings(
        code,
        real_clock_names,
        seed_vars,
        seed_ref_vars,
        RealClockBindingScope::AllLocal,
    )
}

fn is_pub_before(code: &str, kw_pos: usize) -> bool {
    let prefix = code[..kw_pos].trim_end();
    if prefix.ends_with("pub") {
        let start = prefix.len() - 3;
        return is_ident_boundary_left(prefix, start);
    }
    // Handle `pub(crate)`, `pub(super)`, `pub(in ...)` (excluding `pub(self)` / `pub(in self)`).
    if prefix.ends_with(')') {
        if let Some(open) = prefix.rfind('(') {
            let scope = prefix[open + 1..prefix.len() - 1].trim();
            let mut toks = scope.split_whitespace();
            if matches!(
                (toks.next(), toks.next(), toks.next()),
                (Some("self"), None, None) | (Some("in"), Some("self"), None)
            ) {
                return false;
            }
            let before_paren = prefix[..open].trim_end();
            if before_paren.ends_with("pub") {
                let start = before_paren.len() - 3;
                return is_ident_boundary_left(before_paren, start);
            }
        }
    }
    false
}

fn strip_let_else_tail(rhs: &str) -> &str {
    let rb = rhs.as_bytes();
    let mut ri = 0usize;
    let mut r_pd = 0usize;
    let mut r_bd = 0usize;
    let mut r_kd = 0usize;
    let mut top_if_depth = 0usize;
    while ri < rb.len() {
        match rb[ri] {
            b'(' => r_pd += 1,
            b')' => r_pd = r_pd.saturating_sub(1),
            b'{' => r_bd += 1,
            b'}' => r_bd = r_bd.saturating_sub(1),
            b'[' => r_kd += 1,
            b']' => r_kd = r_kd.saturating_sub(1),
            _ if r_pd == 0 && r_bd == 0 && r_kd == 0 => {
                let is_raw_ident = ri >= 2 && rb[ri - 2] == b'r' && rb[ri - 1] == b'#';
                let left_ok =
                    !is_raw_ident && rhs.is_char_boundary(ri) && is_ident_boundary_left(rhs, ri);
                if left_ok && rb[ri..].starts_with(b"if") && is_ident_boundary_right(rhs, ri + 2) {
                    top_if_depth += 1;
                    ri += 2;
                    continue;
                }
                if left_ok && rb[ri..].starts_with(b"else") && is_ident_boundary_right(rhs, ri + 4)
                {
                    if top_if_depth > 0 {
                        top_if_depth -= 1;
                        ri += 4;
                        continue;
                    }
                    let after_else = rhs[ri + 4..].trim();
                    if after_else.starts_with('{') && after_else.ends_with('}') {
                        return rhs[..ri].trim();
                    }
                    ri += 4;
                    continue;
                }
            }
            _ => {}
        }
        ri += 1;
    }
    rhs
}

fn is_let_chain_and_and(code: &str, rhs_start: usize, rhs_end: usize) -> bool {
    let prefix = code[rhs_start..rhs_end].trim_end();
    if prefix.is_empty() {
        return false;
    }
    if prefix.ends_with(|c: char| {
        matches!(
            c,
            '&' | '|'
                | '!'
                | '='
                | ','
                | ';'
                | '('
                | '['
                | '{'
                | '+'
                | '-'
                | '*'
                | '/'
                | '%'
                | '^'
                | '<'
                | '>'
                | ':'
        )
    }) {
        return false;
    }
    let word_start = prefix
        .char_indices()
        .rev()
        .find(|&(_, c)| !is_ident_continue_char(c))
        .map_or(0, |(i, c)| i + c.len_utf8());
    let is_raw = word_start >= 2
        && &prefix.as_bytes()[word_start - 2..word_start] == b"r#"
        && is_ident_boundary_left(prefix, word_start - 2);
    is_raw
        || !matches!(
            &prefix[word_start..],
            "mut" | "return" | "break" | "yield" | "in" | "as"
        )
}

fn strip_leading_amp_mut(mut s: &str) -> (&str, usize) {
    let mut depth = 0usize;
    loop {
        let trimmed = s.trim_start();
        if let Some(after_amp) = trimmed.strip_prefix('&') {
            depth += 1;
            let after_ws = after_amp.trim_start();
            if let Some(after_mut) = after_ws.strip_prefix("mut") {
                if is_ident_boundary_right(after_ws, 3) {
                    s = after_mut;
                    continue;
                }
            }
            s = after_ws;
            continue;
        }
        return (trimmed, depth);
    }
}

fn skip_pat_ref_prefix(code: &str, mut cursor: usize) -> (usize, usize) {
    let bytes = code.as_bytes();
    let mut depth = 0usize;
    loop {
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor < bytes.len() && bytes[cursor] == b'&' {
            depth += 1;
            cursor += 1;
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            if code[cursor..].starts_with("mut") {
                let after = cursor + 3;
                if is_ident_boundary_right(code, after) {
                    cursor = after;
                }
            }
            continue;
        }
        return (cursor, depth);
    }
}

fn has_top_level_comma(input: &str) -> bool {
    let mut paren = 0usize;
    let mut brace = 0usize;
    let mut bracket = 0usize;
    for b in input.bytes() {
        match b {
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b',' if paren == 0 && brace == 0 && bracket == 0 => return true,
            _ => {}
        }
    }
    false
}

fn is_rest_pattern(pat: &str) -> bool {
    let mut pt = pat.trim();
    while let Some(inner) = pt.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
        pt = inner.trim();
    }
    pt == ".."
        || pt
            .strip_suffix("..")
            .is_some_and(|before| before.trim_end().ends_with('@'))
}

fn pair_pat_and_rhs_with_rest<'a>(
    pat_parts: &[&'a str],
    rhs_parts: &[&'a str],
) -> Vec<(&'a str, &'a str)> {
    if let Some(rest_idx) = pat_parts.iter().position(|p| is_rest_pattern(p)) {
        let mut pairs = Vec::new();
        for (&p, &r) in pat_parts[..rest_idx].iter().zip(rhs_parts.iter()) {
            pairs.push((p, r));
        }
        let tail_pat = &pat_parts[rest_idx + 1..];
        let tail_start = rhs_parts.len().saturating_sub(tail_pat.len());
        if tail_start >= rest_idx {
            for (&p, &r) in tail_pat.iter().zip(rhs_parts[tail_start..].iter()) {
                pairs.push((p, r));
            }
        }
        pairs
    } else {
        pat_parts
            .iter()
            .copied()
            .zip(rhs_parts.iter().copied())
            .collect()
    }
}

fn split_top_level_commas(input: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut paren = 0usize;
    let mut brace = 0usize;
    let mut bracket = 0usize;
    for (i, b) in input.bytes().enumerate() {
        match b {
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b',' if paren == 0 && brace == 0 && bracket == 0 => {
                parts.push(input[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    let tail = input[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

fn split_top_level_type_commas(input: &str) -> Vec<&str> {
    let bytes = input.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut paren = 0usize;
    let mut brace = 0usize;
    let mut bracket = 0usize;
    let mut angle = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'>' {
            i += 2;
            continue;
        }
        match bytes[i] {
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'<' if paren == 0 && brace == 0 && bracket == 0 => angle += 1,
            b'>' if paren == 0 && brace == 0 && bracket == 0 => angle = angle.saturating_sub(1),
            b',' if paren == 0 && brace == 0 && bracket == 0 && angle == 0 => {
                parts.push(input[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    let tail = input[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

fn has_top_level_type_comma(input: &str) -> bool {
    let bytes = input.as_bytes();
    let mut paren = 0usize;
    let mut brace = 0usize;
    let mut bracket = 0usize;
    let mut angle = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'>' {
            i += 2;
            continue;
        }
        match bytes[i] {
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'<' if paren == 0 && brace == 0 && bracket == 0 => angle += 1,
            b'>' if paren == 0 && brace == 0 && bracket == 0 => angle = angle.saturating_sub(1),
            b',' if paren == 0 && brace == 0 && bracket == 0 && angle == 0 => return true,
            _ => {}
        }
        i += 1;
    }
    false
}

fn is_outer_delim_pair(s: &str, open: u8, close: u8) -> bool {
    let b = s.as_bytes();
    if b.len() < 2 || b[0] != open || b[b.len() - 1] != close {
        return false;
    }
    let mut depth = 0usize;
    for (idx, &ch) in b.iter().enumerate() {
        if ch == open {
            depth += 1;
        } else if ch == close {
            depth = depth.saturating_sub(1);
            if depth == 0 && idx + 1 < b.len() {
                return false;
            }
        }
    }
    depth == 0
}

fn split_top_level_semi(s: &str) -> Option<(&str, &str)> {
    let mut pd = 0usize;
    let mut bd = 0usize;
    let mut kd = 0usize;
    for (idx, &b) in s.as_bytes().iter().enumerate() {
        match b {
            b'(' => pd += 1,
            b')' => pd = pd.saturating_sub(1),
            b'{' => bd += 1,
            b'}' => bd = bd.saturating_sub(1),
            b'[' => kd += 1,
            b']' => kd = kd.saturating_sub(1),
            b';' if pd == 0 && bd == 0 && kd == 0 => {
                return Some((&s[..idx], &s[idx + 1..]));
            }
            _ => {}
        }
    }
    None
}

fn split_top_level_single_colon(s: &str) -> Option<(&str, &str)> {
    let bytes = s.as_bytes();
    let mut pd = 0usize;
    let mut kd = 0usize;
    let mut bd = 0usize;
    let mut ad = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'>' {
            i += 2;
            continue;
        }
        match bytes[i] {
            b'(' => pd += 1,
            b')' => pd = pd.saturating_sub(1),
            b'[' => kd += 1,
            b']' => kd = kd.saturating_sub(1),
            b'{' => bd += 1,
            b'}' => bd = bd.saturating_sub(1),
            b'<' if pd == 0 && kd == 0 && bd == 0 => ad += 1,
            b'>' if pd == 0 && kd == 0 && bd == 0 => ad = ad.saturating_sub(1),
            b':' if pd == 0 && kd == 0 && bd == 0 && ad == 0 => {
                if i + 1 < bytes.len() && bytes[i + 1] == b':' {
                    i += 2;
                    continue;
                }
                return Some((s[..i].trim(), s[i + 1..].trim()));
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn strip_trailing_await_or_try(s: &str) -> Option<&str> {
    let trimmed = s.trim_end();
    if let Some(rest) = trimmed.strip_suffix('?') {
        return Some(rest.trim_end());
    }
    if let Some(before_await) = trimmed.strip_suffix("await") {
        let before_ws = before_await.trim_end();
        if let Some(before_dot) = before_ws.strip_suffix('.') {
            if !before_dot.ends_with('.') {
                return Some(before_dot.trim_end());
            }
        }
    }
    None
}

/// Normalizes a Rust label (`'blk` or `'r#blk`) to its canonical identifier (`"blk"`).
fn normalize_rust_label(label: &str) -> &str {
    let s = label.strip_prefix('\'').unwrap_or(label);
    s.strip_prefix("r#").unwrap_or(s)
}

/// Parses a leading Rust label (`'ident` or `'r#ident`) starting at byte 0 of `s`.
/// Returns `(raw_label_slice, end_byte_offset)` if a valid non-empty label is found.
fn parse_leading_rust_label(s: &str) -> Option<(&str, usize)> {
    let rb = s.as_bytes();
    if rb.first() != Some(&b'\'') {
        return None;
    }
    let mut ls = 1usize;
    let is_raw = ls + 2 <= rb.len() && rb[ls] == b'r' && rb[ls + 1] == b'#';
    if is_raw {
        ls += 2;
    }
    let ident_start = ls;
    while ls < rb.len() {
        if let Some(ch) = s[ls..].chars().next() {
            if is_rust_ident_char(ch) {
                ls += ch.len_utf8();
                continue;
            }
        }
        break;
    }
    if ls > ident_start {
        Some((&s[..ls], ls))
    } else {
        None
    }
}

/// Strips a leading block modifier (`const { ... }`, `unsafe { ... }`, `async [move] { ... }`,
/// `try { ... }`, `loop { ... }`, `'label: { ... }`, or `'label: loop { ... }`) when the
/// block's matching `}` is at `s.len() - 1`.
/// Returns `(optional_label, is_loop, "{ ... }")`.
fn strip_leading_block_modifier(s: &str) -> Option<(Option<&str>, bool, &str)> {
    let s = s.trim();
    if !s.ends_with('}') {
        return None;
    }
    let rb = s.as_bytes();
    let mut blk_start: Option<usize> = None;
    let mut label: Option<&str> = None;
    let mut is_loop = false;
    if let Some((raw_lbl, ls)) = parse_leading_rust_label(s) {
        let after_lbl = skip_ws(rb, ls);
        if after_lbl < rb.len() && rb[after_lbl] == b':' {
            let after_colon = skip_ws(rb, after_lbl + 1);
            if after_colon < rb.len() && rb[after_colon] == b'{' {
                label = Some(raw_lbl);
                blk_start = Some(after_colon);
            } else if after_colon < rb.len() && is_ident_start(rb[after_colon]) {
                if let Some((kw, kw_end)) = read_ident(rb, after_colon) {
                    if kw == "loop"
                        && !is_raw_ident_prefix(s, after_colon)
                        && is_ident_boundary_right(s, kw_end)
                    {
                        let nxt = skip_ws(rb, kw_end);
                        if nxt < rb.len() && rb[nxt] == b'{' {
                            label = Some(raw_lbl);
                            is_loop = true;
                            blk_start = Some(nxt);
                        }
                    }
                }
            }
        }
    } else if let Some((kw, kw_end)) = read_ident(rb, 0) {
        if is_ident_boundary_right(s, kw_end) {
            if kw == "loop" {
                let nxt = skip_ws(rb, kw_end);
                if nxt < rb.len() && rb[nxt] == b'{' {
                    is_loop = true;
                    blk_start = Some(nxt);
                }
            } else if matches!(kw, "const" | "unsafe" | "async" | "try") {
                let mut nxt = skip_ws(rb, kw_end);
                if kw == "async" && nxt < rb.len() && is_ident_start(rb[nxt]) {
                    if let Some((w2, w2_end)) = read_ident(rb, nxt) {
                        if w2 == "move" && is_ident_boundary_right(s, w2_end) {
                            nxt = skip_ws(rb, w2_end);
                        }
                    }
                }
                if nxt < rb.len() && rb[nxt] == b'{' {
                    blk_start = Some(nxt);
                }
            }
        }
    }
    if let Some(bs) = blk_start {
        if find_matching_close_brace(rb, bs) == Some(rb.len() - 1) {
            return Some((label, is_loop, &s[bs..]));
        }
    }
    None
}

/// Extracts value expressions from `break ['label] <expr>` inside a labeled block or loop body
/// `inner`, respecting label shadowing (`R2-57-P1-2`), nested `break` inside break expressions
/// (`R2-57-P2-1`), raw/non-raw label equivalence (`R2-57-P2-2`), and nested unlabeled loops
/// (`R2-57-P2-3`).
fn extract_block_break_exprs<'a>(
    inner: &'a str,
    target_label: Option<&str>,
    depth: usize,
) -> Vec<&'a str> {
    let mut out = Vec::new();
    if depth > 8 {
        return out;
    }
    let target_norm = target_label.map(normalize_rust_label);
    let bytes = inner.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        // Skip shadowed inner labeled blocks / loops with the same canonical label (R2-57-P1-2).
        if bytes[i] == b'\'' {
            if let Some((inner_lbl, rel_end)) = parse_leading_rust_label(&inner[i..]) {
                let after_lbl = skip_ws(bytes, i + rel_end);
                if after_lbl < len && bytes[after_lbl] == b':' {
                    let after_colon = skip_ws(bytes, after_lbl + 1);
                    if target_norm == Some(normalize_rust_label(inner_lbl)) {
                        let open_brace = if after_colon < len && bytes[after_colon] == b'{' {
                            Some(after_colon)
                        } else if after_colon < len && is_ident_start(bytes[after_colon]) {
                            read_ident(bytes, after_colon).and_then(|(kw, kw_end)| {
                                if is_raw_ident_prefix(inner, after_colon)
                                    || !is_ident_boundary_right(inner, kw_end)
                                {
                                    return None;
                                }
                                if kw == "loop" {
                                    let nxt = skip_ws(bytes, kw_end);
                                    (nxt < len && bytes[nxt] == b'{').then_some(nxt)
                                } else if matches!(kw, "while" | "for") {
                                    let (hdr_end, found) = find_header_expr_end_full(
                                        inner,
                                        kw_end,
                                        false,
                                        true,
                                        true,
                                        kw == "for",
                                    );
                                    if found && kw == "for" {
                                        let hdr_expr = inner[kw_end..hdr_end].trim();
                                        if !hdr_expr.is_empty() && hdr_expr.len() < inner.len() {
                                            out.extend(extract_block_break_exprs(
                                                hdr_expr,
                                                target_label,
                                                depth + 1,
                                            ));
                                        }
                                    }
                                    found.then_some(hdr_end)
                                } else {
                                    None
                                }
                            })
                        } else {
                            None
                        };
                        if let Some(ob) = open_brace {
                            if let Some(cb) = find_matching_close_brace(bytes, ob) {
                                i = cb + 1;
                                continue;
                            }
                        }
                    }
                    i = after_lbl + 1;
                    continue;
                }
            }
        }
        if is_ident_start(bytes[i]) {
            if let Some((w, w_end)) = read_ident(bytes, i) {
                let is_kw = !is_raw_ident_prefix(inner, i)
                    && is_ident_boundary_left(inner, i)
                    && is_ident_boundary_right(inner, w_end);
                // When collecting unlabeled `break <expr>` for an enclosing `loop`, skip bodies of
                // nested loops (`loop`, `while`, `for`) whose unlabeled `break` targets them.
                if is_kw && target_norm.is_none() && matches!(w, "loop" | "while" | "for") {
                    if w == "loop" {
                        let nxt = skip_ws(bytes, w_end);
                        if nxt < len && bytes[nxt] == b'{' {
                            if let Some(cb) = find_matching_close_brace(bytes, nxt) {
                                i = cb + 1;
                                continue;
                            }
                        }
                    } else if w != "for"
                        || (bytes.get(skip_ws(bytes, w_end)) != Some(&b'<')
                            && !header_has_keyword(inner, i, "impl"))
                    {
                        let (hdr_end, found) =
                            find_header_expr_end_full(inner, w_end, false, true, true, w == "for");
                        if found {
                            // Recursively scan the `while`/`for` header expression itself in case
                            // it contains an unlabeled `break` targeting the outer loop, then skip body.
                            let hdr_expr = inner[w_end..hdr_end].trim();
                            if !hdr_expr.is_empty() && hdr_expr.len() < inner.len() {
                                out.extend(extract_block_break_exprs(
                                    hdr_expr,
                                    target_label,
                                    depth + 1,
                                ));
                            }
                            if let Some(cb) = find_matching_close_brace(bytes, hdr_end) {
                                i = cb + 1;
                                continue;
                            }
                        }
                    }
                }
                if is_kw && w == "break" {
                    let after_break = skip_ws(bytes, w_end);
                    let expr_start_opt = match target_norm {
                        Some(tn) => {
                            if let Some((b_lbl, rel_end)) =
                                parse_leading_rust_label(&inner[after_break..])
                            {
                                let lbl_end = after_break + rel_end;
                                if normalize_rust_label(b_lbl) == tn
                                    && is_ident_boundary_right(inner, lbl_end)
                                {
                                    Some(skip_ws(bytes, lbl_end))
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        }
                        None => {
                            if parse_leading_rust_label(&inner[after_break..]).is_none() {
                                Some(after_break)
                            } else {
                                None
                            }
                        }
                    };
                    if let Some(expr_start) = expr_start_opt {
                        let mut j = expr_start;
                        let mut pd = 0usize;
                        let mut kd = 0usize;
                        let mut bd = 0usize;
                        while j < len {
                            match bytes[j] {
                                b'(' => pd += 1,
                                b')' => {
                                    if pd == 0 {
                                        break;
                                    }
                                    pd -= 1;
                                }
                                b'[' => kd += 1,
                                b']' => {
                                    if kd == 0 {
                                        break;
                                    }
                                    kd -= 1;
                                }
                                b'{' => {
                                    if pd == 0
                                        && kd == 0
                                        && bd == 0
                                        && (header_has_keyword_before(inner, j, i, "if")
                                            || header_has_keyword_before(inner, j, i, "match")
                                            || header_has_keyword_before(inner, j, i, "while")
                                            || header_has_keyword_before(inner, j, i, "for"))
                                    {
                                        break;
                                    }
                                    bd += 1;
                                }
                                b'}' => {
                                    if bd == 0 {
                                        break;
                                    }
                                    bd -= 1;
                                }
                                b';' | b',' if pd == 0 && kd == 0 && bd == 0 => break,
                                b'=' if pd == 0
                                    && kd == 0
                                    && bd == 0
                                    && j + 1 < bytes.len()
                                    && bytes[j + 1] == b'>' =>
                                {
                                    break;
                                }
                                _ => {}
                            }
                            j += 1;
                        }
                        let expr = inner[expr_start..j].trim();
                        if !expr.is_empty() {
                            out.push(expr);
                            // Also scan inside `expr` for nested `break 'label <expr>` (R2-57-P2-1).
                            if expr.len() < inner.len() {
                                out.extend(extract_block_break_exprs(
                                    expr,
                                    target_label,
                                    depth + 1,
                                ));
                            }
                        }
                        i = j;
                        continue;
                    }
                }
                i = w_end;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn extract_block_tail_expr(inner: &str) -> &str {
    let ib = inner.as_bytes();
    let mut tail_start = 0usize;
    let mut d_paren = 0usize;
    let mut d_brace = 0usize;
    let mut d_bracket = 0usize;
    for (idx, &b) in ib.iter().enumerate() {
        match b {
            b'(' => d_paren += 1,
            b')' => d_paren = d_paren.saturating_sub(1),
            b'{' => d_brace += 1,
            b'}' => {
                let was_top = d_paren == 0 && d_bracket == 0 && d_brace == 1;
                d_brace = d_brace.saturating_sub(1);
                if was_top {
                    let after = skip_ws(ib, idx + 1);
                    if after < ib.len() {
                        let nb = ib[after];
                        let is_cont_punct = matches!(
                            nb,
                            b'.' | b'?'
                                | b';'
                                | b','
                                | b')'
                                | b']'
                                | b'}'
                                | b'+'
                                | b'-'
                                | b'*'
                                | b'/'
                                | b'%'
                                | b'^'
                                | b'|'
                                | b'&'
                                | b'='
                                | b'!'
                                | b'<'
                                | b'>'
                        );
                        let is_cont_kw = is_ident_start(nb)
                            && !is_raw_ident_prefix(inner, after)
                            && read_ident(ib, after).is_some_and(|(w, w_end)| {
                                matches!(w, "else" | "as") && is_ident_boundary_right(inner, w_end)
                            });
                        if !is_cont_punct && !is_cont_kw {
                            tail_start = idx + 1;
                        }
                    }
                }
            }
            b'[' => d_bracket += 1,
            b']' => d_bracket = d_bracket.saturating_sub(1),
            b';' if d_paren == 0 && d_brace == 0 && d_bracket == 0 => {
                tail_start = idx + 1;
            }
            _ => {}
        }
    }
    inner[tail_start..].trim()
}

fn unwrap_grouping_parens_and_block_branches_inner<'a>(
    s: &'a str,
    depth: usize,
    out: &mut Vec<&'a str>,
) {
    if depth > 8 || out.len() >= 32 {
        out.push(s.trim());
        return;
    }
    let mut cur = s;
    loop {
        let prev = cur;
        cur = cur.trim();
        if let Some(stripped) = strip_trailing_await_or_try(cur) {
            if !stripped.is_empty() {
                cur = stripped;
                continue;
            }
        }
        if is_outer_delim_pair(cur, b'(', b')') {
            let inner = cur[1..cur.len() - 1].trim();
            if !has_top_level_comma(inner) {
                cur = inner;
                continue;
            }
        }
        let mut active_label: Option<&str> = None;
        let mut is_loop = false;
        if let Some((lbl, lp, blk)) = strip_leading_block_modifier(cur) {
            active_label = lbl;
            is_loop = lp;
            cur = blk;
        }
        if is_outer_delim_pair(cur, b'{', b'}') {
            let inner = cur[1..cur.len() - 1].trim();
            if active_label.is_some() || is_loop {
                let mut candidates = extract_block_break_exprs(inner, active_label, 0);
                if is_loop && active_label.is_some() {
                    for e in extract_block_break_exprs(inner, None, 0) {
                        if !candidates.contains(&e) {
                            candidates.push(e);
                        }
                    }
                }
                if !is_loop {
                    let tail = extract_block_tail_expr(inner);
                    if !tail.is_empty() && !candidates.contains(&tail) {
                        candidates.push(tail);
                    }
                }
                if !candidates.is_empty() {
                    if candidates.len() == 1 {
                        cur = candidates[0];
                        continue;
                    }
                    for cand in candidates {
                        unwrap_grouping_parens_and_block_branches_inner(cand, depth + 1, out);
                    }
                    return;
                }
                if is_loop {
                    break;
                }
            } else {
                let tail = extract_block_tail_expr(inner);
                if !tail.is_empty() {
                    cur = tail;
                    continue;
                }
            }
        }
        if cur.starts_with("if") && cur.len() > 2 && is_ident_boundary_right(cur, 2) {
            let rb = cur.as_bytes();
            let mut cursor = 2usize;
            let mut branches: Vec<&'a str> = Vec::new();
            let mut last_close_end: Option<usize> = None;
            loop {
                let (open, found_brace) = find_header_expr_end(cur, cursor, false, false);
                if !found_brace {
                    break;
                }
                let Some(c) = find_matching_close_brace(rb, open) else {
                    break;
                };
                branches.push(&cur[open..=c]);
                last_close_end = Some(c + 1);
                let after_branch = skip_ws(rb, c + 1);
                if after_branch >= rb.len()
                    || !is_ident_start(rb[after_branch])
                    || is_raw_ident_prefix(cur, after_branch)
                {
                    break;
                }
                let Some((w, w_end)) = read_ident(rb, after_branch) else {
                    break;
                };
                if w != "else" || !is_ident_boundary_right(cur, w_end) {
                    break;
                }
                let after_else = skip_ws(rb, w_end);
                if after_else < rb.len() && rb[after_else] == b'{' {
                    if let Some(ec) = find_matching_close_brace(rb, after_else) {
                        branches.push(&cur[after_else..=ec]);
                        last_close_end = Some(ec + 1);
                    }
                    break;
                } else if after_else < rb.len()
                    && is_ident_start(rb[after_else])
                    && !is_raw_ident_prefix(cur, after_else)
                {
                    if let Some((w2, w2_end)) = read_ident(rb, after_else) {
                        if w2 == "if" && is_ident_boundary_right(cur, w2_end) {
                            cursor = w2_end;
                            continue;
                        }
                    }
                    break;
                } else {
                    break;
                }
            }
            if !branches.is_empty()
                && last_close_end.is_some_and(|end| skip_ws(rb, end) == rb.len())
            {
                for br in branches {
                    unwrap_grouping_parens_and_block_branches_inner(br, depth + 1, out);
                }
                return;
            }
        }
        if cur.starts_with("match")
            && cur.len() > 5
            && is_ident_boundary_right(cur, 5)
            && cur.ends_with('}')
        {
            let rb = cur.as_bytes();
            let (end_pos, found_brace) = find_header_expr_end(cur, 5, false, false);
            if found_brace
                && end_pos + 1 < cur.len()
                && find_matching_close_brace(rb, end_pos) == Some(rb.len() - 1)
            {
                let body = &cur[end_pos + 1..cur.len() - 1];
                let bb = body.as_bytes();
                let mut bi = 0usize;
                let mut apd = 0usize;
                let mut abd = 0usize;
                let mut akd = 0usize;
                let mut arms: Vec<&'a str> = Vec::new();
                while bi < bb.len() {
                    let b = bb[bi];
                    if apd == 0
                        && abd == 0
                        && akd == 0
                        && b == b'='
                        && bi + 1 < bb.len()
                        && bb[bi + 1] == b'>'
                    {
                        let expr_start = bi + 2;
                        let (expr_end, next_arm) = find_match_arm_body_end(body, expr_start);
                        let arm_expr = body[expr_start..expr_end].trim();
                        if !arm_expr.is_empty() {
                            arms.push(arm_expr);
                        }
                        bi = next_arm;
                        continue;
                    }
                    match b {
                        b'(' => apd += 1,
                        b')' => apd = apd.saturating_sub(1),
                        b'[' => akd += 1,
                        b']' => akd = akd.saturating_sub(1),
                        b'{' => abd += 1,
                        b'}' => abd = abd.saturating_sub(1),
                        _ => {}
                    }
                    bi += 1;
                }
                if !arms.is_empty() {
                    for arm in arms {
                        unwrap_grouping_parens_and_block_branches_inner(arm, depth + 1, out);
                    }
                    return;
                }
            }
        }
        if cur == prev {
            break;
        }
    }
    if !out.contains(&cur) {
        out.push(cur);
    }
}

fn unwrap_grouping_parens_and_block_branches(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    unwrap_grouping_parens_and_block_branches_inner(s, 0, &mut out);
    out
}

fn unwrap_parens_blocks_and_refs_branches(s: &str) -> Vec<(&str, usize)> {
    let mut out: Vec<(&str, usize)> = Vec::new();
    let mut stack: Vec<(&str, isize, usize)> = vec![(s, 0, 0)];
    while let Some((cur_s, mut net_ref_depth, depth)) = stack.pop() {
        if depth > 12 || out.len() >= 32 {
            let entry = (cur_s.trim(), net_ref_depth.max(0) as usize);
            if !out.contains(&entry) {
                out.push(entry);
            }
            continue;
        }
        let mut v = cur_s.trim();
        let prev = v;
        while let Some(rest) = v.strip_prefix('*') {
            net_ref_depth -= 1;
            v = rest.trim_start();
        }
        let (after_amp, d) = strip_leading_amp_mut(v);
        net_ref_depth += d as isize;
        let branches = unwrap_grouping_parens_and_block_branches(after_amp);
        for mut b in branches {
            if let Some(inner) = unwrap_smart_pointer_ctor_expr(b) {
                b = inner;
            }
            if b != prev {
                stack.push((b, net_ref_depth, depth + 1));
            } else {
                let entry = (b, net_ref_depth.max(0) as usize);
                if !out.contains(&entry) {
                    out.push(entry);
                }
            }
        }
    }
    out
}

enum ArrayElems<'a> {
    Repeat(&'a str),
    List(Vec<&'a str>),
    AnyOf(Vec<ArrayElems<'a>>),
}

fn slice_array_elems<'a>(base: ArrayElems<'a>, start_s: &str, rest: &str) -> ArrayElems<'a> {
    match base {
        ArrayElems::Repeat(e) => ArrayElems::Repeat(e),
        ArrayElems::AnyOf(variants) => ArrayElems::AnyOf(
            variants
                .into_iter()
                .map(|v| slice_array_elems(v, start_s, rest))
                .collect(),
        ),
        ArrayElems::List(elems) => {
            let start_s = start_s.trim();
            let start = if start_s.is_empty() {
                Some(0usize)
            } else {
                parse_rust_usize_literal(start_s)
            };
            let (inclusive, end_s) = if let Some(after_eq) = rest.strip_prefix('=') {
                (true, after_eq.trim())
            } else {
                (false, rest.trim())
            };
            let end =
                if end_s.is_empty() {
                    Some(elems.len())
                } else {
                    parse_rust_usize_literal(end_s).map(|n| {
                        if inclusive {
                            n.saturating_add(1)
                        } else {
                            n
                        }
                    })
                };
            match (start, end) {
                (Some(st), Some(en)) if st <= en && st <= elems.len() => {
                    let clamped_en = en.min(elems.len());
                    ArrayElems::List(elems[st..clamped_en].to_vec())
                }
                (Some(st), None) if st <= elems.len() => {
                    let mut variants = Vec::new();
                    for en in st..=elems.len() {
                        variants.push(ArrayElems::List(elems[st..en].to_vec()));
                    }
                    ArrayElems::AnyOf(variants)
                }
                (Some(_), _) => ArrayElems::List(Vec::new()),
                (None, Some(en)) => {
                    let clamped_en = en.min(elems.len());
                    let mut variants = Vec::new();
                    for st in 0..=clamped_en {
                        variants.push(ArrayElems::List(elems[st..clamped_en].to_vec()));
                    }
                    ArrayElems::AnyOf(variants)
                }
                (None, None) => {
                    let mut variants = Vec::new();
                    if elems.len() <= 16 {
                        for st in 0..=elems.len() {
                            for en in st..=elems.len() {
                                variants.push(ArrayElems::List(elems[st..en].to_vec()));
                            }
                        }
                    } else {
                        for st in 0..=elems.len() {
                            variants.push(ArrayElems::List(elems[st..].to_vec()));
                        }
                        for en in 0..=elems.len() {
                            variants.push(ArrayElems::List(elems[..en].to_vec()));
                        }
                    }
                    ArrayElems::AnyOf(variants)
                }
            }
        }
    }
}

fn index_array_elems<'a>(base: ArrayElems<'a>, idx_inner: &str) -> Option<ArrayElems<'a>> {
    match base {
        ArrayElems::Repeat(e) => resolve_array_literal_elements(e),
        ArrayElems::AnyOf(variants) => {
            let out: Vec<_> = variants
                .into_iter()
                .filter_map(|v| index_array_elems(v, idx_inner))
                .collect();
            if out.is_empty() {
                None
            } else {
                Some(ArrayElems::AnyOf(out))
            }
        }
        ArrayElems::List(elems) => {
            if let Some(n) = parse_rust_usize_literal(idx_inner) {
                resolve_array_literal_elements(elems.get(n)?)
            } else {
                let mut variants = Vec::new();
                for e in elems {
                    if let Some(sub) = resolve_array_literal_elements(e) {
                        variants.push(sub);
                    }
                }
                if variants.is_empty() {
                    None
                } else {
                    Some(ArrayElems::AnyOf(variants))
                }
            }
        }
    }
}

fn find_matching_call_open_paren(s: &str) -> Option<usize> {
    if !s.ends_with(')') {
        return None;
    }
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    for idx in (0..bytes.len()).rev() {
        if bytes[idx] == b')' {
            depth += 1;
        } else if bytes[idx] == b'(' {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return if idx > 0 { Some(idx) } else { None };
            }
        }
    }
    None
}

fn strip_trailing_turbofish(s: &str) -> &str {
    let t = s.trim();
    if !t.ends_with('>') {
        return t;
    }
    let bytes = t.as_bytes();
    let mut angle = 0usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut idx = bytes.len();
    while idx > 0 {
        idx -= 1;
        if idx > 0 && bytes[idx - 1] == b'-' && bytes[idx] == b'>' {
            idx -= 1;
            continue;
        }
        match bytes[idx] {
            b')' => paren += 1,
            b'(' => paren = paren.saturating_sub(1),
            b']' => bracket += 1,
            b'[' => bracket = bracket.saturating_sub(1),
            b'}' => brace += 1,
            b'{' => brace = brace.saturating_sub(1),
            b'>' if paren == 0 && bracket == 0 && brace == 0 => angle += 1,
            b'<' if paren == 0 && bracket == 0 && brace == 0 => {
                angle = angle.saturating_sub(1);
                if angle == 0 {
                    let before = t[..idx].trim_end();
                    return before.strip_suffix("::").unwrap_or(before).trim_end();
                }
            }
            _ => {}
        }
    }
    t
}

fn extract_smart_pointer_base(ty_path: &str) -> &str {
    let mut cur = ty_path.trim();
    loop {
        let prev = cur;
        cur = strip_grouping_parens(cur);
        if cur.starts_with('<')
            && cur.ends_with('>')
            && find_matching_angle(cur.as_bytes(), 0) == Some(cur.len() - 1)
        {
            let inner = cur[1..cur.len() - 1].trim();
            let self_ty = split_qualified_self_type(inner).trim();
            if self_ty != cur {
                cur = self_ty;
                continue;
            }
        }
        if cur == prev {
            break;
        }
    }
    let ty_no_tf = strip_trailing_turbofish(cur);
    let last = ty_no_tf.rsplit("::").next().unwrap_or(ty_no_tf).trim();
    last.strip_prefix("r#").unwrap_or(last)
}

fn unwrap_smart_pointer_ctor_expr(s: &str) -> Option<&str> {
    let open = find_matching_call_open_paren(s)?;
    let callee = s[..open].trim();
    let callee_no_method_tf = strip_trailing_turbofish(callee);
    let (ty_path, method_raw) = callee_no_method_tf.rsplit_once("::")?;
    let method = method_raw.trim();
    let method = method.strip_prefix("r#").unwrap_or(method);
    let ty_base = extract_smart_pointer_base(ty_path);
    let is_smart_ctor = (matches!(ty_base, "Box" | "Arc" | "Rc")
        && matches!(method, "new" | "from" | "pin"))
        || (ty_base == "Pin" && matches!(method, "new" | "new_unchecked" | "from"))
        || (ty_base == "ManuallyDrop" && method == "new")
        || (ty_base == "Cow" && matches!(method, "Borrowed" | "Owned"));
    if is_smart_ctor {
        let raw_inner = s[open + 1..s.len() - 1].trim();
        let inner = raw_inner.strip_suffix(',').unwrap_or(raw_inner).trim();
        if !inner.is_empty() && !has_top_level_comma(inner) {
            return Some(inner);
        }
    }
    None
}

fn unwrap_single_arg_wrapper_expr(s: &str) -> Option<&str> {
    let t = s.trim();
    if let Some(inner) = unwrap_smart_pointer_ctor_expr(t) {
        return Some(inner);
    }
    let open = find_matching_call_open_paren(t)?;
    let prefix = strip_trailing_turbofish(t[..open].trim());
    let last_raw = prefix.rsplit("::").next().unwrap_or(prefix).trim();
    let last_seg = last_raw.strip_prefix("r#").unwrap_or(last_raw);
    if matches!(last_seg, "Some" | "Ok" | "Err" | "Borrowed" | "Owned") {
        let raw_inner = t[open + 1..t.len() - 1].trim();
        let inner = raw_inner.strip_suffix(',').unwrap_or(raw_inner).trim();
        if !inner.is_empty() && !has_top_level_comma(inner) {
            return Some(inner);
        }
    }
    None
}

fn unwrap_tuple_projection_all<'a>(expr: &'a str, depth: usize) -> Vec<(&'a str, usize)> {
    let mut out = Vec::new();
    if depth > 16 {
        return out;
    }
    let s = expr.trim();
    let Some(dot_pos) = s.rfind('.') else {
        return out;
    };
    let field_s = s[dot_pos + 1..].trim();
    if field_s.is_empty() || !field_s.bytes().all(|b| b.is_ascii_digit()) {
        return out;
    }
    let Ok(field_idx) = field_s.parse::<usize>() else {
        return out;
    };
    let base = s[..dot_pos].trim_end();
    let unwrap_base_all = |start: &'a str| -> Vec<(&'a str, usize)> {
        let mut res = Vec::new();
        let mut stack: Vec<(&'a str, usize, usize)> = vec![(start, 0, 0)];
        while let Some((v, rd, d)) = stack.pop() {
            if d > 8 || res.len() >= 32 {
                res.push((v, rd));
                continue;
            }
            for (u, add_rd) in unwrap_parens_blocks_and_refs_branches(v) {
                let total_rd = rd + add_rd;
                if let Some(inner) = unwrap_single_arg_wrapper_expr(u) {
                    stack.push((inner, total_rd, d + 1));
                } else if !res.contains(&(u, total_rd)) {
                    res.push((u, total_rd));
                }
            }
        }
        res
    };
    for (base_val, base_ref_depth) in unwrap_base_all(base) {
        if is_outer_delim_pair(base_val, b'(', b')')
            && has_top_level_comma(&base_val[1..base_val.len() - 1])
        {
            let parts = split_top_level_commas(&base_val[1..base_val.len() - 1]);
            if let Some(&elem) = parts.get(field_idx) {
                if !out.contains(&(elem, base_ref_depth)) {
                    out.push((elem, base_ref_depth));
                }
            }
        } else {
            for (proj_val, proj_ref) in unwrap_tuple_projection_all(base_val, depth + 1) {
                for (unwrapped_proj, extra_ref) in unwrap_base_all(proj_val) {
                    if is_outer_delim_pair(unwrapped_proj, b'(', b')')
                        && has_top_level_comma(&unwrapped_proj[1..unwrapped_proj.len() - 1])
                    {
                        let parts =
                            split_top_level_commas(&unwrapped_proj[1..unwrapped_proj.len() - 1]);
                        if let Some(&elem) = parts.get(field_idx) {
                            let total_rd = base_ref_depth + proj_ref + extra_ref;
                            if !out.contains(&(elem, total_rd)) {
                                out.push((elem, total_rd));
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

fn find_transparent_ctor_prefix_start(code: &str, open_idx: usize) -> Option<usize> {
    let before = code[..open_idx].trim_end();
    if before.is_empty() {
        return None;
    }
    // Extract trailing identifier (optionally after `::` path segments or turbofish `::<...>`).
    let mut end = before.len();
    // Skip trailing turbofish `::<...>` if present
    if before[..end].ends_with('>')
        && !before[..end].ends_with("->")
        && !before[..end].ends_with("=>")
    {
        let mut depth = 0usize;
        let mut paren_depth = 0usize;
        let mut bracket_depth = 0usize;
        let mut brace_depth = 0usize;
        let mut open_lt = None;
        let b_bytes = before.as_bytes();
        for (pos, ch) in before[..end].char_indices().rev() {
            match ch {
                ')' => paren_depth += 1,
                '(' => {
                    if paren_depth == 0 {
                        break;
                    }
                    paren_depth -= 1;
                }
                ']' => bracket_depth += 1,
                '[' => {
                    if bracket_depth == 0 {
                        break;
                    }
                    bracket_depth -= 1;
                }
                '}' => brace_depth += 1,
                '{' => {
                    if brace_depth == 0 {
                        break;
                    }
                    brace_depth -= 1;
                }
                ';' if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 => break,
                '>' if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 => {
                    if pos > 0 && matches!(b_bytes[pos - 1], b'-' | b'=') {
                        continue;
                    }
                    depth += 1;
                }
                '<' if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        open_lt = Some(pos);
                        break;
                    }
                }
                _ => {}
            }
        }
        if let Some(idx) = open_lt {
            let pre_tf = before[..idx].trim_end();
            if let Some(stripped) = pre_tf.strip_suffix("::") {
                end = stripped.trim_end().len();
            }
        }
    }
    let ident_start = before[..end]
        .char_indices()
        .rev()
        .take_while(|&(_, c)| is_ident_continue_char(c))
        .last()
        .map(|(i, _)| i)?;
    let last_ident = &before[ident_start..end];
    if !matches!(
        last_ident,
        "new" | "from" | "pin" | "Owned" | "Borrowed" | "new_unchecked"
    ) {
        return None;
    }
    // Walk backwards across `::` path segments (e.g. `std::boxed::Box::new`, `Box::r#new`, `Cow::Owned`).
    let mut start = ident_start;
    if start >= 2 && before[..start].ends_with("r#") && is_ident_boundary_left(before, start - 2) {
        start -= 2;
    }
    loop {
        let pre = before[..start].trim_end();
        if let Some(before_colons) = pre.strip_suffix("::") {
            let seg_end = before_colons.trim_end().len();
            if seg_end == 0 {
                start = 0;
                break;
            }
            // Skip turbofish on type segment (e.g. `Box::<(RealClock, i32)>::new`)
            // or UFCS qualified type (e.g. `<Box<_> as From<_>>::from`, `<Box<(RealClock, i32)>>::new`).
            let mut seg_scan = seg_end;
            if before[..seg_scan].ends_with('>')
                && !before[..seg_scan].ends_with("->")
                && !before[..seg_scan].ends_with("=>")
            {
                let mut depth = 0usize;
                let mut paren_depth = 0usize;
                let mut bracket_depth = 0usize;
                let mut brace_depth = 0usize;
                let mut lt_pos = None;
                let b_bytes = before.as_bytes();
                for (pos, ch) in before[..seg_scan].char_indices().rev() {
                    match ch {
                        ')' => paren_depth += 1,
                        '(' => {
                            if paren_depth == 0 {
                                break;
                            }
                            paren_depth -= 1;
                        }
                        ']' => bracket_depth += 1,
                        '[' => {
                            if bracket_depth == 0 {
                                break;
                            }
                            bracket_depth -= 1;
                        }
                        '}' => brace_depth += 1,
                        '{' => {
                            if brace_depth == 0 {
                                break;
                            }
                            brace_depth -= 1;
                        }
                        ';' if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 => {
                            break;
                        }
                        '>' if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 => {
                            if pos > 0 && matches!(b_bytes[pos - 1], b'-' | b'=') {
                                continue;
                            }
                            depth += 1;
                        }
                        '<' if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 => {
                            depth = depth.saturating_sub(1);
                            if depth == 0 {
                                lt_pos = Some(pos);
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                if let Some(open_lt) = lt_pos {
                    let pre_tf = before[..open_lt].trim_end();
                    if let Some(stripped) = pre_tf.strip_suffix("::") {
                        seg_scan = stripped.trim_end().len();
                    } else {
                        let is_type_ident_before = pre_tf
                            .chars()
                            .next_back()
                            .is_some_and(is_ident_continue_char)
                            && {
                                let kw_start = pre_tf
                                    .char_indices()
                                    .rev()
                                    .take_while(|&(_, c)| is_ident_continue_char(c))
                                    .last()
                                    .map(|(i, _)| i)
                                    .unwrap_or(pre_tf.len());
                                let is_label = (kw_start > 0
                                    && pre_tf.as_bytes()[kw_start - 1] == b'\'')
                                    || (kw_start >= 3
                                        && &pre_tf.as_bytes()[kw_start - 3..kw_start] == b"'r#");
                                let is_raw = kw_start >= 2
                                    && &pre_tf.as_bytes()[kw_start - 2..kw_start] == b"r#"
                                    && !is_label;
                                !is_label
                                    && (is_raw
                                        || !matches!(
                                            &pre_tf[kw_start..],
                                            "return"
                                                | "break"
                                                | "match"
                                                | "if"
                                                | "while"
                                                | "in"
                                                | "yield"
                                                | "else"
                                                | "loop"
                                                | "for"
                                                | "as"
                                                | "ref"
                                                | "mut"
                                                | "move"
                                                | "unsafe"
                                                | "async"
                                                | "let"
                                                | "const"
                                                | "static"
                                        ))
                            };
                        if is_type_ident_before {
                            seg_scan = pre_tf.len();
                        } else {
                            start = open_lt;
                            break;
                        }
                    }
                }
            }
            if let Some((mut seg_start, _)) = before[..seg_scan]
                .char_indices()
                .rev()
                .take_while(|&(_, c)| is_ident_continue_char(c))
                .last()
            {
                if seg_start >= 2
                    && before[..seg_start].ends_with("r#")
                    && is_ident_boundary_left(before, seg_start - 2)
                {
                    seg_start -= 2;
                }
                start = seg_start;
                continue;
            }
        }
        break;
    }
    Some(start)
}

fn ends_with_turbofish_before_paren(before: &str) -> bool {
    if !before.ends_with('>') || before.ends_with("=>") || before.ends_with("->") {
        return false;
    }
    let b_bytes = before.as_bytes();
    let mut angle_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut brace_depth = 0usize;
    let mut open_lt = None;
    for (pos, ch) in before.char_indices().rev() {
        match ch {
            ')' => paren_depth += 1,
            '(' => {
                if paren_depth == 0 {
                    return false;
                }
                paren_depth -= 1;
            }
            ']' => bracket_depth += 1,
            '[' => {
                if bracket_depth == 0 {
                    return false;
                }
                bracket_depth -= 1;
            }
            '}' => brace_depth += 1,
            '{' => {
                if brace_depth == 0 {
                    return false;
                }
                brace_depth -= 1;
            }
            ';' if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 => {
                return false;
            }
            '>' if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 => {
                if pos > 0 && matches!(b_bytes[pos - 1], b'-' | b'=') {
                    continue;
                }
                angle_depth += 1;
            }
            '<' if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 => {
                angle_depth = angle_depth.saturating_sub(1);
                if angle_depth == 0 {
                    open_lt = Some(pos);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(lt_idx) = open_lt else {
        return false;
    };
    before[..lt_idx].trim_end().ends_with("::")
}

fn leaf_denotes_clock_match(
    code: &str,
    leaf_start: usize,
    leaf_end: usize,
    match_pos: usize,
    match_end: usize,
) -> bool {
    if !(leaf_start <= match_pos && match_end <= leaf_end) {
        return false;
    }
    let prefix = code[leaf_start..match_pos].trim();
    let prefix_ok = if prefix.is_empty() || prefix == "r#" {
        true
    } else {
        let p = prefix.strip_suffix("r#").unwrap_or(prefix).trim_end();
        p.ends_with("::")
    };
    if !prefix_ok {
        return false;
    }
    let mut suffix = code[match_end..leaf_end].trim();
    for _ in 0..8 {
        if suffix.is_empty() {
            return true;
        }
        if let Some(rest) = suffix.strip_prefix('{') {
            let r = rest.trim_start();
            if let Some(after) = r.strip_prefix('}') {
                suffix = after.trim_start();
                continue;
            }
            return false;
        }
        if let Some(rest) = suffix.strip_prefix("::") {
            let r = rest.trim_start();
            if let Some(after_def) = r.strip_prefix("default") {
                if after_def.is_empty()
                    || !after_def
                        .as_bytes()
                        .first()
                        .is_some_and(|&b| is_ident_continue(b))
                {
                    let r2 = after_def.trim_start();
                    if let Some(after_lp) = r2.strip_prefix('(') {
                        let r3 = after_lp.trim_start();
                        if let Some(after_rp) = r3.strip_prefix(')') {
                            suffix = after_rp.trim_start();
                            continue;
                        }
                    }
                }
            }
            return false;
        }
        if let Some(rest) = suffix.strip_prefix('.') {
            let r = rest.trim_start();
            if let Some(after_cl) = r.strip_prefix("clone") {
                if after_cl.is_empty()
                    || !after_cl
                        .as_bytes()
                        .first()
                        .is_some_and(|&b| is_ident_continue(b))
                {
                    let r2 = after_cl.trim_start();
                    if let Some(after_lp) = r2.strip_prefix('(') {
                        let r3 = after_lp.trim_start();
                        if let Some(after_rp) = r3.strip_prefix(')') {
                            suffix = after_rp.trim_start();
                            continue;
                        }
                    }
                }
            }
            return false;
        }
        if let Some(rest) = suffix.strip_prefix("as") {
            if rest
                .as_bytes()
                .first()
                .is_some_and(|&b| b.is_ascii_whitespace())
            {
                return true;
            }
        }
        return false;
    }
    suffix.is_empty()
}

fn find_enclosing_block_or_ctrl_ends(code: &str, match_pos: usize, match_end: usize) -> Vec<usize> {
    let bytes = code.as_bytes();
    let mut ends: Vec<usize> = Vec::new();
    let mut scan = match_pos;
    let min_scan = match_pos.saturating_sub(2048);
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut brace_depth = 0usize;
    let mut checked = 0usize;

    let find_kw_before = |pos: usize| -> Option<(&str, usize)> {
        let mut p = pos;
        while p > 0 && bytes[p - 1].is_ascii_whitespace() {
            p -= 1;
        }
        if p == 0 || !is_ident_continue(bytes[p - 1]) {
            return None;
        }
        let end = p;
        while p > 0 && is_ident_continue(bytes[p - 1]) {
            p -= 1;
        }
        if is_raw_ident_prefix(code, p) {
            return None;
        }
        Some((&code[p..end], p))
    };

    let extend_if_chain_end = |mut cur_close: usize| -> usize {
        loop {
            let after = skip_ws(bytes, cur_close + 1);
            if after >= bytes.len()
                || !is_ident_start(bytes[after])
                || is_raw_ident_prefix(code, after)
            {
                break;
            }
            let Some((w, w_end)) = read_ident(bytes, after) else {
                break;
            };
            if w != "else" || !is_ident_boundary_right(code, w_end) {
                break;
            }
            let after_else = skip_ws(bytes, w_end);
            if after_else < bytes.len() && bytes[after_else] == b'{' {
                if let Some(ec) = find_matching_close_brace(bytes, after_else) {
                    cur_close = ec;
                }
                break;
            } else if after_else < bytes.len()
                && is_ident_start(bytes[after_else])
                && !is_raw_ident_prefix(code, after_else)
            {
                if let Some((w2, w2_end)) = read_ident(bytes, after_else) {
                    if w2 == "if" && is_ident_boundary_right(code, w2_end) {
                        let (open, found_brace) = find_header_expr_end(code, w2_end, false, false);
                        if found_brace {
                            if let Some(nc) = find_matching_close_brace(bytes, open) {
                                cur_close = nc;
                                continue;
                            }
                        }
                    }
                }
                break;
            } else {
                break;
            }
        }
        cur_close + 1
    };

    while scan > min_scan && checked < 8 {
        scan -= 1;
        match bytes[scan] {
            b')' => paren_depth += 1,
            b'(' => paren_depth = paren_depth.saturating_sub(1),
            b']' => bracket_depth += 1,
            b'[' => bracket_depth = bracket_depth.saturating_sub(1),
            b'}' => brace_depth += 1,
            b'{' => {
                if brace_depth > 0 {
                    brace_depth -= 1;
                    continue;
                }
                if paren_depth > 0 || bracket_depth > 0 {
                    continue;
                }
                checked += 1;
                let open_brace = scan;
                let Some(cb) = find_matching_close_brace(bytes, open_brace) else {
                    continue;
                };
                if cb < match_end {
                    continue;
                }
                // Determine expression start & end for `{ ... }`, `if ... { ... } else { ... }`,
                // `match ... { ... }`, `loop { ... }`, `unsafe { ... }`, `'lbl: { ... }`.
                let mut expr_start = open_brace;
                let mut expr_end = cb + 1;
                if let Some((kw, kw_start)) = find_kw_before(open_brace) {
                    if matches!(kw, "unsafe" | "const" | "async" | "move" | "loop") {
                        expr_start = kw_start;
                    } else if kw == "else" {
                        // Walk backward to the start of the `if` chain.
                        let mut p = kw_start;
                        let mut found_if = None;
                        let min_p = kw_start.saturating_sub(1024);
                        let mut pd = 0usize;
                        let mut bd = 0usize;
                        let mut kd = 0usize;
                        while p > min_p {
                            p -= 1;
                            match bytes[p] {
                                b')' => pd += 1,
                                b'(' => {
                                    if pd == 0 {
                                        break;
                                    }
                                    pd -= 1;
                                }
                                b']' => kd += 1,
                                b'[' => {
                                    if kd == 0 {
                                        break;
                                    }
                                    kd -= 1;
                                }
                                b'}' => bd += 1,
                                b'{' => {
                                    if bd == 0 {
                                        break;
                                    }
                                    bd -= 1;
                                }
                                b';' if pd == 0 && bd == 0 && kd == 0 => break,
                                _ if pd == 0
                                    && bd == 0
                                    && kd == 0
                                    && is_ident_start(bytes[p])
                                    && is_ident_boundary_left(code, p)
                                    && !is_raw_ident_prefix(code, p) =>
                                {
                                    if let Some((w, w_end)) = read_ident(bytes, p) {
                                        if w == "if" && is_ident_boundary_right(code, w_end) {
                                            let prev_kw = find_kw_before(p).map(|(pw, _)| pw);
                                            found_if = Some(p);
                                            if prev_kw != Some("else") {
                                                break;
                                            }
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                        if let Some(if_pos) = found_if {
                            expr_start = if_pos;
                            expr_end = extend_if_chain_end(cb);
                        }
                    } else {
                        // Could be `if <cond> { ... }` or `match <scrutinee> { ... }`.
                        let mut p = open_brace;
                        let min_p = open_brace.saturating_sub(512);
                        let mut pd = 0usize;
                        let mut bd = 0usize;
                        let mut kd = 0usize;
                        while p > min_p {
                            p -= 1;
                            match bytes[p] {
                                b')' => pd += 1,
                                b'(' => {
                                    if pd == 0 {
                                        break;
                                    }
                                    pd -= 1;
                                }
                                b']' => kd += 1,
                                b'[' => {
                                    if kd == 0 {
                                        break;
                                    }
                                    kd -= 1;
                                }
                                b'}' => bd += 1,
                                b'{' => {
                                    if bd == 0 {
                                        break;
                                    }
                                    bd -= 1;
                                }
                                b';' | b',' if pd == 0 && bd == 0 && kd == 0 => break,
                                _ if pd == 0
                                    && bd == 0
                                    && kd == 0
                                    && is_ident_start(bytes[p])
                                    && is_ident_boundary_left(code, p)
                                    && !is_raw_ident_prefix(code, p) =>
                                {
                                    if let Some((w, w_end)) = read_ident(bytes, p) {
                                        if !is_ident_boundary_right(code, w_end) {
                                            continue;
                                        }
                                        if w == "match" {
                                            let (h_end, fb) =
                                                find_header_expr_end(code, w_end, false, false);
                                            if fb && h_end == open_brace {
                                                expr_start = p;
                                                break;
                                            }
                                        } else if w == "if" {
                                            let (h_end, fb) =
                                                find_header_expr_end(code, w_end, false, false);
                                            if fb && h_end == open_brace {
                                                expr_start = p;
                                                expr_end = extend_if_chain_end(cb);
                                                // If preceded by `else`, keep scanning to outer `if`.
                                                if find_kw_before(p).map(|(pw, _)| pw)
                                                    != Some("else")
                                                {
                                                    break;
                                                }
                                            }
                                        } else if matches!(
                                            w,
                                            "fn" | "struct"
                                                | "enum"
                                                | "trait"
                                                | "impl"
                                                | "mod"
                                                | "while"
                                                | "for"
                                        ) {
                                            break;
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                } else {
                    // Check for `'label: { ... }` or `if <expr-ending-in-punct> { ... }` / `match <expr> { ... }`.
                    let mut p = open_brace;
                    while p > 0 && bytes[p - 1].is_ascii_whitespace() {
                        p -= 1;
                    }
                    if p > 0 && bytes[p - 1] == b':' {
                        let mut lp = p - 1;
                        while lp > 0 && bytes[lp - 1].is_ascii_whitespace() {
                            lp -= 1;
                        }
                        while lp > 0 && is_ident_continue(bytes[lp - 1]) {
                            lp -= 1;
                        }
                        if lp > 0 && bytes[lp - 1] == b'\'' {
                            expr_start = lp - 1;
                        }
                    } else {
                        let min_p = open_brace.saturating_sub(512);
                        let mut pd = 0usize;
                        let mut bd = 0usize;
                        let mut kd = 0usize;
                        let mut q = open_brace;
                        while q > min_p {
                            q -= 1;
                            match bytes[q] {
                                b')' => pd += 1,
                                b'(' => {
                                    if pd == 0 {
                                        break;
                                    }
                                    pd -= 1;
                                }
                                b']' => kd += 1,
                                b'[' => {
                                    if kd == 0 {
                                        break;
                                    }
                                    kd -= 1;
                                }
                                b'}' => bd += 1,
                                b'{' => {
                                    if bd == 0 {
                                        break;
                                    }
                                    bd -= 1;
                                }
                                b';' | b',' if pd == 0 && bd == 0 && kd == 0 => break,
                                _ if pd == 0
                                    && bd == 0
                                    && kd == 0
                                    && is_ident_start(bytes[q])
                                    && is_ident_boundary_left(code, q)
                                    && !is_raw_ident_prefix(code, q) =>
                                {
                                    if let Some((w, w_end)) = read_ident(bytes, q) {
                                        if !is_ident_boundary_right(code, w_end) {
                                            continue;
                                        }
                                        if w == "match" {
                                            let (h_end, fb) =
                                                find_header_expr_end(code, w_end, false, false);
                                            if fb && h_end == open_brace {
                                                expr_start = q;
                                                break;
                                            }
                                        } else if w == "if" {
                                            let (h_end, fb) =
                                                find_header_expr_end(code, w_end, false, false);
                                            if fb && h_end == open_brace {
                                                expr_start = q;
                                                expr_end = extend_if_chain_end(cb);
                                                if find_kw_before(q).map(|(pw, _)| pw)
                                                    != Some("else")
                                                {
                                                    break;
                                                }
                                            }
                                        } else if matches!(
                                            w,
                                            "fn" | "struct"
                                                | "enum"
                                                | "trait"
                                                | "impl"
                                                | "mod"
                                                | "while"
                                                | "for"
                                        ) {
                                            break;
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }

                // Check for optional `. <digits>` tuple projections after `expr_end`.
                let mut q = expr_end;
                let mut proj_end = None;
                loop {
                    let mut p = q;
                    while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                        p += 1;
                    }
                    if p < bytes.len() && bytes[p] == b'.' {
                        let mut r = p + 1;
                        while r < bytes.len() && bytes[r].is_ascii_whitespace() {
                            r += 1;
                        }
                        if r < bytes.len() && bytes[r].is_ascii_digit() {
                            while r < bytes.len() && bytes[r].is_ascii_digit() {
                                r += 1;
                            }
                            proj_end = Some(r);
                            q = r;
                            continue;
                        }
                    }
                    break;
                }

                let target_end = proj_end.unwrap_or(expr_end);
                let slice = &code[expr_start..target_end];
                let slice_ptr = slice.as_ptr() as usize;
                let matched = if proj_end.is_some() {
                    let projs = unwrap_tuple_projection_all(slice, 0);
                    projs.iter().any(|(elem, _)| {
                        unwrap_rhs_wrappers_and_refs_all(elem)
                            .into_iter()
                            .any(|(leaf, _)| {
                                let leaf_ptr = leaf.as_ptr() as usize;
                                if leaf_ptr >= slice_ptr
                                    && leaf_ptr + leaf.len() <= slice_ptr + slice.len()
                                {
                                    let leaf_start = expr_start + (leaf_ptr - slice_ptr);
                                    let leaf_end = leaf_start + leaf.len();
                                    leaf_denotes_clock_match(
                                        code, leaf_start, leaf_end, match_pos, match_end,
                                    )
                                } else {
                                    false
                                }
                            })
                    })
                } else {
                    unwrap_rhs_wrappers_and_refs_all(slice)
                        .into_iter()
                        .any(|(leaf, _)| {
                            let leaf_ptr = leaf.as_ptr() as usize;
                            if leaf_ptr >= slice_ptr
                                && leaf_ptr + leaf.len() <= slice_ptr + slice.len()
                            {
                                let leaf_start = expr_start + (leaf_ptr - slice_ptr);
                                let leaf_end = leaf_start + leaf.len();
                                leaf_denotes_clock_match(
                                    code, leaf_start, leaf_end, match_pos, match_end,
                                )
                            } else {
                                false
                            }
                        })
                };
                if matched && !ends.contains(&target_end) {
                    ends.push(target_end);
                }
            }
            _ => {}
        }
    }
    ends
}

fn check_inline_tuple_projection(code: &str, match_pos: usize, match_end: usize) -> Vec<usize> {
    let bytes = code.as_bytes();
    let mut scan = match_pos;
    let min_scan = match_pos.saturating_sub(4096);
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut brace_depth = 0usize;
    let mut unmatched_braces = 0usize;
    let mut checked = 0usize;
    let mut proj_ends: Vec<usize> = Vec::new();
    let mut cur_end = match_end;

    while scan > min_scan && checked < 16 {
        scan -= 1;
        match bytes[scan] {
            b')' => paren_depth += 1,
            b'(' => {
                if paren_depth > 0 {
                    paren_depth -= 1;
                } else if bracket_depth == 0 && brace_depth == 0 {
                    checked += 1;
                    let open_idx = scan;
                    let before = code[..open_idx].trim_end();
                    let expr_start = if let Some(ctor_start) =
                        find_transparent_ctor_prefix_start(code, open_idx)
                    {
                        ctor_start
                    } else {
                        // Reject function/macro call parentheses, while allowing Rust expression
                        // keywords (`return`, `break`, `match`, `if`, `while`, `in`, `yield`, etc.),
                        // `match` fat arrows (`=>`), binary comparison `>`, and loop/block labels (`'blk`).
                        let is_ordinary_ident_tail = |s: &str| -> bool {
                            let Some(tail_ch) = s.chars().next_back() else {
                                return false;
                            };
                            if !is_ident_continue_char(tail_ch) {
                                return false;
                            }
                            let kw_start = s
                                .char_indices()
                                .rev()
                                .take_while(|&(_, c)| is_ident_continue_char(c))
                                .last()
                                .map(|(i, _)| i)
                                .unwrap_or(s.len());
                            let is_label = (kw_start > 0 && s.as_bytes()[kw_start - 1] == b'\'')
                                || (kw_start >= 3
                                    && &s.as_bytes()[kw_start - 3..kw_start] == b"'r#");
                            if is_label {
                                return false;
                            }
                            let is_raw =
                                kw_start >= 2 && &s.as_bytes()[kw_start - 2..kw_start] == b"r#";
                            if is_raw {
                                return true;
                            }
                            !matches!(
                                &s[kw_start..],
                                "return"
                                    | "break"
                                    | "match"
                                    | "if"
                                    | "while"
                                    | "in"
                                    | "yield"
                                    | "else"
                                    | "loop"
                                    | "for"
                                    | "as"
                                    | "ref"
                                    | "mut"
                                    | "move"
                                    | "unsafe"
                                    | "async"
                            )
                        };
                        let is_call = if let Some(last_ch) = before.chars().next_back() {
                            if matches!(last_ch, ')' | ']') {
                                true
                            } else if last_ch == '!' {
                                let before_bang = before[..before.len() - 1].trim_end();
                                is_ordinary_ident_tail(before_bang)
                            } else if last_ch == '>' {
                                ends_with_turbofish_before_paren(before)
                            } else if is_ident_continue_char(last_ch) {
                                is_ordinary_ident_tail(before)
                            } else {
                                false
                            }
                        } else {
                            false
                        };
                        if is_call {
                            continue;
                        }
                        open_idx
                    };
                    // Find matching `)`
                    let mut pd = 0usize;
                    let mut close_idx = None;
                    for (idx, &b) in bytes.iter().enumerate().skip(open_idx) {
                        if b == b'(' {
                            pd += 1;
                        } else if b == b')' {
                            pd = pd.saturating_sub(1);
                            if pd == 0 {
                                close_idx = Some(idx);
                                break;
                            }
                        }
                    }
                    let Some(cp) = close_idx else {
                        continue;
                    };
                    if cp < cur_end {
                        continue;
                    }
                    // Consume one or more `. <digits>` tuple projections after `)`
                    let mut q = cp + 1;
                    let mut proj_end = None;
                    loop {
                        let mut p = q;
                        while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                            p += 1;
                        }
                        if p < bytes.len() && bytes[p] == b'.' {
                            let mut r = p + 1;
                            while r < bytes.len() && bytes[r].is_ascii_whitespace() {
                                r += 1;
                            }
                            if r < bytes.len() && bytes[r].is_ascii_digit() {
                                while r < bytes.len() && bytes[r].is_ascii_digit() {
                                    r += 1;
                                }
                                proj_end = Some(r);
                                q = r;
                                continue;
                            }
                        }
                        break;
                    }
                    let Some(pe) = proj_end else {
                        continue;
                    };
                    let slice = &code[expr_start..pe];
                    let projs = unwrap_tuple_projection_all(slice, 0);
                    if !projs.is_empty() {
                        let slice_ptr = slice.as_ptr() as usize;
                        let matched = projs.iter().any(|(elem, _)| {
                            unwrap_rhs_wrappers_and_refs_all(elem)
                                .into_iter()
                                .any(|(leaf, _)| {
                                    let leaf_ptr = leaf.as_ptr() as usize;
                                    if leaf_ptr >= slice_ptr
                                        && leaf_ptr + leaf.len() <= slice_ptr + slice.len()
                                    {
                                        let leaf_start = expr_start + (leaf_ptr - slice_ptr);
                                        let leaf_end = leaf_start + leaf.len();
                                        leaf_denotes_clock_match(
                                            code, leaf_start, leaf_end, match_pos, match_end,
                                        )
                                    } else {
                                        false
                                    }
                                })
                        });
                        if matched {
                            proj_ends.push(pe);
                            cur_end = pe;
                        } else {
                            // An enclosing projected tuple discarded our expression; preserve
                            // any inner projection ends already recorded before the discard.
                            break;
                        }
                    }
                }
            }
            b']' => bracket_depth += 1,
            b'[' => bracket_depth = bracket_depth.saturating_sub(1),
            b'}' => brace_depth += 1,
            b'{' => {
                if brace_depth > 0 {
                    brace_depth -= 1;
                } else {
                    unmatched_braces += 1;
                    if unmatched_braces > 8 {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    proj_ends
}

fn unwrap_rhs_wrappers_and_refs_all(s: &str) -> Vec<(&str, usize)> {
    let mut out: Vec<(&str, usize)> = Vec::new();
    let mut stack: Vec<(&str, usize, usize)> = vec![(s, 0, 0)];
    while let Some((cur, ref_depth, depth)) = stack.pop() {
        if depth > 8 || out.len() >= 32 {
            out.push((cur.trim(), ref_depth));
            continue;
        }
        for (unwrapped, d) in unwrap_parens_blocks_and_refs_branches(cur) {
            let rd = ref_depth + d;
            if let Some(inner) = unwrap_single_arg_wrapper_expr(unwrapped) {
                stack.push((inner, rd, depth + 1));
                continue;
            }
            let projs = unwrap_tuple_projection_all(unwrapped, 0);
            if !projs.is_empty() {
                for (elem, proj_ref) in projs {
                    stack.push((elem, rd + proj_ref, depth + 1));
                }
                continue;
            }
            if !out.contains(&(unwrapped, rd)) {
                out.push((unwrapped, rd));
            }
        }
    }
    out
}

fn unwrap_structured_pattern_arms<'a>(
    pat_only: &'a str,
    const_static_only: bool,
) -> Vec<(&'a str, usize, bool, bool)> {
    let mut pending: Vec<(&'a str, usize)> = vec![(pat_only.trim(), 0)];
    let mut out: Vec<(&'a str, usize, bool, bool)> = Vec::new();
    let mut steps = 0usize;
    while let Some((mut p, mut deref_d)) = pending.pop() {
        steps += 1;
        if steps > 128 {
            break;
        }
        let mut split_requeued = false;
        loop {
            let prev = p;
            p = strip_leading_rust_attrs(p.trim());
            let or_arms = split_top_level_or_patterns(p);
            if or_arms.len() > 1 || p.starts_with('|') {
                for arm in or_arms.into_iter().rev() {
                    let a = arm.trim();
                    if !a.is_empty() {
                        pending.push((a, deref_d));
                    }
                }
                split_requeued = true;
                break;
            }
            let (after_amp, d) = strip_leading_amp_mut(p);
            deref_d += d;
            p = after_amp;
            if is_outer_delim_pair(p, b'(', b')') {
                let inner = p[1..p.len() - 1].trim();
                if !has_top_level_comma(inner) {
                    p = inner;
                    continue;
                }
            }
            if let Some(open) = find_matching_call_open_paren(p) {
                let prefix = strip_trailing_turbofish(p[..open].trim());
                let last_raw = prefix.rsplit("::").next().unwrap_or(prefix).trim();
                let last_seg = last_raw.strip_prefix("r#").unwrap_or(last_raw);
                if matches!(last_seg, "Some" | "Ok" | "Err" | "Borrowed" | "Owned") {
                    let raw_inner = p[open + 1..p.len() - 1].trim();
                    let inner = raw_inner.strip_suffix(',').unwrap_or(raw_inner).trim();
                    if !inner.is_empty() && !has_top_level_comma(inner) {
                        p = inner;
                        continue;
                    }
                }
            }
            if let Some((_, rhs_pat)) = split_top_level_at_pattern(p) {
                p = rhs_pat;
                continue;
            }
            if p == prev {
                break;
            }
        }
        if split_requeued {
            continue;
        }
        let is_tuple =
            is_outer_delim_pair(p, b'(', b')') && has_top_level_comma(&p[1..p.len() - 1]);
        let is_array = !const_static_only && is_outer_delim_pair(p, b'[', b']');
        out.push((p, deref_d, is_tuple, is_array));
    }
    out
}

fn parse_rust_usize_literal(s: &str) -> Option<usize> {
    let t = s.trim();
    let without_suffix = t.strip_suffix("usize").unwrap_or(t);
    let cleaned: String = without_suffix.chars().filter(|&c| c != '_').collect();
    if let Some(hex) = cleaned
        .strip_prefix("0x")
        .or_else(|| cleaned.strip_prefix("0X"))
    {
        if hex.is_empty() {
            return None;
        }
        return usize::from_str_radix(hex, 16).ok();
    }
    if let Some(bin) = cleaned
        .strip_prefix("0b")
        .or_else(|| cleaned.strip_prefix("0B"))
    {
        if bin.is_empty() {
            return None;
        }
        return usize::from_str_radix(bin, 2).ok();
    }
    if let Some(oct) = cleaned
        .strip_prefix("0o")
        .or_else(|| cleaned.strip_prefix("0O"))
    {
        if oct.is_empty() {
            return None;
        }
        return usize::from_str_radix(oct, 8).ok();
    }
    if cleaned.is_empty() || !cleaned.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    cleaned.parse::<usize>().ok()
}

fn resolve_array_literal_elements(expr: &str) -> Option<ArrayElems<'_>> {
    let branches = unwrap_parens_blocks_and_refs_branches(expr);
    if branches.len() > 1 {
        let mut variants = Vec::new();
        for (b, _) in branches {
            if let Some(elems) = resolve_array_literal_elements(b) {
                variants.push(elems);
            }
        }
        return match variants.len() {
            0 => None,
            1 => variants.into_iter().next(),
            _ => Some(ArrayElems::AnyOf(variants)),
        };
    }
    let (s, _) = branches.into_iter().next().unwrap_or((expr.trim(), 0));
    if is_outer_delim_pair(s, b'[', b']') {
        let inner = &s[1..s.len() - 1];
        if let Some((elem, _)) = split_top_level_semi(inner) {
            return Some(ArrayElems::Repeat(elem.trim()));
        }
        return Some(ArrayElems::List(split_top_level_commas(inner)));
    }
    if !s.ends_with(']') {
        return None;
    }
    let b = s.as_bytes();
    let mut depth = 0usize;
    let mut open_idx = None;
    for idx in (0..b.len()).rev() {
        if b[idx] == b']' {
            depth += 1;
        } else if b[idx] == b'[' {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                open_idx = Some(idx);
                break;
            }
        }
    }
    let idx_open = open_idx?;
    let idx_inner = s[idx_open + 1..b.len() - 1].trim();
    let base = s[..idx_open].trim_end();
    if base.is_empty() {
        return None;
    }
    let base_elems = resolve_array_literal_elements(base)?;
    if let Some((start_s, rest)) = idx_inner.split_once("..") {
        Some(slice_array_elems(base_elems, start_s, rest))
    } else {
        index_array_elems(base_elems, idx_inner)
    }
}

fn is_raw_ident_prefix(s: &str, pos: usize) -> bool {
    let bytes = s.as_bytes();
    pos >= 2
        && bytes[pos - 2] == b'r'
        && bytes[pos - 1] == b'#'
        && is_ident_boundary_left(s, pos - 2)
}

fn strip_leading_rust_attrs(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        let Some(after_hash) = s.strip_prefix('#') else {
            return s;
        };
        let after_ws = after_hash.trim_start();
        if !after_ws.starts_with('[') {
            return s;
        }
        let b = after_ws.as_bytes();
        let mut depth = 0usize;
        let mut close = None;
        for (idx, &ch) in b.iter().enumerate() {
            if ch == b'[' {
                depth += 1;
            } else if ch == b']' {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    close = Some(idx);
                    break;
                }
            }
        }
        if let Some(c) = close {
            s = &after_ws[c + 1..];
        } else {
            return s;
        }
    }
}

/// Scans a Rust expression inside an `if let` / `while let` / `match` / `for` header
/// (where bare struct literals are disallowed) and returns `(pos, is_header_brace)` for the
/// enclosing header's opening `{` (or `;` / let-chain `&&` / EOF).
/// Skips inner expression blocks such as `{ ... }`, `&{ ... }`, `if cond { ... } else { ... }`,
/// `match x { ... }`, `loop { ... }`, `unsafe { ... }`, `async { ... }`, `const { ... }`.
fn find_header_expr_end(
    code: &str,
    start: usize,
    cond_let: bool,
    stop_at_semi: bool,
) -> (usize, bool) {
    find_header_expr_end_with_pat(code, start, cond_let, stop_at_semi, false)
}

fn find_header_expr_end_with_pat(
    code: &str,
    start: usize,
    cond_let: bool,
    stop_at_semi: bool,
    start_in_pat: bool,
) -> (usize, bool) {
    find_header_expr_end_full(
        code,
        start,
        cond_let,
        cond_let || !stop_at_semi,
        stop_at_semi,
        start_in_pat,
    )
}

fn find_header_expr_end_full(
    code: &str,
    start: usize,
    cond_let: bool,
    stop_at_header_brace: bool,
    stop_at_semi: bool,
    start_in_pat: bool,
) -> (usize, bool) {
    let bytes = code.as_bytes();
    let len = bytes.len();
    let mut cur = start;
    let mut pd = 0usize;
    let mut kd = 0usize;
    let mut bd = 0usize;
    let mut ad = 0usize;
    let mut last_gt_was_generic = false;
    let mut in_as_type = false;
    let mut expect_expr_blocks = 0usize;
    let mut in_pat = start_in_pat;
    while cur < len {
        let b = bytes[cur];
        if pd == 0 && kd == 0 && bd == 0 && ad == 0 && is_ident_start(b) {
            let is_raw = is_raw_ident_prefix(code, cur);
            let left_ok = is_ident_boundary_left(code, cur);
            if let Some((ident, end)) = read_ident(bytes, cur) {
                if !is_raw && left_ok && is_ident_boundary_right(code, end) {
                    if matches!(ident, "if" | "while" | "match" | "for") {
                        let is_hrtb = ident == "for" && {
                            let after = skip_ws(bytes, end);
                            after < len && bytes[after] == b'<'
                        };
                        if !is_hrtb {
                            expect_expr_blocks += 1;
                            if ident == "for" {
                                in_pat = true;
                            }
                        }
                    } else if ident == "let" {
                        in_pat = true;
                        in_as_type = false;
                    } else if ident == "in" {
                        in_pat = false;
                        in_as_type = false;
                    } else if ident == "as" {
                        in_as_type = true;
                    } else if matches!(ident, "else" | "where" | "return" | "break" | "yield") {
                        in_as_type = false;
                    }
                }
                last_gt_was_generic = false;
                cur = end;
                continue;
            }
        }
        if pd == 0 && kd == 0 && bd == 0 && ad == 0 && !b.is_ascii_whitespace() && b != b'{' {
            last_gt_was_generic = false;
        }
        if pd == 0 && kd == 0 && bd == 0 && ad == 0 {
            if b == b'='
                && !(cur + 1 < len && (bytes[cur + 1] == b'=' || bytes[cur + 1] == b'>'))
                && !(cur > 0 && matches!(bytes[cur - 1], b'=' | b'!' | b'<' | b'>'))
            {
                in_pat = false;
                in_as_type = false;
            } else if matches!(b, b';' | b',' | b'{' | b'}' | b'=' | b'|' | b'^' | b'?')
                || (b == b'&' && cur + 1 < len && bytes[cur + 1] == b'&')
            {
                in_as_type = false;
            }
        }
        match b {
            b'(' => pd += 1,
            b')' => pd = pd.saturating_sub(1),
            b'[' => kd += 1,
            b']' => kd = kd.saturating_sub(1),
            b'<' if pd == 0 && kd == 0 && bd == 0 => {
                let before_lt = code[start..cur].trim_end();
                let after_hrtb_for = before_lt.ends_with("for")
                    && is_ident_boundary_left(before_lt, before_lt.len() - 3)
                    && !is_raw_ident_prefix(before_lt, before_lt.len() - 3);
                let as_generic_lt = in_as_type && {
                    let mut p = cur;
                    let mut d = 0usize;
                    let mut balanced = false;
                    while p < len {
                        match bytes[p] {
                            b'<' => d += 1,
                            b'>' => {
                                if !(p > 0 && matches!(bytes[p - 1], b'-' | b'=')) {
                                    d = d.saturating_sub(1);
                                    if d == 0 {
                                        balanced = true;
                                        break;
                                    }
                                }
                            }
                            b'{' | b'}' | b';' => break,
                            b'&' if p + 1 < len && bytes[p + 1] == b'&' => break,
                            b'|' if p + 1 < len && bytes[p + 1] == b'|' => break,
                            _ => {}
                        }
                        p += 1;
                    }
                    balanced
                };
                if ad > 0 || before_lt.ends_with("::") || after_hrtb_for || as_generic_lt {
                    ad += 1;
                }
            }
            b'>' if pd == 0 && kd == 0 && bd == 0 && ad > 0 => {
                // Do not treat `->` inside turbofish function pointer types as closing `>`.
                if cur == 0 || bytes[cur - 1] != b'-' {
                    ad -= 1;
                    if ad == 0 {
                        last_gt_was_generic = true;
                    }
                }
            }
            b'{' if pd == 0 && kd == 0 && bd == 0 && ad == 0 => {
                let prefix = code[start..cur].trim();
                let prefix_starts_inner_block = if prefix.is_empty() {
                    true
                } else {
                    let last = prefix.as_bytes()[prefix.len() - 1];
                    if matches!(
                        last,
                        b'&' | b'*'
                            | b'!'
                            | b'-'
                            | b'+'
                            | b'/'
                            | b'%'
                            | b'^'
                            | b'|'
                            | b'='
                            | b'<'
                            | b','
                            | b';'
                            | b':'
                    ) || (last == b'>' && !last_gt_was_generic)
                    {
                        true
                    } else if is_ident_continue(last) {
                        let mut wstart = prefix.len();
                        while wstart > 0 && is_ident_continue(prefix.as_bytes()[wstart - 1]) {
                            wstart -= 1;
                        }
                        let word = &prefix[wstart..];
                        !is_raw_ident_prefix(prefix, wstart)
                            && is_ident_boundary_left(prefix, wstart)
                            && matches!(
                                word,
                                "if" | "while"
                                    | "match"
                                    | "mut"
                                    | "const"
                                    | "unsafe"
                                    | "async"
                                    | "move"
                                    | "try"
                                    | "loop"
                                    | "else"
                                    | "return"
                                    | "break"
                                    | "yield"
                                    | "in"
                                    | "as"
                                    | "ref"
                            )
                    } else {
                        false
                    }
                };
                let is_inner_block = if in_pat || prefix_starts_inner_block {
                    true
                } else if expect_expr_blocks > 0 {
                    expect_expr_blocks -= 1;
                    true
                } else {
                    false
                };
                if is_inner_block {
                    bd = 1;
                } else if stop_at_header_brace {
                    return (cur, true);
                } else {
                    bd = 1;
                }
            }
            b'{' if pd == 0 && kd == 0 => bd += 1,
            b'}' if pd == 0 && kd == 0 => bd = bd.saturating_sub(1),
            b'&' if cond_let
                && expect_expr_blocks == 0
                && pd == 0
                && bd == 0
                && kd == 0
                && cur + 1 < len
                && bytes[cur + 1] == b'&' =>
            {
                if is_let_chain_and_and(code, start, cur) {
                    return (cur, false);
                }
                cur += 2;
                continue;
            }
            b';' if stop_at_semi && pd == 0 && bd == 0 && kd == 0 => return (cur, false),
            _ => {}
        }
        cur += 1;
    }
    (cur, false)
}

/// Finds the matching closing `}` for an opening `{` at `open_brace`.
fn find_matching_close_brace(bytes: &[u8], open_brace: usize) -> Option<usize> {
    if open_brace >= bytes.len() || bytes[open_brace] != b'{' {
        return None;
    }
    let mut depth = 0usize;
    for (idx, &b) in bytes.iter().enumerate().skip(open_brace) {
        if b == b'{' {
            depth += 1;
        } else if b == b'}' {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(idx);
            }
        }
    }
    None
}

/// Scans a Rust `match` arm body starting immediately after `=>` (`expr_start`) and returns
/// `(expr_end, next_arm_start)`.
///
/// Follows Rust's `MatchArm` grammar:
/// - `ExprWithBlock` (`{ ... }`, `if ... { ... } (else ...)?`, `match ... { ... }`,
///   `while ... { ... }`, `for ... { ... }`, `loop { ... }`, `unsafe/async/const/try { ... }`)
///   uses `find_header_expr_end` to skip inner `{ ... }` blocks in headers and terminates
///   after its closing `}` (plus optional `,`) unless continued by a postfix/binary operator.
/// - `ExprWithoutBlock` (e.g. `Caller {}(...)`, `Sink {}`, `foo(a, b)`) terminates only at a
///   top-level `,` or the enclosing match's closing `}`.
fn find_match_arm_body_end(body: &str, expr_start: usize) -> (usize, usize) {
    let bytes = body.as_bytes();
    let len = bytes.len();
    let mut cur = skip_ws(bytes, expr_start);
    if cur >= len {
        return (len, len);
    }

    // Optional loop/block label `'label:` (including Unicode and raw `'r#ident:` labels).
    let mut scan = cur;
    if bytes[scan] == b'\'' {
        let mut ls = scan + 1;
        if ls + 2 <= len && bytes[ls] == b'r' && bytes[ls + 1] == b'#' {
            ls += 2;
        }
        while ls < len {
            if let Some(ch) = body[ls..].chars().next() {
                if is_rust_ident_char(ch) {
                    ls += ch.len_utf8();
                    continue;
                }
            }
            break;
        }
        let after_lbl = skip_ws(bytes, ls);
        if after_lbl < len && bytes[after_lbl] == b':' {
            scan = skip_ws(bytes, after_lbl + 1);
        }
    }

    // Check if the arm expression begins with an `ExprWithBlock`.
    let mut block_close: Option<usize> = None;
    let mut started_with_if = false;
    if scan < len && bytes[scan] == b'{' {
        block_close = find_matching_close_brace(bytes, scan);
    } else if scan < len && is_ident_start(bytes[scan]) && !is_raw_ident_prefix(body, scan) {
        if let Some((kw, kw_end)) = read_ident(bytes, scan) {
            if is_ident_boundary_right(body, kw_end) {
                if matches!(kw, "if" | "while" | "for" | "match") {
                    let is_hrtb = kw == "for" && {
                        let after = skip_ws(bytes, kw_end);
                        after < len && bytes[after] == b'<'
                    };
                    if !is_hrtb {
                        started_with_if = kw == "if";
                        let (open_pos, found_brace) =
                            find_header_expr_end_with_pat(body, kw_end, false, false, kw == "for");
                        if found_brace {
                            block_close = find_matching_close_brace(bytes, open_pos);
                        }
                    }
                } else if matches!(kw, "unsafe" | "async" | "const" | "try" | "loop") {
                    let mut next = skip_ws(bytes, kw_end);
                    if kw == "async" && next < len && is_ident_start(bytes[next]) {
                        if let Some((w2, w2_end)) = read_ident(bytes, next) {
                            if w2 == "move"
                                && !is_raw_ident_prefix(body, next)
                                && is_ident_boundary_right(body, w2_end)
                            {
                                next = skip_ws(bytes, w2_end);
                            }
                        }
                    }
                    if next < len && bytes[next] == b'{' {
                        block_close = find_matching_close_brace(bytes, next);
                    }
                }
            }
        }
    }

    if let Some(mut close) = block_close {
        // Consume `else if ... { ... }` and `else { ... }` chains for `if` arms.
        if started_with_if {
            loop {
                let nxt = skip_ws(bytes, close + 1);
                if nxt >= len || !is_ident_start(bytes[nxt]) || is_raw_ident_prefix(body, nxt) {
                    break;
                }
                let Some((w, w_end)) = read_ident(bytes, nxt) else {
                    break;
                };
                if w != "else" || !is_ident_boundary_right(body, w_end) {
                    break;
                }
                let after_else = skip_ws(bytes, w_end);
                if after_else < len && bytes[after_else] == b'{' {
                    if let Some(ec) = find_matching_close_brace(bytes, after_else) {
                        close = ec;
                    }
                    break;
                } else if after_else < len
                    && is_ident_start(bytes[after_else])
                    && !is_raw_ident_prefix(body, after_else)
                {
                    if let Some((w2, w2_end)) = read_ident(bytes, after_else) {
                        if w2 == "if" && is_ident_boundary_right(body, w2_end) {
                            let (open_pos, found_brace) =
                                find_header_expr_end(body, w2_end, false, false);
                            if found_brace {
                                if let Some(ec) = find_matching_close_brace(bytes, open_pos) {
                                    close = ec;
                                    continue;
                                }
                            }
                        }
                    }
                    break;
                } else {
                    break;
                }
            }
        }

        let nxt = skip_ws(bytes, close + 1);
        // In Rust's `MatchArm` grammar, only postfix `.` (not `..`/`..=`) and `?` can continue
        // an `ExprWithBlock` arm; tokens like `-`, `..`/`..=`, `&&`, or `<` start the next arm's pattern.
        let continues = nxt < len
            && ((bytes[nxt] == b'.' && bytes.get(nxt + 1) != Some(&b'.')) || bytes[nxt] == b'?');
        if !continues {
            let expr_end = close + 1;
            let next_arm = if nxt < len && bytes[nxt] == b',' {
                nxt + 1
            } else {
                nxt
            };
            return (expr_end, next_arm);
        }
        cur = nxt;
    }

    // Non-block expression (or block expression continued by postfix/binary operator):
    // scan until top-level `,` or unmatched closing `}`.
    let mut pd = 0usize;
    let mut kd = 0usize;
    let mut bd = 0usize;
    while cur < len {
        match bytes[cur] {
            b'(' => pd += 1,
            b')' => pd = pd.saturating_sub(1),
            b'[' => kd += 1,
            b']' => kd = kd.saturating_sub(1),
            b'{' => bd += 1,
            b'}' => {
                if pd == 0 && kd == 0 && bd == 0 {
                    return (cur, cur);
                }
                bd = bd.saturating_sub(1);
            }
            b',' if pd == 0 && kd == 0 && bd == 0 => {
                return (cur, cur + 1);
            }
            _ => {}
        }
        cur += 1;
    }
    (len, len)
}

fn split_top_level_or_patterns(s: &str) -> Vec<&str> {
    let bytes = s.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut pd = 0usize;
    let mut bd = 0usize;
    let mut kd = 0usize;
    for (idx, &b) in bytes.iter().enumerate() {
        match b {
            b'(' => pd += 1,
            b')' => pd = pd.saturating_sub(1),
            b'{' => bd += 1,
            b'}' => bd = bd.saturating_sub(1),
            b'[' => kd += 1,
            b']' => kd = kd.saturating_sub(1),
            b'|' if pd == 0 && bd == 0 && kd == 0 => {
                let seg = s[start..idx].trim();
                if !seg.is_empty() {
                    parts.push(seg);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    let tail = s[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

fn split_top_level_at_pattern(s: &str) -> Option<(&str, &str)> {
    let mut pd = 0usize;
    let mut bd = 0usize;
    let mut kd = 0usize;
    for (idx, &b) in s.as_bytes().iter().enumerate() {
        match b {
            b'(' => pd += 1,
            b')' => pd = pd.saturating_sub(1),
            b'{' => bd += 1,
            b'}' => bd = bd.saturating_sub(1),
            b'[' => kd += 1,
            b']' => kd = kd.saturating_sub(1),
            b'@' if pd == 0 && bd == 0 && kd == 0 => {
                return Some((s[..idx].trim(), s[idx + 1..].trim()));
            }
            _ => {}
        }
    }
    None
}

fn extract_pat_idents(pat: &str) -> Vec<(&str, bool, usize)> {
    let s0 = strip_leading_rust_attrs(pat.trim());
    let or_parts = split_top_level_or_patterns(s0);
    if or_parts.len() > 1 || (or_parts.len() == 1 && s0.starts_with('|')) {
        let mut out = Vec::new();
        for part in or_parts {
            out.extend(extract_pat_idents(part));
        }
        return out;
    }
    let mut s = s0;
    let mut is_ref = false;
    let mut pat_deref = 0usize;
    loop {
        let prev = s;
        s = strip_leading_rust_attrs(s.trim());
        if is_outer_delim_pair(s, b'(', b')') {
            let inner = s[1..s.len() - 1].trim();
            if !has_top_level_comma(inner) {
                s = inner;
                continue;
            }
        }
        if let Some(rest) = s.strip_prefix('&') {
            pat_deref += 1;
            s = rest.trim_start();
            if let Some(after_mut) = s.strip_prefix("mut") {
                if after_mut
                    .chars()
                    .next()
                    .is_none_or(|c| !is_ident_continue_char(c))
                {
                    s = after_mut.trim_start();
                }
            }
            continue;
        }
        if let Some(rest) = s.strip_prefix("ref") {
            if rest.starts_with(char::is_whitespace) {
                is_ref = true;
                s = rest.trim_start();
                continue;
            }
        }
        if let Some(rest) = s.strip_prefix("mut") {
            if rest.starts_with(char::is_whitespace) {
                s = rest.trim_start();
                continue;
            }
        }
        if s == prev {
            break;
        }
    }
    // Re-check OR-patterns after unwrapping outer parens / `&` / `ref` / `mut`
    // (e.g. `(Some(c1) | Err(c1))` or `&(Some(c2) | Ok(c2))`).
    let inner_or = split_top_level_or_patterns(s);
    if inner_or.len() > 1 || (inner_or.len() == 1 && s.starts_with('|')) {
        let mut out = Vec::new();
        for part in inner_or {
            for (inner_ident, inner_ref, inner_deref) in extract_pat_idents(part) {
                out.push((inner_ident, is_ref || inner_ref, pat_deref + inner_deref));
            }
        }
        return out;
    }
    // Handle `@`-binding patterns (e.g., `c @ _`, `ref c @ Some(_)`, `_unused @ Some(c)`).
    if let Some((lhs, rhs)) = split_top_level_at_pattern(s) {
        let mut out = Vec::new();
        let lhs_clean = lhs.strip_prefix("r#").unwrap_or(lhs);
        if !lhs_clean.is_empty() && lhs_clean != "_" && is_ident_str(lhs_clean) {
            out.push((lhs_clean, is_ref, pat_deref));
        }
        for (inner_ident, inner_ref, inner_deref) in extract_pat_idents(rhs) {
            out.push((inner_ident, is_ref || inner_ref, pat_deref + inner_deref));
        }
        return out;
    }
    // Unwrap single-argument enum/tuple-struct patterns like `Some(c)`, `Ok(c)`, `Err(c)`,
    // `Option::Some(ref c,)`, `Result::<RealClock, ()>::Ok(c)`, etc.
    if let Some(open_p) = find_matching_call_open_paren(s) {
        let prefix = strip_trailing_turbofish(s[..open_p].trim());
        let last_raw = prefix.rsplit("::").next().unwrap_or(prefix).trim();
        let last_seg = last_raw.strip_prefix("r#").unwrap_or(last_raw);
        if matches!(last_seg, "Some" | "Ok" | "Err" | "Borrowed" | "Owned") {
            let raw_inner = s[open_p + 1..s.len() - 1].trim();
            let inner = raw_inner.strip_suffix(',').unwrap_or(raw_inner).trim();
            if !inner.is_empty() && !has_top_level_comma(inner) {
                let inner_idents = extract_pat_idents(inner);
                if !inner_idents.is_empty() {
                    return inner_idents
                        .into_iter()
                        .map(|(id, ir, ideref)| (id, is_ref || ir, pat_deref + ideref))
                        .collect();
                }
            }
        }
    }
    let s = s.strip_prefix("r#").unwrap_or(s);
    if !s.is_empty() && s != "_" && is_ident_str(s) {
        vec![(s, is_ref, pat_deref)]
    } else {
        Vec::new()
    }
}

fn record_real_clock_binding(
    name: &str,
    eff_ref_depth: usize,
    vars: &mut std::collections::BTreeSet<String>,
    ref_depths: &mut std::collections::BTreeMap<String, usize>,
) {
    vars.insert(name.to_string());
    if eff_ref_depth > 0 {
        ref_depths
            .entry(name.to_string())
            .and_modify(|d| *d = (*d).max(eff_ref_depth))
            .or_insert(eff_ref_depth);
    }
}

fn calc_eff_ref_depth(source_ref_depth: usize, pat_is_ref: bool, pat_deref: usize) -> usize {
    if pat_is_ref {
        source_ref_depth.saturating_sub(pat_deref) + 1
    } else {
        source_ref_depth.saturating_sub(pat_deref)
    }
}

/// Strips a `match` arm guard (`if <cond>`) separated by any ASCII whitespace outside delimiters.
fn strip_match_arm_guard(pat_raw: &str) -> &str {
    let bytes = pat_raw.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut pd = 0usize;
    let mut bd = 0usize;
    let mut kd = 0usize;
    while i < len {
        match bytes[i] {
            b'(' => pd += 1,
            b')' => pd = pd.saturating_sub(1),
            b'{' => bd += 1,
            b'}' => bd = bd.saturating_sub(1),
            b'[' => kd += 1,
            b']' => kd = kd.saturating_sub(1),
            b'i' if pd == 0 && bd == 0 && kd == 0 && i + 1 < len && bytes[i + 1] == b'f' => {
                let is_raw_ident = i >= 2 && bytes[i - 2] == b'r' && bytes[i - 1] == b'#';
                let left_ok = i > 0
                    && !is_raw_ident
                    && pat_raw.is_char_boundary(i)
                    && is_ident_boundary_left(pat_raw, i);
                let right_ok = i + 2 < len && is_ident_boundary_right(pat_raw, i + 2);
                if left_ok && right_ok {
                    return pat_raw[..i].trim();
                }
            }
            _ => {}
        }
        i += 1;
    }
    pat_raw.trim()
}

fn resolve_indexed_array_elem_clock(
    elems: &ArrayElems<'_>,
    idx_inner: &str,
    real_clock_names: &std::collections::BTreeSet<String>,
    vars: &std::collections::BTreeSet<String>,
    ref_depths: &std::collections::BTreeMap<String, usize>,
) -> Option<usize> {
    match elems {
        ArrayElems::Repeat(elem_val) => {
            rhs_resolves_to_real_clock(elem_val, real_clock_names, vars, ref_depths)
        }
        ArrayElems::List(list) => {
            if !idx_inner.contains("..") {
                if let Some(n) = parse_rust_usize_literal(idx_inner) {
                    return list.get(n).and_then(|elem_val| {
                        rhs_resolves_to_real_clock(elem_val, real_clock_names, vars, ref_depths)
                    });
                }
            }
            for elem_val in list {
                if let Some(d) =
                    rhs_resolves_to_real_clock(elem_val, real_clock_names, vars, ref_depths)
                {
                    return Some(d);
                }
            }
            None
        }
        ArrayElems::AnyOf(variants) => {
            for variant in variants {
                if let Some(d) = resolve_indexed_array_elem_clock(
                    variant,
                    idx_inner,
                    real_clock_names,
                    vars,
                    ref_depths,
                ) {
                    return Some(d);
                }
            }
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn bind_array_elems_to_pat_recursive(
    elems: &ArrayElems<'_>,
    pat_parts: &[&str],
    inherited_ref_depth: usize,
    const_static_only: bool,
    depth: usize,
    real_clock_names: &std::collections::BTreeSet<String>,
    vars: &mut std::collections::BTreeSet<String>,
    ref_depths: &mut std::collections::BTreeMap<String, usize>,
) {
    match elems {
        ArrayElems::Repeat(repeat_elem) => {
            for pat_elem in pat_parts {
                if is_rest_pattern(pat_elem) {
                    continue;
                }
                bind_pattern_from_value(
                    pat_elem,
                    repeat_elem,
                    inherited_ref_depth,
                    const_static_only,
                    depth,
                    real_clock_names,
                    vars,
                    ref_depths,
                );
            }
        }
        ArrayElems::List(rhs_parts) => {
            for (pat_elem, rhs_elem) in pair_pat_and_rhs_with_rest(pat_parts, rhs_parts) {
                bind_pattern_from_value(
                    pat_elem,
                    rhs_elem,
                    inherited_ref_depth,
                    const_static_only,
                    depth,
                    real_clock_names,
                    vars,
                    ref_depths,
                );
            }
        }
        ArrayElems::AnyOf(alts) => {
            for alt in alts {
                bind_array_elems_to_pat_recursive(
                    alt,
                    pat_parts,
                    inherited_ref_depth,
                    const_static_only,
                    depth,
                    real_clock_names,
                    vars,
                    ref_depths,
                );
            }
        }
    }
}

fn bind_for_iter_expr(
    pat_str: &str,
    iter_raw: &str,
    outer_ref_depth: usize,
    real_clock_names: &std::collections::BTreeSet<String>,
    vars: &mut std::collections::BTreeSet<String>,
    ref_depths: &mut std::collections::BTreeMap<String, usize>,
    depth: usize,
) {
    if depth > 8 {
        return;
    }
    let mut iter_base = iter_raw.trim();
    for suffix in [".into_iter()", ".iter()", ".iter_mut()"] {
        if let Some(s) = iter_base.strip_suffix(suffix) {
            iter_base = s.trim_end();
            break;
        }
    }
    let iter_branches = unwrap_rhs_wrappers_and_refs_all(iter_base);
    if iter_branches.len() > 1 {
        for (branch_val, branch_ref_depth) in iter_branches {
            bind_for_iter_expr(
                pat_str,
                branch_val,
                outer_ref_depth + branch_ref_depth,
                real_clock_names,
                vars,
                ref_depths,
                depth + 1,
            );
        }
        return;
    }
    let (iter_val, iter_ref_depth) = iter_branches.into_iter().next().unwrap_or((iter_base, 0));
    let total_ref_depth = outer_ref_depth + iter_ref_depth;
    if let Some(elems) = resolve_array_literal_elements(iter_val) {
        bind_for_array_elems(
            pat_str,
            &elems,
            total_ref_depth,
            real_clock_names,
            vars,
            ref_depths,
        );
        return;
    }
    if iter_val.starts_with("if") && iter_val.len() > 2 && is_ident_boundary_right(iter_val, 2) {
        let mut cursor = 0usize;
        let ib = iter_val.as_bytes();
        let mut matched_branch = false;
        while cursor < ib.len() {
            while cursor < ib.len() && ib[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            let open_opt = if iter_val[cursor..].starts_with("if")
                && is_ident_boundary_right(iter_val, cursor + 2)
            {
                let (end_pos, found) = find_header_expr_end(iter_val, cursor + 2, false, false);
                found.then_some(end_pos)
            } else if iter_val[cursor..].starts_with("else")
                && is_ident_boundary_right(iter_val, cursor + 4)
            {
                cursor += 4;
                while cursor < ib.len() && ib[cursor].is_ascii_whitespace() {
                    cursor += 1;
                }
                if iter_val[cursor..].starts_with("if")
                    && is_ident_boundary_right(iter_val, cursor + 2)
                {
                    let (end_pos, found) = find_header_expr_end(iter_val, cursor + 2, false, false);
                    found.then_some(end_pos)
                } else if cursor < ib.len() && ib[cursor] == b'{' {
                    Some(cursor)
                } else {
                    None
                }
            } else {
                None
            };
            let Some(open) = open_opt else {
                break;
            };
            let mut bdepth = 0usize;
            let mut close = None;
            for (idx, &b) in ib.iter().enumerate().skip(open) {
                if b == b'{' {
                    bdepth += 1;
                } else if b == b'}' {
                    bdepth = bdepth.saturating_sub(1);
                    if bdepth == 0 {
                        close = Some(idx);
                        break;
                    }
                }
            }
            let Some(c) = close else {
                break;
            };
            matched_branch = true;
            let branch = &iter_val[open..=c];
            bind_for_iter_expr(
                pat_str,
                branch,
                total_ref_depth,
                real_clock_names,
                vars,
                ref_depths,
                depth + 1,
            );
            cursor = c + 1;
        }
        if matched_branch {
            return;
        }
    }
    if iter_val.starts_with("match") && iter_val.len() > 5 && is_ident_boundary_right(iter_val, 5) {
        let (open_pos, found) = find_header_expr_end(iter_val, 5, false, false);
        if found {
            let ib = iter_val.as_bytes();
            let mut bdepth = 0usize;
            let mut close_pos = None;
            for (idx, &b) in ib.iter().enumerate().skip(open_pos) {
                if b == b'{' {
                    bdepth += 1;
                } else if b == b'}' {
                    bdepth = bdepth.saturating_sub(1);
                    if bdepth == 0 {
                        close_pos = Some(idx);
                        break;
                    }
                }
            }
            if let Some(cp) = close_pos {
                let body = &iter_val[open_pos + 1..cp];
                let bb = body.as_bytes();
                let mut cur = 0usize;
                let mut matched_arm = false;
                while cur < bb.len() {
                    // Find top-level `=>` separating pattern from arm body.
                    let mut pd = 0usize;
                    let mut kd = 0usize;
                    let mut bd = 0usize;
                    let mut arrow = None;
                    while cur < bb.len() {
                        match bb[cur] {
                            b'(' => pd += 1,
                            b')' => pd = pd.saturating_sub(1),
                            b'[' => kd += 1,
                            b']' => kd = kd.saturating_sub(1),
                            b'{' => bd += 1,
                            b'}' => bd = bd.saturating_sub(1),
                            b'=' if pd == 0
                                && kd == 0
                                && bd == 0
                                && cur + 1 < bb.len()
                                && bb[cur + 1] == b'>' =>
                            {
                                arrow = Some(cur);
                                break;
                            }
                            _ => {}
                        }
                        cur += 1;
                    }
                    let Some(ar) = arrow else {
                        break;
                    };
                    let expr_start = ar + 2;
                    let (expr_end, next_arm) = find_match_arm_body_end(body, expr_start);
                    cur = next_arm;
                    let arm_expr = body[expr_start..expr_end].trim();
                    if !arm_expr.is_empty() {
                        matched_arm = true;
                        bind_for_iter_expr(
                            pat_str,
                            arm_expr,
                            total_ref_depth,
                            real_clock_names,
                            vars,
                            ref_depths,
                            depth + 1,
                        );
                    }
                }
                if matched_arm {
                    return;
                }
            }
        }
    }
    bind_pattern_from_value(
        pat_str,
        iter_base,
        outer_ref_depth,
        false,
        depth,
        real_clock_names,
        vars,
        ref_depths,
    );
}

fn bind_for_array_elems(
    pat_str: &str,
    elems: &ArrayElems<'_>,
    iter_ref_depth: usize,
    real_clock_names: &std::collections::BTreeSet<String>,
    vars: &mut std::collections::BTreeSet<String>,
    ref_depths: &mut std::collections::BTreeMap<String, usize>,
) {
    match elems {
        ArrayElems::Repeat(elem) => {
            bind_pattern_from_value(
                pat_str,
                elem,
                iter_ref_depth,
                false,
                0,
                real_clock_names,
                vars,
                ref_depths,
            );
        }
        ArrayElems::List(list) => {
            for elem in list {
                bind_pattern_from_value(
                    pat_str,
                    elem,
                    iter_ref_depth,
                    false,
                    0,
                    real_clock_names,
                    vars,
                    ref_depths,
                );
            }
        }
        ArrayElems::AnyOf(alts) => {
            for alt in alts {
                bind_for_array_elems(
                    pat_str,
                    alt,
                    iter_ref_depth,
                    real_clock_names,
                    vars,
                    ref_depths,
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn bind_pattern_from_value(
    pat: &str,
    rhs: &str,
    inherited_ref_depth: usize,
    const_static_only: bool,
    depth: usize,
    real_clock_names: &std::collections::BTreeSet<String>,
    vars: &mut std::collections::BTreeSet<String>,
    ref_depths: &mut std::collections::BTreeMap<String, usize>,
) {
    if depth > 16 {
        return;
    }
    if let Some(rhs_elem_ref_depth) =
        rhs_resolves_to_real_clock(rhs, real_clock_names, vars, ref_depths)
    {
        for (vname, pat_is_ref, pat_deref) in extract_pat_idents(pat) {
            let eff = calc_eff_ref_depth(
                rhs_elem_ref_depth + inherited_ref_depth,
                pat_is_ref,
                pat_deref,
            );
            record_real_clock_binding(vname, eff, vars, ref_depths);
        }
    }
    let rhs_branches = unwrap_rhs_wrappers_and_refs_all(rhs);
    if rhs_branches.len() > 1 {
        for (branch_val, branch_ref_depth) in rhs_branches {
            bind_pattern_from_value(
                pat,
                branch_val,
                inherited_ref_depth + branch_ref_depth,
                const_static_only,
                depth + 1,
                real_clock_names,
                vars,
                ref_depths,
            );
        }
        return;
    }
    let (rhs_val, rhs_ref_depth) = rhs_branches.into_iter().next().unwrap_or((rhs.trim(), 0));
    let rhs_is_tuple = is_outer_delim_pair(rhs_val, b'(', b')')
        && has_top_level_comma(&rhs_val[1..rhs_val.len() - 1]);
    let rhs_array_elems = resolve_array_literal_elements(rhs_val);
    if !rhs_is_tuple && rhs_array_elems.is_none() {
        return;
    }
    for (arm_pat, arm_deref, is_tuple, is_array) in
        unwrap_structured_pattern_arms(pat, const_static_only)
    {
        let next_inherited = (inherited_ref_depth + rhs_ref_depth).saturating_sub(arm_deref);
        if is_tuple && rhs_is_tuple {
            let pat_parts = split_top_level_commas(&arm_pat[1..arm_pat.len() - 1]);
            let rhs_parts = split_top_level_commas(&rhs_val[1..rhs_val.len() - 1]);
            for (pat_elem, rhs_elem) in pair_pat_and_rhs_with_rest(&pat_parts, &rhs_parts) {
                bind_pattern_from_value(
                    pat_elem,
                    rhs_elem,
                    next_inherited,
                    const_static_only,
                    depth + 1,
                    real_clock_names,
                    vars,
                    ref_depths,
                );
            }
        } else if is_array {
            if let Some(elems) = rhs_array_elems.as_ref() {
                let pat_parts = split_top_level_commas(&arm_pat[1..arm_pat.len() - 1]);
                bind_array_elems_to_pat_recursive(
                    elems,
                    &pat_parts,
                    next_inherited,
                    const_static_only,
                    depth + 1,
                    real_clock_names,
                    vars,
                    ref_depths,
                );
            }
        }
    }
}

fn rhs_resolves_to_real_clock(
    rhs_raw: &str,
    real_clock_names: &std::collections::BTreeSet<String>,
    vars: &std::collections::BTreeSet<String>,
    ref_depths: &std::collections::BTreeMap<String, usize>,
) -> Option<usize> {
    let mut rhs = rhs_raw.trim();
    let mut ref_depth: isize = 0;
    loop {
        let prev = rhs;
        rhs = rhs.trim();
        // Strip outer parentheses
        if rhs.starts_with('(') && rhs.ends_with(')') && rhs.len() >= 2 {
            let mut depth = 0usize;
            let mut matches_end = true;
            for (idx, b) in rhs.bytes().enumerate() {
                if b == b'(' {
                    depth += 1;
                } else if b == b')' {
                    depth = depth.saturating_sub(1);
                    if depth == 0 && idx + 1 < rhs.len() {
                        matches_end = false;
                        break;
                    }
                }
            }
            if matches_end {
                rhs = &rhs[1..rhs.len() - 1];
                continue;
            }
        }
        // Strip trailing `.await` or `?` so `async [move] { RealClock }.await` and
        // `try { RealClock }?` unwrap cleanly (R2-56-P2-2).
        if let Some(stripped) = strip_trailing_await_or_try(rhs) {
            if !stripped.is_empty() {
                rhs = stripped;
                continue;
            }
        }
        // Strip leading block modifiers (`const { ... }`, `unsafe { ... }`, `async [move] { ... }`,
        // `try { ... }`, `loop { ... }`, `'label: { ... }`, and `'label: loop { ... }`).
        if let Some((opt_label, is_loop, blk)) = strip_leading_block_modifier(rhs) {
            if opt_label.is_some() || is_loop {
                let inner = blk[1..blk.len() - 1].trim();
                let mut break_exprs = extract_block_break_exprs(inner, opt_label, 0);
                if is_loop && opt_label.is_some() {
                    for e in extract_block_break_exprs(inner, None, 0) {
                        if !break_exprs.contains(&e) {
                            break_exprs.push(e);
                        }
                    }
                }
                for break_expr in break_exprs {
                    if let Some(d) =
                        rhs_resolves_to_real_clock(break_expr, real_clock_names, vars, ref_depths)
                    {
                        return Some((d as isize + ref_depth).max(0) as usize);
                    }
                }
                if is_loop {
                    return None;
                }
            }
            rhs = blk;
            continue;
        }
        // Strip outer block expression `{ ...; tail }`
        if rhs.starts_with('{') && rhs.ends_with('}') && rhs.len() >= 2 {
            let mut depth = 0usize;
            let mut matches_end = true;
            for (idx, b) in rhs.bytes().enumerate() {
                if b == b'{' {
                    depth += 1;
                } else if b == b'}' {
                    depth = depth.saturating_sub(1);
                    if depth == 0 && idx + 1 < rhs.len() {
                        matches_end = false;
                        break;
                    }
                }
            }
            if matches_end {
                let inner = rhs[1..rhs.len() - 1].trim();
                let tail = extract_block_tail_expr(inner);
                if !tail.is_empty() {
                    rhs = tail;
                    continue;
                }
            }
        }
        // Unwrap 1-arg wrapper constructors like `Some(RealClock)`, `Ok(RealClock)`, `Err(RealClock)`,
        // `Box::<T>::new(...)`, `<Box<RealClock>>::new(...)`, and trailing-comma forms.
        if let Some(inner) = unwrap_single_arg_wrapper_expr(rhs) {
            rhs = inner;
            continue;
        }
        if let Some(rest) = rhs.strip_prefix('&') {
            ref_depth += 1;
            rhs = rest.trim_start();
            if let Some(mut_rest) = rhs.strip_prefix("mut") {
                if is_ident_boundary_right(rhs, 3) {
                    rhs = mut_rest.trim_start();
                }
            }
            continue;
        }
        if let Some(rest) = rhs.strip_prefix('*') {
            ref_depth -= 1;
            rhs = rest.trim_start();
            continue;
        }
        // Strip trailing `.clone()`
        let trimmed_end = rhs.trim_end();
        if let Some(before_paren) = trimmed_end.strip_suffix(")") {
            let bp = before_paren.trim_end();
            if let Some(before_open) = bp.strip_suffix("(") {
                let bo = before_open.trim_end();
                if let Some(before_clone) = bo.strip_suffix("clone") {
                    let bc = before_clone.trim_end();
                    if let Some(before_dot) = bc.strip_suffix('.') {
                        rhs = before_dot.trim_end();
                        continue;
                    }
                }
            }
        }
        // Strip trailing top-level `as <Type>` cast (e.g. `&RealClock as &dyn Clock`).
        // For `if ... { ... }` and `match ... { ... }` expressions, skip past the final closing `}`
        // so `as` casts inside the condition/scrutinee never truncate the header.
        {
            let rb = rhs.as_bytes();
            let as_scan_start =
                if rhs.starts_with("match") && rhs.len() > 5 && is_ident_boundary_right(rhs, 5) {
                    let (ob, found) = find_header_expr_end(rhs, 5, false, false);
                    if found {
                        find_matching_close_brace(rb, ob)
                            .map(|c| c + 1)
                            .unwrap_or(rb.len())
                    } else {
                        rb.len()
                    }
                } else if rhs.starts_with("if") && rhs.len() > 2 && is_ident_boundary_right(rhs, 2)
                {
                    let mut cursor = 2usize;
                    let mut end_pos = rb.len();
                    loop {
                        let (ob, found) = find_header_expr_end(rhs, cursor, false, false);
                        if !found {
                            break;
                        }
                        let Some(c) = find_matching_close_brace(rb, ob) else {
                            break;
                        };
                        end_pos = c + 1;
                        let after_br = skip_ws(rb, c + 1);
                        if after_br >= rb.len()
                            || !is_ident_start(rb[after_br])
                            || is_raw_ident_prefix(rhs, after_br)
                        {
                            break;
                        }
                        let Some((w, w_end)) = read_ident(rb, after_br) else {
                            break;
                        };
                        if w != "else" || !is_ident_boundary_right(rhs, w_end) {
                            break;
                        }
                        let after_else = skip_ws(rb, w_end);
                        if after_else < rb.len() && rb[after_else] == b'{' {
                            if let Some(ec) = find_matching_close_brace(rb, after_else) {
                                end_pos = ec + 1;
                            }
                            break;
                        } else if after_else < rb.len()
                            && is_ident_start(rb[after_else])
                            && !is_raw_ident_prefix(rhs, after_else)
                        {
                            if let Some((w2, w2_end)) = read_ident(rb, after_else) {
                                if w2 == "if" && is_ident_boundary_right(rhs, w2_end) {
                                    cursor = w2_end;
                                    continue;
                                }
                            }
                            break;
                        } else {
                            break;
                        }
                    }
                    end_pos
                } else {
                    0usize
                };
            let mut d_paren = 0usize;
            let mut d_brace = 0usize;
            let mut d_bracket = 0usize;
            let mut d_angle = 0usize;
            let mut top_as_pos = None;
            let mut idx = as_scan_start;
            while idx < rb.len() {
                if rb[idx] == b'-' && idx + 1 < rb.len() && rb[idx + 1] == b'>' {
                    idx += 2;
                    continue;
                }
                match rb[idx] {
                    b'(' => d_paren += 1,
                    b')' => d_paren = d_paren.saturating_sub(1),
                    b'{' => d_brace += 1,
                    b'}' => d_brace = d_brace.saturating_sub(1),
                    b'[' => d_bracket += 1,
                    b']' => d_bracket = d_bracket.saturating_sub(1),
                    b'<' if d_paren == 0 && d_brace == 0 && d_bracket == 0 => d_angle += 1,
                    b'>' if d_paren == 0 && d_brace == 0 && d_bracket == 0 => {
                        d_angle = d_angle.saturating_sub(1);
                    }
                    b'a' if d_paren == 0
                        && d_brace == 0
                        && d_bracket == 0
                        && d_angle == 0
                        && idx + 2 <= rb.len()
                        && rb[idx + 1] == b's'
                        && idx > 0
                        && !(idx >= 2 && &rb[idx - 2..idx] == b"r#")
                        && is_ident_boundary_left(rhs, idx)
                        && is_ident_boundary_right(rhs, idx + 2) =>
                    {
                        top_as_pos = Some(idx);
                    }
                    _ => {}
                }
                idx += 1;
            }
            if let Some(as_pos) = top_as_pos {
                let before_as = rhs[..as_pos].trim_end();
                if !before_as.is_empty() {
                    rhs = before_as;
                    continue;
                }
            }
        }
        // Unwrap single or chained tuple field projections `(e0, e1).0` / `((e0, e1), e2).0.0`.
        let tuple_projs = unwrap_tuple_projection_all(rhs, 0);
        if tuple_projs.len() == 1 {
            let (elem, base_ref_depth) = tuple_projs[0];
            ref_depth += base_ref_depth as isize;
            rhs = elem;
            continue;
        } else if !tuple_projs.is_empty() {
            for (elem, base_ref_depth) in tuple_projs {
                if let Some(d) =
                    rhs_resolves_to_real_clock(elem, real_clock_names, vars, ref_depths)
                {
                    return Some((ref_depth + base_ref_depth as isize + d as isize).max(0) as usize);
                }
            }
            return None;
        }
        // Unwrap array indexing `[e1, ...][idx]` -> check elements of array literal.
        if rhs.ends_with(']') {
            let rb = rhs.as_bytes();
            let mut depth = 0usize;
            let mut open_idx = None;
            for idx in (0..rb.len()).rev() {
                if rb[idx] == b']' {
                    depth += 1;
                } else if rb[idx] == b'[' {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        open_idx = Some(idx);
                        break;
                    }
                }
            }
            if let Some(idx_open) = open_idx {
                let base = rhs[..idx_open].trim_end();
                let idx_inner = rhs[idx_open + 1..rhs.len() - 1].trim();
                if let Some(elems) = resolve_array_literal_elements(base) {
                    if let Some(elem_ref_depth) = resolve_indexed_array_elem_clock(
                        &elems,
                        idx_inner,
                        real_clock_names,
                        vars,
                        ref_depths,
                    ) {
                        return Some((ref_depth + elem_ref_depth as isize).max(0) as usize);
                    }
                }
            }
        }
        if rhs == prev {
            break;
        }
    }

    // Handle `if ... { ... } else if ... { ... } else { ... }` branch expressions,
    // skipping condition expressions via `find_header_expr_end` so `{ RealClock }` in a condition
    // does not trigger a false positive.
    if rhs.starts_with("if") && rhs.len() > 2 && is_ident_boundary_right(rhs, 2) {
        let rb = rhs.as_bytes();
        let mut cursor = 2usize;
        let mut branches: Vec<&str> = Vec::new();
        let mut last_close_end: Option<usize> = None;
        loop {
            let (open, found_brace) = find_header_expr_end(rhs, cursor, false, false);
            if !found_brace {
                break;
            }
            let Some(c) = find_matching_close_brace(rb, open) else {
                break;
            };
            branches.push(&rhs[open..=c]);
            last_close_end = Some(c + 1);
            let after_branch = skip_ws(rb, c + 1);
            if after_branch >= rb.len()
                || !is_ident_start(rb[after_branch])
                || is_raw_ident_prefix(rhs, after_branch)
            {
                break;
            }
            let Some((w, w_end)) = read_ident(rb, after_branch) else {
                break;
            };
            if w != "else" || !is_ident_boundary_right(rhs, w_end) {
                break;
            }
            let after_else = skip_ws(rb, w_end);
            if after_else < rb.len() && rb[after_else] == b'{' {
                if let Some(ec) = find_matching_close_brace(rb, after_else) {
                    branches.push(&rhs[after_else..=ec]);
                    last_close_end = Some(ec + 1);
                }
                break;
            } else if after_else < rb.len()
                && is_ident_start(rb[after_else])
                && !is_raw_ident_prefix(rhs, after_else)
            {
                if let Some((w2, w2_end)) = read_ident(rb, after_else) {
                    if w2 == "if" && is_ident_boundary_right(rhs, w2_end) {
                        cursor = w2_end;
                        continue;
                    }
                }
                break;
            } else {
                break;
            }
        }
        if !branches.is_empty() && last_close_end.is_some_and(|end| skip_ws(rb, end) == rb.len()) {
            for branch in branches {
                if let Some(br_ref_depth) =
                    rhs_resolves_to_real_clock(branch, real_clock_names, vars, ref_depths)
                {
                    return Some((ref_depth + br_ref_depth as isize).max(0) as usize);
                }
            }
        }
    }

    // Handle `match <scrutinee> { pat => expr, ... }` RHS expressions.
    if rhs.starts_with("match")
        && rhs.len() > 5
        && is_ident_boundary_right(rhs, 5)
        && rhs.ends_with('}')
    {
        let rb = rhs.as_bytes();
        let (end_pos, found_brace) = find_header_expr_end(rhs, 5, false, false);
        let open_brace = found_brace
            .then_some(end_pos)
            .filter(|&ob| find_matching_close_brace(rb, ob) == Some(rb.len() - 1));
        if let Some(ob) = open_brace {
            if ob + 1 < rhs.len() {
                let body = &rhs[ob + 1..rhs.len() - 1];
                let bb = body.as_bytes();
                let mut bi = 0usize;
                let mut apd = 0usize;
                let mut abd = 0usize;
                let mut akd = 0usize;
                while bi < bb.len() {
                    let b = bb[bi];
                    if apd == 0
                        && abd == 0
                        && akd == 0
                        && b == b'='
                        && bi + 1 < bb.len()
                        && bb[bi + 1] == b'>'
                    {
                        let expr_start = bi + 2;
                        let (expr_end, next_arm) = find_match_arm_body_end(body, expr_start);
                        let arm_expr = body[expr_start..expr_end].trim();
                        if let Some(arm_ref) =
                            rhs_resolves_to_real_clock(arm_expr, real_clock_names, vars, ref_depths)
                        {
                            return Some((ref_depth + arm_ref as isize).max(0) as usize);
                        }
                        bi = next_arm;
                        continue;
                    }
                    match b {
                        b'(' => apd += 1,
                        b')' => apd = apd.saturating_sub(1),
                        b'[' => akd += 1,
                        b']' => akd = akd.saturating_sub(1),
                        b'{' => abd += 1,
                        b'}' => abd = abd.saturating_sub(1),
                        _ => {}
                    }
                    bi += 1;
                }
            }
        }
    }

    // Compact whitespace for unit-struct literals (`RealClock {}`) and `RealClock::default()`.
    let compact_raw: String = rhs.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    let rhs_target = if let Some(stripped) = compact_raw.strip_suffix("{}") {
        stripped.to_string()
    } else if let Some(stripped) = compact_raw
        .strip_suffix("::default()")
        .or_else(|| compact_raw.strip_suffix("::r#default()"))
    {
        if stripped.starts_with('<') && stripped.ends_with('>') {
            let orig_before_def = rhs
                .rsplit_once("::")
                .map(|(l, _)| l)
                .unwrap_or(rhs)
                .trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .trim();
            let self_ty = split_qualified_self_type(orig_before_def);
            let (clean_self_ty, _) = strip_type_wrappers(self_ty);
            clean_self_ty
        } else {
            stripped.to_string()
        }
    } else {
        compact_raw
    };
    let compact_clean = rhs_target.replace("r#", "");
    if !compact_clean.is_empty()
        && compact_clean
            .chars()
            .all(|c| is_ident_continue_char(c) || c == ':')
    {
        if let Some(last_seg) = compact_clean.rsplit("::").next() {
            if real_clock_names.contains(last_seg) || vars.contains(last_seg) {
                let base_ref: isize = ref_depths.get(last_seg).copied().unwrap_or(0) as isize;
                return Some((ref_depth + base_ref).max(0) as usize);
            }
        }
    }
    None
}

fn is_conditional_let(code: &str, kw_pos: usize) -> bool {
    let prefix = code[..kw_pos].trim_end();
    if prefix.ends_with("&&") {
        return true;
    }
    let pb = prefix.as_bytes();
    for kw in ["if", "while"] {
        if prefix.ends_with(kw) {
            let before = pb.len().saturating_sub(kw.len());
            if is_ident_boundary_left(prefix, before) {
                return true;
            }
        }
    }
    false
}

fn collect_real_clock_bindings(
    code: &str,
    real_clock_names: &std::collections::BTreeSet<String>,
    seed_vars: &std::collections::BTreeSet<String>,
    seed_ref_vars: &std::collections::BTreeSet<String>,
    scope: RealClockBindingScope,
) -> (
    std::collections::BTreeSet<String>,
    std::collections::BTreeSet<String>,
) {
    let const_static_only = scope != RealClockBindingScope::AllLocal;
    let mut vars = seed_vars.clone();
    let mut ref_depths: std::collections::BTreeMap<String, usize> = seed_ref_vars
        .iter()
        .map(|name| (name.clone(), 1usize))
        .collect();
    let mut matched_vars = std::collections::BTreeSet::new();
    let mut matched_ref_depths: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    if !const_static_only {
        collect_typed_param_real_clock_vars(code, real_clock_names, &mut vars, &mut ref_depths);
    }
    let bytes = code.as_bytes();
    let mut binding_sites: Vec<(usize, usize)> = Vec::new();
    let kws: &[&str] = if const_static_only {
        &["const", "static"]
    } else {
        &["let", "const", "static"]
    };
    for &kw in kws {
        let mut scan = 0usize;
        while let Some(rel) = code[scan..].find(kw) {
            let pos = scan + rel;
            let after_kw = pos + kw.len();
            scan = after_kw;
            let left_ok = is_ident_boundary_left(code, pos)
                && !(pos >= 2 && &bytes[pos - 2..pos] == b"r#")
                && !(pos > 0 && bytes[pos - 1] == b'\'');
            let right_ok = after_kw < bytes.len()
                && if kw == "let" {
                    is_ident_boundary_right(code, after_kw)
                } else {
                    bytes[after_kw].is_ascii_whitespace()
                };
            if left_ok && right_ok {
                if scope == RealClockBindingScope::PubConstStatic && !is_pub_before(code, pos) {
                    continue;
                }
                binding_sites.push((pos, after_kw));
            }
        }
    }
    binding_sites.sort_unstable_by_key(|&(pos, _)| pos);

    let mut match_sites: Vec<usize> = Vec::new();
    let mut for_sites: Vec<usize> = Vec::new();
    if !const_static_only {
        let mut scan = 0usize;
        while let Some(rel) = code[scan..].find("match") {
            let pos = scan + rel;
            let after_kw = pos + 5;
            scan = after_kw;
            let left_ok = is_ident_boundary_left(code, pos)
                && !(pos >= 2 && &bytes[pos - 2..pos] == b"r#")
                && !(pos > 0 && bytes[pos - 1] == b'\'');
            let right_ok = after_kw < bytes.len() && is_ident_boundary_right(code, after_kw);
            if left_ok && right_ok {
                match_sites.push(after_kw);
            }
        }
        let mut fscan = 0usize;
        while let Some(rel) = code[fscan..].find("for") {
            let pos = fscan + rel;
            let after_kw = pos + 3;
            fscan = after_kw;
            let left_ok = is_ident_boundary_left(code, pos)
                && !(pos >= 2 && &bytes[pos - 2..pos] == b"r#")
                && !(pos > 0 && bytes[pos - 1] == b'\'');
            let right_ok = after_kw < bytes.len() && is_ident_boundary_right(code, after_kw);
            if left_ok && right_ok {
                for_sites.push(after_kw);
            }
        }
    }

    for _ in 0..8 {
        let prev_counts = (
            vars.len(),
            ref_depths.len(),
            ref_depths.values().sum::<usize>(),
        );
        for &(kw_pos, after_kw) in &binding_sites {
            let cond_let = !const_static_only && is_conditional_let(code, kw_pos);
            let mut cursor = after_kw;
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            if cursor >= bytes.len() {
                continue;
            }

            // Support simple tuple destructuring `let (a, b) = (e1, e2);` (and `&(...)` patterns)
            let (tup_cursor, tup_pat_deref) = skip_pat_ref_prefix(code, cursor);
            if tup_cursor < bytes.len() && bytes[tup_cursor] == b'(' {
                let open_p = tup_cursor;
                let mut depth = 0usize;
                let mut close_p = None;
                for (idx, &b) in bytes.iter().enumerate().skip(open_p) {
                    if b == b'(' {
                        depth += 1;
                    } else if b == b')' {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            close_p = Some(idx);
                            break;
                        }
                    }
                }
                if let Some(end_p) = close_p {
                    let pat_inner = &code[open_p + 1..end_p];
                    // Only consume real tuple patterns (with a top-level comma) here;
                    // parenthesized single patterns like `let (c): RealClock = ...;` or
                    // `let &(c) = &r;` fall through to the general `let` branch below.
                    if has_top_level_comma(pat_inner) {
                        let mut eq_cur = end_p + 1;
                        let mut found_eq = None;
                        let mut eq_kd = 0usize;
                        let mut eq_pd = 0usize;
                        while eq_cur < bytes.len() {
                            let b = bytes[eq_cur];
                            match b {
                                b'(' => eq_pd += 1,
                                b')' => eq_pd = eq_pd.saturating_sub(1),
                                b'[' => eq_kd += 1,
                                b']' => eq_kd = eq_kd.saturating_sub(1),
                                b'=' if eq_pd == 0 && eq_kd == 0 => {
                                    if eq_cur + 1 < bytes.len() && bytes[eq_cur + 1] == b'=' {
                                        break;
                                    }
                                    found_eq = Some(eq_cur);
                                    break;
                                }
                                b';' | b'{' | b'}' if eq_pd == 0 && eq_kd == 0 => break,
                                _ => {}
                            }
                            eq_cur += 1;
                        }
                        let has_or_after_tup = found_eq.is_some_and(|eq_pos| {
                            split_top_level_or_patterns(&code[cursor..eq_pos]).len() > 1
                        });
                        if let Some(eq_pos) = found_eq.filter(|_| !has_or_after_tup) {
                            if let Some(ty_ann) = code[end_p + 1..eq_pos].trim().strip_prefix(':') {
                                bind_pattern_from_type(
                                    &code[cursor..=end_p],
                                    ty_ann,
                                    0,
                                    real_clock_names,
                                    &mut vars,
                                    &mut ref_depths,
                                    Some((&mut matched_vars, &mut matched_ref_depths)),
                                );
                            }
                            let rhs_start = eq_pos + 1;
                            let (rhs_end, _) =
                                find_header_expr_end(code, rhs_start, cond_let, true);
                            let mut rhs_trim = code[rhs_start..rhs_end].trim();
                            if !const_static_only && !cond_let {
                                rhs_trim = strip_let_else_tail(rhs_trim);
                            }
                            let _ = tup_pat_deref;
                            bind_pattern_from_value(
                                &code[cursor..=end_p],
                                rhs_trim,
                                0,
                                const_static_only,
                                0,
                                real_clock_names,
                                &mut vars,
                                &mut ref_depths,
                            );
                            continue;
                        }
                    }
                }
            }

            // Handle array destructuring `let [c, ...] = [RealClock, ...];` (and `&[...]` patterns)
            let (arr_cursor, arr_pat_deref) = skip_pat_ref_prefix(code, cursor);
            if !const_static_only && arr_cursor < bytes.len() && bytes[arr_cursor] == b'[' {
                let open_b = arr_cursor;
                let mut depth = 0usize;
                let mut close_b = None;
                for (idx, &b) in bytes.iter().enumerate().skip(open_b) {
                    if b == b'[' {
                        depth += 1;
                    } else if b == b']' {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            close_b = Some(idx);
                            break;
                        }
                    }
                }
                if let Some(end_b) = close_b {
                    let pat_inner = &code[open_b + 1..end_b];
                    let mut eq_cur = end_b + 1;
                    let mut found_eq = None;
                    let mut eq_kd = 0usize;
                    let mut eq_pd = 0usize;
                    while eq_cur < bytes.len() {
                        let b = bytes[eq_cur];
                        match b {
                            b'(' => eq_pd += 1,
                            b')' => eq_pd = eq_pd.saturating_sub(1),
                            b'[' => eq_kd += 1,
                            b']' => eq_kd = eq_kd.saturating_sub(1),
                            b'=' if eq_pd == 0 && eq_kd == 0 => {
                                if eq_cur + 1 < bytes.len() && bytes[eq_cur + 1] == b'=' {
                                    break;
                                }
                                found_eq = Some(eq_cur);
                                break;
                            }
                            b';' | b'{' | b'}' if eq_pd == 0 && eq_kd == 0 => break,
                            _ => {}
                        }
                        eq_cur += 1;
                    }
                    let has_or_after_arr = found_eq.is_some_and(|eq_pos| {
                        split_top_level_or_patterns(&code[cursor..eq_pos]).len() > 1
                    });
                    if let Some(eq_pos) = found_eq.filter(|_| !has_or_after_arr) {
                        if let Some(ty_ann) = code[end_b + 1..eq_pos].trim().strip_prefix(':') {
                            bind_pattern_from_type(
                                &code[cursor..=end_b],
                                ty_ann,
                                0,
                                real_clock_names,
                                &mut vars,
                                &mut ref_depths,
                                Some((&mut matched_vars, &mut matched_ref_depths)),
                            );
                        }
                        let rhs_start = eq_pos + 1;
                        let (rhs_end, _) = find_header_expr_end(code, rhs_start, cond_let, true);
                        let mut rhs_trim = code[rhs_start..rhs_end].trim();
                        if !const_static_only && !cond_let {
                            rhs_trim = strip_let_else_tail(rhs_trim);
                        }
                        let _ = (arr_pat_deref, pat_inner);
                        bind_pattern_from_value(
                            &code[cursor..=end_b],
                            rhs_trim,
                            0,
                            const_static_only,
                            0,
                            real_clock_names,
                            &mut vars,
                            &mut ref_depths,
                        );
                        continue;
                    }
                }
            }
            let pat_start = cursor;
            let mut found_eq = None;
            let mut pat_pd = 0usize;
            let mut pat_kd = 0usize;
            let mut pat_bd = 0usize;
            while cursor < bytes.len() {
                let b = bytes[cursor];
                match b {
                    b'(' => pat_pd += 1,
                    b')' => pat_pd = pat_pd.saturating_sub(1),
                    b'[' => pat_kd += 1,
                    b']' => pat_kd = pat_kd.saturating_sub(1),
                    b'{' => pat_bd += 1,
                    b'}' => {
                        if pat_bd == 0 {
                            break;
                        }
                        pat_bd -= 1;
                    }
                    b'=' if pat_pd == 0 && pat_kd == 0 && pat_bd == 0 => {
                        if cursor + 1 < bytes.len() && bytes[cursor + 1] == b'=' {
                            break;
                        }
                        found_eq = Some(cursor);
                        break;
                    }
                    b';' if pat_pd == 0 && pat_kd == 0 && pat_bd == 0 => break,
                    _ => {}
                }
                cursor += 1;
            }
            let Some(eq_pos) = found_eq else {
                continue;
            };
            let lhs_full = code[pat_start..eq_pos].trim();
            // Split optional `: Type` annotation at top level (ignoring `::` path separators).
            let mut colon_split = None;
            {
                let lb = lhs_full.as_bytes();
                let mut lp = 0usize;
                let mut lk = 0usize;
                let mut lbd = 0usize;
                let mut li = 0usize;
                while li < lb.len() {
                    match lb[li] {
                        b'(' => lp += 1,
                        b')' => lp = lp.saturating_sub(1),
                        b'[' => lk += 1,
                        b']' => lk = lk.saturating_sub(1),
                        b'{' => lbd += 1,
                        b'}' => lbd = lbd.saturating_sub(1),
                        b':' if lp == 0 && lk == 0 && lbd == 0 => {
                            if li + 1 < lb.len() && lb[li + 1] == b':' {
                                li += 2;
                                continue;
                            }
                            colon_split = Some(li);
                            break;
                        }
                        _ => {}
                    }
                    li += 1;
                }
            }
            let (pat_only, type_ann_slice) = match colon_split {
                Some(ci) => (lhs_full[..ci].trim(), lhs_full[ci..].trim()),
                None => (lhs_full, ""),
            };
            if let Some(ty) = type_ann_slice.strip_prefix(':') {
                bind_pattern_from_type(
                    pat_only,
                    ty,
                    0,
                    real_clock_names,
                    &mut vars,
                    &mut ref_depths,
                    Some((&mut matched_vars, &mut matched_ref_depths)),
                );
            }
            let pat_idents = extract_pat_idents(pat_only);
            let unwrapped_arms = unwrap_structured_pattern_arms(pat_only, const_static_only);
            let has_structured_arm = unwrapped_arms
                .iter()
                .any(|&(_, _, is_tup, is_arr)| is_tup || is_arr);
            if pat_idents.is_empty() && !has_structured_arm {
                continue;
            }
            let (type_ann_is_real_clock, type_ann_ref_depth) =
                if let Some(ty) = type_ann_slice.strip_prefix(':') {
                    let (clean_ty, ty_ref_depth) = strip_type_wrappers(ty);
                    let matches = clean_ty
                        .rsplit("::")
                        .next()
                        .is_some_and(|seg| real_clock_names.contains(seg));
                    (matches, ty_ref_depth)
                } else {
                    (false, 0)
                };

            let rhs_start = eq_pos + 1;
            let (rhs_end, _) = find_header_expr_end(code, rhs_start, cond_let, true);
            let mut rhs_slice = code[rhs_start..rhs_end].trim();
            // Strip `else { ... }` tail for `let Pat = expr else { ... };` without
            // stripping the `else` branch of an `if ... else ...` initializer or nested `if/else`.
            if !const_static_only && !cond_let {
                rhs_slice = strip_let_else_tail(rhs_slice);
            }
            if has_structured_arm {
                let _ = &unwrapped_arms;
                bind_pattern_from_value(
                    pat_only,
                    rhs_slice,
                    0,
                    const_static_only,
                    0,
                    real_clock_names,
                    &mut vars,
                    &mut ref_depths,
                );
            }
            if type_ann_is_real_clock {
                let (_, rhs_ref_depth) = strip_leading_amp_mut(rhs_slice);
                let total_ref_depth = type_ann_ref_depth.max(rhs_ref_depth);
                for (var_name, pat_is_ref, pat_deref) in &pat_idents {
                    let eff = calc_eff_ref_depth(total_ref_depth, *pat_is_ref, *pat_deref);
                    record_real_clock_binding(var_name, eff, &mut vars, &mut ref_depths);
                    record_real_clock_binding(
                        var_name,
                        eff,
                        &mut matched_vars,
                        &mut matched_ref_depths,
                    );
                }
            } else if let Some(rhs_ref_depth) =
                rhs_resolves_to_real_clock(rhs_slice, real_clock_names, &vars, &ref_depths)
            {
                let total_ref_depth = rhs_ref_depth.max(type_ann_ref_depth);
                for (var_name, pat_is_ref, pat_deref) in &pat_idents {
                    let eff = calc_eff_ref_depth(total_ref_depth, *pat_is_ref, *pat_deref);
                    record_real_clock_binding(var_name, eff, &mut vars, &mut ref_depths);
                    record_real_clock_binding(
                        var_name,
                        eff,
                        &mut matched_vars,
                        &mut matched_ref_depths,
                    );
                }
            }
        }
        for &after_match in &match_sites {
            let (end_pos, found_brace) = find_header_expr_end(code, after_match, false, false);
            let open_brace = found_brace.then_some(end_pos);
            let Some(ob) = open_brace else {
                continue;
            };
            let scrutinee = code[after_match..ob].trim();
            let direct_ref_depth =
                rhs_resolves_to_real_clock(scrutinee, real_clock_names, &vars, &ref_depths);
            let scrut_branches = unwrap_rhs_wrappers_and_refs_all(scrutinee);
            let scrut_is_destructurable = scrut_branches.iter().any(|&(sv, _)| {
                (is_outer_delim_pair(sv, b'(', b')') && has_top_level_comma(&sv[1..sv.len() - 1]))
                    || resolve_array_literal_elements(sv).is_some()
            });
            if direct_ref_depth.is_none() && !scrut_is_destructurable {
                continue;
            }
            let mut bd = 0usize;
            let mut close_brace = None;
            for (idx, &b) in bytes.iter().enumerate().skip(ob) {
                if b == b'{' {
                    bd += 1;
                } else if b == b'}' {
                    bd = bd.saturating_sub(1);
                    if bd == 0 {
                        close_brace = Some(idx);
                        break;
                    }
                }
            }
            let Some(cb) = close_brace else {
                continue;
            };
            let body = &code[ob + 1..cb];
            let bbytes = body.as_bytes();
            let mut arm_start = 0usize;
            let mut bi = 0usize;
            let mut apd = 0usize;
            let mut abd = 0usize;
            let mut akd = 0usize;
            while bi < bbytes.len() {
                let b = bbytes[bi];
                if apd == 0
                    && abd == 0
                    && akd == 0
                    && b == b'='
                    && bi + 1 < bbytes.len()
                    && bbytes[bi + 1] == b'>'
                {
                    let pat_raw = body[arm_start..bi].trim();
                    let pat_no_guard = strip_match_arm_guard(pat_raw);
                    if let Some(rhs_ref_depth) = direct_ref_depth {
                        for (vname, pat_is_ref, pat_deref) in extract_pat_idents(pat_no_guard) {
                            let eff = calc_eff_ref_depth(rhs_ref_depth, pat_is_ref, pat_deref);
                            record_real_clock_binding(vname, eff, &mut vars, &mut ref_depths);
                        }
                    }
                    if scrut_is_destructurable {
                        bind_pattern_from_value(
                            pat_no_guard,
                            scrutinee,
                            0,
                            false,
                            0,
                            real_clock_names,
                            &mut vars,
                            &mut ref_depths,
                        );
                    }
                    let (_, next_arm) = find_match_arm_body_end(body, bi + 2);
                    arm_start = next_arm;
                    bi = next_arm;
                    continue;
                }
                match b {
                    b'(' => apd += 1,
                    b')' => apd = apd.saturating_sub(1),
                    b'[' => akd += 1,
                    b']' => akd = akd.saturating_sub(1),
                    b'{' => abd += 1,
                    b'}' => abd = abd.saturating_sub(1),
                    _ => {}
                }
                bi += 1;
            }
        }
        for &after_for in &for_sites {
            let mut cur = after_for;
            let mut pd = 0usize;
            let mut kd = 0usize;
            let mut bd = 0usize;
            let mut in_pos = None;
            while cur < bytes.len() {
                match bytes[cur] {
                    b'(' => pd += 1,
                    b')' => pd = pd.saturating_sub(1),
                    b'[' => kd += 1,
                    b']' => kd = kd.saturating_sub(1),
                    b'{' => bd += 1,
                    b'}' => {
                        if bd == 0 {
                            break;
                        }
                        bd -= 1;
                    }
                    b';' if pd == 0 && kd == 0 && bd == 0 => break,
                    b'i' if pd == 0
                        && kd == 0
                        && bd == 0
                        && cur + 2 <= bytes.len()
                        && bytes[cur + 1] == b'n'
                        && !(cur >= 2 && &bytes[cur - 2..cur] == b"r#")
                        && is_ident_boundary_left(code, cur)
                        && is_ident_boundary_right(code, cur + 2) =>
                    {
                        in_pos = Some(cur);
                        break;
                    }
                    _ => {}
                }
                cur += 1;
            }
            let Some(ip) = in_pos else {
                continue;
            };
            let pat_str = code[after_for..ip].trim();
            if pat_str.is_empty() {
                continue;
            }
            let iter_start = ip + 2;
            let (end_pos, found_brace) = find_header_expr_end(code, iter_start, false, false);
            let iter_end = found_brace.then_some(end_pos);
            let Some(ie) = iter_end else {
                continue;
            };
            let iter_raw = code[iter_start..ie].trim();
            bind_for_iter_expr(
                pat_str,
                iter_raw,
                0,
                real_clock_names,
                &mut vars,
                &mut ref_depths,
                0,
            );
        }
        if (
            vars.len(),
            ref_depths.len(),
            ref_depths.values().sum::<usize>(),
        ) == prev_counts
        {
            break;
        }
    }
    if scope == RealClockBindingScope::PubConstStatic {
        (matched_vars, matched_ref_depths.into_keys().collect())
    } else {
        (vars, ref_depths.into_keys().collect())
    }
}

fn unwrap_smart_pointer_type(ty: &str) -> Option<&str> {
    let open = ty.find('<')?;
    if !ty.ends_with('>') || open == 0 {
        return None;
    }
    let bytes = ty.as_bytes();
    let mut depth = 0usize;
    let mut pd = 0usize;
    let mut kd = 0usize;
    let mut bd = 0usize;
    let mut idx = open;
    while idx < bytes.len() {
        if bytes[idx] == b'-' && idx + 1 < bytes.len() && bytes[idx + 1] == b'>' {
            idx += 2;
            continue;
        }
        match bytes[idx] {
            b'(' => pd += 1,
            b')' => pd = pd.saturating_sub(1),
            b'[' => kd += 1,
            b']' => kd = kd.saturating_sub(1),
            b'{' => bd += 1,
            b'}' => bd = bd.saturating_sub(1),
            b'<' if pd == 0 && kd == 0 && bd == 0 => depth += 1,
            b'>' if pd == 0 && kd == 0 && bd == 0 => {
                depth = depth.saturating_sub(1);
                if depth == 0 && idx + 1 < bytes.len() {
                    return None;
                }
            }
            _ => {}
        }
        idx += 1;
    }
    if depth != 0 {
        return None;
    }
    let prefix = ty[..open].trim();
    let is_plain_type_path = !prefix.is_empty()
        && prefix
            .strip_prefix("::")
            .unwrap_or(prefix)
            .split("::")
            .all(|seg| {
                let seg = seg.trim();
                let raw = seg.strip_prefix("r#").unwrap_or(seg);
                is_ident_str(raw)
                    && !matches!(raw, "fn" | "dyn" | "impl" | "unsafe" | "extern" | "for")
            });
    let last_raw = prefix.rsplit("::").next().unwrap_or(prefix).trim();
    let last_seg = last_raw.strip_prefix("r#").unwrap_or(last_raw);
    if !is_plain_type_path
        || !matches!(
            last_seg,
            "Box" | "Arc" | "Rc" | "Pin" | "ManuallyDrop" | "Cow"
        )
    {
        return None;
    }
    let inner = ty[open + 1..ty.len() - 1].trim();
    // Take first non-lifetime top-level generic argument (e.g. `Box<RealClock, Global>` ->
    // `RealClock`, `Cow<'_, RealClock>` -> `RealClock`).
    Some(
        split_top_level_type_commas(inner)
            .into_iter()
            .find(|arg| !arg.trim_start().starts_with('\''))
            .unwrap_or(inner),
    )
}

fn strip_type_refs_and_smart_ptrs(mut ty: &str) -> (&str, usize) {
    let mut ref_depth = 0usize;
    loop {
        let prev = ty;
        ty = ty.trim();
        if is_outer_delim_pair(ty, b'(', b')') {
            let inner = ty[1..ty.len() - 1].trim();
            if !has_top_level_type_comma(inner) {
                ty = inner;
                continue;
            }
        }
        if let Some(rest) = ty.strip_prefix('&') {
            ref_depth += 1;
            ty = rest.trim();
            if let Some(after_lt) = ty.strip_prefix('\'') {
                let lt_len: usize = after_lt
                    .chars()
                    .take_while(|&c| is_ident_continue_char(c))
                    .map(char::len_utf8)
                    .sum();
                ty = after_lt[lt_len..].trim();
            }
            if let Some(mrest) = ty.strip_prefix("mut") {
                if mrest.is_empty() || !mrest.chars().next().is_some_and(is_ident_continue_char) {
                    ty = mrest.trim();
                }
            }
            continue;
        }
        if let Some(inner) = unwrap_smart_pointer_type(ty) {
            ty = inner;
            continue;
        }
        if ty == prev {
            break;
        }
    }
    (ty, ref_depth)
}

fn strip_type_wrappers(ty: &str) -> (String, usize) {
    let (inner, ref_depth) = strip_type_refs_and_smart_ptrs(ty);
    let ty_clean: String = inner
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect::<String>()
        .replace("r#", "");
    (ty_clean, ref_depth)
}

#[allow(clippy::too_many_arguments)]
fn bind_pattern_from_type(
    pat_raw: &str,
    ty_raw: &str,
    inherited_ref_depth: usize,
    real_clock_names: &std::collections::BTreeSet<String>,
    vars: &mut std::collections::BTreeSet<String>,
    ref_depths: &mut std::collections::BTreeMap<String, usize>,
    mut matched: Option<(
        &mut std::collections::BTreeSet<String>,
        &mut std::collections::BTreeMap<String, usize>,
    )>,
) {
    let mut pat_stripped = pat_raw.trim();
    let mut pat_deref = 0usize;
    loop {
        let prev = pat_stripped;
        pat_stripped = strip_leading_rust_attrs(pat_stripped.trim());
        let (after_amp, d) = strip_leading_amp_mut(pat_stripped);
        pat_deref += d;
        pat_stripped = after_amp;
        if is_outer_delim_pair(pat_stripped, b'(', b')') {
            let inner = pat_stripped[1..pat_stripped.len() - 1].trim();
            if !has_top_level_comma(inner) {
                pat_stripped = inner;
                continue;
            }
        }
        if pat_stripped == prev {
            break;
        }
    }
    let (ty_stripped, ty_ref_depth) = strip_type_refs_and_smart_ptrs(ty_raw);
    let eff_container_depth = (inherited_ref_depth + ty_ref_depth).saturating_sub(pat_deref);

    if let Some((lhs, rhs)) = split_top_level_at_pattern(pat_stripped) {
        let (ty_clean, _) = strip_type_wrappers(ty_stripped);
        if !ty_clean.is_empty()
            && ty_clean
                .chars()
                .all(|c| is_ident_continue_char(c) || c == ':')
        {
            if let Some(last_seg) = ty_clean.rsplit("::").next() {
                if real_clock_names.contains(last_seg) {
                    for (var_name, pat_is_ref, inner_deref) in extract_pat_idents(lhs) {
                        let eff = calc_eff_ref_depth(eff_container_depth, pat_is_ref, inner_deref);
                        record_real_clock_binding(var_name, eff, vars, ref_depths);
                        if let Some((ref mut mv, ref mut mr)) = matched {
                            record_real_clock_binding(var_name, eff, mv, mr);
                        }
                    }
                }
            }
        }
        let sub_matched = matched.as_mut().map(|(mv, mr)| (&mut **mv, &mut **mr));
        bind_pattern_from_type(
            rhs,
            ty_stripped,
            eff_container_depth,
            real_clock_names,
            vars,
            ref_depths,
            sub_matched,
        );
        return;
    }

    if is_outer_delim_pair(pat_stripped, b'(', b')')
        && has_top_level_comma(&pat_stripped[1..pat_stripped.len() - 1])
        && is_outer_delim_pair(ty_stripped, b'(', b')')
    {
        let pat_parts = split_top_level_commas(&pat_stripped[1..pat_stripped.len() - 1]);
        let ty_parts = split_top_level_type_commas(&ty_stripped[1..ty_stripped.len() - 1]);
        for (p_elem, t_elem) in pair_pat_and_rhs_with_rest(&pat_parts, &ty_parts) {
            let sub_matched = matched.as_mut().map(|(mv, mr)| (&mut **mv, &mut **mr));
            bind_pattern_from_type(
                p_elem,
                t_elem,
                eff_container_depth,
                real_clock_names,
                vars,
                ref_depths,
                sub_matched,
            );
        }
        return;
    }

    if is_outer_delim_pair(pat_stripped, b'[', b']') && is_outer_delim_pair(ty_stripped, b'[', b']')
    {
        let ty_inner = &ty_stripped[1..ty_stripped.len() - 1];
        let elem_ty = split_top_level_semi(ty_inner)
            .map(|(e, _)| e.trim())
            .unwrap_or_else(|| ty_inner.trim());
        for p_elem in split_top_level_commas(&pat_stripped[1..pat_stripped.len() - 1]) {
            if is_rest_pattern(p_elem) {
                continue;
            }
            let sub_matched = matched.as_mut().map(|(mv, mr)| (&mut **mv, &mut **mr));
            bind_pattern_from_type(
                p_elem,
                elem_ty,
                eff_container_depth,
                real_clock_names,
                vars,
                ref_depths,
                sub_matched,
            );
        }
        return;
    }

    let (ty_clean, _) = strip_type_wrappers(ty_stripped);
    if !ty_clean.is_empty()
        && ty_clean
            .chars()
            .all(|c| is_ident_continue_char(c) || c == ':')
    {
        if let Some(last_seg) = ty_clean.rsplit("::").next() {
            if real_clock_names.contains(last_seg) {
                for (var_name, pat_is_ref, inner_deref) in extract_pat_idents(pat_stripped) {
                    let eff = calc_eff_ref_depth(eff_container_depth, pat_is_ref, inner_deref);
                    record_real_clock_binding(var_name, eff, vars, ref_depths);
                    if let Some((ref mut mv, ref mut mr)) = matched {
                        record_real_clock_binding(var_name, eff, mv, mr);
                    }
                }
            }
        }
    }
}

fn split_qualified_self_type(orig_before_def: &str) -> &str {
    let bytes = orig_before_def.as_bytes();
    let mut angle_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut brace_depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'>' {
            i += 2;
            continue;
        }
        match bytes[i] {
            b'<' if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 => angle_depth += 1,
            b'>' if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 => {
                angle_depth = angle_depth.saturating_sub(1);
            }
            b'(' => paren_depth += 1,
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b'[' => bracket_depth += 1,
            b']' => bracket_depth = bracket_depth.saturating_sub(1),
            b'{' => brace_depth += 1,
            b'}' => brace_depth = brace_depth.saturating_sub(1),
            _ => {}
        }
        if angle_depth == 0
            && paren_depth == 0
            && bracket_depth == 0
            && brace_depth == 0
            && i > 0
            && i + 2 < bytes.len()
            && &bytes[i..i + 2] == b"as"
            && !is_raw_ident_prefix(orig_before_def, i)
            && is_ident_boundary_left(orig_before_def, i)
            && is_ident_boundary_right(orig_before_def, i + 2)
        {
            return orig_before_def[..i].trim();
        }
        i += 1;
    }
    orig_before_def.trim()
}

fn collect_typed_params_from_slice(
    params: &str,
    real_clock_names: &std::collections::BTreeSet<String>,
    vars: &mut std::collections::BTreeSet<String>,
    ref_depths: &mut std::collections::BTreeMap<String, usize>,
) {
    for param in split_top_level_type_commas(params) {
        let param = param.trim();
        let Some((pat, ty)) = split_top_level_single_colon(param) else {
            continue;
        };
        bind_pattern_from_type(pat, ty, 0, real_clock_names, vars, ref_depths, None);
    }
}

fn collect_typed_param_real_clock_vars(
    code: &str,
    real_clock_names: &std::collections::BTreeSet<String>,
    vars: &mut std::collections::BTreeSet<String>,
    ref_depths: &mut std::collections::BTreeMap<String, usize>,
) {
    let bytes = code.as_bytes();
    // 1. Collect `fn name<...>(params)` bindings.
    let mut scan = 0usize;
    while let Some(rel) = code[scan..].find("fn") {
        let pos = scan + rel;
        let after_fn = pos + 2;
        scan = after_fn;
        let left_ok =
            is_ident_boundary_left(code, pos) && !(pos >= 2 && &bytes[pos - 2..pos] == b"r#");
        let right_ok = after_fn < bytes.len() && bytes[after_fn].is_ascii_whitespace();
        if !left_ok || !right_ok {
            continue;
        }
        let mut cur = after_fn;
        while cur < bytes.len() && bytes[cur].is_ascii_whitespace() {
            cur += 1;
        }
        if code[cur..].starts_with("r#") {
            cur += 2;
        }
        let Some((_, after_name)) = read_ident(bytes, cur) else {
            continue;
        };
        cur = after_name;
        while cur < bytes.len() && bytes[cur].is_ascii_whitespace() {
            cur += 1;
        }
        if cur < bytes.len() && bytes[cur] == b'<' {
            if let Some(close) = find_matching_angle(bytes, cur) {
                cur = close + 1;
            } else {
                continue;
            }
            while cur < bytes.len() && bytes[cur].is_ascii_whitespace() {
                cur += 1;
            }
        }
        if cur < bytes.len() && bytes[cur] == b'(' {
            let open = cur;
            let mut pdepth = 0usize;
            let mut kdepth = 0usize;
            let mut bdepth = 0usize;
            let mut close = None;
            while cur < bytes.len() {
                match bytes[cur] {
                    b'(' => pdepth += 1,
                    b')' => {
                        pdepth = pdepth.saturating_sub(1);
                        if pdepth == 0 {
                            close = Some(cur);
                            break;
                        }
                    }
                    b'[' => kdepth += 1,
                    b']' => kdepth = kdepth.saturating_sub(1),
                    b'{' => bdepth += 1,
                    b'}' => {
                        if bdepth == 0 {
                            break;
                        }
                        bdepth -= 1;
                    }
                    b';' if kdepth == 0 && bdepth == 0 => break,
                    _ => {}
                }
                cur += 1;
            }
            if let Some(close_idx) = close {
                collect_typed_params_from_slice(
                    &code[open + 1..close_idx],
                    real_clock_names,
                    vars,
                    ref_depths,
                );
            }
        }
    }
    // 2. Collect typed closure `|params|` bindings.
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'|' {
            if i + 1 < bytes.len() && (bytes[i + 1] == b'|' || bytes[i + 1] == b'=') {
                i += 2;
                continue;
            }
            let open = i;
            let mut cur = i + 1;
            let mut pdepth = 0usize;
            let mut adepth = 0usize;
            let mut kdepth = 0usize;
            let mut bdepth = 0usize;
            let mut close = None;
            let mut saw_inner_pipe = false;
            while cur < bytes.len() {
                if bytes[cur] == b'-' && cur + 1 < bytes.len() && bytes[cur + 1] == b'>' {
                    cur += 2;
                    continue;
                }
                match bytes[cur] {
                    b'(' => pdepth += 1,
                    b')' => {
                        if pdepth == 0 {
                            break;
                        }
                        pdepth -= 1;
                    }
                    b'<' if pdepth == 0 && kdepth == 0 && bdepth == 0 => adepth += 1,
                    b'>' if pdepth == 0 && kdepth == 0 && bdepth == 0 => {
                        adepth = adepth.saturating_sub(1);
                    }
                    b'[' => kdepth += 1,
                    b']' => {
                        if kdepth == 0 {
                            break;
                        }
                        kdepth -= 1;
                    }
                    b'{' => bdepth += 1,
                    b'}' => {
                        if bdepth == 0 {
                            break;
                        }
                        bdepth -= 1;
                    }
                    b'=' if pdepth == 0
                        && adepth == 0
                        && kdepth == 0
                        && bdepth == 0
                        && cur + 1 < bytes.len()
                        && bytes[cur + 1] == b'>' =>
                    {
                        break;
                    }
                    b'|' if pdepth == 0 && kdepth == 0 && bdepth == 0 => {
                        if adepth == 0 {
                            close = Some(cur);
                            break;
                        }
                        saw_inner_pipe = true;
                    }
                    b';' if kdepth == 0 && bdepth == 0 => break,
                    _ => {}
                }
                cur += 1;
            }
            if let Some(close_idx) = close {
                let inner = &code[open + 1..close_idx];
                let has_typed_param = !saw_inner_pipe
                    && split_top_level_type_commas(inner).into_iter().any(|p| {
                        split_top_level_single_colon(p).is_some_and(|(lhs, rhs)| {
                            let trailing_tok = lhs
                                .trim_end()
                                .rsplit(|c: char| !c.is_alphanumeric() && c != '_' && c != '\'')
                                .next()
                                .unwrap_or("");
                            !lhs.is_empty()
                                && !lhs.starts_with('\'')
                                && !trailing_tok.starts_with('\'')
                                && !rhs.is_empty()
                        })
                    });
                if has_typed_param {
                    collect_typed_params_from_slice(inner, real_clock_names, vars, ref_depths);
                    i = close_idx + 1;
                } else {
                    i = open + 1;
                }
                continue;
            }
        }
        i += 1;
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_rust_source_for_direct_real_clock(
    rel_path: &str,
    content: &str,
    preprocessed_override: Option<&str>,
    real_clock_names: &std::collections::BTreeSet<String>,
    clock_trait_names: &std::collections::BTreeSet<String>,
    global_const_real_clocks: &std::collections::BTreeSet<String>,
    global_const_ref_real_clocks: &std::collections::BTreeSet<String>,
    violations: &mut Vec<ClockViolation>,
) {
    if rel_path == REAL_CLOCK_TRAITS_REL_PATH {
        return;
    }
    let is_deterministic_core = rel_path.starts_with("crates/ucc-core/src/")
        || rel_path.starts_with("crates/ucc-contracts/src/")
        || rel_path.starts_with("crates/ucc-daemon-core/src/");
    let raw_mentions_any = real_clock_names
        .iter()
        .chain(global_const_real_clocks.iter())
        .chain(global_const_ref_real_clocks.iter())
        .any(|name| content.contains(name.as_str()));
    if !raw_mentions_any {
        return;
    }
    let owned_code;
    let code = match preprocessed_override {
        Some(p) => p,
        None => {
            owned_code = preprocess_rust_source(content, true, true);
            owned_code.as_str()
        }
    };
    let prod_mentions_any = real_clock_names
        .iter()
        .chain(global_const_real_clocks.iter())
        .chain(global_const_ref_real_clocks.iter())
        .any(|name| code_contains_ident(code, name));
    if !prod_mentions_any {
        return;
    }
    let raw_lines: Vec<&str> = content.lines().collect();
    let stripped_owned = if content.contains(CLOCK_HYGIENE_ALLOW_MARKER) {
        Some(preprocess_rust_source(content, false, false))
    } else {
        None
    };
    let stripped_lines: Vec<&str> = stripped_owned
        .as_deref()
        .map(|s| s.lines().collect())
        .unwrap_or_default();

    let byte_offset_to_line = |offset: usize| -> usize {
        code.as_bytes()[..offset.min(code.len())]
            .iter()
            .filter(|&&b| b == b'\n')
            .count()
            + 1
    };

    let mut reported_lines: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
    let bytes = code.as_bytes();
    let mut record_violation = |start_line: usize, end_line: usize| {
        if has_clock_hygiene_marker(&raw_lines, &stripped_lines, start_line, end_line) {
            return;
        }
        if reported_lines.insert(start_line) {
            let idx = start_line.saturating_sub(1);
            violations.push(ClockViolation {
                file: rel_path.to_string(),
                line: start_line,
                snippet: raw_lines.get(idx).copied().unwrap_or("").trim().to_string(),
            });
        }
    };

    let (local_vars, local_ref_vars) = collect_local_real_clock_vars(
        code,
        real_clock_names,
        global_const_real_clocks,
        global_const_ref_real_clocks,
    );
    // Compute enclosing `fn ... { ... }` byte spans so local bindings in one function
    // never pollute identically-named parameters/locals in sibling functions (R2-P2-2/R2-P2-3).
    let fn_spans: Vec<(usize, usize)> = {
        let mut spans = Vec::new();
        let mut scan = 0usize;
        while let Some(rel) = code[scan..].find("fn") {
            let fpos = scan + rel;
            scan = fpos + 2;
            let is_raw_ident = fpos >= 2 && bytes[fpos - 2] == b'r' && bytes[fpos - 1] == b'#';
            let left_ok = !is_raw_ident && is_ident_boundary_left(code, fpos);
            let right_ok = fpos + 2 < bytes.len() && bytes[fpos + 2].is_ascii_whitespace();
            if !left_ok || !right_ok {
                continue;
            }
            // Reject function pointer types like `fn () -> ()`: a `fn` item must be followed by an identifier.
            let mut name_cur = skip_ws(bytes, fpos + 2);
            if name_cur + 2 <= bytes.len() && bytes[name_cur] == b'r' && bytes[name_cur + 1] == b'#'
            {
                name_cur += 2;
            }
            let Some((_, after_name)) = read_ident(bytes, name_cur) else {
                continue;
            };
            let mut cur = after_name;
            let mut paren_d = 0usize;
            let mut bracket_d = 0usize;
            let mut angle_d = 0usize;
            let mut brace_d = 0usize;
            let mut brace_open = None;
            while cur < bytes.len() {
                if bytes[cur] == b'-' && cur + 1 < bytes.len() && bytes[cur + 1] == b'>' {
                    cur += 2;
                    continue;
                }
                match bytes[cur] {
                    b'(' => paren_d += 1,
                    b')' => paren_d = paren_d.saturating_sub(1),
                    b'[' => bracket_d += 1,
                    b']' => bracket_d = bracket_d.saturating_sub(1),
                    b'<' if paren_d == 0 && bracket_d == 0 && brace_d == 0 => angle_d += 1,
                    b'>' if paren_d == 0 && bracket_d == 0 && brace_d == 0 => {
                        angle_d = angle_d.saturating_sub(1);
                    }
                    b';' if paren_d == 0 && bracket_d == 0 && angle_d == 0 && brace_d == 0 => break,
                    b'{' if paren_d == 0 && bracket_d == 0 && angle_d == 0 && brace_d == 0 => {
                        brace_open = Some(cur);
                        break;
                    }
                    b'{' => brace_d += 1,
                    b'}' => brace_d = brace_d.saturating_sub(1),
                    _ => {}
                }
                cur += 1;
            }
            if let Some(open) = brace_open {
                let mut depth = 0usize;
                let mut close = None;
                for (idx, &b) in bytes.iter().enumerate().skip(open) {
                    if b == b'{' {
                        depth += 1;
                    } else if b == b'}' {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            close = Some(idx + 1);
                            break;
                        }
                    }
                }
                if let Some(end_idx) = close {
                    spans.push((fpos, end_idx));
                }
            }
        }
        spans
    };
    let enclosing_fn_span = |pos: usize| -> Option<(usize, usize)> {
        fn_spans
            .iter()
            .copied()
            .filter(|&(s_idx, e_idx)| pos >= s_idx && pos < e_idx)
            .min_by_key(|&(s_idx, e_idx)| e_idx - s_idx)
    };
    let (file_const_vars, file_const_ref_vars) = {
        let mut outside_fn = bytes.to_vec();
        for &(fs, fe) in &fn_spans {
            for b in &mut outside_fn[fs..fe] {
                if *b != b'\n' {
                    *b = b' ';
                }
            }
        }
        let outside_str = String::from_utf8_lossy(&outside_fn);
        collect_real_clock_bindings(
            &outside_str,
            real_clock_names,
            global_const_real_clocks,
            global_const_ref_real_clocks,
            RealClockBindingScope::FileConstStatic,
        )
    };
    let mut file_and_global_consts = global_const_real_clocks.clone();
    file_and_global_consts.extend(file_const_vars.iter().cloned());
    let mut file_and_global_const_refs = global_const_ref_real_clocks.clone();
    file_and_global_const_refs.extend(file_const_ref_vars.iter().cloned());
    let mask_inner_fns = |span: (usize, usize)| -> String {
        let mut slice_bytes = code.as_bytes()[span.0..span.1].to_vec();
        for &(ns, ne) in &fn_spans {
            if ns >= span.0 && ne <= span.1 && (ns, ne) != span {
                for b in &mut slice_bytes[(ns - span.0)..(ne - span.0)] {
                    if *b != b'\n' {
                        *b = b' ';
                    }
                }
            }
        }
        String::from_utf8_lossy(&slice_bytes).into_owned()
    };
    let collect_enclosing_fn_consts = |span: (usize, usize)| {
        let mut consts = file_and_global_consts.clone();
        let mut const_refs = file_and_global_const_refs.clone();
        let mut outers: Vec<(usize, usize)> = fn_spans
            .iter()
            .copied()
            .filter(|&(os, oe)| os <= span.0 && oe >= span.1 && (os, oe) != span)
            .collect();
        outers.sort_unstable_by_key(|&(os, oe)| std::cmp::Reverse(oe - os));
        for outer in outers {
            let masked_outer = mask_inner_fns(outer);
            let (oc, ocr) = collect_real_clock_bindings(
                &masked_outer,
                real_clock_names,
                &consts,
                &const_refs,
                RealClockBindingScope::FileConstStatic,
            );
            consts.extend(oc);
            const_refs.extend(ocr);
        }
        (consts, const_refs)
    };
    let mut fn_local_cache: std::collections::BTreeMap<
        (usize, usize),
        (
            std::collections::BTreeSet<String>,
            std::collections::BTreeSet<String>,
        ),
    > = std::collections::BTreeMap::new();
    let mut effective_real_clocks = real_clock_names.clone();
    effective_real_clocks.extend(local_vars.iter().cloned());

    let is_os_boundary_entrypoint = matches!(
        rel_path,
        "crates/uccd/src/main.rs"
            | "crates/uccd/src/orchestrator.rs"
            | "crates/uccd/src/bin/ucc-sleep.rs"
    );

    // 1. Scan all identifier occurrences of `RealClock` (and its aliases / local bindings):
    //    core crates ban all unannotated uses of `RealClock`/aliases;
    //    all non-entrypoint target crates ban direct `.now()` method calls.
    for rc_name in &effective_real_clocks {
        let is_type_or_alias = real_clock_names.contains(rc_name);
        let mut search_from = 0usize;
        while let Some(rel_pos) = code[search_from..].find(rc_name.as_str()) {
            let pos = search_from + rel_pos;
            let end = pos + rc_name.len();
            search_from = end;
            let left_ok = is_ident_boundary_left(code, pos);
            let right_ok = is_ident_boundary_right(code, end);
            if !left_ok || !right_ok {
                continue;
            }
            let is_global_binding = is_type_or_alias
                || global_const_real_clocks.contains(rc_name)
                || global_const_ref_real_clocks.contains(rc_name)
                || file_const_vars.contains(rc_name)
                || file_const_ref_vars.contains(rc_name);
            if !is_global_binding {
                if let Some(span) = enclosing_fn_span(pos) {
                    let (fn_vars, _) = fn_local_cache.entry(span).or_insert_with(|| {
                        let (seed_consts, seed_const_refs) = collect_enclosing_fn_consts(span);
                        let masked = mask_inner_fns(span);
                        collect_local_real_clock_vars(
                            &masked,
                            real_clock_names,
                            &seed_consts,
                            &seed_const_refs,
                        )
                    });
                    if !fn_vars.contains(rc_name) {
                        continue;
                    }
                }
            }
            let start_line = byte_offset_to_line(pos);
            if is_deterministic_core
                && (is_type_or_alias
                    || global_const_real_clocks.contains(rc_name)
                    || global_const_ref_real_clocks.contains(rc_name))
            {
                record_violation(start_line, start_line);
                continue;
            }
            if is_os_boundary_entrypoint {
                continue;
            }
            // Check associated/UFCS calls on RealClock (`RealClock::monotonic_now()`,
            // `RealClock::now(...)`, `<RealClock>::now(...)`, `RealClock::default().now()`)
            // and unit-struct braced literals (`RealClock {}.now()`).
            let mut cursor = end;
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            if is_type_or_alias {
                let mut assoc_cur = cursor;
                // Handle `<(RealClock)>::...` and `<(RealClock) as TraitPath>::...`.
                while assoc_cur < bytes.len() && bytes[assoc_cur] == b')' {
                    assoc_cur += 1;
                    while assoc_cur < bytes.len() && bytes[assoc_cur].is_ascii_whitespace() {
                        assoc_cur += 1;
                    }
                }
                // Handle `<RealClock>::...` and `<RealClock as TraitPath>::...`.
                if code[assoc_cur..].starts_with("as") {
                    let after_as = assoc_cur + 2;
                    if after_as < bytes.len() && is_ident_boundary_right(code, after_as) {
                        let mut gt_cur = after_as;
                        let mut angle_depth = 1usize;
                        while gt_cur < bytes.len() {
                            match bytes[gt_cur] {
                                b'<' => angle_depth += 1,
                                b'>' => {
                                    angle_depth = angle_depth.saturating_sub(1);
                                    if angle_depth == 0 {
                                        assoc_cur = gt_cur;
                                        break;
                                    }
                                }
                                b';' | b'{' | b'}' => break,
                                _ => {}
                            }
                            gt_cur += 1;
                        }
                    }
                }
                if assoc_cur < bytes.len() && bytes[assoc_cur] == b'>' {
                    assoc_cur += 1;
                    while assoc_cur < bytes.len() && bytes[assoc_cur].is_ascii_whitespace() {
                        assoc_cur += 1;
                    }
                }
                if code[assoc_cur..].starts_with("::") {
                    assoc_cur += 2;
                    while assoc_cur < bytes.len() && bytes[assoc_cur].is_ascii_whitespace() {
                        assoc_cur += 1;
                    }
                    if code[assoc_cur..].starts_with("r#") {
                        assoc_cur += 2;
                    }
                    for forbidden_fn in ["monotonic_now", "now"] {
                        if forbidden_fn == "monotonic_now"
                            && rel_path.starts_with("crates/ucc-hardware/src/")
                        {
                            continue;
                        }
                        if code[assoc_cur..].starts_with(forbidden_fn) {
                            let after_fn = assoc_cur + forbidden_fn.len();
                            if is_ident_boundary_right(code, after_fn) {
                                let end_line = byte_offset_to_line(after_fn.saturating_sub(1));
                                record_violation(start_line, end_line);
                            }
                        }
                    }
                    if code[assoc_cur..].starts_with("default") {
                        let after_def = assoc_cur + "default".len();
                        if is_ident_boundary_right(code, after_def) {
                            let mut p = after_def;
                            while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                                p += 1;
                            }
                            if p < bytes.len() && bytes[p] == b'(' {
                                let mut depth = 0usize;
                                let mut close_p = None;
                                for (idx, &b) in bytes.iter().enumerate().skip(p) {
                                    if b == b'(' {
                                        depth += 1;
                                    } else if b == b')' {
                                        depth = depth.saturating_sub(1);
                                        if depth == 0 {
                                            close_p = Some(idx);
                                            break;
                                        }
                                    }
                                }
                                if let Some(close_idx) = close_p {
                                    cursor = close_idx + 1;
                                }
                            }
                        }
                    }
                } else if cursor < bytes.len() && bytes[cursor] == b'{' {
                    let mut bcur = cursor + 1;
                    while bcur < bytes.len() && bytes[bcur].is_ascii_whitespace() {
                        bcur += 1;
                    }
                    if bcur < bytes.len() && bytes[bcur] == b'}' {
                        cursor = bcur + 1;
                    }
                }
            }
            // Try direct method-call resolution first (so `(RealClock.now(), 0).0` and
            // `(sink.push(RealClock.now()), 0).1` are caught directly), then fall back to
            // inline tuple field projections (`(RealClock, 0).0.now()`, `((RealClock, 0).0, 1).0.now()`,
            // `Box::new((RealClock, 0)).0.now()`, `return (RealClock, 0).0.now()`).
            let candidate_cursors = std::iter::once(cursor)
                .chain(check_inline_tuple_projection(code, pos, end))
                .chain(find_enclosing_block_or_ctrl_ends(code, pos, end));
            let mut recorded_for_match = false;
            for mut cursor in candidate_cursors {
                if recorded_for_match {
                    break;
                }
                // Check method-call syntax: `rc.now(...)`, `(rc).now(...)`, `RealClock {}.now(...)`,
                // `RealClock::default().now(...)`, `RealClock.clone().now(...)`,
                // `(&RealClock as &dyn Clock).now(...)`, `[RealClock][0].now(...)`.
                loop {
                    let prev = cursor;
                    while cursor < bytes.len()
                        && (bytes[cursor].is_ascii_whitespace() || bytes[cursor] == b')')
                    {
                        cursor += 1;
                    }
                    // Handle trailing comma before `)` (`Box::new(RealClock,).now()`).
                    if cursor < bytes.len() && bytes[cursor] == b',' {
                        let mut p = cursor + 1;
                        while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                            p += 1;
                        }
                        if p < bytes.len() && bytes[p] == b')' {
                            cursor = p + 1;
                            continue;
                        }
                    }
                    // Handle array literal + index: `[RealClock][0]` or `[RealClock; N][0]`
                    if cursor < bytes.len() && bytes[cursor] == b';' {
                        let mut p = cursor + 1;
                        let mut b_depth = 0usize;
                        while p < bytes.len() {
                            match bytes[p] {
                                b'[' => b_depth += 1,
                                b']' if b_depth == 0 => break,
                                b']' => b_depth = b_depth.saturating_sub(1),
                                b'{' | b'}' => break,
                                _ => {}
                            }
                            p += 1;
                        }
                        if p < bytes.len() && bytes[p] == b']' {
                            cursor = p;
                        }
                    }
                    if cursor < bytes.len() && bytes[cursor] == b']' {
                        let mut p = cursor + 1;
                        while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                            p += 1;
                        }
                        if p < bytes.len() && bytes[p] == b'[' {
                            let mut depth = 0usize;
                            let mut close_b = None;
                            for (idx, &b) in bytes.iter().enumerate().skip(p) {
                                if b == b'[' {
                                    depth += 1;
                                } else if b == b']' {
                                    depth = depth.saturating_sub(1);
                                    if depth == 0 {
                                        close_b = Some(idx);
                                        break;
                                    }
                                }
                            }
                            if let Some(cb) = close_b {
                                cursor = cb + 1;
                                continue;
                            }
                        }
                    }
                    // Handle parenthesized trait-object cast: `(&RealClock as &dyn Clock).now()`
                    if code[cursor..].starts_with("as") {
                        let after_as = cursor + 2;
                        if after_as < bytes.len() && is_ident_boundary_right(code, after_as) {
                            let mut p = after_as;
                            while p < bytes.len()
                                && !matches!(bytes[p], b')' | b';' | b'{' | b'}' | b',')
                            {
                                p += 1;
                            }
                            if p < bytes.len() && bytes[p] == b')' {
                                cursor = p + 1;
                                continue;
                            }
                        }
                    }
                    // Handle `.clone()` chaining before `.now()`
                    if cursor < bytes.len() && bytes[cursor] == b'.' {
                        let mut p = cursor + 1;
                        while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                            p += 1;
                        }
                        if code[p..].starts_with("clone") {
                            let after_cl = p + 5;
                            if is_ident_boundary_right(code, after_cl) {
                                let mut q = after_cl;
                                while q < bytes.len() && bytes[q].is_ascii_whitespace() {
                                    q += 1;
                                }
                                if q < bytes.len() && bytes[q] == b'(' {
                                    let mut r = q + 1;
                                    while r < bytes.len() && bytes[r].is_ascii_whitespace() {
                                        r += 1;
                                    }
                                    if r < bytes.len() && bytes[r] == b')' {
                                        cursor = r + 1;
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                    if cursor == prev {
                        break;
                    }
                }
                if cursor < bytes.len() && bytes[cursor] == b'.' {
                    cursor += 1;
                    while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                        cursor += 1;
                    }
                    if code[cursor..].starts_with("r#") {
                        cursor += 2;
                    }
                    if code[cursor..].starts_with("now") {
                        let after_now = cursor + "now".len();
                        let now_boundary_ok = is_ident_boundary_right(code, after_now);
                        if now_boundary_ok {
                            let mut p = after_now;
                            while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                                p += 1;
                            }
                            if p < bytes.len() && bytes[p] == b'(' {
                                let end_line = byte_offset_to_line(p);
                                record_violation(start_line, end_line);
                                recorded_for_match = true;
                            }
                        }
                    }
                }
            }
        }
    }

    if is_os_boundary_entrypoint {
        return;
    }

    // 2. Scan multi-line UFCS calls `Clock::now(...)`, `C::now(...)`, `<RealClock as Clock>::now(...)`,
    //    including parenthesized reference arguments like `Clock::now((&RealClock))`.
    for clock_name in clock_trait_names {
        let mut ufcs_from = 0usize;
        while let Some(rel_pos) = code[ufcs_from..].find(clock_name.as_str()) {
            let pos = ufcs_from + rel_pos;
            let end = pos + clock_name.len();
            ufcs_from = end;
            let left_ok = is_ident_boundary_left(code, pos);
            let right_ok = is_ident_boundary_right(code, end);
            if !left_ok || !right_ok {
                continue;
            }
            let mut cursor = end;
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            // Allow `<T as Clock>::now(...)` qualified path closing `>`.
            if cursor < bytes.len() && bytes[cursor] == b'>' {
                cursor += 1;
                while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                    cursor += 1;
                }
            }
            if !code[cursor..].starts_with("::") {
                continue;
            }
            cursor += 2;
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            if code[cursor..].starts_with("r#") {
                cursor += 2;
            }
            if !code[cursor..].starts_with("now") {
                continue;
            }
            let after_now = cursor + "now".len();
            if !is_ident_boundary_right(code, after_now) {
                continue;
            }
            cursor = after_now;
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            if cursor < bytes.len() && bytes[cursor] == b'(' {
                let open_paren = cursor;
                let mut depth = 0usize;
                let mut close_paren = None;
                for (i, &b) in bytes.iter().enumerate().skip(open_paren) {
                    if b == b'(' {
                        depth += 1;
                    } else if b == b')' {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            close_paren = Some(i);
                            break;
                        }
                    }
                }
                let Some(close_idx) = close_paren else {
                    continue;
                };
                let arg_slice = &code[open_paren + 1..close_idx];
                let mentions_real_clock_arg = if let Some(span) = enclosing_fn_span(pos) {
                    let (fn_vars, fn_ref_vars) = fn_local_cache.entry(span).or_insert_with(|| {
                        let (seed_consts, seed_const_refs) = collect_enclosing_fn_consts(span);
                        let masked = mask_inner_fns(span);
                        collect_local_real_clock_vars(
                            &masked,
                            real_clock_names,
                            &seed_consts,
                            &seed_const_refs,
                        )
                    });
                    real_clock_names
                        .iter()
                        .chain(file_and_global_consts.iter())
                        .chain(file_and_global_const_refs.iter())
                        .chain(fn_vars.iter())
                        .chain(fn_ref_vars.iter())
                        .any(|rc| code_contains_ident(arg_slice, rc))
                } else {
                    effective_real_clocks
                        .iter()
                        .any(|rc| code_contains_ident(arg_slice, rc))
                        || local_ref_vars
                            .iter()
                            .any(|rv| code_contains_ident(arg_slice, rv))
                };
                if mentions_real_clock_arg {
                    let start_line = byte_offset_to_line(pos);
                    let end_line = byte_offset_to_line(close_idx);
                    record_violation(start_line, end_line);
                }
            } else {
                // Only flag a bare `Clock::now` function item when the enclosing function/scope
                // actually references a RealClock type/alias or RealClock binding (avoids FP on
                // generic helpers like `fn sample<C: Clock>(c: Option<&C>) { c.map(Clock::now) }`).
                let enclosing_span = enclosing_fn_span(pos);
                let scope_slice = if let Some((fs, fe)) = enclosing_span {
                    &code[fs..fe]
                } else {
                    code
                };
                let (outer_consts, outer_const_refs) = if let Some(span) = enclosing_span {
                    collect_enclosing_fn_consts(span)
                } else {
                    (
                        std::collections::BTreeSet::new(),
                        std::collections::BTreeSet::new(),
                    )
                };
                let scope_mentions_rc = real_clock_names
                    .iter()
                    .chain(file_and_global_consts.iter())
                    .chain(file_and_global_const_refs.iter())
                    .chain(outer_consts.iter())
                    .chain(outer_const_refs.iter())
                    .any(|rc| code_contains_ident(scope_slice, rc));
                if scope_mentions_rc {
                    let start_line = byte_offset_to_line(pos);
                    let end_line = byte_offset_to_line(after_now.saturating_sub(1));
                    record_violation(start_line, end_line);
                }
            }
        }
    }
}
fn collect_prod_rs_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    collect_prod_rs_files_inner(dir, 0, out)
}

fn collect_prod_rs_files_inner(
    dir: &Path,
    depth: usize,
    out: &mut Vec<PathBuf>,
) -> Result<(), String> {
    if depth > MAX_DIR_DEPTH {
        return Err(format!(
            "directory traversal depth limit ({MAX_DIR_DEPTH}) exceeded at {}",
            dir.display()
        ));
    }
    if !check_dir_not_symlink(dir)? {
        return Err(format!("not a directory: {}", dir.display()));
    }
    let entries = fs::read_dir(dir).map_err(|e| format!("read_dir failed: {e}"))?;
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("dir entry error: {e}"))?;
        paths.push(entry.path());
    }
    paths.sort();
    for path in paths {
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("symlink_metadata failed for {}: {e}", path.display()))?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            return Err(format!("symlink is forbidden: {}", path.display()));
        }
        if ft.is_dir() {
            collect_prod_rs_files_inner(&path, depth + 1, out)?;
        } else if ft.is_file() {
            if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                out.push(path);
            }
        } else {
            return Err(format!("non-regular file is forbidden: {}", path.display()));
        }
    }
    Ok(())
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_ident_start_or_utf8(b: u8) -> bool {
    is_ident_start(b) || b >= 0x80
}

fn is_ident_start_char(c: char) -> bool {
    c.is_alphabetic() || c == '_'
}

fn is_ident_continue_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_ident_str(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(is_ident_start_char) && chars.all(is_ident_continue_char)
}

fn is_ident_boundary_left(code: &str, pos: usize) -> bool {
    pos == 0
        || code[..pos]
            .chars()
            .next_back()
            .is_none_or(|c| !is_ident_continue_char(c))
}

fn is_ident_boundary_right(code: &str, end: usize) -> bool {
    end >= code.len()
        || code[end..]
            .chars()
            .next()
            .is_none_or(|c| !is_ident_continue_char(c))
}

fn line_has_clock_hygiene_marker_in_comment(raw_line: &str, stripped_line: &str) -> bool {
    if !raw_line.contains(CLOCK_HYGIENE_ALLOW_MARKER) {
        return false;
    }
    let raw_count = raw_line.matches(CLOCK_HYGIENE_ALLOW_MARKER).count();
    let stripped_count = stripped_line.matches(CLOCK_HYGIENE_ALLOW_MARKER).count();
    raw_count > stripped_count
}

fn has_clock_hygiene_marker(
    raw_lines: &[&str],
    stripped_lines: &[&str],
    start_line: usize,
    end_line: usize,
) -> bool {
    if start_line == 0 || start_line > raw_lines.len() {
        return false;
    }
    let last_line = end_line.clamp(start_line, raw_lines.len());
    for (idx, raw_line) in raw_lines
        .iter()
        .enumerate()
        .take(last_line)
        .skip(start_line - 1)
    {
        let stripped_line = stripped_lines.get(idx).copied().unwrap_or("");
        if line_has_clock_hygiene_marker_in_comment(raw_line, stripped_line) {
            return true;
        }
    }
    // Also allow the marker on the immediately preceding non-empty line.
    let mut idx = start_line - 1;
    while idx > 0 {
        idx -= 1;
        if raw_lines[idx].trim().is_empty() {
            continue;
        }
        let raw_line = raw_lines[idx];
        let stripped_line = stripped_lines.get(idx).copied().unwrap_or("");
        return line_has_clock_hygiene_marker_in_comment(raw_line, stripped_line);
    }
    false
}

fn split_top_level_args(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut in_str = false;
    let mut escape = false;
    let mut start = 0usize;
    for (idx, b) in s.bytes().enumerate() {
        if in_str {
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                parts.push(&s[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start < s.len() {
        parts.push(&s[start..]);
    }
    parts
}

fn is_cfg_pred_test_only(pred: &str) -> bool {
    is_cfg_pred_test_only_inner(pred, 0)
}

fn is_cfg_pred_test_only_inner(pred: &str, depth: usize) -> bool {
    if depth > MAX_CFG_DEPTH {
        // Fail closed: deeply nested cfg predicates are never treated as test-only.
        return false;
    }
    if pred == "test" {
        return true;
    }
    if let Some(inner) = pred.strip_prefix("all(").and_then(|s| s.strip_suffix(')')) {
        return split_top_level_args(inner)
            .into_iter()
            .any(|arg| is_cfg_pred_test_only_inner(arg, depth + 1));
    }
    if let Some(inner) = pred.strip_prefix("any(").and_then(|s| s.strip_suffix(')')) {
        let args = split_top_level_args(inner);
        return !args.is_empty()
            && args
                .into_iter()
                .all(|arg| is_cfg_pred_test_only_inner(arg, depth + 1));
    }
    // Never treat `not(...)` or unknown predicates as test-only.
    false
}

pub(crate) fn is_cfg_test_attribute(attr_body: &str) -> bool {
    let compact: String = attr_body.chars().filter(|c| !c.is_whitespace()).collect();
    compact
        .strip_prefix("cfg(")
        .and_then(|s| s.strip_suffix(')'))
        .is_some_and(is_cfg_pred_test_only)
}

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn read_rust_ident(bytes: &[u8], start: usize) -> Option<(&str, usize)> {
    let s = if start + 2 < bytes.len()
        && bytes[start] == b'r'
        && bytes[start + 1] == b'#'
        && is_ident_start_or_utf8(bytes[start + 2])
    {
        start + 2
    } else {
        start
    };
    read_ident(bytes, s)
}

enum TypeRhsTarget<'a> {
    Simple(&'a str),
    Applied(&'a str, Vec<&'a str>),
}

fn strip_grouping_parens(mut s: &str) -> &str {
    s = s.trim();
    while is_outer_delim_pair(s, b'(', b')') {
        let inner = s[1..s.len() - 1].trim();
        if !has_top_level_type_comma(inner) {
            s = inner;
        } else {
            break;
        }
    }
    s
}

fn split_top_level_generic_args(s: &str) -> Vec<&str> {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut args = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut angle = 0usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;

    while i < len {
        if bytes[i] == b'-' && i + 1 < len && bytes[i + 1] == b'>' {
            i += 2;
            continue;
        }
        match bytes[i] {
            b'<' if brace == 0 && bracket == 0 && paren == 0 => angle += 1,
            b'>' if brace == 0 && bracket == 0 && paren == 0 => angle = angle.saturating_sub(1),
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b',' if angle == 0 && paren == 0 && bracket == 0 && brace == 0 => {
                let part = s[start..i].trim();
                if !part.is_empty() {
                    args.push(part);
                }
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    let tail = s[start..].trim();
    if !tail.is_empty() {
        args.push(tail);
    }
    args
}

fn extract_type_param_names(header: &str) -> Vec<(String, Option<String>)> {
    let trimmed = header.trim();
    let Some(open) = trimmed.find('<') else {
        return Vec::new();
    };
    let bytes = trimmed.as_bytes();
    let mut i = open + 1;
    let mut angle = 1usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut close = None;
    while i < bytes.len() {
        if bytes[i] == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'>' {
            i += 2;
            continue;
        }
        match bytes[i] {
            b'<' if brace == 0 && bracket == 0 && paren == 0 => angle += 1,
            b'>' if brace == 0 && bracket == 0 && paren == 0 => {
                angle -= 1;
                if angle == 0 {
                    close = Some(i);
                    break;
                }
            }
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }
    let Some(close_idx) = close else {
        return Vec::new();
    };
    let mut params = Vec::new();
    for raw_param in split_top_level_generic_args(&trimmed[open + 1..close_idx]) {
        let p = raw_param.trim();
        if p.starts_with('\'') {
            continue;
        }
        if let Some((first, first_end)) = read_rust_ident(p.as_bytes(), 0) {
            if first == "const" {
                params.push((String::new(), None));
            } else {
                let pbytes = p.as_bytes();
                let mut k = first_end;
                let mut p_angle = 0usize;
                let mut p_paren = 0usize;
                let mut p_bracket = 0usize;
                let mut p_brace = 0usize;
                let mut default_ty = None;
                while k < pbytes.len() {
                    if pbytes[k] == b'-' && k + 1 < pbytes.len() && pbytes[k + 1] == b'>' {
                        k += 2;
                        continue;
                    }
                    match pbytes[k] {
                        b'<' if p_brace == 0 && p_bracket == 0 && p_paren == 0 => p_angle += 1,
                        b'>' if p_brace == 0 && p_bracket == 0 && p_paren == 0 => {
                            p_angle = p_angle.saturating_sub(1)
                        }
                        b'(' => p_paren += 1,
                        b')' => p_paren = p_paren.saturating_sub(1),
                        b'[' => p_bracket += 1,
                        b']' => p_bracket = p_bracket.saturating_sub(1),
                        b'{' => p_brace += 1,
                        b'}' => p_brace = p_brace.saturating_sub(1),
                        b'=' if p_angle == 0 && p_paren == 0 && p_bracket == 0 && p_brace == 0 => {
                            let def = p[k + 1..].trim();
                            if !def.is_empty() {
                                default_ty = Some(def.to_string());
                            }
                            break;
                        }
                        _ => {}
                    }
                    k += 1;
                }
                params.push((first.to_string(), default_ty));
            }
        }
    }
    params
}

fn find_matching_angle(bytes: &[u8], open_pos: usize) -> Option<usize> {
    let len = bytes.len();
    let mut j = open_pos + 1;
    let mut angle = 1usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    while j < len {
        if bytes[j] == b'-' && j + 1 < len && bytes[j + 1] == b'>' {
            j += 2;
            continue;
        }
        match bytes[j] {
            b'<' if brace == 0 && bracket == 0 && paren == 0 => angle += 1,
            b'>' if brace == 0 && bracket == 0 && paren == 0 => {
                angle -= 1;
                if angle == 0 {
                    return Some(j);
                }
            }
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            _ => {}
        }
        j += 1;
    }
    None
}

fn extract_type_rhs_target(raw_rhs: &str) -> Option<TypeRhsTarget<'_>> {
    let rhs = strip_grouping_parens(raw_rhs);
    if rhs.is_empty() {
        return None;
    }
    let bytes = rhs.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    // Tuple `(A, B)` / `()`, slice/array `[T]`, reference `&T`, raw pointer `*const T`, never `!`.
    if matches!(bytes[0], b'(' | b'[' | b'&' | b'*' | b'!') {
        return None;
    }

    if bytes[0] == b'<' {
        let close = find_matching_angle(bytes, 0)?;
        i = skip_ws(bytes, close + 1);
        if i + 1 >= len || bytes[i] != b':' || bytes[i + 1] != b':' {
            return None;
        }
        i = skip_ws(bytes, i + 2);
    } else if i + 1 < len && bytes[i] == b':' && bytes[i + 1] == b':' {
        i = skip_ws(bytes, i + 2);
    }

    let mut last_seg: Option<&str>;
    let mut last_args: Vec<&str> = Vec::new();
    let mut seg_count = 0usize;

    loop {
        if i >= len || !is_ident_start_or_utf8(bytes[i]) {
            return None;
        }
        let is_raw = i + 2 < len
            && bytes[i] == b'r'
            && bytes[i + 1] == b'#'
            && is_ident_start_or_utf8(bytes[i + 2]);
        let (seg, seg_end) = read_rust_ident(bytes, i)?;
        if seg_count == 0
            && !is_raw
            && matches!(seg, "dyn" | "impl" | "fn" | "unsafe" | "extern" | "for")
        {
            return None;
        }
        seg_count += 1;
        last_seg = Some(seg);
        last_args.clear();
        i = skip_ws(bytes, seg_end);

        if i < len && bytes[i] == b'<' {
            let close = find_matching_angle(bytes, i)?;
            let inner = &rhs[i + 1..close];
            last_args = split_top_level_generic_args(inner)
                .into_iter()
                .filter(|arg| !arg.trim_start().starts_with('\''))
                .collect();
            i = skip_ws(bytes, close + 1);
        } else if i + 1 < len && bytes[i] == b':' && bytes[i + 1] == b':' {
            let after_colons = skip_ws(bytes, i + 2);
            if after_colons < len && bytes[after_colons] == b'<' {
                let close = find_matching_angle(bytes, after_colons)?;
                let inner = &rhs[after_colons + 1..close];
                last_args = split_top_level_generic_args(inner)
                    .into_iter()
                    .filter(|arg| !arg.trim_start().starts_with('\''))
                    .collect();
                i = skip_ws(bytes, close + 1);
            }
        }

        if i + 1 < len && bytes[i] == b':' && bytes[i + 1] == b':' {
            i = skip_ws(bytes, i + 2);
            continue;
        }
        break;
    }

    if i < len {
        let trailing_is_where = matches!(read_ident(bytes, i), Some(("where", _)));
        if !trailing_is_where {
            return None;
        }
    }

    let root = last_seg?;
    if last_args.is_empty() {
        Some(TypeRhsTarget::Simple(root))
    } else {
        Some(TypeRhsTarget::Applied(root, last_args))
    }
}

struct GenericAliasApp {
    alias_name: String,
    type_params: Vec<(String, Option<String>)>,
    ctor: String,
    args: Vec<String>,
}

fn record_type_alias_rhs(
    alias_name: &str,
    type_params: &[(String, Option<String>)],
    rhs: &str,
    active_impl_target: Option<&str>,
    pairs: &mut Vec<(String, String)>,
    transparent_generics: &mut std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<usize, Option<String>>,
    >,
    generic_apps: &mut Vec<GenericAliasApp>,
) {
    let trimmed_rhs = strip_grouping_parens(rhs);
    if trimmed_rhs.starts_with('<') {
        let rb = trimmed_rhs.as_bytes();
        if let Some(close) = find_matching_angle(rb, 0) {
            let inside = &trimmed_rhs[1..close];
            let self_ty = split_qualified_self_type(inside);
            if !self_ty.is_empty() && self_ty != trimmed_rhs {
                record_type_alias_rhs(
                    alias_name,
                    type_params,
                    self_ty,
                    active_impl_target,
                    pairs,
                    transparent_generics,
                    generic_apps,
                );
            }
        }
    }
    let Some(target) = extract_type_rhs_target(rhs) else {
        return;
    };
    match target {
        TypeRhsTarget::Simple(tok) => {
            if tok == "Self" {
                if let Some(impl_target) = active_impl_target {
                    record_type_alias_rhs(
                        alias_name,
                        &[],
                        impl_target,
                        None,
                        pairs,
                        transparent_generics,
                        generic_apps,
                    );
                }
            } else if let Some(param_idx) = type_params
                .iter()
                .position(|(p, _)| !p.is_empty() && p == tok)
            {
                let default_ty = type_params[param_idx].1.clone();
                let entry = transparent_generics
                    .entry(alias_name.to_string())
                    .or_default();
                match entry.get_mut(&param_idx) {
                    None => {
                        entry.insert(param_idx, default_ty.clone());
                    }
                    Some(existing @ None) if default_ty.is_some() => {
                        *existing = default_ty.clone();
                    }
                    _ => {}
                }
                if let Some(def_ty) = default_ty {
                    record_type_alias_rhs(
                        alias_name,
                        &[],
                        &def_ty,
                        active_impl_target,
                        pairs,
                        transparent_generics,
                        generic_apps,
                    );
                }
            } else if !tok.is_empty() && tok != alias_name {
                pairs.push((alias_name.to_string(), tok.to_string()));
            }
        }
        TypeRhsTarget::Applied(ctor, args) => {
            let resolved_args: Vec<String> = args
                .into_iter()
                .map(|arg| {
                    if strip_grouping_parens(arg) == "Self" {
                        active_impl_target.unwrap_or(arg).to_string()
                    } else {
                        arg.to_string()
                    }
                })
                .collect();
            generic_apps.push(GenericAliasApp {
                alias_name: alias_name.to_string(),
                type_params: type_params.to_vec(),
                ctor: ctor.to_string(),
                args: resolved_args,
            });
        }
    }
}

fn finalize_generic_alias_apps(
    pairs: &mut Vec<(String, String)>,
    transparent_generics: &mut std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<usize, Option<String>>,
    >,
    generic_apps: &[GenericAliasApp],
) {
    // Fixed-point loop propagating transparent generic aliases through direct alias `pairs`
    // (e.g. `use m::Id as IdAlias`) and multi-step `generic_apps` (e.g. `type Wrap<T> = Id<T>`)
    // before resolving concrete applications.
    let mut changed = true;
    while changed {
        changed = false;
        for (alias, target) in pairs.iter() {
            if let Some(indices) = transparent_generics.get(target).cloned() {
                let entry = transparent_generics.entry(alias.clone()).or_default();
                for (idx, def_ty) in indices {
                    match entry.get_mut(&idx) {
                        None => {
                            entry.insert(idx, def_ty);
                            changed = true;
                        }
                        Some(existing @ None) if def_ty.is_some() => {
                            *existing = def_ty;
                            changed = true;
                        }
                        _ => {}
                    }
                }
            }
        }
        for app in generic_apps {
            if app.type_params.is_empty() {
                continue;
            }
            let mut worklist: Vec<(String, Vec<String>, usize)> =
                vec![(app.ctor.clone(), app.args.clone(), 0)];
            while let Some((cur_ctor, cur_args, depth)) = worklist.pop() {
                if depth >= 16 {
                    continue;
                }
                let Some(indices) = transparent_generics.get(&cur_ctor).cloned() else {
                    continue;
                };
                for (param_idx, default_ty) in indices {
                    let Some(arg_str) = cur_args.get(param_idx).or(default_ty.as_ref()) else {
                        continue;
                    };
                    let Some(parsed) = extract_type_rhs_target(arg_str) else {
                        continue;
                    };
                    match parsed {
                        TypeRhsTarget::Simple(tok) => {
                            if let Some(outer_idx) = app
                                .type_params
                                .iter()
                                .position(|(p, _)| !p.is_empty() && p == tok)
                            {
                                let outer_def = app.type_params[outer_idx].1.clone();
                                let entry = transparent_generics
                                    .entry(app.alias_name.clone())
                                    .or_default();
                                match entry.get_mut(&outer_idx) {
                                    None => {
                                        entry.insert(outer_idx, outer_def);
                                        changed = true;
                                    }
                                    Some(existing @ None) if outer_def.is_some() => {
                                        *existing = outer_def;
                                        changed = true;
                                    }
                                    _ => {}
                                }
                            }
                        }
                        TypeRhsTarget::Applied(next_ctor, next_args) => {
                            worklist.push((
                                next_ctor.to_string(),
                                next_args.into_iter().map(String::from).collect(),
                                depth + 1,
                            ));
                        }
                    }
                }
            }
        }
    }

    // Propagate any default type arguments of transparent generic aliases as fallback targets.
    for (alias_name, indices) in transparent_generics.iter() {
        for default_ty in indices.values().flatten() {
            let mut worklist: Vec<(String, usize)> = vec![(default_ty.clone(), 0)];
            while let Some((ty_str, depth)) = worklist.pop() {
                if depth >= 16 {
                    continue;
                }
                let Some(parsed) = extract_type_rhs_target(&ty_str) else {
                    continue;
                };
                match parsed {
                    TypeRhsTarget::Simple(tok) => {
                        if !tok.is_empty() && tok != alias_name {
                            pairs.push((alias_name.clone(), tok.to_string()));
                        }
                    }
                    TypeRhsTarget::Applied(next_ctor, next_args) => {
                        let explicit_transparent =
                            !next_args.is_empty() && transparent_generics.contains_key(next_ctor);
                        if !explicit_transparent && !next_ctor.is_empty() && next_ctor != alias_name
                        {
                            pairs.push((alias_name.clone(), next_ctor.to_string()));
                        }
                        if let Some(inner_indices) = transparent_generics.get(next_ctor) {
                            for (&p_idx, inner_def) in inner_indices {
                                if let Some(arg) =
                                    next_args.get(p_idx).copied().or(inner_def.as_deref())
                                {
                                    worklist.push((arg.to_string(), depth + 1));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    for app in generic_apps {
        let explicit_transparent =
            !app.args.is_empty() && transparent_generics.contains_key(&app.ctor);
        if !explicit_transparent
            && !app.ctor.is_empty()
            && app.ctor != app.alias_name
            && !app.type_params.iter().any(|(p, _)| p == &app.ctor)
        {
            pairs.push((app.alias_name.clone(), app.ctor.clone()));
        }
        let mut worklist: Vec<(String, Vec<String>, usize)> =
            vec![(app.ctor.clone(), app.args.clone(), 0)];
        while let Some((cur_ctor, cur_args, depth)) = worklist.pop() {
            if depth >= 16 {
                continue;
            }
            let Some(indices) = transparent_generics.get(&cur_ctor) else {
                continue;
            };
            for (&param_idx, default_ty) in indices {
                let Some(arg_str) = cur_args.get(param_idx).or(default_ty.as_ref()) else {
                    continue;
                };
                let Some(parsed) = extract_type_rhs_target(arg_str) else {
                    continue;
                };
                match parsed {
                    TypeRhsTarget::Simple(tok) => {
                        if !tok.is_empty()
                            && tok != app.alias_name
                            && !app.type_params.iter().any(|(p, _)| p == tok)
                        {
                            pairs.push((app.alias_name.clone(), tok.to_string()));
                        }
                    }
                    TypeRhsTarget::Applied(next_ctor, next_args) => {
                        let explicit_transparent =
                            !next_args.is_empty() && transparent_generics.contains_key(next_ctor);
                        if !explicit_transparent
                            && !next_ctor.is_empty()
                            && next_ctor != app.alias_name
                            && !app.type_params.iter().any(|(p, _)| p == next_ctor)
                        {
                            pairs.push((app.alias_name.clone(), next_ctor.to_string()));
                        }
                        worklist.push((
                            next_ctor.to_string(),
                            next_args.into_iter().map(String::from).collect(),
                            depth + 1,
                        ));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
fn collect_instant_alias_pairs(preprocessed: &str, pairs: &mut Vec<(String, String)>) {
    let mut transparent_generics = std::collections::BTreeMap::new();
    let mut generic_apps = Vec::new();
    collect_instant_alias_info(
        preprocessed,
        pairs,
        &mut transparent_generics,
        &mut generic_apps,
    );
    finalize_generic_alias_apps(pairs, &mut transparent_generics, &generic_apps);
}

fn collect_instant_alias_info(
    preprocessed: &str,
    pairs: &mut Vec<(String, String)>,
    transparent_generics: &mut std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<usize, Option<String>>,
    >,
    generic_apps: &mut Vec<GenericAliasApp>,
) {
    let bytes = preprocessed.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let has_type = preprocessed.contains("type");
    let mut brace_depth = 0usize;
    let mut pending_impl_target: Option<(usize, &str)> = None;
    let mut active_impl_targets: Vec<(usize, &str)> = Vec::new();

    while i < len {
        if bytes[i] == b'{' {
            if let Some((brace_idx, target)) = pending_impl_target.take() {
                if brace_idx == i {
                    active_impl_targets.push((brace_depth, target));
                } else {
                    pending_impl_target = Some((brace_idx, target));
                }
            }
            brace_depth += 1;
            i += 1;
            continue;
        }
        if bytes[i] == b'}' {
            brace_depth = brace_depth.saturating_sub(1);
            if active_impl_targets
                .last()
                .is_some_and(|(d, _)| *d == brace_depth)
            {
                active_impl_targets.pop();
            }
            i += 1;
            continue;
        }
        if is_ident_start(bytes[i]) {
            let start = i;
            let Some((ident, end)) = read_ident(bytes, start) else {
                i += 1;
                continue;
            };
            let prev_is_ident = start > 0 && is_ident_continue(bytes[start - 1]);
            i = end;
            if prev_is_ident {
                continue;
            }
            if has_type && ident == "impl" && pending_impl_target.is_none() {
                if let Some((target, brace_idx)) = extract_impl_header_target(bytes, end) {
                    pending_impl_target = Some((brace_idx, target));
                }
                continue;
            }
            if ident == "type" {
                let p_name = skip_ws(bytes, end);
                let Some((alias_name, after_name)) = read_rust_ident(bytes, p_name) else {
                    continue;
                };
                let mut j = after_name;
                let mut angle = 0usize;
                let mut paren = 0usize;
                let mut bracket = 0usize;
                let mut brace = 0usize;
                let mut eq_pos = None;
                while j < len {
                    let b = bytes[j];
                    if b == b'-' && j + 1 < len && bytes[j + 1] == b'>' {
                        j += 2;
                        continue;
                    }
                    match b {
                        b'<' if brace == 0 && bracket == 0 && paren == 0 => angle += 1,
                        b'>' if brace == 0 && bracket == 0 && paren == 0 => {
                            angle = angle.saturating_sub(1)
                        }
                        b'(' => paren += 1,
                        b')' => paren = paren.saturating_sub(1),
                        b'[' => bracket += 1,
                        b']' => bracket = bracket.saturating_sub(1),
                        b'{' if angle == 0 && paren == 0 && bracket == 0 && brace == 0 => break,
                        b'{' => brace += 1,
                        b'}' => brace = brace.saturating_sub(1),
                        b'=' if angle == 0 && paren == 0 && bracket == 0 && brace == 0 => {
                            eq_pos = Some(j);
                            break;
                        }
                        b';' if angle == 0 && paren == 0 && bracket == 0 && brace == 0 => break,
                        _ => {}
                    }
                    j += 1;
                }
                let Some(eq_idx) = eq_pos else {
                    continue;
                };
                let type_params = extract_type_param_names(&preprocessed[after_name..eq_idx]);
                let rhs_start = eq_idx + 1;
                let mut k = rhs_start;
                let mut r_angle = 0usize;
                let mut r_paren = 0usize;
                let mut r_bracket = 0usize;
                let mut r_brace = 0usize;
                let mut semi_pos = None;
                while k < len {
                    let b = bytes[k];
                    if b == b'-' && k + 1 < len && bytes[k + 1] == b'>' {
                        k += 2;
                        continue;
                    }
                    match b {
                        b'<' if r_brace == 0 && r_bracket == 0 && r_paren == 0 => r_angle += 1,
                        b'>' if r_brace == 0 && r_bracket == 0 && r_paren == 0 => {
                            r_angle = r_angle.saturating_sub(1)
                        }
                        b'(' => r_paren += 1,
                        b')' => r_paren = r_paren.saturating_sub(1),
                        b'[' => r_bracket += 1,
                        b']' => r_bracket = r_bracket.saturating_sub(1),
                        b'{' => r_brace += 1,
                        b'}' => r_brace = r_brace.saturating_sub(1),
                        b';' if r_angle == 0 && r_paren == 0 && r_bracket == 0 && r_brace == 0 => {
                            semi_pos = Some(k);
                            break;
                        }
                        _ => {}
                    }
                    k += 1;
                }
                if let Some(semi) = semi_pos {
                    if alias_name != "_" {
                        let rhs = preprocessed[rhs_start..semi].trim();
                        let active_impl_target = active_impl_targets.last().map(|(_, t)| *t);
                        record_type_alias_rhs(
                            alias_name,
                            &type_params,
                            rhs,
                            active_impl_target,
                            pairs,
                            transparent_generics,
                            generic_apps,
                        );
                    }
                    i = semi + 1;
                }
            } else if ident == "use" {
                let p_tree = skip_ws(bytes, end);
                if p_tree >= len || bytes[p_tree] == b'<' {
                    continue;
                }
                let mut j = p_tree;
                let mut brace = 0usize;
                let mut semi_pos = None;
                while j < len {
                    match bytes[j] {
                        b'{' => brace += 1,
                        b'}' => {
                            if brace == 0 {
                                break;
                            }
                            brace -= 1;
                        }
                        b';' if brace == 0 => {
                            semi_pos = Some(j);
                            break;
                        }
                        b'(' | b'=' if brace == 0 => break,
                        _ => {}
                    }
                    j += 1;
                }
                if let Some(semi) = semi_pos {
                    let tree = &bytes[p_tree..semi];
                    let mut ti = 0usize;
                    let mut prev_ident: Option<&str> = None;
                    while ti < tree.len() {
                        if is_ident_start_or_utf8(tree[ti]) {
                            let is_raw = ti + 2 < tree.len()
                                && tree[ti] == b'r'
                                && tree[ti + 1] == b'#'
                                && is_ident_start_or_utf8(tree[ti + 2]);
                            if let Some((tok, tend)) = read_rust_ident(tree, ti) {
                                if !is_raw && tok == "as" {
                                    let p_alias = skip_ws(tree, tend);
                                    if let Some((alias, after_alias)) =
                                        read_rust_ident(tree, p_alias)
                                    {
                                        if let Some(orig) = prev_ident {
                                            if orig != "self" && alias != "_" {
                                                pairs.push((alias.to_string(), orig.to_string()));
                                            }
                                        }
                                        prev_ident = None;
                                        ti = after_alias;
                                        continue;
                                    }
                                } else {
                                    prev_ident = Some(tok);
                                }
                                ti = tend;
                                continue;
                            }
                        } else if matches!(tree[ti], b',' | b'{' | b'}' | b'*') {
                            prev_ident = None;
                        }
                        ti += 1;
                    }
                    i = semi + 1;
                }
            }
        } else {
            i += 1;
        }
    }
}

fn resolve_named_aliases(
    pairs: &[(String, String)],
    seed: &str,
) -> std::collections::BTreeSet<String> {
    let mut aliases = std::collections::BTreeSet::new();
    let mut changed = true;
    while changed {
        changed = false;
        for (alias, target) in pairs {
            if (target == seed || aliases.contains(target)) && aliases.insert(alias.clone()) {
                changed = true;
            }
        }
    }
    aliases
}

fn resolve_instant_aliases(pairs: &[(String, String)]) -> std::collections::BTreeSet<String> {
    resolve_named_aliases(pairs, "Instant")
}

fn read_ident(bytes: &[u8], start: usize) -> Option<(&str, usize)> {
    if start >= bytes.len() {
        return None;
    }
    let s = std::str::from_utf8(&bytes[start..]).ok()?;
    let mut chars = s.char_indices();
    let (_, first) = chars.next()?;
    if !is_ident_start_char(first) {
        return None;
    }
    let mut len = first.len_utf8();
    for (idx, c) in chars {
        if is_ident_continue_char(c) {
            len = idx + c.len_utf8();
        } else {
            break;
        }
    }
    Some((&s[..len], start + len))
}

fn extract_impl_header_target(bytes: &[u8], after_impl: usize) -> Option<(&str, usize)> {
    let len = bytes.len();
    let mut j = after_impl;
    let mut angle = 0usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut for_end: Option<usize> = None;
    let mut target_end: Option<usize> = None;
    let mut body_brace: Option<usize> = None;

    while j < len {
        if j + 1 < len && bytes[j] == b'/' && bytes[j + 1] == b'/' {
            j += 2;
            while j < len && bytes[j] != b'\n' {
                j += 1;
            }
            continue;
        }
        if j + 1 < len && bytes[j] == b'/' && bytes[j + 1] == b'*' {
            j += 2;
            let mut cdepth = 1usize;
            while j < len && cdepth > 0 {
                if j + 1 < len && bytes[j] == b'/' && bytes[j + 1] == b'*' {
                    cdepth += 1;
                    j += 2;
                } else if j + 1 < len && bytes[j] == b'*' && bytes[j + 1] == b'/' {
                    cdepth -= 1;
                    j += 2;
                } else {
                    j += 1;
                }
            }
            continue;
        }
        if bytes[j] == b'"' {
            j += 1;
            while j < len {
                if bytes[j] == b'\\' && j + 1 < len {
                    j += 2;
                } else if bytes[j] == b'"' {
                    j += 1;
                    break;
                } else {
                    j += 1;
                }
            }
            continue;
        }
        if bytes[j] == b'\'' && j + 2 < len {
            if bytes[j + 1] == b'\\' {
                let mut k = j + 2;
                let limit = (j + 16).min(len);
                let mut closed = false;
                while k < limit && bytes[k] != b'\n' {
                    if bytes[k] == b'\'' {
                        j = k + 1;
                        closed = true;
                        break;
                    }
                    k += 1;
                }
                if closed {
                    continue;
                }
            } else if bytes[j + 1] != b'\'' && bytes[j + 1] != b'\n' {
                if bytes[j + 1] < 0x80 && bytes[j + 2] == b'\'' {
                    j += 3;
                    continue;
                } else if let Some(ch) = std::str::from_utf8(&bytes[j + 1..])
                    .ok()
                    .and_then(|s| s.chars().next())
                {
                    let ch_end = j + 1 + ch.len_utf8();
                    if ch_end < len && bytes[ch_end] == b'\'' {
                        j = ch_end + 1;
                        continue;
                    }
                }
            }
        }
        if j + 1 < len
            && ((bytes[j] == b'-' && bytes[j + 1] == b'>')
                || (bytes[j] == b'=' && bytes[j + 1] == b'>'))
        {
            j += 2;
            continue;
        }
        match bytes[j] {
            b'<' if brace == 0 && bracket == 0 && paren == 0 => {
                if j + 1 < len && (bytes[j + 1] == b'=' || bytes[j + 1] == b'<') {
                    j += 2;
                } else {
                    angle += 1;
                    j += 1;
                }
            }
            b'>' if brace == 0 && bracket == 0 && paren == 0 => {
                if angle > 0 {
                    angle -= 1;
                    j += 1;
                } else if j + 1 < len && (bytes[j + 1] == b'=' || bytes[j + 1] == b'>') {
                    j += 2;
                } else {
                    j += 1;
                }
            }
            b'(' => {
                paren += 1;
                j += 1;
            }
            b')' => {
                paren = paren.saturating_sub(1);
                j += 1;
            }
            b'[' => {
                bracket += 1;
                j += 1;
            }
            b']' => {
                bracket = bracket.saturating_sub(1);
                j += 1;
            }
            b'{' => {
                if angle == 0 && paren == 0 && bracket == 0 && brace == 0 {
                    if target_end.is_none() {
                        target_end = Some(j);
                    }
                    body_brace = Some(j);
                    break;
                }
                brace += 1;
                j += 1;
            }
            b'}' => {
                brace = brace.saturating_sub(1);
                j += 1;
            }
            b';' if angle == 0 && paren == 0 && bracket == 0 && brace == 0 => {
                return None;
            }
            b if is_ident_start_or_utf8(b) => {
                let is_raw = j + 2 < len
                    && bytes[j] == b'r'
                    && bytes[j + 1] == b'#'
                    && is_ident_start_or_utf8(bytes[j + 2]);
                if let Some((tok, end)) = read_rust_ident(bytes, j) {
                    if angle == 0
                        && paren == 0
                        && bracket == 0
                        && brace == 0
                        && !is_raw
                        && target_end.is_none()
                    {
                        if tok == "for" {
                            let after_ws = skip_ws(bytes, end);
                            let is_hrtb = after_ws < len && bytes[after_ws] == b'<' && {
                                let inner = skip_ws(bytes, after_ws + 1);
                                inner < len && bytes[inner] == b'\''
                            };
                            if !is_hrtb {
                                for_end = Some(end);
                            }
                        } else if tok == "where" {
                            target_end = Some(j);
                        }
                    }
                    j = end;
                } else {
                    j += 1;
                }
            }
            _ => {
                j += 1;
            }
        }
    }

    let (Some(start), Some(end), Some(brace_idx)) = (for_end, target_end, body_brace) else {
        return None;
    };
    let Ok(raw_target) = std::str::from_utf8(&bytes[start..end]) else {
        return None;
    };
    Some((strip_grouping_parens(raw_target), brace_idx))
}

fn impl_header_targets_instant(
    bytes: &[u8],
    after_impl: usize,
    instant_aliases: &std::collections::BTreeSet<String>,
) -> Option<usize> {
    let (target, brace_idx) = extract_impl_header_target(bytes, after_impl)?;
    let target_bytes = target.as_bytes();
    let mut ti = 0usize;
    while ti < target_bytes.len() {
        if is_ident_start_or_utf8(target_bytes[ti]) {
            let is_raw = ti + 2 < target_bytes.len()
                && target_bytes[ti] == b'r'
                && target_bytes[ti + 1] == b'#'
                && is_ident_start_or_utf8(target_bytes[ti + 2]);
            if let Some((ident, tend)) = read_rust_ident(target_bytes, ti) {
                let is_kw = !is_raw
                    && matches!(
                        ident,
                        "as" | "dyn"
                            | "impl"
                            | "for"
                            | "where"
                            | "mut"
                            | "const"
                            | "fn"
                            | "unsafe"
                            | "extern"
                            | "pub"
                            | "crate"
                            | "super"
                            | "self"
                            | "Self"
                    );
                if !is_kw && (ident == "Instant" || instant_aliases.contains(ident)) {
                    return Some(brace_idx);
                }
                ti = tend;
                continue;
            }
        }
        ti += 1;
    }
    None
}

fn transparent_generic_arg_resolves_to_instant(
    raw_arg: &str,
    instant_aliases: &std::collections::BTreeSet<String>,
    transparent_generics: &std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<usize, Option<String>>,
    >,
    depth: usize,
) -> bool {
    if depth > 16 {
        return false;
    }
    let trimmed = strip_grouping_parens(raw_arg).trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with('<') {
        if let Some(close) = find_matching_angle(trimmed.as_bytes(), 0) {
            let self_ty = split_qualified_self_type(&trimmed[1..close]);
            if !self_ty.is_empty() && self_ty != trimmed {
                return transparent_generic_arg_resolves_to_instant(
                    self_ty,
                    instant_aliases,
                    transparent_generics,
                    depth + 1,
                );
            }
        }
    }
    // Separate head path from optional `<...>` / `::<...>` generic arguments.
    let bytes = trimmed.as_bytes();
    let lt_pos = bytes.iter().position(|&b| b == b'<');
    let head_raw = match lt_pos {
        Some(lp) => trimmed[..lp].trim_end().trim_end_matches("::").trim(),
        None => trimmed,
    };
    let head_last = head_raw
        .rsplit("::")
        .next()
        .unwrap_or(head_raw)
        .trim()
        .trim_start_matches("r#");
    if head_last == "Instant" {
        return true;
    }
    if let Some(param_map) = transparent_generics.get(head_last) {
        let mut has_explicit_args = false;
        let supplied_args: Vec<&str> = if let Some(lp) = lt_pos {
            if let Some(close) = find_matching_angle(bytes, lp) {
                has_explicit_args = true;
                split_top_level_generic_args(&trimmed[lp + 1..close])
                    .into_iter()
                    .filter(|arg| !arg.trim_start().starts_with('\''))
                    .collect()
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        for (&pidx, default_opt) in param_map {
            let candidate = supplied_args.get(pidx).copied().or(default_opt.as_deref());
            if let Some(arg) = candidate {
                if transparent_generic_arg_resolves_to_instant(
                    arg,
                    instant_aliases,
                    transparent_generics,
                    depth + 1,
                ) {
                    return true;
                }
            }
        }
        if has_explicit_args {
            return false;
        }
    }
    if instant_aliases.contains(head_last) {
        return true;
    }
    false
}

/// Scans a single Rust source file for forbidden `Instant::now` calls.
#[cfg(test)]
fn scan_rust_source_for_instant_now(
    rel_path: &str,
    content: &str,
    preprocessed_opt: Option<&str>,
    instant_aliases: &std::collections::BTreeSet<String>,
    violations: &mut Vec<ClockViolation>,
) {
    let empty_generics = std::collections::BTreeMap::new();
    scan_rust_source_for_instant_now_with_generics(
        rel_path,
        content,
        preprocessed_opt,
        instant_aliases,
        &empty_generics,
        violations,
    );
}

fn scan_rust_source_for_instant_now_with_generics(
    rel_path: &str,
    content: &str,
    preprocessed_opt: Option<&str>,
    instant_aliases: &std::collections::BTreeSet<String>,
    transparent_generics: &std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<usize, Option<String>>,
    >,
    violations: &mut Vec<ClockViolation>,
) {
    let has_any_alias = instant_aliases
        .iter()
        .any(|alias| content.contains(alias.as_str()));
    let has_any_transparent = transparent_generics
        .keys()
        .any(|alias| content.contains(alias.as_str()));
    if !content.contains("Instant")
        && !content.contains("elapsed")
        && !has_any_alias
        && !has_any_transparent
    {
        return;
    }
    let mut lines: Option<Vec<&str>> = None;
    let comment_stripped = content
        .contains(CLOCK_HYGIENE_ALLOW_MARKER)
        .then(|| preprocess_rust_source(content, false, false));
    let mut comment_stripped_lines: Option<Vec<&str>> = None;
    let preprocessed_owned;
    let preprocessed = match preprocessed_opt {
        Some(p) => p,
        None => {
            preprocessed_owned = preprocess_rust_source(content, true, true);
            &preprocessed_owned
        }
    };
    let bytes = preprocessed.as_bytes();
    let len = bytes.len();
    let is_traits_rs = rel_path == REAL_CLOCK_TRAITS_REL_PATH;

    let mut i = 0usize;
    let mut line_num = 1usize;
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;

    let mut pending_real_clock_impl = false;
    let mut in_real_clock_impl_until_depth: Option<usize> = None;

    let mut pending_real_clock_inherent = false;
    let mut in_real_clock_inherent_until_depth: Option<usize> = None;

    let mut pending_monotonic_now = false;
    let mut in_monotonic_now_until_depth: Option<usize> = None;

    let mut pending_instant_impl_brace: Option<usize> = None;
    let mut in_instant_impl_until_depth: Option<usize> = None;

    while i < len {
        match bytes[i] {
            b'\n' => {
                line_num += 1;
                i += 1;
            }
            b'(' => {
                paren_depth += 1;
                i += 1;
            }
            b')' => {
                paren_depth = paren_depth.saturating_sub(1);
                i += 1;
            }
            b'[' => {
                bracket_depth += 1;
                i += 1;
            }
            b']' => {
                bracket_depth = bracket_depth.saturating_sub(1);
                i += 1;
            }
            b'{' => {
                if paren_depth == 0 && bracket_depth == 0 {
                    if pending_real_clock_impl {
                        in_real_clock_impl_until_depth = Some(brace_depth);
                        pending_real_clock_impl = false;
                    }
                    if pending_real_clock_inherent {
                        in_real_clock_inherent_until_depth = Some(brace_depth);
                        pending_real_clock_inherent = false;
                    }
                    if pending_monotonic_now {
                        in_monotonic_now_until_depth = Some(brace_depth);
                        pending_monotonic_now = false;
                    }
                }
                if pending_instant_impl_brace == Some(i) {
                    if in_instant_impl_until_depth.is_none() {
                        in_instant_impl_until_depth = Some(brace_depth);
                    }
                    pending_instant_impl_brace = None;
                }
                brace_depth += 1;
                i += 1;
            }
            b'}' => {
                brace_depth = brace_depth.saturating_sub(1);
                if in_real_clock_impl_until_depth == Some(brace_depth) {
                    in_real_clock_impl_until_depth = None;
                }
                if in_real_clock_inherent_until_depth == Some(brace_depth) {
                    in_real_clock_inherent_until_depth = None;
                }
                if in_monotonic_now_until_depth == Some(brace_depth) {
                    in_monotonic_now_until_depth = None;
                }
                if in_instant_impl_until_depth == Some(brace_depth) {
                    in_instant_impl_until_depth = None;
                }
                i += 1;
            }
            b';' => {
                if paren_depth == 0 && bracket_depth == 0 {
                    pending_monotonic_now = false;
                    pending_real_clock_impl = false;
                    pending_real_clock_inherent = false;
                }
                i += 1;
            }
            b if is_ident_start_or_utf8(b) => {
                let start = i;
                let Some((ident, end)) = read_ident(bytes, start) else {
                    i += 1;
                    continue;
                };
                i = end;

                if is_traits_rs {
                    if ident == "impl" {
                        let p1 = skip_ws(bytes, end);
                        if let Some((first, e1)) = read_ident(bytes, p1) {
                            if first == "Clock" {
                                let p2 = skip_ws(bytes, e1);
                                if let Some(("for", e2)) = read_ident(bytes, p2) {
                                    let p3 = skip_ws(bytes, e2);
                                    if let Some(("RealClock", _)) = read_ident(bytes, p3) {
                                        pending_real_clock_impl = true;
                                    }
                                }
                            } else if first == "RealClock" {
                                pending_real_clock_inherent = true;
                            }
                        }
                    } else if ident == "fn" && in_real_clock_inherent_until_depth.is_some() {
                        let p1 = skip_ws(bytes, end);
                        if let Some(("monotonic_now", _)) = read_ident(bytes, p1) {
                            pending_monotonic_now = true;
                        }
                    }
                }

                if ident == "impl" && pending_instant_impl_brace.is_none() {
                    pending_instant_impl_brace =
                        impl_header_targets_instant(bytes, end, instant_aliases);
                }

                let transparent_match_end: (Option<usize>, bool) =
                    if let Some(param_map) = transparent_generics.get(ident) {
                        let p0 = skip_ws(bytes, end);
                        let lt_opt = if p0 < len && bytes[p0] == b'<' {
                            Some(p0)
                        } else if p0 + 1 < len && bytes[p0] == b':' && bytes[p0 + 1] == b':' {
                            let ac = skip_ws(bytes, p0 + 2);
                            if ac < len && bytes[ac] == b'<' {
                                Some(ac)
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        if let Some(lt) = lt_opt {
                            if let Some(close_gt) = find_matching_angle(bytes, lt) {
                                let args: Vec<&str> =
                                    split_top_level_generic_args(&preprocessed[lt + 1..close_gt])
                                        .into_iter()
                                        .filter(|arg| !arg.trim_start().starts_with('\''))
                                        .collect();
                                let matches = param_map.iter().any(|(&pidx, default_opt)| {
                                    args.get(pidx)
                                        .copied()
                                        .or(default_opt.as_deref())
                                        .is_some_and(|arg| {
                                            transparent_generic_arg_resolves_to_instant(
                                                arg,
                                                instant_aliases,
                                                transparent_generics,
                                                0,
                                            )
                                        })
                                });
                                if matches {
                                    (Some(close_gt + 1), false)
                                } else {
                                    (None, true)
                                }
                            } else {
                                (None, false)
                            }
                        } else {
                            (None, false)
                        }
                    } else {
                        (None, false)
                    };
                let (transparent_match_end, transparent_explicit_override) = transparent_match_end;

                if ident == "Instant"
                    || (instant_aliases.contains(ident) && !transparent_explicit_override)
                    || (ident == "Self" && in_instant_impl_until_depth.is_some())
                    || transparent_match_end.is_some()
                {
                    let mut p1 = skip_ws(bytes, transparent_match_end.unwrap_or(end));
                    let mut is_qualified_path = false;
                    loop {
                        if p1 < len && bytes[p1] == b')' {
                            p1 = skip_ws(bytes, p1 + 1);
                            continue;
                        }
                        if p1 < len && bytes[p1] == b'>' {
                            // Only skip `>` when `ident` is the Self type of a qualified path `<Instant>::now()`
                            // rather than a generic type argument `MockClock::<Instant>::now()`.
                            let mut back = end.saturating_sub(ident.len());
                            if back >= 2 && bytes[back - 2] == b'r' && bytes[back - 1] == b'#' {
                                back -= 2;
                            }
                            loop {
                                while back > 0 && bytes[back - 1].is_ascii_whitespace() {
                                    back -= 1;
                                }
                                if back >= 2 && bytes[back - 1] == b':' && bytes[back - 2] == b':' {
                                    back -= 2;
                                    while back > 0 && bytes[back - 1].is_ascii_whitespace() {
                                        back -= 1;
                                    }
                                    while let Some(ch) = preprocessed[..back]
                                        .chars()
                                        .next_back()
                                        .filter(|&c| is_ident_continue_char(c))
                                    {
                                        back -= ch.len_utf8();
                                    }
                                    if back >= 2
                                        && bytes[back - 2] == b'r'
                                        && bytes[back - 1] == b'#'
                                    {
                                        back -= 2;
                                    }
                                    continue;
                                }
                                if back > 0 && bytes[back - 1] == b'(' {
                                    back -= 1;
                                    continue;
                                }
                                break;
                            }
                            let is_qualified_angle = if back > 0 && bytes[back - 1] == b'<' {
                                let mut before_lt = back - 1;
                                while before_lt > 0 && bytes[before_lt - 1].is_ascii_whitespace() {
                                    before_lt -= 1;
                                }
                                if before_lt == 0 {
                                    true
                                } else if preprocessed[..before_lt]
                                    .chars()
                                    .next_back()
                                    .is_some_and(is_ident_continue_char)
                                {
                                    let kw_start = preprocessed[..before_lt]
                                        .char_indices()
                                        .rev()
                                        .take_while(|&(_, c)| is_ident_continue_char(c))
                                        .last()
                                        .map(|(i, _)| i)
                                        .unwrap_or(before_lt);
                                    let is_label = (kw_start > 0 && bytes[kw_start - 1] == b'\'')
                                        || (kw_start >= 3
                                            && &bytes[kw_start - 3..kw_start] == b"'r#");
                                    let is_raw = !is_label
                                        && kw_start >= 2
                                        && &bytes[kw_start - 2..kw_start] == b"r#";
                                    is_label
                                        || (!is_raw
                                            && matches!(
                                                &preprocessed[kw_start..before_lt],
                                                "return"
                                                    | "break"
                                                    | "yield"
                                                    | "match"
                                                    | "if"
                                                    | "else"
                                                    | "while"
                                                    | "for"
                                                    | "in"
                                                    | "let"
                                                    | "mut"
                                                    | "ref"
                                                    | "move"
                                                    | "unsafe"
                                                    | "async"
                                                    | "const"
                                                    | "static"
                                                    | "where"
                                                    | "as"
                                                    | "box"
                                            ))
                                } else {
                                    !(before_lt >= 2
                                        && bytes[before_lt - 1] == b':'
                                        && bytes[before_lt - 2] == b':')
                                }
                            } else {
                                false
                            };
                            if is_qualified_angle {
                                p1 = skip_ws(bytes, p1 + 1);
                                continue;
                            }
                        }
                        let generic_start = if p1 < len && bytes[p1] == b'<' {
                            Some((p1 + 1, false))
                        } else if p1 + 1 < len && bytes[p1] == b':' && bytes[p1 + 1] == b':' {
                            let after_colons = skip_ws(bytes, p1 + 2);
                            if after_colons < len && bytes[after_colons] == b'<' {
                                Some((after_colons + 1, false))
                            } else {
                                None
                            }
                        } else if let Some(("as", after_as)) = read_ident(bytes, p1) {
                            Some((after_as, true))
                        } else {
                            None
                        };
                        if let Some((g_start, is_as_clause)) = generic_start {
                            let mut g = g_start;
                            let mut g_angle = 1usize;
                            let mut g_paren = 0usize;
                            let mut g_bracket = 0usize;
                            let mut g_brace = 0usize;
                            let mut closed = false;
                            while g < len {
                                if bytes[g] == b'-' && g + 1 < len && bytes[g + 1] == b'>' {
                                    g += 2;
                                    continue;
                                }
                                match bytes[g] {
                                    b'(' => g_paren += 1,
                                    b')' => {
                                        if g_paren == 0 {
                                            break;
                                        }
                                        g_paren -= 1;
                                    }
                                    b'[' => g_bracket += 1,
                                    b']' => {
                                        if g_bracket == 0 {
                                            break;
                                        }
                                        g_bracket -= 1;
                                    }
                                    b'{' => g_brace += 1,
                                    b'}' => {
                                        if g_brace == 0 {
                                            break;
                                        }
                                        g_brace -= 1;
                                    }
                                    b';' if g_paren == 0 && g_bracket == 0 && g_brace == 0 => break,
                                    b'<' if g_paren == 0 && g_bracket == 0 && g_brace == 0 => {
                                        g_angle += 1
                                    }
                                    b'>' if g_paren == 0 && g_bracket == 0 && g_brace == 0 => {
                                        g_angle -= 1;
                                        if g_angle == 0 {
                                            p1 = skip_ws(bytes, g + 1);
                                            closed = true;
                                            break;
                                        }
                                    }
                                    _ => {}
                                }
                                g += 1;
                            }
                            if closed {
                                if is_as_clause {
                                    is_qualified_path = true;
                                }
                                continue;
                            }
                        }
                        break;
                    }
                    while p1 + 1 < len && bytes[p1] == b':' && bytes[p1 + 1] == b':' {
                        let mut p2 = skip_ws(bytes, p1 + 2);
                        if p2 < len && bytes[p2] == b'<' {
                            let mut g = p2 + 1;
                            let mut g_angle = 1usize;
                            let mut g_paren = 0usize;
                            let mut g_bracket = 0usize;
                            let mut g_brace = 0usize;
                            let mut closed = false;
                            while g < len {
                                if bytes[g] == b'-' && g + 1 < len && bytes[g + 1] == b'>' {
                                    g += 2;
                                    continue;
                                }
                                match bytes[g] {
                                    b'(' => g_paren += 1,
                                    b')' => {
                                        if g_paren == 0 {
                                            break;
                                        }
                                        g_paren -= 1;
                                    }
                                    b'[' => g_bracket += 1,
                                    b']' => {
                                        if g_bracket == 0 {
                                            break;
                                        }
                                        g_bracket -= 1;
                                    }
                                    b'{' => g_brace += 1,
                                    b'}' => {
                                        if g_brace == 0 {
                                            break;
                                        }
                                        g_brace -= 1;
                                    }
                                    b';' if g_paren == 0 && g_bracket == 0 && g_brace == 0 => break,
                                    b'<' if g_paren == 0 && g_bracket == 0 && g_brace == 0 => {
                                        g_angle += 1
                                    }
                                    b'>' if g_paren == 0 && g_bracket == 0 && g_brace == 0 => {
                                        g_angle -= 1;
                                        if g_angle == 0 {
                                            p1 = skip_ws(bytes, g + 1);
                                            closed = true;
                                            break;
                                        }
                                    }
                                    _ => {}
                                }
                                g += 1;
                            }
                            if closed && is_qualified_path {
                                continue;
                            }
                            break;
                        }
                        if p2 + 1 < len && bytes[p2] == b'r' && bytes[p2 + 1] == b'#' {
                            p2 += 2;
                        }
                        let Some((method, method_end)) = read_ident(bytes, p2) else {
                            break;
                        };
                        if method == "now" || method == "elapsed" {
                            let method_line =
                                line_num + bytes[end..p2].iter().filter(|&&b| b == b'\n').count();
                            let allowed = in_real_clock_impl_until_depth.is_some()
                                || in_monotonic_now_until_depth.is_some()
                                || comment_stripped.as_deref().is_some_and(|stripped| {
                                    let raw_lines =
                                        lines.get_or_insert_with(|| content.lines().collect());
                                    let s_lines = comment_stripped_lines
                                        .get_or_insert_with(|| stripped.lines().collect());
                                    has_clock_hygiene_marker(
                                        raw_lines,
                                        s_lines,
                                        line_num,
                                        method_line,
                                    )
                                });
                            if !allowed {
                                let lines_ref =
                                    lines.get_or_insert_with(|| content.lines().collect());
                                let snippet = lines_ref
                                    .get(line_num.saturating_sub(1))
                                    .map(|l| l.trim().to_string())
                                    .unwrap_or_default();
                                violations.push(ClockViolation {
                                    file: rel_path.to_string(),
                                    line: line_num,
                                    snippet,
                                });
                            }
                            line_num += bytes[end..method_end]
                                .iter()
                                .filter(|&&b| b == b'\n')
                                .count();
                            for &ch in &bytes[end..method_end] {
                                match ch {
                                    b'(' => paren_depth += 1,
                                    b')' => paren_depth = paren_depth.saturating_sub(1),
                                    b'[' => bracket_depth += 1,
                                    b']' => bracket_depth = bracket_depth.saturating_sub(1),
                                    _ => {}
                                }
                            }
                            i = method_end;
                            break;
                        }
                        if !is_qualified_path
                            && !(ident == "Self" && in_instant_impl_until_depth.is_some())
                        {
                            break;
                        }
                        p1 = skip_ws(bytes, method_end);
                        if p1 < len && bytes[p1] == b'<' {
                            let mut g = p1 + 1;
                            let mut g_angle = 1usize;
                            let mut g_paren = 0usize;
                            let mut g_bracket = 0usize;
                            let mut g_brace = 0usize;
                            let mut closed = false;
                            while g < len {
                                if bytes[g] == b'-' && g + 1 < len && bytes[g + 1] == b'>' {
                                    g += 2;
                                    continue;
                                }
                                match bytes[g] {
                                    b'(' => g_paren += 1,
                                    b')' => {
                                        if g_paren == 0 {
                                            break;
                                        }
                                        g_paren -= 1;
                                    }
                                    b'[' => g_bracket += 1,
                                    b']' => {
                                        if g_bracket == 0 {
                                            break;
                                        }
                                        g_bracket -= 1;
                                    }
                                    b'{' => g_brace += 1,
                                    b'}' => {
                                        if g_brace == 0 {
                                            break;
                                        }
                                        g_brace -= 1;
                                    }
                                    b';' if g_paren == 0 && g_bracket == 0 && g_brace == 0 => break,
                                    b'<' if g_paren == 0 && g_bracket == 0 && g_brace == 0 => {
                                        g_angle += 1
                                    }
                                    b'>' if g_paren == 0 && g_bracket == 0 && g_brace == 0 => {
                                        g_angle -= 1;
                                        if g_angle == 0 {
                                            p1 = skip_ws(bytes, g + 1);
                                            closed = true;
                                            break;
                                        }
                                    }
                                    _ => {}
                                }
                                g += 1;
                            }
                            if !closed {
                                break;
                            }
                        }
                    }
                } else if ident == "elapsed" {
                    // Check for `.elapsed()` or `.r#elapsed()` method call (preceded by `.` and followed by `(`)
                    let mut prev = start;
                    if prev >= 2 && bytes[prev - 2] == b'r' && bytes[prev - 1] == b'#' {
                        prev -= 2;
                    }
                    while prev > 0 && bytes[prev - 1].is_ascii_whitespace() {
                        prev -= 1;
                    }
                    let preceded_by_dot = prev > 0 && bytes[prev - 1] == b'.';
                    let mut p_after = skip_ws(bytes, end);
                    if p_after + 1 < len && bytes[p_after] == b':' && bytes[p_after + 1] == b':' {
                        let after_colons = skip_ws(bytes, p_after + 2);
                        if after_colons < len && bytes[after_colons] == b'<' {
                            let mut g = after_colons + 1;
                            let mut g_angle = 1usize;
                            let mut g_paren = 0usize;
                            let mut g_bracket = 0usize;
                            while g < len {
                                if bytes[g] == b'-' && g + 1 < len && bytes[g + 1] == b'>' {
                                    g += 2;
                                    continue;
                                }
                                match bytes[g] {
                                    b'(' => g_paren += 1,
                                    b')' => {
                                        if g_paren == 0 {
                                            break;
                                        }
                                        g_paren -= 1;
                                    }
                                    b'[' => g_bracket += 1,
                                    b']' => {
                                        if g_bracket == 0 {
                                            break;
                                        }
                                        g_bracket -= 1;
                                    }
                                    b';' | b'{' | b'}' if g_paren == 0 && g_bracket == 0 => break,
                                    b'<' if g_paren == 0 && g_bracket == 0 => g_angle += 1,
                                    b'>' if g_paren == 0 && g_bracket == 0 => {
                                        g_angle -= 1;
                                        if g_angle == 0 {
                                            p_after = skip_ws(bytes, g + 1);
                                            break;
                                        }
                                    }
                                    _ => {}
                                }
                                g += 1;
                            }
                        }
                    }
                    let followed_by_paren = p_after < len && bytes[p_after] == b'(';
                    if preceded_by_dot && followed_by_paren {
                        let allowed = in_real_clock_impl_until_depth.is_some()
                            || in_monotonic_now_until_depth.is_some()
                            || comment_stripped.as_deref().is_some_and(|stripped| {
                                let raw_lines =
                                    lines.get_or_insert_with(|| content.lines().collect());
                                let s_lines = comment_stripped_lines
                                    .get_or_insert_with(|| stripped.lines().collect());
                                has_clock_hygiene_marker(raw_lines, s_lines, line_num, line_num)
                            });
                        if !allowed {
                            let lines_ref = lines.get_or_insert_with(|| content.lines().collect());
                            let snippet = lines_ref
                                .get(line_num.saturating_sub(1))
                                .map(|l| l.trim().to_string())
                                .unwrap_or_default();
                            violations.push(ClockViolation {
                                file: rel_path.to_string(),
                                line: line_num,
                                snippet,
                            });
                        }
                    }
                }
            }
            _ => {
                i += 1;
            }
        }
    }
}

fn extract_toml_array_strings(segment: &str, out: &mut Vec<String>) -> bool {
    let bytes = segment.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        match bytes[i] {
            b']' => return true,
            b'"' => {
                i += 1;
                let mut val = String::new();
                while i < len {
                    if bytes[i] == b'\\' && i + 1 < len {
                        match bytes[i + 1] {
                            b'"' => {
                                val.push('"');
                                i += 2;
                            }
                            b'\\' => {
                                val.push('\\');
                                i += 2;
                            }
                            _ => {
                                let ch = segment[i + 1..].chars().next().unwrap_or(' ');
                                val.push(ch);
                                i += 1 + ch.len_utf8();
                            }
                        }
                    } else if bytes[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        let ch = segment[i..].chars().next().unwrap_or(' ');
                        val.push(ch);
                        i += ch.len_utf8();
                    }
                }
                if !val.is_empty() {
                    out.push(val);
                }
            }
            b'\'' => {
                i += 1;
                let start = i;
                while i < len && bytes[i] != b'\'' {
                    i += 1;
                }
                let val = &segment[start..i];
                if !val.is_empty() {
                    out.push(val.to_string());
                }
                if i < len && bytes[i] == b'\'' {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    false
}

fn parse_workspace_array_from_toml(content: &str, key: &str) -> Vec<String> {
    let mut section: Vec<String> = Vec::new();
    let mut in_array = false;
    let mut values = Vec::new();
    for (_, stmt) in combine_multiline_toml_statements(content) {
        if !in_array && stmt.starts_with('[') && stmt.ends_with(']') {
            if stmt.starts_with("[[") && stmt.ends_with("]]") {
                section = vec!["[[".to_string()];
            } else {
                let parsed = split_toml_key_segments(&stmt[1..stmt.len() - 1]);
                section = if parsed.is_empty() {
                    vec!["[invalid]".to_string()]
                } else {
                    parsed
                };
            }
            continue;
        }
        if !in_array {
            let Some((lhs, rhs)) = split_once_outside_quotes(&stmt, '=') else {
                continue;
            };
            let lhs_segs = split_toml_key_segments(lhs);
            let is_target_key = (section.len() == 1
                && section[0] == "workspace"
                && lhs_segs.len() == 1
                && lhs_segs[0] == key)
                || (section.is_empty()
                    && lhs_segs.len() == 2
                    && lhs_segs[0] == "workspace"
                    && lhs_segs[1] == key);
            if is_target_key {
                if let Some(after_bracket) = rhs.trim_start().strip_prefix('[') {
                    if !extract_toml_array_strings(after_bracket, &mut values) {
                        in_array = true;
                    }
                }
            } else if section.is_empty() && lhs_segs.len() == 1 && lhs_segs[0] == "workspace" {
                if let Some(body) = rhs
                    .trim()
                    .strip_prefix('{')
                    .and_then(|s| s.strip_suffix('}'))
                {
                    for entry in split_toml_inline_commas(body) {
                        if let Some((ek, ev)) = split_once_outside_quotes(entry.trim(), '=') {
                            let e_segs = split_toml_key_segments(ek);
                            if e_segs.len() == 1 && e_segs[0] == key {
                                if let Some(after_bracket) = ev.trim_start().strip_prefix('[') {
                                    extract_toml_array_strings(after_bracket, &mut values);
                                }
                            }
                        }
                    }
                }
            }
        } else if extract_toml_array_strings(&stmt, &mut values) {
            in_array = false;
        }
    }
    values
}

fn parse_workspace_members_from_toml(content: &str) -> Vec<String> {
    parse_workspace_array_from_toml(content, "members")
}

fn parse_workspace_exclude_from_toml(content: &str) -> Vec<String> {
    parse_workspace_array_from_toml(content, "exclude")
}

struct GlobCharClass {
    next_pi: usize,
    negated: bool,
    ranges: Vec<(char, char)>,
}

fn parse_glob_char_class(p: &[char], start: usize) -> Option<GlobCharClass> {
    let mut i = start + 1;
    if i >= p.len() {
        return None;
    }
    let negated = p[i] == '!' || p[i] == '^';
    if negated {
        i += 1;
    }
    let mut ranges = Vec::new();
    let first = i;
    while i < p.len() {
        if p[i] == ']' && i > first {
            return Some(GlobCharClass {
                next_pi: i + 1,
                negated,
                ranges,
            });
        }
        let c = p[i];
        if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
            ranges.push((c, p[i + 2]));
            i += 3;
        } else {
            ranges.push((c, c));
            i += 1;
        }
    }
    None
}

pub(crate) fn glob_segment_matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    while ti < t.len() {
        if pi < p.len() && p[pi] == '[' {
            if let Some(cls) = parse_glob_char_class(&p, pi) {
                let ch = t[ti];
                let in_class = cls.ranges.iter().any(|&(lo, hi)| ch >= lo && ch <= hi);
                if in_class != cls.negated {
                    pi = cls.next_pi;
                    ti += 1;
                    continue;
                }
            } else if p[pi] == t[ti] {
                pi += 1;
                ti += 1;
                continue;
            }
            if let Some(sp) = star_pi {
                pi = sp + 1;
                star_ti += 1;
                ti = star_ti;
            } else {
                return false;
            }
        } else if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

pub(crate) fn check_dir_not_symlink(p: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(p) {
        Ok(m) if m.file_type().is_symlink() => {
            Err(format!("symlink is forbidden: {}", p.display()))
        }
        Ok(m) => Ok(m.is_dir()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("symlink_metadata failed for {}: {e}", p.display())),
    }
}

pub(crate) fn check_file_not_symlink(p: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(p) {
        Ok(m) if m.file_type().is_symlink() => {
            Err(format!("symlink is forbidden: {}", p.display()))
        }
        Ok(m) => Ok(m.is_file()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("symlink_metadata failed for {}: {e}", p.display())),
    }
}

pub(crate) fn check_path_no_symlinks(
    repo_root: &Path,
    rel: &str,
) -> Result<Option<fs::Metadata>, String> {
    let mut cur = repo_root.to_path_buf();
    let components: Vec<_> = Path::new(rel).components().collect();
    if components.is_empty() {
        return Ok(None);
    }
    let last_idx = components.len() - 1;
    for (idx, comp) in components.into_iter().enumerate() {
        cur.push(comp);
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!("symlink is forbidden: {}", cur.display()));
            }
            Ok(meta) if idx == last_idx => return Ok(Some(meta)),
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Ok(None),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(format!(
                    "symlink_metadata failed for {}: {e}",
                    cur.display()
                ));
            }
        }
    }
    Ok(None)
}

fn collapse_glob_segments<'a>(segments: &[&'a str]) -> Vec<&'a str> {
    let mut collapsed: Vec<&'a str> = Vec::with_capacity(segments.len());
    for &seg in segments {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == "**" && collapsed.last().copied() == Some("**") {
            continue;
        }
        collapsed.push(seg);
    }
    collapsed
}

pub(crate) fn expand_workspace_member_pattern(
    base: &Path,
    segments: &[&str],
    out: &mut Vec<PathBuf>,
) -> Result<(), String> {
    let collapsed = collapse_glob_segments(segments);
    expand_workspace_member_pattern_inner(base, &collapsed, 0, true, out)
}

pub(crate) fn expand_workspace_exclude_pattern(
    base: &Path,
    segments: &[&str],
    out: &mut Vec<PathBuf>,
) -> Result<(), String> {
    let collapsed = collapse_glob_segments(segments);
    expand_workspace_member_pattern_inner(base, &collapsed, 0, false, out)
}

fn read_validated_glob_subdirs<F>(
    base: &Path,
    skip_cargo_target_dir: bool,
    filter: F,
) -> Result<Vec<PathBuf>, String>
where
    F: Fn(&str) -> bool,
{
    let entries = match fs::read_dir(base) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("Failed to read {}: {e}", base.display())),
    };
    let mut subdirs = Vec::new();
    for entry in entries {
        let entry =
            entry.map_err(|e| format!("Failed reading entry in {}: {e}", base.display()))?;
        let p = entry.path();
        let meta = fs::symlink_metadata(&p)
            .map_err(|e| format!("symlink_metadata failed for {}: {e}", p.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!("symlink is forbidden: {}", p.display()));
        }
        let is_dir = meta.is_dir();
        if !is_dir && !meta.is_file() {
            return Err(format!("non-regular file is forbidden: {}", p.display()));
        }
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            return Err(format!(
                "non-UTF-8 entry name is forbidden in workspace glob directory: {}",
                p.display()
            ));
        };
        if is_dir && name != ".git" && !(skip_cargo_target_dir && name == "target") && filter(name)
        {
            subdirs.push(p);
        }
    }
    subdirs.sort();
    Ok(subdirs)
}

fn expand_workspace_member_pattern_inner(
    base: &Path,
    segments: &[&str],
    depth: usize,
    require_manifest: bool,
    out: &mut Vec<PathBuf>,
) -> Result<(), String> {
    if depth > MAX_DIR_DEPTH {
        return Err(format!(
            "directory traversal depth limit ({MAX_DIR_DEPTH}) exceeded at {}",
            base.display()
        ));
    }
    if segments.is_empty() {
        if check_dir_not_symlink(base)? {
            if !require_manifest {
                out.push(base.to_path_buf());
                return Ok(());
            }
            let manifest = base.join("Cargo.toml");
            match fs::symlink_metadata(&manifest) {
                Ok(m) if m.file_type().is_symlink() => {
                    return Err(format!("symlink is forbidden: {}", manifest.display()));
                }
                Ok(m) if m.is_file() => {
                    out.push(base.to_path_buf());
                }
                Ok(_) => {
                    return Err(format!(
                        "non-regular file is forbidden: {}",
                        manifest.display()
                    ));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(format!(
                        "symlink_metadata failed for {}: {e}",
                        manifest.display()
                    ));
                }
            }
        }
        return Ok(());
    }
    let seg = segments[0];
    let rest = &segments[1..];
    if seg == "**" {
        expand_workspace_member_pattern_inner(base, rest, depth, require_manifest, out)?;
        let skip_target = depth == 0 || check_file_not_symlink(&base.join("Cargo.toml"))?;
        let subdirs = read_validated_glob_subdirs(base, skip_target, |_| true)?;
        for subdir in subdirs {
            expand_workspace_member_pattern_inner(
                &subdir,
                segments,
                depth + 1,
                require_manifest,
                out,
            )?;
        }
    } else if seg.contains('*') || seg.contains('?') || seg.contains('[') {
        let skip_target = depth == 0 || check_file_not_symlink(&base.join("Cargo.toml"))?;
        let subdirs =
            read_validated_glob_subdirs(base, skip_target, |name| glob_segment_matches(seg, name))?;
        for subdir in subdirs {
            expand_workspace_member_pattern_inner(&subdir, rest, depth + 1, require_manifest, out)?;
        }
    } else {
        if seg == ".git" {
            return Ok(());
        }
        let next = base.join(seg);
        if check_dir_not_symlink(&next)? {
            expand_workspace_member_pattern_inner(&next, rest, depth + 1, require_manifest, out)?;
        }
    }
    Ok(())
}

fn collect_tools_manifest_dirs(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    collect_tools_manifest_dirs_inner(dir, dir, 0, out)
}

fn collect_tools_manifest_dirs_inner(
    tools_root: &Path,
    dir: &Path,
    depth: usize,
    out: &mut Vec<PathBuf>,
) -> Result<(), String> {
    if depth > MAX_DIR_DEPTH {
        return Err(format!(
            "directory traversal depth limit ({MAX_DIR_DEPTH}) exceeded at {}",
            dir.display()
        ));
    }
    let entries =
        fs::read_dir(dir).map_err(|e| format!("Failed to read {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("Failed reading entry in {}: {e}", dir.display()))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("symlink_metadata failed for {}: {e}", path.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!("symlink is forbidden: {}", path.display()));
        }
        if !meta.is_dir() {
            if !meta.is_file() {
                return Err(format!("non-regular file is forbidden: {}", path.display()));
            }
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str());
        if name == Some(".git")
            || (name == Some("target")
                && (dir == tools_root || check_file_not_symlink(&dir.join("Cargo.toml"))?))
        {
            continue;
        }
        let manifest = path.join("Cargo.toml");
        match fs::symlink_metadata(&manifest) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(format!("symlink is forbidden: {}", manifest.display()));
            }
            Ok(m) if m.is_file() => {
                out.push(path.clone());
            }
            Ok(_) => {
                return Err(format!(
                    "non-regular file is forbidden: {}",
                    manifest.display()
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(format!(
                    "symlink_metadata failed for {}: {e}",
                    manifest.display()
                ));
            }
        }
        collect_tools_manifest_dirs_inner(tools_root, &path, depth + 1, out)?;
    }
    Ok(())
}

fn split_toml_inline_commas(s: &str) -> Vec<&str> {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut brace = 0usize;
    let mut bracket = 0usize;
    while i < len {
        match bytes[i] {
            b'"' => {
                i += 1;
                while i < len {
                    if bytes[i] == b'\\' && i + 1 < len {
                        i += 2;
                    } else if bytes[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            b'\'' => {
                i += 1;
                while i < len && bytes[i] != b'\'' {
                    i += 1;
                }
                if i < len {
                    i += 1;
                }
            }
            b'{' => {
                brace += 1;
                i += 1;
            }
            b'}' => {
                brace = brace.saturating_sub(1);
                i += 1;
            }
            b'[' => {
                bracket += 1;
                i += 1;
            }
            b']' => {
                bracket = bracket.saturating_sub(1);
                i += 1;
            }
            b',' if brace == 0 && bracket == 0 => {
                parts.push(&s[start..i]);
                start = i + 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    if start < len {
        parts.push(&s[start..]);
    }
    parts
}

/// Discovers all `[package] name = "..."` (and dotted `package.name = "..."` / inline `package = { name = "..." }`)
/// values from `tools/` workspace members (parsed from `tools/Cargo.toml` `[workspace] members`, supporting nested
/// paths and globs) as well as all recursively walked `tools/**/Cargo.toml` directories.
pub(crate) fn discover_tools_package_names(repo_root: &Path) -> Result<Vec<String>, String> {
    let tools_dir = repo_root.join("tools");
    match fs::symlink_metadata(&tools_dir) {
        Ok(m) if m.file_type().is_symlink() => {
            return Err(format!("symlink is forbidden: {}", tools_dir.display()));
        }
        Ok(m) if m.is_dir() => {}
        Ok(_) => {
            return Err(format!(
                "expected directory at {}, found non-directory",
                tools_dir.display()
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(format!(
                "symlink_metadata failed for {}: {e}",
                tools_dir.display()
            ));
        }
    }
    let mut dirs = Vec::new();
    collect_tools_manifest_dirs(&tools_dir, &mut dirs)?;
    let tools_manifest = tools_dir.join("Cargo.toml");
    match fs::symlink_metadata(&tools_manifest) {
        Ok(m) if m.file_type().is_symlink() => {
            return Err(format!(
                "symlink is forbidden: {}",
                tools_manifest.display()
            ));
        }
        Ok(m) if m.is_file() => {
            dirs.push(tools_dir.clone());
            let ws_content = crate::read_regular_to_string_nofollow(&tools_manifest)
                .map_err(|e| format!("Failed to read {}: {e}", tools_manifest.display()))?;
            for member in parse_workspace_members_from_toml(&ws_content) {
                let normalized = member.replace('\\', "/");
                if Path::new(&normalized).components().any(|c| {
                    matches!(
                        c,
                        Component::ParentDir | Component::RootDir | Component::Prefix(_)
                    )
                }) {
                    return Err(format!(
                        "invalid workspace member path `{member}` in {}: parent/root path components are forbidden",
                        tools_manifest.display()
                    ));
                }
                let segments: Vec<&str> = normalized.split('/').collect();
                expand_workspace_member_pattern(&tools_dir, &segments, &mut dirs)?;
            }
        }
        Ok(_) => {
            return Err(format!(
                "non-regular file is forbidden: {}",
                tools_manifest.display()
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(format!(
                "symlink_metadata failed for {}: {e}",
                tools_manifest.display()
            ));
        }
    }
    dirs.sort();
    dirs.dedup();
    let mut names = Vec::new();
    for dir in dirs {
        let manifest_path = dir.join("Cargo.toml");
        let content = crate::read_regular_to_string_nofollow(&manifest_path)
            .map_err(|e| format!("Failed to read {}: {e}", manifest_path.display()))?;
        let mut section: Vec<String> = Vec::new();
        for (_, stmt_owned) in combine_multiline_toml_statements(&content) {
            let stmt = stmt_owned.as_str();
            if stmt.starts_with('[') && stmt.ends_with(']') {
                if stmt.starts_with("[[") && stmt.ends_with("]]") {
                    section = vec!["[[".to_string()];
                } else {
                    let parsed = split_toml_key_segments(&stmt[1..stmt.len() - 1]);
                    section = if parsed.is_empty() {
                        vec!["[invalid]".to_string()]
                    } else {
                        parsed
                    };
                }
                continue;
            }
            let pkg_name = if section.len() == 1 && section[0] == "package" {
                parse_toml_string_field(stmt, "name")
            } else if section.is_empty() {
                if let Some((lhs, rhs)) = split_once_outside_quotes(stmt, '=') {
                    let segs = split_toml_key_segments(lhs);
                    if segs.len() == 2 && segs[0] == "package" && segs[1] == "name" {
                        parse_toml_string_field(&format!("name = {}", rhs.trim()), "name")
                    } else if segs.len() == 1 && segs[0] == "package" {
                        rhs.trim()
                            .strip_prefix('{')
                            .and_then(|s| s.strip_suffix('}'))
                            .and_then(|body| {
                                split_toml_inline_commas(body)
                                    .into_iter()
                                    .find_map(|entry| parse_toml_string_field(entry.trim(), "name"))
                            })
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(pkg_name) = pkg_name {
                if !pkg_name.is_empty() {
                    names.push(pkg_name);
                }
                break;
            }
        }
    }
    names.sort();
    names.dedup();
    Ok(names)
}

/// Parses root `Cargo.lock` and verifies that zero forbidden simulation/stand crates
/// (static [`FORBIDDEN_SIM_CRATES`] plus dynamically discovered `tools/*/Cargo.toml` packages)
/// are present in the production lockfile.
pub fn check_no_sim_deps_in_prod_lock(repo_root: &Path) -> SimDepsLockReport {
    let mut forbidden: std::collections::BTreeSet<String> = FORBIDDEN_SIM_CRATES
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    match discover_tools_package_names(repo_root) {
        Ok(dynamic) => forbidden.extend(dynamic),
        Err(err) => {
            return SimDepsLockReport {
                rule: "NO_SIM_DEPS_IN_PROD_LOCK",
                passed: false,
                packages_scanned: 0,
                violations: Vec::new(),
                error: Some(err),
            };
        }
    }

    let lock_path = repo_root.join("Cargo.lock");
    if let Err(err) = check_file_not_symlink(&lock_path) {
        return SimDepsLockReport {
            rule: "NO_SIM_DEPS_IN_PROD_LOCK",
            passed: false,
            packages_scanned: 0,
            violations: Vec::new(),
            error: Some(err),
        };
    }
    let content = match crate::read_regular_to_string_nofollow(&lock_path) {
        Ok(c) => c,
        Err(err) => {
            return SimDepsLockReport {
                rule: "NO_SIM_DEPS_IN_PROD_LOCK",
                passed: false,
                packages_scanned: 0,
                violations: Vec::new(),
                error: Some(format!("Failed to read {}: {err}", lock_path.display())),
            };
        }
    };
    check_no_sim_deps_in_lock_content_with_forbidden(&content, &forbidden)
}

/// Parses raw `Cargo.lock` content for [`FORBIDDEN_SIM_CRATES`] using `decode_toml_statements`
/// scoped strictly to `[[package]]` tables.
pub fn check_no_sim_deps_in_lock_content(lock_content: &str) -> SimDepsLockReport {
    let forbidden: std::collections::BTreeSet<String> = FORBIDDEN_SIM_CRATES
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    check_no_sim_deps_in_lock_content_with_forbidden(lock_content, &forbidden)
}

fn check_no_sim_deps_in_lock_content_with_forbidden(
    lock_content: &str,
    forbidden: &std::collections::BTreeSet<String>,
) -> SimDepsLockReport {
    let mut packages_scanned = 0usize;
    let mut violations = Vec::new();
    let mut in_package = false;
    let mut current_name: Option<String> = None;
    let mut current_version: Option<String> = None;

    let flush_pkg = |name: &mut Option<String>,
                     version: &mut Option<String>,
                     scanned: &mut usize,
                     violations: &mut Vec<SimDepViolation>| {
        if let Some(pkg_name) = name.take() {
            *scanned += 1;
            let pkg_ver = version.take().unwrap_or_default();
            if forbidden.contains(&pkg_name) {
                violations.push(SimDepViolation {
                    crate_name: pkg_name,
                    version: pkg_ver,
                });
            }
        } else {
            *version = None;
        }
    };

    for_each_toml_statement(lock_content, |_, stmt| {
        if let Some(inner) = stmt.strip_prefix("[[").and_then(|s| s.strip_suffix("]]")) {
            let segs = split_toml_key_segments(inner);
            flush_pkg(
                &mut current_name,
                &mut current_version,
                &mut packages_scanned,
                &mut violations,
            );
            in_package = segs.len() == 1 && segs[0] == "package";
            return true;
        }
        if stmt.starts_with('[') && stmt.ends_with(']') {
            flush_pkg(
                &mut current_name,
                &mut current_version,
                &mut packages_scanned,
                &mut violations,
            );
            in_package = false;
            return true;
        }
        if !in_package {
            return true;
        }
        if let Some(v) = parse_toml_string_field(stmt, "name") {
            current_name = Some(v);
        } else if let Some(v) = parse_toml_string_field(stmt, "version") {
            current_version = Some(v);
        }
        true
    });
    flush_pkg(
        &mut current_name,
        &mut current_version,
        &mut packages_scanned,
        &mut violations,
    );

    let error = if packages_scanned == 0 {
        Some("No [[package]] entries found in Cargo.lock".to_string())
    } else {
        None
    };

    SimDepsLockReport {
        rule: "NO_SIM_DEPS_IN_PROD_LOCK",
        passed: error.is_none() && violations.is_empty(),
        packages_scanned,
        violations,
        error,
    }
}

pub(crate) fn parse_toml_string_field(stmt: &str, key: &str) -> Option<String> {
    let (lhs, rhs) = split_once_outside_quotes(stmt, '=')?;
    let segs = split_toml_key_segments(lhs);
    if segs.len() != 1 || segs[0] != key {
        return None;
    }
    crate::phase3_check::parse_toml_string_literal(rhs)
}

/// Validates `specs/perf-baseline-v1.0.json` schema and core repository invariants.
pub fn run_baseline_check(repo_root: &Path) -> BaselineCheckReport {
    let mut errors = Vec::new();
    let spec_path = repo_root.join(PERF_BASELINE_SPEC_REL_PATH);

    // 1. Workspace crate count invariant
    let workspace_crates = match count_workspace_crates(&repo_root.join("Cargo.toml")) {
        Ok(count) => {
            if count < MIN_WORKSPACE_CRATES {
                errors.push(format!(
                    "Workspace crate count is {count}, expected at least {MIN_WORKSPACE_CRATES}"
                ));
            }
            count
        }
        Err(err) => {
            errors.push(err);
            0
        }
    };

    // 1b. Count actual versioned manifests present in repo_root
    let mut versioned_manifests = 0usize;
    for rel in VERSIONED_MANIFEST_REL_PATHS {
        match check_path_no_symlinks(repo_root, rel) {
            Ok(Some(meta)) if meta.is_file() => versioned_manifests += 1,
            Ok(_) => {}
            Err(err) => errors.push(err),
        }
    }

    // 2. kernel/uwcc-rs presence invariant
    let kernel_dir = repo_root.join("kernel/uwcc-rs");
    let kernel_uwcc_rs_present = match check_path_no_symlinks(repo_root, "kernel/uwcc-rs") {
        Ok(Some(meta)) if meta.is_dir() => true,
        Ok(_) => {
            errors.push(format!(
                "Missing required kernel directory: {}",
                kernel_dir.display()
            ));
            false
        }
        Err(err) => {
            errors.push(err);
            false
        }
    };

    // 3. specs/perf-baseline-v1.0.json presence, schema validity, and strict count parity (F-54)
    let spec_valid = match check_path_no_symlinks(repo_root, PERF_BASELINE_SPEC_REL_PATH) {
        Ok(Some(meta)) if meta.is_file() => {
            match crate::read_regular_to_string_nofollow(&spec_path) {
                Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                    Ok(json) => {
                        let mut schema_errors = validate_perf_baseline_schema(&json);
                        if let Some(counts) =
                            json.get("workspace_counts").and_then(Value::as_object)
                        {
                            if let Some(spec_crates) =
                                counts.get("workspace_crates").and_then(Value::as_u64)
                            {
                                if workspace_crates > 0 && spec_crates != workspace_crates as u64 {
                                    schema_errors.push(format!(
                                    "Baseline mismatch: `workspace_counts.workspace_crates` ({spec_crates}) != actual workspace crates ({workspace_crates})"
                                ));
                                }
                            }
                            if let Some(spec_manifests) =
                                counts.get("versioned_manifests").and_then(Value::as_u64)
                            {
                                if spec_manifests != versioned_manifests as u64 {
                                    schema_errors.push(format!(
                                    "Baseline mismatch: `workspace_counts.versioned_manifests` ({spec_manifests}) != actual versioned manifests ({versioned_manifests})"
                                ));
                                }
                            }
                            if let Some(crates_table) =
                                counts.get("crates").and_then(Value::as_object)
                            {
                                if workspace_crates > 0 && crates_table.len() != workspace_crates {
                                    schema_errors.push(format!(
                                    "Baseline mismatch: `workspace_counts.crates` has {} entries, expected {workspace_crates}",
                                    crates_table.len()
                                ));
                                }
                            }
                        }
                        let ok = schema_errors.is_empty();
                        errors.append(&mut schema_errors);
                        ok
                    }
                    Err(err) => {
                        errors.push(format!(
                            "Invalid JSON in {}: {err}",
                            PERF_BASELINE_SPEC_REL_PATH
                        ));
                        false
                    }
                },
                Err(err) => {
                    errors.push(format!(
                        "Missing or unreadable {}: {err}",
                        PERF_BASELINE_SPEC_REL_PATH
                    ));
                    false
                }
            }
        }
        Ok(_) => {
            errors.push(format!(
                "Missing or unreadable {}: not a regular file",
                PERF_BASELINE_SPEC_REL_PATH
            ));
            false
        }
        Err(err) => {
            errors.push(format!("{PERF_BASELINE_SPEC_REL_PATH}: {err}"));
            false
        }
    };

    BaselineCheckReport {
        passed: errors.is_empty(),
        spec_path: PERF_BASELINE_SPEC_REL_PATH.to_string(),
        workspace_crates,
        versioned_manifests,
        kernel_uwcc_rs_present,
        spec_valid,
        errors,
    }
}

fn count_workspace_crates(cargo_toml_path: &Path) -> Result<usize, String> {
    if !check_file_not_symlink(cargo_toml_path)? {
        return Err(format!(
            "Failed reading {}: file missing",
            cargo_toml_path.display()
        ));
    }
    let raw = crate::read_regular_to_string_nofollow(cargo_toml_path)
        .map_err(|e| format!("Failed reading {}: {e}", cargo_toml_path.display()))?;
    let ws_root = cargo_toml_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut dirs = Vec::new();
    for member in parse_workspace_members_from_toml(&raw) {
        let normalized = member.replace('\\', "/");
        if Path::new(&normalized).components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        }) {
            return Err(format!(
                "invalid workspace member path `{member}` in {}: parent/root path components are forbidden",
                cargo_toml_path.display()
            ));
        }
        let segments: Vec<&str> = normalized.split('/').filter(|s| !s.is_empty()).collect();
        if !segments.is_empty() {
            expand_workspace_member_pattern(ws_root, &segments, &mut dirs)?;
        }
    }
    let mut excluded_dirs = Vec::new();
    for excl in parse_workspace_exclude_from_toml(&raw) {
        let normalized = excl.replace('\\', "/");
        if Path::new(&normalized).components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        }) {
            return Err(format!(
                "invalid workspace exclude path `{excl}` in {}: parent/root path components are forbidden",
                cargo_toml_path.display()
            ));
        }
        let segments: Vec<&str> = normalized.split('/').filter(|s| !s.is_empty()).collect();
        if segments.is_empty() {
            continue;
        }
        if segments
            .iter()
            .any(|s| *s == "**" || s.contains('*') || s.contains('?') || s.contains('['))
        {
            expand_workspace_exclude_pattern(ws_root, &segments, &mut excluded_dirs)?;
        } else {
            let mut target = ws_root.to_path_buf();
            let mut all_dirs_exist = true;
            for seg in segments {
                target.push(seg);
                if !check_dir_not_symlink(&target)? {
                    all_dirs_exist = false;
                    break;
                }
            }
            if all_dirs_exist {
                excluded_dirs.push(target);
            }
        }
    }
    let canonicalize_dir = |p: PathBuf| -> PathBuf { fs::canonicalize(&p).unwrap_or(p) };
    let excluded: Vec<PathBuf> = excluded_dirs.into_iter().map(canonicalize_dir).collect();
    let mut canonical_dirs: Vec<PathBuf> = dirs
        .into_iter()
        .map(canonicalize_dir)
        .filter(|d| !excluded.iter().any(|ex| d.starts_with(ex)))
        .collect();
    canonical_dirs.sort();
    canonical_dirs.dedup();
    Ok(canonical_dirs.len())
}

/// Validates all required fields of `specs/perf-baseline-v1.0.json`.
pub fn validate_perf_baseline_schema(json: &Value) -> Vec<String> {
    let mut errors = Vec::new();
    let Some(root) = json.as_object() else {
        errors.push("Root of perf baseline JSON must be an object".to_string());
        return errors;
    };

    for field in ["schema_version", "baseline_commit"] {
        match root.get(field).and_then(Value::as_str) {
            Some(s) if !s.trim().is_empty() => {}
            _ => errors.push(format!("Missing or invalid string field `{field}`")),
        }
    }

    match root.get("metrics").and_then(Value::as_object) {
        Some(metrics) => {
            let required_metrics = [
                "idle_cpu_pct",
                "rss_kib",
                "pss_kib",
                "wakeups_per_sec",
                "dbus_read_p50_us",
                "dbus_read_p99_us",
                "dbus_write_p50_us",
                "dbus_write_p99_us",
            ];
            for key in required_metrics {
                match metrics.get(key).and_then(Value::as_f64) {
                    Some(v) if v.is_finite() && v >= 0.0 => {}
                    _ => errors.push(format!(
                        "Missing or invalid non-negative numeric field `metrics.{key}`"
                    )),
                }
            }
            if let (Some(p50), Some(p99)) = (
                metrics.get("dbus_read_p50_us").and_then(Value::as_f64),
                metrics.get("dbus_read_p99_us").and_then(Value::as_f64),
            ) {
                if p99 < p50 {
                    errors.push(
                        "Invalid latency metrics: `metrics.dbus_read_p99_us` < `metrics.dbus_read_p50_us`"
                            .to_string(),
                    );
                }
            }
            if let (Some(p50), Some(p99)) = (
                metrics.get("dbus_write_p50_us").and_then(Value::as_f64),
                metrics.get("dbus_write_p99_us").and_then(Value::as_f64),
            ) {
                if p99 < p50 {
                    errors.push(
                        "Invalid latency metrics: `metrics.dbus_write_p99_us` < `metrics.dbus_write_p50_us`"
                            .to_string(),
                    );
                }
            }
        }
        None => errors.push("Missing or invalid object field `metrics`".to_string()),
    }

    match root.get("status").and_then(|v| v.as_str()) {
        Some(
            "provisional_budget_pending_hil" | "measured_reference_v1_0" | "hil_verified_v1_0",
        ) => {}
        Some(other) => errors.push(format!("Invalid perf baseline status: {other}")),
        None => errors.push("Missing required string field: status".to_string()),
    }
    if let Some(metrics) = root.get("metrics").and_then(Value::as_object) {
        if let (Some(pss), Some(rss)) = (
            metrics.get("pss_kib").and_then(Value::as_f64),
            metrics.get("rss_kib").and_then(Value::as_f64),
        ) {
            if pss > rss {
                errors.push(
                    "Invalid memory metrics: `metrics.pss_kib` > `metrics.rss_kib`".to_string(),
                );
            }
        }
    }

    match root.get("budgets").and_then(|v| v.as_object()) {
        Some(budgets) if !budgets.is_empty() => {
            const REQUIRED_BUDGET_PAIRS: &[(&str, &str)] = &[
                ("idle_cpu_pct", "max_idle_cpu_pct"),
                ("rss_kib", "max_rss_kib"),
                ("pss_kib", "max_pss_kib"),
                ("wakeups_per_sec", "max_wakeups_per_sec"),
                ("dbus_read_p50_us", "max_dbus_read_p50_us"),
                ("dbus_read_p99_us", "max_dbus_read_p99_us"),
                ("dbus_write_p50_us", "max_dbus_write_p50_us"),
                ("dbus_write_p99_us", "max_dbus_write_p99_us"),
            ];
            let metrics_obj = root.get("metrics").and_then(Value::as_object);
            for &(metric_key, budget_key) in REQUIRED_BUDGET_PAIRS {
                match budgets.get(budget_key).and_then(Value::as_f64) {
                    Some(max_val) if max_val.is_finite() && max_val >= 0.0 => {
                        if let Some(mval) = metrics_obj
                            .and_then(|m| m.get(metric_key))
                            .and_then(Value::as_f64)
                        {
                            if mval > max_val {
                                errors.push(format!(
                                    "Metric `metrics.{metric_key}` ({mval}) exceeds `budgets.{budget_key}` ({max_val})"
                                ));
                            }
                        }
                    }
                    _ => errors.push(format!(
                        "Missing or invalid non-negative numeric field `budgets.{budget_key}`"
                    )),
                }
            }
        }
        _ => errors.push("Missing or empty required object field: budgets".to_string()),
    }
    match root.get("workspace_counts").and_then(Value::as_object) {
        Some(counts) if !counts.is_empty() => {
            let declared_workspace_crates = counts.get("workspace_crates").and_then(Value::as_u64);
            match declared_workspace_crates {
                Some(n) if n >= MIN_WORKSPACE_CRATES as u64 => {}
                Some(n) => errors.push(format!(
                    "Invalid `workspace_counts.workspace_crates`: {n} < {MIN_WORKSPACE_CRATES}"
                )),
                None => errors
                    .push("Missing numeric field `workspace_counts.workspace_crates`".to_string()),
            }
            match counts.get("versioned_manifests").and_then(Value::as_u64) {
                Some(n) if n >= 1 => {}
                Some(n) => errors.push(format!(
                    "Invalid `workspace_counts.versioned_manifests`: {n} < 1"
                )),
                None => errors.push(
                    "Missing numeric field `workspace_counts.versioned_manifests`".to_string(),
                ),
            }
            if let Some(crates_val) = counts.get("crates") {
                match crates_val.as_object() {
                    Some(crates_map) if !crates_map.is_empty() => {
                        if let Some(declared_crates) = declared_workspace_crates {
                            let actual_crates = crates_map.len() as u64;
                            if actual_crates != declared_crates {
                                errors.push(format!(
                                    "Arithmetic mismatch in `workspace_counts.workspace_crates`: declared {declared_crates} != crates.len() {actual_crates}"
                                ));
                            }
                        }
                        let mut sum_rs_files = 0u64;
                        let mut sum_loc = 0u64;
                        let mut sum_tests = 0u64;
                        let mut all_entries_valid = true;
                        for (crate_name, entry) in crates_map {
                            let Some(entry_obj) = entry.as_object() else {
                                errors.push(format!(
                                    "Invalid `workspace_counts.crates.{crate_name}`: expected object"
                                ));
                                all_entries_valid = false;
                                continue;
                            };
                            for (field, acc) in [
                                ("rs_files", &mut sum_rs_files),
                                ("loc", &mut sum_loc),
                                ("tests", &mut sum_tests),
                            ] {
                                match entry_obj.get(field).and_then(Value::as_u64) {
                                    Some(v) => match acc.checked_add(v) {
                                        Some(sum) => *acc = sum,
                                        None => {
                                            errors.push(format!(
                                                "Numeric overflow accumulating `workspace_counts.crates.{crate_name}.{field}`"
                                            ));
                                            all_entries_valid = false;
                                        }
                                    },
                                    None => {
                                        errors.push(format!(
                                            "Missing or invalid numeric field `workspace_counts.crates.{crate_name}.{field}`"
                                        ));
                                        all_entries_valid = false;
                                    }
                                }
                            }
                        }
                        if all_entries_valid {
                            for (total_key, crate_key, expected_sum) in [
                                ("rust_source_files", "rs_files", sum_rs_files),
                                ("rust_loc", "loc", sum_loc),
                                ("rust_tests", "tests", sum_tests),
                            ] {
                                match counts.get(total_key).and_then(Value::as_u64) {
                                    Some(declared) if declared == expected_sum => {}
                                    Some(declared) => errors.push(format!(
                                        "Arithmetic mismatch in `workspace_counts.{total_key}`: declared {declared} != sum(crates.*.{crate_key}) {expected_sum}"
                                    )),
                                    None => errors.push(format!(
                                        "Missing numeric field `workspace_counts.{total_key}` required to reconcile `workspace_counts.crates`"
                                    )),
                                }
                            }
                        }
                    }
                    _ => errors.push(
                        "Invalid or empty object field `workspace_counts.crates`".to_string(),
                    ),
                }
            }
        }
        _ => errors.push("Missing or empty object field `workspace_counts`".to_string()),
    }

    errors
}

// ============================================================================
// Phase 2 (v1.1.3) CI Gates: `phase2-check`
// ============================================================================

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
pub struct Phase2GateReport {
    pub rule: &'static str,
    pub passed: bool,
    pub violations: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Phase2CheckReport {
    pub passed: bool,
    pub safety_contract_isolation: Phase2GateReport,
    pub safety_contract_citations: Phase2GateReport,
    pub validation_gen_zero_diff: Phase2GateReport,
    pub kernel_validation_bounds: Phase2GateReport,
}

struct PreloadedSafetyContractSrc {
    path: PathBuf,
    rel: String,
    content: String,
    prod: String,
    prod_masked: String,
}

fn preload_safety_contract_src(repo_root: &Path) -> Option<Vec<PreloadedSafetyContractSrc>> {
    match check_path_no_symlinks(repo_root, SAFETY_CONTRACT_SRC_REL_PATH) {
        Ok(Some(meta)) if meta.is_dir() => {}
        _ => return None,
    }
    let src_dir = repo_root.join(SAFETY_CONTRACT_SRC_REL_PATH);
    let mut rs_files = Vec::new();
    if collect_all_rs_files(&src_dir, None, &mut rs_files).is_err() || rs_files.is_empty() {
        return None;
    }
    rs_files.sort();
    let mut preloaded = Vec::with_capacity(rs_files.len());
    for file in rs_files {
        let rel = file
            .strip_prefix(repo_root)
            .unwrap_or(&file)
            .to_string_lossy()
            .replace('\\', "/");
        let Ok(content) = crate::read_regular_to_string_nofollow(&file) else {
            return None;
        };
        let (prod, prod_masked) = preprocess_rust_source_pair(&content, true);
        preloaded.push(PreloadedSafetyContractSrc {
            path: file,
            rel,
            content,
            prod,
            prod_masked,
        });
    }
    Some(preloaded)
}

/// Runs all 4 fail-closed Phase 2 CI gates against `repo_root`.
pub fn run_phase2_check(repo_root: &Path) -> Phase2CheckReport {
    let (
        safety_contract_isolation,
        safety_contract_citations,
        validation_gen_zero_diff,
        kernel_validation_bounds,
    ) = std::thread::scope(|s| {
        let gen_handle = s.spawn(|| check_validation_gen_zero_diff(repo_root));
        let preloaded_contract_src = preload_safety_contract_src(repo_root);
        let isolation = check_safety_contract_isolation_with_preloaded(
            repo_root,
            preloaded_contract_src.as_deref(),
        );
        let citations = check_safety_contract_citations_with_preloaded(
            repo_root,
            preloaded_contract_src.as_deref(),
        );
        let bounds = check_kernel_validation_bounds_with_preloaded(
            repo_root,
            preloaded_contract_src.as_deref(),
        );
        let gen = match gen_handle.join() {
            Ok(report) => report,
            Err(payload) => std::panic::resume_unwind(payload),
        };
        (isolation, citations, gen, bounds)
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

/// Collects all `.rs` files recursively under `dir`, rejecting symlinks and skipping only
/// `skip_dir` when provided (including any `tests/` subdirectories so Phase 2 gates cannot
/// be bypassed via `src/tests/mod.rs` or `tests/tests/*.rs`).
pub(crate) fn collect_all_rs_files(
    dir: &Path,
    skip_dir: Option<&Path>,
    out: &mut Vec<PathBuf>,
) -> Result<(), String> {
    collect_all_rs_files_inner(dir, skip_dir, 0, out)
}

fn collect_all_rs_files_inner(
    dir: &Path,
    skip_dir: Option<&Path>,
    depth: usize,
    out: &mut Vec<PathBuf>,
) -> Result<(), String> {
    if depth > MAX_DIR_DEPTH {
        return Err(format!(
            "directory traversal depth limit ({MAX_DIR_DEPTH}) exceeded at {}",
            dir.display()
        ));
    }
    if !check_dir_not_symlink(dir)? {
        return Err(format!("not a directory: {}", dir.display()));
    }
    let entries = fs::read_dir(dir).map_err(|e| format!("read_dir failed: {e}"))?;
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("dir entry error: {e}"))?;
        paths.push(entry.path());
    }
    paths.sort();
    for path in paths {
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("symlink_metadata failed for {}: {e}", path.display()))?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            return Err(format!("symlink is forbidden: {}", path.display()));
        }
        if ft.is_dir() {
            if skip_dir.is_some_and(|skip| path == skip) {
                continue;
            }
            collect_all_rs_files_inner(&path, skip_dir, depth + 1, out)?;
        } else if ft.is_file() {
            if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                out.push(path);
            }
        } else {
            return Err(format!("non-regular file is forbidden: {}", path.display()));
        }
    }
    Ok(())
}

/// Decodes a TOML basic string escape sequence starting right after `\`.
/// Returns `(decoded_char_or_none_for_line_trim, bytes_consumed)`.
fn decode_toml_escape(s: &str, multiline: bool) -> (Option<char>, usize) {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return (None, 0);
    }
    match bytes[0] {
        b'b' => (Some('\u{0008}'), 1),
        b't' => (Some('\t'), 1),
        b'n' => (Some('\n'), 1),
        b'f' => (Some('\u{000C}'), 1),
        b'r' => (Some('\r'), 1),
        b'"' => (Some('"'), 1),
        b'\\' => (Some('\\'), 1),
        b'u' => {
            if let Some(hex) = s
                .get(1..5)
                .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                if let Ok(code) = u32::from_str_radix(hex, 16) {
                    if let Some(ch) = char::from_u32(code) {
                        return (Some(ch), 5);
                    }
                }
            }
            (Some('u'), 1)
        }
        b'U' => {
            if let Some(hex) = s
                .get(1..9)
                .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                if let Ok(code) = u32::from_str_radix(hex, 16) {
                    if let Some(ch) = char::from_u32(code) {
                        return (Some(ch), 9);
                    }
                }
            }
            (Some('U'), 1)
        }
        b' ' | b'\t' | b'\r' | b'\n' if multiline => {
            let mut k = 0usize;
            while k < bytes.len() && matches!(bytes[k], b' ' | b'\t' | b'\r' | b'\n') {
                k += 1;
            }
            (None, k)
        }
        _ => {
            let ch = s.chars().next().unwrap_or(' ');
            (Some(ch), ch.len_utf8())
        }
    }
}

/// Streams comment-free, escape-decoded logical TOML statements with 1-based starting line
/// numbers, reusing a single statement buffer. Returning `false` from `f` stops iteration early.
fn for_each_toml_statement(content: &str, mut f: impl FnMut(usize, &str) -> bool) {
    let bytes = content.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut line_no = 1usize;
    let mut cur = String::new();
    let mut cur_start_line = 1usize;

    let mut flush = |cur: &mut String, start_line: usize| -> bool {
        let trimmed = cur.trim();
        let keep_going = if !trimmed.is_empty() {
            f(start_line, trimmed)
        } else {
            true
        };
        cur.clear();
        keep_going
    };

    while i < len {
        if cur.is_empty() && !matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
            cur_start_line = line_no;
        }

        if bytes[i] == b'#' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        if i + 2 < len && bytes[i] == b'"' && bytes[i + 1] == b'"' && bytes[i + 2] == b'"' {
            i += 3;
            if i < len && bytes[i] == b'\r' {
                i += 1;
            }
            if i < len && bytes[i] == b'\n' {
                i += 1;
                line_no += 1;
            }
            cur.push('"');
            let mut closed = false;
            while i < len {
                if i + 2 < len && bytes[i] == b'"' && bytes[i + 1] == b'"' && bytes[i + 2] == b'"' {
                    i += 3;
                    while i < len && bytes[i] == b'"' {
                        cur.push_str("\\\"");
                        i += 1;
                    }
                    closed = true;
                    break;
                }
                if bytes[i] == b'\\' {
                    i += 1;
                    let (decoded, consumed) = decode_toml_escape(&content[i..], true);
                    for &b in &bytes[i..i + consumed] {
                        if b == b'\n' {
                            line_no += 1;
                        }
                    }
                    if let Some(ch) = decoded {
                        match ch {
                            '\n' => cur.push(' '),
                            '"' => cur.push_str("\\\""),
                            '\\' => cur.push_str("\\\\"),
                            other => cur.push(other),
                        }
                    }
                    i += consumed;
                } else {
                    let ch = content[i..].chars().next().unwrap_or(' ');
                    if ch == '\n' {
                        line_no += 1;
                        cur.push(' ');
                    } else if ch == '"' {
                        cur.push_str("\\\"");
                    } else if ch == '\\' {
                        cur.push_str("\\\\");
                    } else {
                        cur.push(ch);
                    }
                    i += ch.len_utf8();
                }
            }
            if closed {
                cur.push('"');
            }
            continue;
        }

        if i + 2 < len && bytes[i] == b'\'' && bytes[i + 1] == b'\'' && bytes[i + 2] == b'\'' {
            i += 3;
            if i < len && bytes[i] == b'\r' {
                i += 1;
            }
            if i < len && bytes[i] == b'\n' {
                i += 1;
                line_no += 1;
            }
            cur.push('"');
            let mut closed = false;
            while i < len {
                if i + 2 < len
                    && bytes[i] == b'\''
                    && bytes[i + 1] == b'\''
                    && bytes[i + 2] == b'\''
                {
                    i += 3;
                    while i < len && bytes[i] == b'\'' {
                        cur.push('\'');
                        i += 1;
                    }
                    closed = true;
                    break;
                }
                let ch = content[i..].chars().next().unwrap_or(' ');
                if ch == '\n' {
                    line_no += 1;
                    cur.push(' ');
                } else if ch == '"' {
                    cur.push_str("\\\"");
                } else if ch == '\\' {
                    cur.push_str("\\\\");
                } else {
                    cur.push(ch);
                }
                i += ch.len_utf8();
            }
            if closed {
                cur.push('"');
            }
            continue;
        }

        if bytes[i] == b'"' {
            i += 1;
            cur.push('"');
            let mut closed = false;
            while i < len && bytes[i] != b'\n' {
                if bytes[i] == b'"' {
                    i += 1;
                    closed = true;
                    break;
                }
                if bytes[i] == b'\\' {
                    if i + 1 >= len || bytes[i + 1] == b'\n' || bytes[i + 1] == b'\r' {
                        cur.push_str("\\\\");
                        i += 1;
                        break;
                    }
                    i += 1;
                    let (decoded, consumed) = decode_toml_escape(&content[i..], false);
                    if let Some(ch) = decoded {
                        match ch {
                            '"' => cur.push_str("\\\""),
                            '\\' => cur.push_str("\\\\"),
                            other => cur.push(other),
                        }
                    }
                    i += consumed;
                } else {
                    let ch = content[i..].chars().next().unwrap_or(' ');
                    cur.push(ch);
                    i += ch.len_utf8();
                }
            }
            if closed {
                cur.push('"');
            }
            continue;
        }

        if bytes[i] == b'\'' {
            i += 1;
            cur.push('\'');
            let mut closed = false;
            while i < len && bytes[i] != b'\n' {
                if bytes[i] == b'\'' {
                    i += 1;
                    closed = true;
                    break;
                }
                let ch = content[i..].chars().next().unwrap_or(' ');
                cur.push(ch);
                i += ch.len_utf8();
            }
            if closed {
                cur.push('\'');
            }
            continue;
        }

        if bytes[i] == b'\n' {
            if !flush(&mut cur, cur_start_line) {
                return;
            }
            line_no += 1;
            i += 1;
            continue;
        }

        let ch = content[i..].chars().next().unwrap_or(' ');
        cur.push(ch);
        i += ch.len_utf8();
    }
    let _ = flush(&mut cur, cur_start_line);
}

/// Decodes a TOML document into comment-free, escape-decoded logical statements with 1-based
/// starting line numbers. Properly handles multi-line basic/literal strings, unicode escapes,
/// and backslash line-ending trimming so no TOML syntax trick can hide forbidden dependencies.
pub(crate) fn decode_toml_statements(content: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    for_each_toml_statement(content, |line_no, stmt| {
        out.push((line_no, stmt.to_string()));
        true
    });
    out
}

/// Counts net bracket (`[`/`]`) and brace (`{`/`}`) depths outside quoted strings.
fn toml_delimiter_deltas_outside_strings(s: &str) -> (isize, isize) {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut bracket_delta = 0isize;
    let mut brace_delta = 0isize;
    while i < len {
        match bytes[i] {
            b'"' => {
                i += 1;
                while i < len {
                    if bytes[i] == b'\\' && i + 1 < len {
                        i += 2;
                    } else if bytes[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            b'\'' => {
                i += 1;
                while i < len && bytes[i] != b'\'' {
                    i += 1;
                }
                if i < len {
                    i += 1;
                }
            }
            b'[' => {
                bracket_delta += 1;
                i += 1;
            }
            b']' => {
                bracket_delta -= 1;
                i += 1;
            }
            b'{' => {
                brace_delta += 1;
                i += 1;
            }
            b'}' => {
                brace_delta -= 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    (bracket_delta, brace_delta)
}

/// Combines multi-line TOML array and inline-table (TOML 1.1) statements returned by `decode_toml_statements`.
pub(crate) fn combine_multiline_toml_statements(content: &str) -> Vec<(usize, String)> {
    let raw_stmts = decode_toml_statements(content);
    let mut stmts: Vec<(usize, String)> = Vec::new();
    let mut pending_line = 0usize;
    let mut pending_buf = String::new();
    let mut open_brackets = 0isize;
    let mut open_braces = 0isize;

    for (line_no, stmt) in raw_stmts {
        if open_brackets > 0 || open_braces > 0 {
            pending_buf.push(' ');
            pending_buf.push_str(&stmt);
            let (b_delta, brace_delta) = toml_delimiter_deltas_outside_strings(&stmt);
            open_brackets += b_delta;
            open_braces += brace_delta;
            if open_brackets <= 0 && open_braces <= 0 {
                stmts.push((pending_line, std::mem::take(&mut pending_buf)));
                open_brackets = 0;
                open_braces = 0;
            }
        } else {
            let (b_delta, brace_delta) = toml_delimiter_deltas_outside_strings(&stmt);
            if (b_delta > 0 || brace_delta > 0) && !(stmt.starts_with('[') && stmt.ends_with(']')) {
                pending_line = line_no;
                pending_buf = stmt;
                open_brackets = b_delta;
                open_braces = brace_delta;
            } else {
                stmts.push((line_no, stmt));
            }
        }
    }
    if !pending_buf.is_empty() {
        stmts.push((pending_line, pending_buf));
    }
    stmts
}

/// Lexes Rust source preserving line count and byte offsets:
/// - Strips `//` line comments and nested `/* ... */` block comments.
/// - Properly skips normal/byte/c strings (`"..."`, `b"..."`, `c"..."`), raw strings
///   (`r#"..."#`, `br#"..."#`, `cr#"..."#`), and char literals (`'x'`, `'\''`, `b'\''`).
/// - Handles raw strings, char literals, and comments inside `#[...]` attributes without
///   panicking on unclosed or UTF-8 attributes.
/// - If `strip_cfg_test` is true, blanks out `#[cfg(test)]` / `#[cfg(all(test, ...))]` items
///   (both `{ ... }` blocks and `;`-terminated items).
/// - If `mask_strings` is true, blanks out string/char literal bodies.
fn prev_char_is_ident_continue(s: &str, pos: usize) -> bool {
    if pos == 0 || !s.is_char_boundary(pos) {
        return false;
    }
    let Some(ch) = s[..pos].chars().next_back() else {
        return false;
    };
    if ch.is_ascii() {
        is_ident_continue(ch as u8)
    } else {
        !matches!(
            ch,
            '\u{0085}' | '\u{200E}' | '\u{200F}' | '\u{2028}' | '\u{2029}'
        ) && !ch.is_whitespace()
    }
}

fn prev_bytes_char_is_ident_continue(buf: &[u8], pos: usize) -> bool {
    if pos == 0 {
        return false;
    }
    let prev = buf[pos - 1];
    if prev < 0x80 {
        return is_ident_continue(prev);
    }
    let min_start = pos.saturating_sub(4);
    let mut start = pos - 1;
    while start > min_start && (buf[start] & 0xC0) == 0x80 {
        start -= 1;
    }
    let Some(ch) = std::str::from_utf8(&buf[start..pos])
        .ok()
        .and_then(|s| s.chars().next_back())
    else {
        return false;
    };
    !matches!(
        ch,
        '\u{0085}' | '\u{200E}' | '\u{200F}' | '\u{2028}' | '\u{2029}'
    ) && !ch.is_whitespace()
}

fn skip_ws_and_block_comments_backwards(buf: &[u8], mut p: usize) -> usize {
    loop {
        while p > 0 && buf[p - 1].is_ascii_whitespace() {
            p -= 1;
        }
        if p >= 2 && buf[p - 2] == b'*' && buf[p - 1] == b'/' {
            let mut depth = 1usize;
            let mut q = p - 2;
            while q >= 2 && depth > 0 {
                if buf[q - 2] == b'*' && buf[q - 1] == b'/' {
                    depth += 1;
                    q -= 2;
                } else if buf[q - 2] == b'/' && buf[q - 1] == b'*' {
                    depth -= 1;
                    q -= 2;
                } else {
                    q -= 1;
                }
            }
            if depth == 0 {
                p = q;
                continue;
            }
        }
        break;
    }
    p
}

fn prev_rust_ident_token(buf: &[u8], end: usize) -> Option<(&[u8], bool, usize)> {
    let tok_end = skip_ws_and_block_comments_backwards(buf, end);
    if tok_end == 0 || !prev_bytes_char_is_ident_continue(buf, tok_end) {
        return None;
    }
    let mut start = tok_end;
    while start > 0 && prev_bytes_char_is_ident_continue(buf, start) {
        if buf[start - 1] < 0x80 {
            start -= 1;
        } else {
            let mut s = start - 1;
            let min_s = start.saturating_sub(4);
            while s > min_s && (buf[s] & 0xC0) == 0x80 {
                s -= 1;
            }
            start = s;
        }
    }
    if buf[start].is_ascii_digit() {
        return None;
    }
    let (is_raw, full_start) = if start >= 2
        && buf[start - 2] == b'r'
        && buf[start - 1] == b'#'
        && !prev_bytes_char_is_ident_continue(buf, start - 2)
    {
        (true, start - 2)
    } else {
        (false, start)
    };
    Some((&buf[start..tok_end], is_raw, full_start))
}

fn prev_tokens_open_decl_generics(buf: &[u8]) -> bool {
    let Some((tok1, is_raw1, start1)) = prev_rust_ident_token(buf, buf.len()) else {
        return false;
    };
    if !is_raw1 && matches!(tok1, b"impl" | b"for") {
        return true;
    }
    let Some((tok2, is_raw2, _)) = prev_rust_ident_token(buf, start1) else {
        return false;
    };
    !is_raw2
        && matches!(
            tok2,
            b"fn" | b"struct" | b"enum" | b"trait" | b"union" | b"type"
        )
}

#[inline]
fn push_byte_both(u: &mut Option<Vec<u8>>, m: &mut Option<Vec<u8>>, b: u8) {
    if let Some(buf) = u.as_mut() {
        buf.push(b);
    }
    if let Some(buf) = m.as_mut() {
        buf.push(b);
    }
}

#[inline]
fn push_masked_slice(buf: &mut Vec<u8>, slice: &[u8]) {
    for &b in slice {
        buf.push(if b == b'\n' { b'\n' } else { b' ' });
    }
}

#[inline]
fn push_masked_both(u: &mut Option<Vec<u8>>, m: &mut Option<Vec<u8>>, slice: &[u8]) {
    if let Some(buf) = u.as_mut() {
        push_masked_slice(buf, slice);
    }
    if let Some(buf) = m.as_mut() {
        push_masked_slice(buf, slice);
    }
}

#[inline]
fn push_literal_both(
    u: &mut Option<Vec<u8>>,
    m: &mut Option<Vec<u8>>,
    slice: &[u8],
    cfg_masked: bool,
) {
    if let Some(buf) = u.as_mut() {
        if cfg_masked {
            push_masked_slice(buf, slice);
        } else {
            buf.extend_from_slice(slice);
        }
    }
    if let Some(buf) = m.as_mut() {
        push_masked_slice(buf, slice);
    }
}

pub(crate) fn preprocess_rust_source(
    content: &str,
    strip_cfg_test: bool,
    mask_strings: bool,
) -> String {
    let (u, m) = preprocess_rust_source_impl(content, strip_cfg_test, !mask_strings, mask_strings);
    if mask_strings {
        m
    } else {
        u
    }
}

pub(crate) fn preprocess_rust_source_pair(content: &str, strip_cfg_test: bool) -> (String, String) {
    preprocess_rust_source_impl(content, strip_cfg_test, true, true)
}

fn has_matching_closure_pipe_params(bytes: &[u8], pipe_pos: usize) -> bool {
    let len = bytes.len();
    let limit = (pipe_pos + 1 + 4096).min(len);
    let mut j = pipe_pos + 1;
    let mut p = 0usize;
    let mut br = 0usize;
    let mut bc = 0usize;
    let mut ang = 0usize;

    while j < limit {
        if j + 1 < len && bytes[j] == b'/' && bytes[j + 1] == b'/' {
            j += 2;
            while j < len && bytes[j] != b'\n' {
                j += 1;
            }
            continue;
        }
        if j + 1 < len && bytes[j] == b'/' && bytes[j + 1] == b'*' {
            j += 2;
            let mut cdepth = 1usize;
            while j < len && cdepth > 0 {
                if j + 1 < len && bytes[j] == b'/' && bytes[j + 1] == b'*' {
                    cdepth += 1;
                    j += 2;
                } else if j + 1 < len && bytes[j] == b'*' && bytes[j + 1] == b'/' {
                    cdepth -= 1;
                    j += 2;
                } else {
                    j += 1;
                }
            }
            continue;
        }

        let top_level = p == 0 && br == 0 && bc == 0 && ang == 0;
        let b = bytes[j];

        if !top_level {
            if matches!(b, b'r' | b'b' | b'c') {
                let r_pos = if b == b'r' {
                    Some(j)
                } else if j + 1 < len && bytes[j + 1] == b'r' {
                    Some(j + 1)
                } else {
                    None
                };
                if let Some(rp) = r_pos {
                    let prev_ok = j == 0 || !is_ident_continue(bytes[j - 1]);
                    if prev_ok {
                        let mut k = rp + 1;
                        while k < len && bytes[k] == b'#' {
                            k += 1;
                        }
                        if k < len && bytes[k] == b'"' {
                            let hashes = k - (rp + 1);
                            k += 1;
                            while k < len {
                                if bytes[k] == b'"' {
                                    let mut matched = 0usize;
                                    while matched < hashes
                                        && k + 1 + matched < len
                                        && bytes[k + 1 + matched] == b'#'
                                    {
                                        matched += 1;
                                    }
                                    if matched == hashes {
                                        k = k + 1 + hashes;
                                        break;
                                    }
                                }
                                k += 1;
                            }
                            j = k;
                            continue;
                        }
                    }
                }
            }
            if b == b'"' {
                j += 1;
                while j < len {
                    if bytes[j] == b'\\' && j + 1 < len {
                        j += 2;
                    } else if bytes[j] == b'"' {
                        j += 1;
                        break;
                    } else {
                        j += 1;
                    }
                }
                continue;
            }
            if b == b'\'' && j + 1 < len {
                if bytes[j + 1] == b'\\' {
                    let mut k = j + 2;
                    if k < len && bytes[k] != b'\n' {
                        k += 1;
                    }
                    while k < len && bytes[k] != b'\'' && bytes[k] != b'\n' {
                        k += 1;
                    }
                    if k < len && bytes[k] == b'\'' {
                        j = k + 1;
                        continue;
                    }
                } else if let Some(ch) = std::str::from_utf8(&bytes[j + 1..])
                    .ok()
                    .and_then(|s| s.chars().next())
                {
                    let close_pos = j + 1 + ch.len_utf8();
                    if close_pos < len && bytes[close_pos] == b'\'' {
                        j = close_pos + 1;
                        continue;
                    }
                }
            }
            if j + 1 < len
                && ((b == b'-' && bytes[j + 1] == b'>')
                    || (b == b'=' && bytes[j + 1] == b'>')
                    || (bc > 0
                        && ((b == b'<' && (bytes[j + 1] == b'=' || bytes[j + 1] == b'<'))
                            || (b == b'>' && (bytes[j + 1] == b'=' || bytes[j + 1] == b'>')))))
            {
                j += 2;
                continue;
            }
            match b {
                b'(' => p += 1,
                b')' => {
                    if p == 0 {
                        return false;
                    }
                    p -= 1;
                }
                b'[' => br += 1,
                b']' => {
                    if br == 0 {
                        return false;
                    }
                    br -= 1;
                }
                b'{' => bc += 1,
                b'}' => {
                    if bc == 0 {
                        return false;
                    }
                    bc -= 1;
                }
                b'<' if bc == 0 && p == 0 && br == 0 => ang += 1,
                b'>' if bc == 0 && p == 0 && br == 0 => {
                    if ang == 0 {
                        return false;
                    }
                    ang -= 1;
                }
                _ => {}
            }
            j += 1;
            continue;
        }

        if b == b'|' {
            if j + 1 < len && (bytes[j + 1] == b'|' || bytes[j + 1] == b'=') {
                return false;
            }
            return true;
        }
        if b == b'-' && j + 1 < len && bytes[j + 1] == b'>' {
            j += 2;
            continue;
        }
        if b.is_ascii_whitespace() {
            j += 1;
            continue;
        }
        if is_ident_start(b) {
            j += 1;
            while j < len && is_ident_continue(bytes[j]) {
                j += 1;
            }
            continue;
        }
        match b {
            b'(' => {
                p += 1;
                j += 1;
            }
            b'[' => {
                br += 1;
                j += 1;
            }
            b'{' => {
                // Struct destructuring pattern in closure param: `|S { a }: S, ...|`
                // Must be preceded by a path/generic token (ident, `>`, `]`), never bare `| { 1 } |`.
                let mut prev = j;
                while prev > pipe_pos + 1 && bytes[prev - 1].is_ascii_whitespace() {
                    prev -= 1;
                }
                if prev > pipe_pos + 1
                    && (is_ident_continue(bytes[prev - 1])
                        || bytes[prev - 1] == b'>'
                        || bytes[prev - 1] == b']')
                {
                    bc += 1;
                    j += 1;
                } else {
                    return false;
                }
            }
            b'<' => {
                if j + 1 < len && (bytes[j + 1] == b'=' || bytes[j + 1] == b'<') {
                    return false;
                }
                ang += 1;
                j += 1;
            }
            b','
            | b':'
            | b'&'
            | b'*'
            | b'\''
            | b'#'
            | b'!'
            | b'?'
            | b'+'
            | b'@'
            | b'~'
            | 0x80..=0xFF => {
                j += 1;
            }
            _ => return false,
        }
    }
    false
}

fn preprocess_rust_source_impl(
    content: &str,
    strip_cfg_test: bool,
    emit_unmasked: bool,
    emit_masked: bool,
) -> (String, String) {
    let strip_cfg_test = strip_cfg_test && content.contains("cfg") && content.contains("test");
    let bytes = content.as_bytes();
    let len = bytes.len();
    let mut out_unmasked = emit_unmasked.then(|| Vec::with_capacity(len));
    let mut out_masked = emit_masked.then(|| Vec::with_capacity(len));
    let mut i = 0usize;
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut bracket_depth_code = 0usize;
    let mut pending_cfg_test = false;
    let mut pending_depth = 0usize;
    let mut pending_paren = 0usize;
    let mut pending_bracket = 0usize;
    let mut scope_stack: Vec<(usize, bool)> = Vec::new();
    let mut angle_depth = 0usize;
    let mut pending_angle = 0usize;
    let mut in_pipe_params = false;
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum PendingItemKw {
        Unknown,
        SemiInit,
        Other,
    }
    let mut pending_in_pipe = false;
    let mut pending_semi_terminated = false;
    let mut pending_item_kw = PendingItemKw::Unknown;
    let mut in_where_clause = false;
    let mut pending_is_cond_header = false;
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum PendingCondExpr {
        None,
        ExpectExpr,
    }
    let mut pending_cond_expect_expr = PendingCondExpr::None;
    let mut pending_cond_in_pat = false;
    let mut pending_cond_nested_blocks = 0usize;
    let mut in_cfg_test = false;
    let mut cfg_test_depth = 0usize;
    let mut cfg_test_is_inner = false;
    let mut cfg_test_until_eof = false;
    let mut last_two_code_bytes: (u8, u8) = (0, 0);

    let try_raw_str = |pos: usize| -> Option<usize> {
        let plen = if bytes[pos] == b'r' {
            1usize
        } else if pos + 1 < len
            && (bytes[pos] == b'b' || bytes[pos] == b'c')
            && bytes[pos + 1] == b'r'
        {
            2usize
        } else {
            return None;
        };
        let mut j = pos + plen;
        let mut hashes = 0usize;
        while j < len && bytes[j] == b'#' {
            hashes += 1;
            j += 1;
        }
        if j < len && bytes[j] == b'"' {
            if prev_char_is_ident_continue(content, pos) {
                return None;
            }
            j += 1;
            while j < len {
                if bytes[j] == b'"' {
                    let mut h = 0usize;
                    while h < hashes && j + 1 + h < len && bytes[j + 1 + h] == b'#' {
                        h += 1;
                    }
                    if h == hashes {
                        return Some(j + 1 + hashes);
                    }
                }
                j += 1;
            }
            return Some(len);
        }
        None
    };

    let try_char_lit = |pos: usize| -> Option<usize> {
        let is_bchar = pos + 1 < len
            && bytes[pos] == b'b'
            && bytes[pos + 1] == b'\''
            && !prev_char_is_ident_continue(content, pos);
        if bytes[pos] != b'\'' && !is_bchar {
            return None;
        }
        let quote_pos = if is_bchar { pos + 1 } else { pos };
        let next_pos = quote_pos + 1;
        if next_pos < len && bytes[next_pos] == b'\\' {
            let mut k = next_pos + 1;
            if k < len && bytes[k] != b'\n' {
                k += 1;
            }
            while k < len && bytes[k] != b'\'' && bytes[k] != b'\n' {
                k += 1;
            }
            if k < len && bytes[k] == b'\'' {
                return Some(k + 1);
            }
            return None;
        }
        if next_pos < len {
            if let Some(ch) = content[next_pos..].chars().next() {
                let after_ch = next_pos + ch.len_utf8();
                if ch != '\n' && after_ch < len && bytes[after_ch] == b'\'' {
                    return Some(after_ch + 1);
                }
            }
        }
        None
    };

    let has_matching_generic_close =
        |start: usize, in_expr_context: bool, is_turbofish: bool| -> bool {
            let limit = len.min(start.saturating_add(4096));
            let mut j = start;
            let mut ang = 1usize;
            let mut p = 0usize;
            let mut br = 0usize;
            let mut bc = 0usize;
            while j < limit {
                if j + 1 < len && bytes[j] == b'/' && bytes[j + 1] == b'/' {
                    j += 2;
                    while j < len && bytes[j] != b'\n' {
                        j += 1;
                    }
                    continue;
                }
                if j + 1 < len && bytes[j] == b'/' && bytes[j + 1] == b'*' {
                    j += 2;
                    let mut cdepth = 1usize;
                    while j < len && cdepth > 0 {
                        if j + 1 < len && bytes[j] == b'/' && bytes[j + 1] == b'*' {
                            cdepth += 1;
                            j += 2;
                        } else if j + 1 < len && bytes[j] == b'*' && bytes[j + 1] == b'/' {
                            cdepth -= 1;
                            j += 2;
                        } else {
                            j += 1;
                        }
                    }
                    continue;
                }
                if let Some(end) = try_raw_str(j) {
                    j = end;
                    continue;
                }
                let is_prefixed = j + 1 < len
                    && (bytes[j] == b'b' || bytes[j] == b'c')
                    && bytes[j + 1] == b'"'
                    && !prev_char_is_ident_continue(content, j);
                if bytes[j] == b'"' || is_prefixed {
                    j += if is_prefixed { 2 } else { 1 };
                    while j < len {
                        if bytes[j] == b'\\' && j + 1 < len {
                            j += 2;
                        } else if bytes[j] == b'"' {
                            j += 1;
                            break;
                        } else {
                            j += 1;
                        }
                    }
                    continue;
                }
                if let Some(end) = try_char_lit(j) {
                    j = end;
                    continue;
                }
                if j + 1 < len && bytes[j] == b'-' && bytes[j + 1] == b'>' {
                    j += 2;
                    continue;
                }
                if j + 1 < len && bytes[j] == b'=' && bytes[j + 1] == b'>' {
                    if p == 0 && br == 0 && bc == 0 {
                        return false;
                    }
                    j += 2;
                    continue;
                }
                if j + 1 < len
                    && ((in_expr_context && bytes[j] == b'>' && bytes[j + 1] == b'=')
                        || (bytes[j] == b'=' && bytes[j + 1] == b'=')
                        || (bytes[j] == b'!' && bytes[j + 1] == b'=')
                        || (bytes[j] == b'&' && bytes[j + 1] == b'&')
                        || (bytes[j] == b'|' && bytes[j + 1] == b'|'))
                {
                    if p == 0 && br == 0 && bc == 0 {
                        return false;
                    }
                    j += 2;
                    continue;
                }
                if j + 1 < len && bytes[j] == b'<' && (bytes[j + 1] == b'=' || bytes[j + 1] == b'<')
                {
                    j += 2;
                    continue;
                }
                match bytes[j] {
                    b'(' => {
                        p += 1;
                        j += 1;
                    }
                    b')' => {
                        if p == 0 {
                            return false;
                        }
                        p -= 1;
                        j += 1;
                    }
                    b'[' => {
                        br += 1;
                        j += 1;
                    }
                    b']' => {
                        if br == 0 {
                            return false;
                        }
                        br -= 1;
                        j += 1;
                    }
                    b'{' => {
                        if p == 0 && br == 0 && in_expr_context && !is_turbofish {
                            return false;
                        }
                        bc += 1;
                        j += 1;
                    }
                    b'}' => {
                        if bc == 0 {
                            if p == 0 && br == 0 {
                                return false;
                            }
                        } else {
                            bc -= 1;
                        }
                        j += 1;
                    }
                    b';' | b'.' => {
                        if p == 0 && br == 0 && bc == 0 {
                            return false;
                        }
                        j += 1;
                    }
                    b'<' if p == 0 && br == 0 && bc == 0 => {
                        ang += 1;
                        j += 1;
                    }
                    b'>' if p == 0 && br == 0 && bc == 0 => {
                        ang -= 1;
                        if ang == 0 {
                            let mut k = j + 1;
                            while k < len {
                                if bytes[k].is_ascii_whitespace() {
                                    k += 1;
                                } else if k + 1 < len && bytes[k] == b'/' && bytes[k + 1] == b'/' {
                                    k += 2;
                                    while k < len && bytes[k] != b'\n' {
                                        k += 1;
                                    }
                                } else if k + 1 < len && bytes[k] == b'/' && bytes[k + 1] == b'*' {
                                    k += 2;
                                    let mut cdepth = 1usize;
                                    while k < len && cdepth > 0 {
                                        if k + 1 < len && bytes[k] == b'/' && bytes[k + 1] == b'*' {
                                            cdepth += 1;
                                            k += 2;
                                        } else if k + 1 < len
                                            && bytes[k] == b'*'
                                            && bytes[k + 1] == b'/'
                                        {
                                            cdepth -= 1;
                                            k += 2;
                                        } else {
                                            k += 1;
                                        }
                                    }
                                } else {
                                    break;
                                }
                            }
                            if k < len {
                                let next = bytes[k];
                                let allowed = match next {
                                    b',' | b';' | b')' | b']' | b'}' | b'=' | b'+' => true,
                                    b'(' | b':' => !in_expr_context || is_turbofish,
                                    b'{' => !in_expr_context || is_turbofish,
                                    b'-' => k + 1 < len && bytes[k + 1] == b'>',
                                    b if is_ident_start(b) => {
                                        !in_expr_context
                                            || read_ident(bytes, k)
                                                .is_some_and(|(ident, _)| ident == "as")
                                    }
                                    _ => false,
                                };
                                if !allowed {
                                    return false;
                                }
                            }
                            return true;
                        }
                        j += 1;
                    }
                    _ => {
                        j += 1;
                    }
                }
            }
            false
        };

    while i < len {
        let masked = strip_cfg_test && (in_cfg_test || pending_cfg_test);

        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            let start = i;
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            push_masked_both(&mut out_unmasked, &mut out_masked, &bytes[start..i]);
            continue;
        }

        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            let start = i;
            i += 2;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            push_masked_both(&mut out_unmasked, &mut out_masked, &bytes[start..i]);
            continue;
        }

        if let Some(end) = try_raw_str(i) {
            push_literal_both(&mut out_unmasked, &mut out_masked, &bytes[i..end], masked);
            last_two_code_bytes = (last_two_code_bytes.1, b'"');
            if pending_cfg_test
                && pending_is_cond_header
                && brace_depth == pending_depth
                && paren_depth == pending_paren
                && bracket_depth_code == pending_bracket
                && angle_depth == pending_angle
            {
                pending_cond_expect_expr = PendingCondExpr::None;
            }
            i = end;
            continue;
        }

        let is_prefixed_str = i + 1 < len
            && (bytes[i] == b'b' || bytes[i] == b'c')
            && bytes[i + 1] == b'"'
            && !prev_char_is_ident_continue(content, i);
        if bytes[i] == b'"' || is_prefixed_str {
            let start = i;
            i += if is_prefixed_str { 2 } else { 1 };
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            push_literal_both(&mut out_unmasked, &mut out_masked, &bytes[start..i], masked);
            last_two_code_bytes = (last_two_code_bytes.1, b'"');
            if pending_cfg_test
                && pending_is_cond_header
                && brace_depth == pending_depth
                && paren_depth == pending_paren
                && bracket_depth_code == pending_bracket
                && angle_depth == pending_angle
            {
                pending_cond_expect_expr = PendingCondExpr::None;
            }
            continue;
        }

        if let Some(end) = try_char_lit(i) {
            push_literal_both(&mut out_unmasked, &mut out_masked, &bytes[i..end], masked);
            last_two_code_bytes = (last_two_code_bytes.1, b'\'');
            if pending_cfg_test
                && pending_is_cond_header
                && brace_depth == pending_depth
                && paren_depth == pending_paren
                && bracket_depth_code == pending_bracket
                && angle_depth == pending_angle
            {
                pending_cond_expect_expr = PendingCondExpr::None;
            }
            i = end;
            continue;
        }

        let attr_open_bracket = if strip_cfg_test && !in_cfg_test && bytes[i] == b'#' {
            let mut next = i + 1;
            let mut gap_needs_norm = false;
            let mut is_inner_attr = false;
            let skip_attr_gap = |pos: &mut usize, gap_norm: &mut bool| {
                while *pos < len {
                    if bytes[*pos].is_ascii_whitespace() {
                        if bytes[*pos] == 0x0B || bytes[*pos] == 0x0C {
                            *gap_norm = true;
                        }
                        *pos += 1;
                    } else if *pos + 1 < len && bytes[*pos] == b'/' && bytes[*pos + 1] == b'/' {
                        *gap_norm = true;
                        *pos += 2;
                        while *pos < len && bytes[*pos] != b'\n' {
                            *pos += 1;
                        }
                    } else if *pos + 1 < len && bytes[*pos] == b'/' && bytes[*pos + 1] == b'*' {
                        *gap_norm = true;
                        *pos += 2;
                        let mut cdepth = 1usize;
                        while *pos < len && cdepth > 0 {
                            if *pos + 1 < len && bytes[*pos] == b'/' && bytes[*pos + 1] == b'*' {
                                cdepth += 1;
                                *pos += 2;
                            } else if *pos + 1 < len
                                && bytes[*pos] == b'*'
                                && bytes[*pos + 1] == b'/'
                            {
                                cdepth -= 1;
                                *pos += 2;
                            } else {
                                *pos += 1;
                            }
                        }
                    } else {
                        break;
                    }
                }
            };
            skip_attr_gap(&mut next, &mut gap_needs_norm);
            if next < len && bytes[next] == b'!' {
                is_inner_attr = true;
                next += 1;
                skip_attr_gap(&mut next, &mut gap_needs_norm);
            }
            if next < len && bytes[next] == b'[' {
                Some((next, gap_needs_norm, is_inner_attr))
            } else {
                None
            }
        } else {
            None
        };
        if let Some((bracket_pos, gap_needs_norm, is_inner_attr)) = attr_open_bracket {
            let start = i;
            let mut j = bracket_pos + 1;
            let mut bracket_depth = 1usize;
            let mut needs_norm = gap_needs_norm;
            while j < len && bracket_depth > 0 {
                if j + 1 < len && bytes[j] == b'/' && bytes[j + 1] == b'/' {
                    needs_norm = true;
                    j += 2;
                    while j < len && bytes[j] != b'\n' {
                        j += 1;
                    }
                    continue;
                }
                if j + 1 < len && bytes[j] == b'/' && bytes[j + 1] == b'*' {
                    needs_norm = true;
                    j += 2;
                    let mut cdepth = 1usize;
                    while j < len && cdepth > 0 {
                        if j + 1 < len && bytes[j] == b'/' && bytes[j + 1] == b'*' {
                            cdepth += 1;
                            j += 2;
                        } else if j + 1 < len && bytes[j] == b'*' && bytes[j + 1] == b'/' {
                            cdepth -= 1;
                            j += 2;
                        } else {
                            j += 1;
                        }
                    }
                    continue;
                }
                if let Some(end) = try_raw_str(j) {
                    needs_norm = true;
                    j = end;
                    continue;
                }
                if let Some(end) = try_char_lit(j) {
                    needs_norm = true;
                    j = end;
                    continue;
                }
                match bytes[j] {
                    b'"' => {
                        needs_norm = true;
                        j += 1;
                        while j < len {
                            if bytes[j] == b'\\' && j + 1 < len {
                                j += 2;
                            } else if bytes[j] == b'"' {
                                j += 1;
                                break;
                            } else {
                                j += 1;
                            }
                        }
                    }
                    b'[' => {
                        bracket_depth += 1;
                        j += 1;
                    }
                    b']' => {
                        bracket_depth -= 1;
                        j += 1;
                    }
                    0x0B | 0x0C | 0x80..=0xFF => {
                        needs_norm = true;
                        j += 1;
                    }
                    _ => j += 1,
                }
            }
            if pending_cfg_test {
                push_masked_both(&mut out_unmasked, &mut out_masked, &bytes[start..j]);
            } else {
                let attr_end = if bracket_depth == 0 && j > bracket_pos + 1 {
                    j - 1
                } else {
                    j
                };
                let attr_raw = &content[bracket_pos + 1..attr_end];
                let mut attr_clean_opt: Option<String> = None;
                let is_cfg_test = attr_raw.contains("cfg")
                    && attr_raw.contains("test")
                    && if !needs_norm {
                        is_cfg_test_attribute(attr_raw.trim())
                    } else {
                        let clean = preprocess_rust_source(attr_raw, false, true);
                        let matched = is_cfg_test_attribute(clean.trim());
                        attr_clean_opt = Some(clean);
                        matched
                    };
                if is_cfg_test {
                    if is_inner_attr {
                        pending_cfg_test = false;
                        pending_semi_terminated = false;
                        pending_item_kw = PendingItemKw::Unknown;
                        in_where_clause = false;
                        in_cfg_test = true;
                        cfg_test_is_inner = true;
                        if brace_depth == 0 {
                            cfg_test_until_eof = true;
                            cfg_test_depth = 0;
                        } else {
                            cfg_test_until_eof = false;
                            cfg_test_depth = brace_depth - 1;
                        }
                    } else {
                        pending_cfg_test = true;
                        pending_depth = brace_depth;
                        pending_paren = paren_depth;
                        pending_bracket = bracket_depth_code;
                        pending_angle = angle_depth;
                        pending_in_pipe = in_pipe_params;
                        pending_semi_terminated = false;
                        pending_item_kw = PendingItemKw::Unknown;
                        pending_is_cond_header = false;
                        pending_cond_expect_expr = PendingCondExpr::None;
                        pending_cond_in_pat = false;
                        pending_cond_nested_blocks = 0;
                        in_where_clause = false;
                    }
                    push_masked_both(&mut out_unmasked, &mut out_masked, &bytes[start..j]);
                } else if !needs_norm {
                    if let Some(buf) = out_unmasked.as_mut() {
                        buf.extend_from_slice(&bytes[start..j]);
                    }
                    if let Some(buf) = out_masked.as_mut() {
                        buf.extend_from_slice(&bytes[start..j]);
                    }
                } else if let Some(attr_clean) = attr_clean_opt {
                    if let Some(buf) = out_masked.as_mut() {
                        if bracket_pos == start + 1 {
                            buf.extend_from_slice(b"#[");
                        } else {
                            let prefix_clean = preprocess_rust_source(
                                &content[start..bracket_pos + 1],
                                false,
                                true,
                            );
                            buf.extend_from_slice(prefix_clean.as_bytes());
                        }
                        buf.extend_from_slice(attr_clean.as_bytes());
                        if attr_end < j {
                            buf.push(b']');
                        }
                    }
                    if let Some(buf) = out_unmasked.as_mut() {
                        let attr_norm = preprocess_rust_source(&content[start..j], false, false);
                        buf.extend_from_slice(attr_norm.as_bytes());
                    }
                } else {
                    let (u_norm, m_norm) = preprocess_rust_source_impl(
                        &content[start..j],
                        false,
                        out_unmasked.is_some(),
                        out_masked.is_some(),
                    );
                    if let Some(buf) = out_unmasked.as_mut() {
                        buf.extend_from_slice(u_norm.as_bytes());
                    }
                    if let Some(buf) = out_masked.as_mut() {
                        buf.extend_from_slice(m_norm.as_bytes());
                    }
                }
            }
            i = j;
            continue;
        }

        let b = bytes[i];
        if strip_cfg_test {
            let prev_two_code_bytes = last_two_code_bytes;
            if !b.is_ascii_whitespace() {
                last_two_code_bytes = (last_two_code_bytes.1, b);
            }
            if strip_cfg_test
                && pending_cfg_test
                && !in_cfg_test
                && brace_depth == pending_depth
                && paren_depth == pending_paren
                && bracket_depth_code == pending_bracket
                && angle_depth == pending_angle
                && is_ident_start(b)
                && !prev_char_is_ident_continue(content, i)
                && !(i > 0 && bytes[i - 1] == b'\'')
                && !(i > 0 && bytes[i - 1] == b'#')
            {
                if let Some((kw, kw_end)) = read_ident(bytes, i) {
                    let is_raw = kw == "r" && kw_end < len && bytes[kw_end] == b'#';
                    let is_kw = !is_raw && is_ident_boundary_right(content, kw_end);
                    if is_kw && kw == "where" {
                        in_where_clause = true;
                    }
                    if pending_item_kw == PendingItemKw::Unknown {
                        if is_kw && matches!(kw, "pub" | "unsafe" | "else") {
                            // Visibility (`pub`, `pub(...)`), `unsafe`, and `else` precede the item/branch keyword.
                        } else if is_kw && matches!(kw, "const" | "static" | "type" | "let") {
                            pending_item_kw = PendingItemKw::SemiInit;
                        } else {
                            if is_kw && matches!(kw, "if" | "while" | "match" | "for") {
                                pending_is_cond_header = true;
                                pending_cond_expect_expr = if kw != "for" {
                                    PendingCondExpr::ExpectExpr
                                } else {
                                    PendingCondExpr::None
                                };
                                pending_cond_in_pat = kw == "for";
                                pending_cond_nested_blocks = 0;
                            }
                            pending_item_kw = PendingItemKw::Other;
                        }
                    } else if pending_is_cond_header {
                        let is_hrtb_for = is_kw && kw == "for" && {
                            let mut after = kw_end;
                            while after < len {
                                if bytes[after].is_ascii_whitespace() {
                                    after += 1;
                                } else if after + 1 < len
                                    && bytes[after] == b'/'
                                    && bytes[after + 1] == b'/'
                                {
                                    after += 2;
                                    while after < len && bytes[after] != b'\n' {
                                        after += 1;
                                    }
                                } else if after + 1 < len
                                    && bytes[after] == b'/'
                                    && bytes[after + 1] == b'*'
                                {
                                    after += 2;
                                    let mut cdepth = 1usize;
                                    while after < len && cdepth > 0 {
                                        if after + 1 < len
                                            && bytes[after] == b'/'
                                            && bytes[after + 1] == b'*'
                                        {
                                            cdepth += 1;
                                            after += 2;
                                        } else if after + 1 < len
                                            && bytes[after] == b'*'
                                            && bytes[after + 1] == b'/'
                                        {
                                            cdepth -= 1;
                                            after += 2;
                                        } else {
                                            after += 1;
                                        }
                                    }
                                } else {
                                    break;
                                }
                            }
                            after < len && bytes[after] == b'<'
                        };
                        if is_kw && matches!(kw, "if" | "while" | "match" | "for") && !is_hrtb_for {
                            pending_cond_nested_blocks += 1;
                            pending_cond_expect_expr = if kw != "for" {
                                PendingCondExpr::ExpectExpr
                            } else {
                                PendingCondExpr::None
                            };
                            pending_cond_in_pat = kw == "for";
                        } else if is_kw && kw == "let" {
                            pending_cond_in_pat = true;
                            pending_cond_expect_expr = PendingCondExpr::None;
                        } else if is_kw && kw == "in" {
                            pending_cond_in_pat = false;
                            pending_cond_expect_expr = PendingCondExpr::ExpectExpr;
                        } else {
                            pending_cond_expect_expr = if is_kw
                                && matches!(
                                    kw,
                                    "unsafe"
                                        | "async"
                                        | "const"
                                        | "move"
                                        | "loop"
                                        | "try"
                                        | "else"
                                        | "return"
                                        | "break"
                                        | "yield"
                                        | "mut"
                                        | "ref"
                                        | "as"
                                ) {
                                PendingCondExpr::ExpectExpr
                            } else {
                                PendingCondExpr::None
                            };
                        }
                    }
                }
            } else if strip_cfg_test
                && pending_cfg_test
                && !in_cfg_test
                && pending_is_cond_header
                && brace_depth == pending_depth
                && paren_depth == pending_paren
                && bracket_depth_code == pending_bracket
                && angle_depth == pending_angle
                && !b.is_ascii_whitespace()
                && !matches!(b, b'{' | b'}' | b'(' | b')' | b'[' | b']')
            {
                if b == b'=' && i > 0 && bytes[i - 1] == b'.' {
                    // `..=` range-inclusive operator in NO_STRUCT_LITERAL header position:
                    // bare `{` after `..=` is never a range upper bound in Rust.
                    pending_cond_expect_expr = PendingCondExpr::None;
                } else if b == b'='
                    && !(i + 1 < len && (bytes[i + 1] == b'=' || bytes[i + 1] == b'>'))
                    && !(i > 0 && matches!(bytes[i - 1], b'=' | b'!' | b'<' | b'>'))
                {
                    pending_cond_in_pat = false;
                    pending_cond_expect_expr = PendingCondExpr::ExpectExpr;
                } else if b == b'.' && i + 1 < len && bytes[i + 1] == b'.' {
                    // `..` / `..=` range operator in NO_STRUCT_LITERAL header position.
                    pending_cond_expect_expr = PendingCondExpr::None;
                } else if matches!(
                    b,
                    b'=' | b'&'
                        | b'|'
                        | b'!'
                        | b'+'
                        | b'-'
                        | b'*'
                        | b'/'
                        | b'%'
                        | b'^'
                        | b'<'
                        | b'>'
                        | b','
                        | b';'
                        | b':'
                ) {
                    pending_cond_expect_expr = PendingCondExpr::ExpectExpr;
                } else if b.is_ascii_digit() {
                    pending_cond_expect_expr = PendingCondExpr::None;
                } else if b >= 0x80 {
                    if let Some(ch) = content[i..].chars().next() {
                        if !matches!(
                            ch,
                            '\u{0085}' | '\u{200E}' | '\u{200F}' | '\u{2028}' | '\u{2029}'
                        ) {
                            pending_cond_expect_expr = PendingCondExpr::None;
                        }
                    }
                }
            }
            if b == b'='
                && strip_cfg_test
                && pending_cfg_test
                && !in_cfg_test
                && pending_item_kw == PendingItemKw::SemiInit
                && brace_depth == pending_depth
                && paren_depth == pending_paren
                && bracket_depth_code == pending_bracket
                && angle_depth == pending_angle
                && !(i + 1 < len && (bytes[i + 1] == b'=' || bytes[i + 1] == b'>'))
                && !(i > 0 && matches!(bytes[i - 1], b'=' | b'!' | b'<' | b'>'))
            {
                pending_semi_terminated = true;
            }

            if b == b'{' {
                if strip_cfg_test
                    && pending_cfg_test
                    && !in_cfg_test
                    && !pending_semi_terminated
                    && brace_depth == pending_depth
                    && paren_depth == pending_paren
                    && bracket_depth_code == pending_bracket
                    && angle_depth == pending_angle
                {
                    let is_cond_inner_block = if pending_is_cond_header {
                        if pending_cond_in_pat {
                            true
                        } else if pending_cond_expect_expr == PendingCondExpr::ExpectExpr {
                            pending_cond_expect_expr = PendingCondExpr::None;
                            true
                        } else if pending_cond_nested_blocks > 0 {
                            pending_cond_nested_blocks -= 1;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if !is_cond_inner_block {
                        in_cfg_test = true;
                        cfg_test_depth = brace_depth;
                        pending_is_cond_header = false;
                        pending_cond_expect_expr = PendingCondExpr::None;
                        pending_cond_in_pat = false;
                        pending_cond_nested_blocks = 0;
                        pending_cfg_test = false;
                        pending_item_kw = PendingItemKw::Unknown;
                        in_where_clause = false;
                    }
                }
                scope_stack.push((angle_depth, in_pipe_params));
                angle_depth = 0;
                in_pipe_params = false;
                brace_depth = brace_depth.saturating_add(1);
                push_byte_both(
                    &mut out_unmasked,
                    &mut out_masked,
                    if strip_cfg_test && (in_cfg_test || pending_cfg_test) {
                        b' '
                    } else {
                        b
                    },
                );
                i += 1;
                continue;
            }

            if b == b'}' {
                let was_in_cfg = strip_cfg_test
                    && (in_cfg_test || (pending_cfg_test && brace_depth > pending_depth));
                if strip_cfg_test
                    && pending_cfg_test
                    && !in_cfg_test
                    && brace_depth == pending_depth
                {
                    pending_cfg_test = false;
                    pending_semi_terminated = false;
                    pending_item_kw = PendingItemKw::Unknown;
                    in_where_clause = false;
                }
                if let Some((prev_angle, prev_pipe)) = scope_stack.pop() {
                    angle_depth = prev_angle;
                    in_pipe_params = prev_pipe;
                } else {
                    angle_depth = 0;
                    in_pipe_params = false;
                }
                brace_depth = brace_depth.saturating_sub(1);
                if strip_cfg_test
                    && pending_cfg_test
                    && !in_cfg_test
                    && pending_is_cond_header
                    && brace_depth == pending_depth
                    && paren_depth == pending_paren
                    && bracket_depth_code == pending_bracket
                    && angle_depth == pending_angle
                {
                    pending_cond_expect_expr = PendingCondExpr::None;
                }
                let mut preserve_closing_brace = false;
                if strip_cfg_test
                    && in_cfg_test
                    && !cfg_test_until_eof
                    && brace_depth <= cfg_test_depth
                {
                    in_cfg_test = false;
                    if cfg_test_is_inner {
                        cfg_test_is_inner = false;
                        preserve_closing_brace = true;
                    } else {
                        let mut la = i + 1;
                        while la < len {
                            if bytes[la].is_ascii_whitespace()
                                || bytes[la] == 0x0B
                                || bytes[la] == 0x0C
                            {
                                la += 1;
                            } else if la + 1 < len && bytes[la] == b'/' && bytes[la + 1] == b'/' {
                                la += 2;
                                while la < len && bytes[la] != b'\n' {
                                    la += 1;
                                }
                            } else if la + 1 < len && bytes[la] == b'/' && bytes[la + 1] == b'*' {
                                la += 2;
                                let mut cdepth = 1usize;
                                while la < len && cdepth > 0 {
                                    if la + 1 < len && bytes[la] == b'/' && bytes[la + 1] == b'*' {
                                        cdepth += 1;
                                        la += 2;
                                    } else if la + 1 < len
                                        && bytes[la] == b'*'
                                        && bytes[la + 1] == b'/'
                                    {
                                        cdepth -= 1;
                                        la += 2;
                                    } else {
                                        la += 1;
                                    }
                                }
                            } else {
                                break;
                            }
                        }
                        let next_is_else = la + 4 <= len
                            && &bytes[la..la + 4] == b"else"
                            && is_ident_boundary_right(content, la + 4);
                        let next_is_fat_arrow =
                            la + 1 < len && bytes[la] == b'=' && bytes[la + 1] == b'>';
                        if next_is_else || next_is_fat_arrow {
                            pending_cfg_test = true;
                            pending_depth = brace_depth;
                            pending_paren = paren_depth;
                            pending_bracket = bracket_depth_code;
                            pending_angle = angle_depth;
                            pending_in_pipe = in_pipe_params;
                            pending_semi_terminated = false;
                            pending_item_kw = PendingItemKw::Unknown;
                            pending_is_cond_header = false;
                            pending_cond_expect_expr = PendingCondExpr::None;
                            pending_cond_in_pat = false;
                            pending_cond_nested_blocks = 0;
                            in_where_clause = false;
                        }
                    }
                }
                push_byte_both(
                    &mut out_unmasked,
                    &mut out_masked,
                    if was_in_cfg && !preserve_closing_brace {
                        b' '
                    } else {
                        b
                    },
                );
                i += 1;
                continue;
            }

            if b == b')'
                && strip_cfg_test
                && pending_cfg_test
                && !in_cfg_test
                && brace_depth == pending_depth
                && paren_depth == pending_paren
                && bracket_depth_code == pending_bracket
            {
                pending_cfg_test = false;
                pending_semi_terminated = false;
                pending_item_kw = PendingItemKw::Unknown;
                in_where_clause = false;
                if let Some((prev_angle, prev_pipe)) = scope_stack.pop() {
                    angle_depth = prev_angle;
                    in_pipe_params = prev_pipe;
                }
                paren_depth = paren_depth.saturating_sub(1);
                push_byte_both(&mut out_unmasked, &mut out_masked, b);
                i += 1;
                continue;
            }
            if b == b']'
                && strip_cfg_test
                && pending_cfg_test
                && !in_cfg_test
                && brace_depth == pending_depth
                && paren_depth == pending_paren
                && bracket_depth_code == pending_bracket
            {
                pending_cfg_test = false;
                pending_semi_terminated = false;
                pending_item_kw = PendingItemKw::Unknown;
                in_where_clause = false;
                if let Some((prev_angle, prev_pipe)) = scope_stack.pop() {
                    angle_depth = prev_angle;
                    in_pipe_params = prev_pipe;
                }
                bracket_depth_code = bracket_depth_code.saturating_sub(1);
                push_byte_both(&mut out_unmasked, &mut out_masked, b);
                i += 1;
                continue;
            }

            let is_cmp_or_shift_lt = b == b'<'
                && ((i + 1 < len && (bytes[i + 1] == b'=' || bytes[i + 1] == b'<'))
                    || (i > 0 && bytes[i - 1] == b'<'));
            let is_fat_arrow_gt = b == b'>' && i > 0 && bytes[i - 1] == b'=';
            let is_non_generic_gt = b == b'>'
                && ((i > 0 && (bytes[i - 1] == b'-' || bytes[i - 1] == b'='))
                    || (angle_depth == 0
                        && ((i + 1 < len && (bytes[i + 1] == b'=' || bytes[i + 1] == b'>'))
                            || (i > 0 && bytes[i - 1] == b'>'))));
            let is_single_pipe = b == b'|'
                && !(i > 0 && bytes[i - 1] == b'|')
                && !(i + 1 < len && (bytes[i + 1] == b'|' || bytes[i + 1] == b'='));
            let pipe_starts_closure = is_single_pipe
                && !in_pipe_params
                && has_matching_closure_pipe_params(bytes, i)
                && {
                    let ref_out: &[u8] = out_masked
                        .as_deref()
                        .or(out_unmasked.as_deref())
                        .unwrap_or(&[]);
                    let mut p = ref_out.len();
                    while p > 0 && ref_out[p - 1].is_ascii_whitespace() {
                        p -= 1;
                    }
                    if p == 0 {
                        true
                    } else {
                        let prev = ref_out[p - 1];
                        let closed_attr = if prev == b']' {
                            let mut k = p - 1;
                            let mut depth = 1usize;
                            while k > 0 && depth > 0 {
                                k -= 1;
                                match ref_out[k] {
                                    b']' => depth += 1,
                                    b'[' => depth -= 1,
                                    _ => {}
                                }
                            }
                            if depth == 0 {
                                let mut q = k;
                                while q > 0 && ref_out[q - 1].is_ascii_whitespace() {
                                    q -= 1;
                                }
                                q > 0 && ref_out[q - 1] == b'#'
                            } else {
                                false
                            }
                        } else {
                            false
                        };
                        closed_attr
                            || matches!(
                                prev,
                                b'=' | b'('
                                    | b'['
                                    | b'{'
                                    | b'}'
                                    | b','
                                    | b';'
                                    | b'>'
                                    | b':'
                                    | b'&'
                                    | b'.'
                            )
                            || [
                                "move", "return", "break", "async", "static", "mut", "match", "if",
                                "while", "for", "in", "loop", "else", "yield",
                            ]
                            .iter()
                            .any(|kw| {
                                let kw_bytes = kw.as_bytes();
                                ref_out[..p].ends_with(kw_bytes)
                                    && !prev_bytes_char_is_ident_continue(
                                        ref_out,
                                        p - kw_bytes.len(),
                                    )
                            })
                    }
                };

            if b == b'>'
                && !is_non_generic_gt
                && strip_cfg_test
                && pending_cfg_test
                && !in_cfg_test
                && pending_angle > 0
                && angle_depth == pending_angle
                && brace_depth == pending_depth
                && paren_depth == pending_paren
                && bracket_depth_code == pending_bracket
            {
                pending_cfg_test = false;
                pending_semi_terminated = false;
                pending_item_kw = PendingItemKw::Unknown;
                in_where_clause = false;
                angle_depth = angle_depth.saturating_sub(1);
                push_byte_both(&mut out_unmasked, &mut out_masked, b);
                i += 1;
                continue;
            }
            if is_single_pipe
                && strip_cfg_test
                && pending_cfg_test
                && !in_cfg_test
                && pending_in_pipe
                && in_pipe_params
                && brace_depth == pending_depth
                && paren_depth == pending_paren
                && bracket_depth_code == pending_bracket
            {
                pending_cfg_test = false;
                pending_semi_terminated = false;
                pending_item_kw = PendingItemKw::Unknown;
                in_where_clause = false;
                in_pipe_params = false;
                push_byte_both(&mut out_unmasked, &mut out_masked, b);
                i += 1;
                continue;
            }

            match b {
                b'(' => {
                    scope_stack.push((angle_depth, in_pipe_params));
                    angle_depth = 0;
                    in_pipe_params = false;
                    paren_depth = paren_depth.saturating_add(1);
                }
                b')' => {
                    if let Some((prev_angle, prev_pipe)) = scope_stack.pop() {
                        angle_depth = prev_angle;
                        in_pipe_params = prev_pipe;
                    }
                    paren_depth = paren_depth.saturating_sub(1);
                    if pending_cfg_test
                        && pending_is_cond_header
                        && brace_depth == pending_depth
                        && paren_depth == pending_paren
                        && bracket_depth_code == pending_bracket
                        && angle_depth == pending_angle
                    {
                        pending_cond_expect_expr = PendingCondExpr::None;
                    }
                }
                b'[' => {
                    scope_stack.push((angle_depth, in_pipe_params));
                    angle_depth = 0;
                    in_pipe_params = false;
                    bracket_depth_code = bracket_depth_code.saturating_add(1);
                }
                b']' => {
                    if let Some((prev_angle, prev_pipe)) = scope_stack.pop() {
                        angle_depth = prev_angle;
                        in_pipe_params = prev_pipe;
                    }
                    bracket_depth_code = bracket_depth_code.saturating_sub(1);
                    if pending_cfg_test
                        && pending_is_cond_header
                        && brace_depth == pending_depth
                        && paren_depth == pending_paren
                        && bracket_depth_code == pending_bracket
                        && angle_depth == pending_angle
                    {
                        pending_cond_expect_expr = PendingCondExpr::None;
                    }
                }
                b'<' if !is_cmp_or_shift_lt && {
                    let in_call_or_array_expr = paren_depth > 0 || bracket_depth_code > 0;
                    let ref_out: &[u8] = out_masked
                        .as_deref()
                        .or(out_unmasked.as_deref())
                        .unwrap_or(&[]);
                    let lookbehind = if masked { &bytes[..i] } else { ref_out };
                    let is_decl_generic = prev_tokens_open_decl_generics(lookbehind);
                    let in_expr_context =
                        !is_decl_generic && (in_call_or_array_expr || brace_depth > 0);
                    let is_turbofish = prev_two_code_bytes == (b':', b':');
                    let prev = prev_two_code_bytes.1;
                    let prev_is_expr_value = prev.is_ascii_alphanumeric()
                        || prev == b'_'
                        || prev >= 0x80
                        || matches!(prev, b')' | b']' | b'"' | b'\'');
                    (!in_expr_context
                        || is_decl_generic
                        || angle_depth > 0
                        || is_turbofish
                        || !prev_is_expr_value)
                        && has_matching_generic_close(i + 1, in_expr_context, is_turbofish)
                } =>
                {
                    angle_depth = angle_depth.saturating_add(1);
                }
                b'>' if is_fat_arrow_gt => {
                    angle_depth = 0;
                    in_pipe_params = false;
                    if pending_cfg_test
                        && brace_depth == pending_depth
                        && paren_depth == pending_paren
                        && bracket_depth_code == pending_bracket
                    {
                        pending_angle = 0;
                    }
                }
                b'>' if !is_non_generic_gt => {
                    let prev_angle = angle_depth;
                    angle_depth = angle_depth.saturating_sub(1);
                    if pending_cfg_test
                        && brace_depth == pending_depth
                        && paren_depth == pending_paren
                        && bracket_depth_code == pending_bracket
                    {
                        if pending_angle > angle_depth {
                            pending_angle = angle_depth;
                        }
                        if pending_is_cond_header
                            && prev_angle > pending_angle
                            && angle_depth == pending_angle
                        {
                            pending_cond_expect_expr = PendingCondExpr::None;
                        }
                    }
                }
                b'|' if is_single_pipe => {
                    if in_pipe_params {
                        in_pipe_params = false;
                    } else if pipe_starts_closure {
                        in_pipe_params = true;
                    }
                }
                b';' => {
                    angle_depth = 0;
                    in_pipe_params = false;
                    if pending_cfg_test
                        && brace_depth == pending_depth
                        && paren_depth == pending_paren
                        && bracket_depth_code == pending_bracket
                    {
                        pending_angle = 0;
                    }
                }
                _ => {}
            }

            let comma_can_terminate = b == b','
                && !in_where_clause
                && angle_depth <= pending_angle
                && (pending_depth > 0
                    || pending_paren > 0
                    || pending_bracket > 0
                    || pending_angle > 0
                    || pending_in_pipe);
            if (b == b';' || comma_can_terminate)
                && strip_cfg_test
                && pending_cfg_test
                && !in_cfg_test
                && brace_depth == pending_depth
                && paren_depth == pending_paren
                && bracket_depth_code == pending_bracket
            {
                pending_cfg_test = false;
                pending_semi_terminated = false;
                pending_item_kw = PendingItemKw::Unknown;
                in_where_clause = false;
                push_byte_both(&mut out_unmasked, &mut out_masked, b' ');
                i += 1;
                continue;
            }
        }

        // Normalize ASCII vertical tab (0x0B) and form feed (0x0C) to ASCII space.
        if b == 0x0B || b == 0x0C {
            push_byte_both(&mut out_unmasked, &mut out_masked, b' ');
            i += 1;
            continue;
        }

        // Normalize non-ASCII Rust Pattern_White_Space (U+0085, U+200E, U+200F, U+2028, U+2029)
        // outside string literals to equal-byte-length ASCII spaces so byte offsets stay aligned.
        if b >= 0x80 {
            if let Some(ch) = content[i..].chars().next() {
                let ch_len = ch.len_utf8();
                if matches!(
                    ch,
                    '\u{0085}' | '\u{200E}' | '\u{200F}' | '\u{2028}' | '\u{2029}'
                ) || masked
                {
                    if let Some(buf) = out_unmasked.as_mut() {
                        buf.resize(buf.len() + ch_len, b' ');
                    }
                    if let Some(buf) = out_masked.as_mut() {
                        buf.resize(buf.len() + ch_len, b' ');
                    }
                } else {
                    if let Some(buf) = out_unmasked.as_mut() {
                        buf.extend_from_slice(&bytes[i..i + ch_len]);
                    }
                    if let Some(buf) = out_masked.as_mut() {
                        buf.extend_from_slice(&bytes[i..i + ch_len]);
                    }
                }
                i += ch_len;
                continue;
            }
        }

        push_byte_both(
            &mut out_unmasked,
            &mut out_masked,
            if masked && b != b'\n' { b' ' } else { b },
        );
        i += 1;
    }

    (
        out_unmasked
            .map(|v| String::from_utf8(v).expect("preprocessed Rust source remains valid UTF-8"))
            .unwrap_or_default(),
        out_masked
            .map(|v| String::from_utf8(v).expect("preprocessed Rust source remains valid UTF-8"))
            .unwrap_or_default(),
    )
}

/// Gate 1: Epistemic isolation of `tools/ucc-safety-contract/Cargo.toml` and its sources.
/// Fails closed if the manifest or `src/` is missing or references any forbidden hardware/spec crate.
pub fn check_safety_contract_isolation(repo_root: &Path) -> Phase2GateReport {
    check_safety_contract_isolation_with_preloaded(repo_root, None)
}

fn check_safety_contract_isolation_with_preloaded(
    repo_root: &Path,
    preloaded_contract_src: Option<&[PreloadedSafetyContractSrc]>,
) -> Phase2GateReport {
    let manifest_path = repo_root.join(SAFETY_CONTRACT_MANIFEST_REL_PATH);
    match check_path_no_symlinks(repo_root, SAFETY_CONTRACT_MANIFEST_REL_PATH) {
        Ok(Some(meta)) if meta.is_file() => {}
        Ok(_) => {
            return Phase2GateReport {
                rule: "SAFETY_CONTRACT_EPISTEMIC_ISOLATION",
                passed: false,
                violations: Vec::new(),
                error: Some(format!(
                    "Missing or unreadable {}: not a regular file",
                    SAFETY_CONTRACT_MANIFEST_REL_PATH
                )),
            };
        }
        Err(err) => {
            return Phase2GateReport {
                rule: "SAFETY_CONTRACT_EPISTEMIC_ISOLATION",
                passed: false,
                violations: Vec::new(),
                error: Some(format!("{SAFETY_CONTRACT_MANIFEST_REL_PATH}: {err}")),
            };
        }
    }
    let content = match crate::read_regular_to_string_nofollow(&manifest_path) {
        Ok(c) => c,
        Err(err) => {
            return Phase2GateReport {
                rule: "SAFETY_CONTRACT_EPISTEMIC_ISOLATION",
                passed: false,
                violations: Vec::new(),
                error: Some(format!(
                    "Missing or unreadable {}: {err}",
                    SAFETY_CONTRACT_MANIFEST_REL_PATH
                )),
            };
        }
    };

    let mut violations = check_safety_contract_manifest_content(&content);

    let crate_root = repo_root.join("tools/ucc-safety-contract");
    match check_path_no_symlinks(repo_root, SAFETY_CONTRACT_SRC_REL_PATH) {
        Ok(Some(meta)) if meta.is_dir() => {}
        Ok(_) => {
            return Phase2GateReport {
                rule: "SAFETY_CONTRACT_EPISTEMIC_ISOLATION",
                passed: false,
                violations,
                error: Some(format!(
                    "Missing {} directory",
                    SAFETY_CONTRACT_SRC_REL_PATH
                )),
            };
        }
        Err(err) => {
            return Phase2GateReport {
                rule: "SAFETY_CONTRACT_EPISTEMIC_ISOLATION",
                passed: false,
                violations,
                error: Some(format!("{SAFETY_CONTRACT_SRC_REL_PATH}: {err}")),
            };
        }
    }

    // Verify tools/Cargo.toml workspace dependencies and [patch] do not redirect allowlisted crates.
    let tools_manifest_path = repo_root.join("tools/Cargo.toml");
    match fs::symlink_metadata(&tools_manifest_path) {
        Ok(m) if m.file_type().is_symlink() => {
            return Phase2GateReport {
                rule: "SAFETY_CONTRACT_EPISTEMIC_ISOLATION",
                passed: false,
                violations,
                error: Some(format!(
                    "symlink is forbidden: {}",
                    tools_manifest_path.display()
                )),
            };
        }
        Ok(_) => match crate::read_regular_to_string_nofollow(&tools_manifest_path) {
            Ok(tools_manifest) => {
                violations.extend(check_tools_workspace_manifest_for_safety_contract(
                    &tools_manifest,
                ));
            }
            Err(err) => {
                return Phase2GateReport {
                    rule: "SAFETY_CONTRACT_EPISTEMIC_ISOLATION",
                    passed: false,
                    violations,
                    error: Some(format!("Failed reading tools/Cargo.toml: {err}")),
                };
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Phase2GateReport {
                rule: "SAFETY_CONTRACT_EPISTEMIC_ISOLATION",
                passed: false,
                violations,
                error: Some(format!("Failed reading tools/Cargo.toml: {err}")),
            };
        }
    }

    // Explicitly reject any `build.rs` regardless of file type (regular, symlink, FIFO, dir).
    let build_rs_path = crate_root.join("build.rs");
    match fs::symlink_metadata(&build_rs_path) {
        Ok(_) => {
            violations.push(
                "tools/ucc-safety-contract/build.rs: `build.rs` is forbidden inside `tools/ucc-safety-contract`"
                    .to_string(),
            );
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            violations.push(format!(
                "tools/ucc-safety-contract/build.rs: failed symlink check: {err}"
            ));
        }
    }

    // Reject any symlink or non-regular file and collect `.rs` files in a single walk.
    let mut rs_files = Vec::new();
    if let Err(err) = check_no_symlinks_and_collect_rs_files(
        repo_root,
        &crate_root,
        Some(&crate_root.join("target")),
        &mut violations,
        &mut rs_files,
    ) {
        return Phase2GateReport {
            rule: "SAFETY_CONTRACT_EPISTEMIC_ISOLATION",
            passed: false,
            violations,
            error: Some(format!("Failed scanning tools/ucc-safety-contract: {err}")),
        };
    }
    rs_files.sort();
    if rs_files.is_empty() {
        return Phase2GateReport {
            rule: "SAFETY_CONTRACT_EPISTEMIC_ISOLATION",
            passed: false,
            violations,
            error: Some(format!(
                "No .rs files found in {}",
                SAFETY_CONTRACT_SRC_REL_PATH
            )),
        };
    }

    for file in rs_files {
        let rel = file
            .strip_prefix(repo_root)
            .unwrap_or(&file)
            .to_string_lossy()
            .replace('\\', "/");
        let preloaded_content = preloaded_contract_src
            .and_then(|files| files.iter().find(|f| f.path == file))
            .map(|f| f.content.as_str());
        let owned_src;
        let src_res: Result<&str, std::io::Error> = match preloaded_content {
            Some(c) => Ok(c),
            None => match crate::read_regular_to_string_nofollow(&file) {
                Ok(s) => {
                    owned_src = s;
                    Ok(owned_src.as_str())
                }
                Err(err) => Err(err),
            },
        };
        match src_res {
            Ok(src) => {
                if rel == "tools/ucc-safety-contract/build.rs" {
                    violations.push(format!(
                        "{rel}: `build.rs` is forbidden inside `tools/ucc-safety-contract`"
                    ));
                }
                let (with_strings, code_only) = preprocess_rust_source_pair(src, false);
                let unescaped_all = unescape_rust_strings_in_source(&with_strings);
                let norm_paths = collapse_dotdot_in_text(&unescaped_all);
                for forbidden_path in [
                    "specs/hardware",
                    "crates/ucc-hardware",
                    "kernel/uwcc-rs",
                    "tools/ucc-spec-gen",
                    "../ucc-spec-gen",
                ] {
                    if norm_paths.contains(forbidden_path) {
                        violations.push(format!(
                            "{rel}: forbidden epistemic path reference `{forbidden_path}` (detected in normalized source)"
                        ));
                    }
                }
                let code_compact: String = code_only
                    .chars()
                    .filter(|c| !c.is_whitespace())
                    .collect::<String>()
                    .replace("r#", "");
                let is_top_level_test_file = rel
                    .strip_prefix("tools/ucc-safety-contract/tests/")
                    .is_some_and(|rest| !rest.contains('/'));
                let has_code_include = code_contains_include_macro_or_import(&code_only)
                    || code_contains_ident(&code_only, "include_bytes")
                    || code_compact.contains("#[path=")
                    || code_compact.contains("#![path=")
                    || has_cfg_attr_path_directive(&code_only);
                if has_code_include {
                    violations.push(format!(
                        "{rel}: `include!`, `include_bytes!`, and `#[path]` are forbidden inside `tools/ucc-safety-contract`"
                    ));
                }
                if !is_top_level_test_file
                    && (code_compact.contains("macro_rules!")
                        || code_compact.contains("std::fs")
                        || code_compact.contains("File::open")
                        || code_compact.contains("read_to_string")
                        || code_contains_ident(&code_only, "fs")
                        || code_contains_ident(&code_only, "OpenOptions")
                        || code_contains_ident(&code_only, "File"))
                {
                    violations.push(format!(
                        "{rel}: `macro_rules!` and `std::fs` I/O are forbidden in `tools/ucc-safety-contract` production sources"
                    ));
                }
                if code_contains_ident(&code_only, "include_str") {
                    if !is_top_level_test_file {
                        violations.push(format!(
                            "{rel}: `include_str!` is forbidden in `tools/ucc-safety-contract` production sources"
                        ));
                    } else if !all_include_str_calls_are_cargo_toml(&code_only, &with_strings) {
                        violations.push(format!(
                            "{rel}: forbidden dynamic or non-Cargo.toml `include_str!` in tests"
                        ));
                    }
                }
                let candidate_forbidden: Vec<&str> = FORBIDDEN_SAFETY_CONTRACT_DEPS
                    .iter()
                    .copied()
                    .filter(|forbidden| code_only.contains(forbidden))
                    .collect();
                if !candidate_forbidden.is_empty() {
                    for (idx, code) in code_only.lines().enumerate() {
                        for &forbidden in &candidate_forbidden {
                            if code_contains_ident(code, forbidden) {
                                violations.push(format!(
                                    "{}:{}: forbidden epistemic reference `{}`",
                                    rel,
                                    idx + 1,
                                    forbidden
                                ));
                            }
                        }
                    }
                }
            }
            Err(err) => {
                return Phase2GateReport {
                    rule: "SAFETY_CONTRACT_EPISTEMIC_ISOLATION",
                    passed: false,
                    violations,
                    error: Some(format!("Failed reading {rel}: {err}")),
                };
            }
        }
    }

    Phase2GateReport {
        rule: "SAFETY_CONTRACT_EPISTEMIC_ISOLATION",
        passed: violations.is_empty(),
        violations,
        error: None,
    }
}

pub(crate) fn split_toml_key_segments(key_path: &str) -> Vec<String> {
    #[derive(Copy, Clone, PartialEq, Eq)]
    enum KeyState {
        ExpectSegment,
        InBare,
        AfterSegment,
    }
    let mut segs = Vec::new();
    let mut cur = String::new();
    let mut in_quote: Option<char> = None;
    let mut escaped = false;
    let mut state = KeyState::ExpectSegment;
    for ch in key_path.chars() {
        if let Some(q) = in_quote {
            if q == '"' && escaped {
                cur.push(ch);
                escaped = false;
            } else if q == '"' && ch == '\\' {
                escaped = true;
            } else if ch == q {
                in_quote = None;
                segs.push(std::mem::take(&mut cur));
                state = KeyState::AfterSegment;
            } else {
                cur.push(ch);
            }
            continue;
        }
        match state {
            KeyState::ExpectSegment => match ch {
                ' ' | '\t' => {}
                '"' | '\'' => {
                    in_quote = Some(ch);
                }
                c if c.is_ascii_alphanumeric() || c == '_' || c == '-' => {
                    cur.push(c);
                    state = KeyState::InBare;
                }
                _ => return Vec::new(),
            },
            KeyState::InBare => match ch {
                c if c.is_ascii_alphanumeric() || c == '_' || c == '-' => {
                    cur.push(c);
                }
                ' ' | '\t' => {
                    segs.push(std::mem::take(&mut cur));
                    state = KeyState::AfterSegment;
                }
                '.' => {
                    segs.push(std::mem::take(&mut cur));
                    state = KeyState::ExpectSegment;
                }
                _ => return Vec::new(),
            },
            KeyState::AfterSegment => match ch {
                ' ' | '\t' => {}
                '.' => {
                    state = KeyState::ExpectSegment;
                }
                _ => return Vec::new(),
            },
        }
    }
    if in_quote.is_some() || escaped {
        return Vec::new();
    }
    match state {
        KeyState::InBare => {
            segs.push(cur);
            segs
        }
        KeyState::AfterSegment => segs,
        KeyState::ExpectSegment => Vec::new(),
    }
}

pub(crate) fn split_once_outside_quotes(s: &str, delim: char) -> Option<(&str, &str)> {
    let mut in_quote: Option<char> = None;
    let mut escaped = false;
    for (idx, ch) in s.char_indices() {
        if let Some(q) = in_quote {
            if q == '"' && escaped {
                escaped = false;
            } else if q == '"' && ch == '\\' {
                escaped = true;
            } else if ch == q {
                in_quote = None;
            }
        } else if ch == '"' || ch == '\'' {
            in_quote = Some(ch);
        } else if ch == delim {
            return Some((&s[..idx], &s[idx + ch.len_utf8()..]));
        }
    }
    None
}

fn is_dep_table_key(s: &str) -> bool {
    matches!(
        s,
        "dependencies"
            | "dev-dependencies"
            | "dev_dependencies"
            | "build-dependencies"
            | "build_dependencies"
    )
}

fn key_segments_reference_deps(segs: &[String]) -> bool {
    segs.iter().any(|s| is_dep_table_key(s))
}

fn check_no_symlinks_and_collect_rs_files(
    repo_root: &Path,
    dir: &Path,
    skip_dir: Option<&Path>,
    violations: &mut Vec<String>,
    rs_files: &mut Vec<PathBuf>,
) -> Result<(), String> {
    check_no_symlinks_and_collect_rs_files_inner(repo_root, dir, skip_dir, 0, violations, rs_files)
}

fn check_no_symlinks_and_collect_rs_files_inner(
    repo_root: &Path,
    dir: &Path,
    skip_dir: Option<&Path>,
    depth: usize,
    violations: &mut Vec<String>,
    rs_files: &mut Vec<PathBuf>,
) -> Result<(), String> {
    if depth > MAX_DIR_DEPTH {
        return Err(format!(
            "directory traversal depth limit ({MAX_DIR_DEPTH}) exceeded at {}",
            dir.display()
        ));
    }
    let rel_dir = dir
        .strip_prefix(repo_root)
        .unwrap_or(dir)
        .to_string_lossy()
        .replace('\\', "/");
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            violations.push(format!(
                "{rel_dir}: symlinks are forbidden inside `tools/ucc-safety-contract`"
            ));
            return Ok(());
        }
        Ok(_) => {}
        Err(err) => {
            violations.push(format!("{rel_dir}: failed symlink check: {err}"));
            return Err(format!("symlink_metadata failed: {err}"));
        }
    }
    let entries = fs::read_dir(dir).map_err(|err| {
        violations.push(format!("{rel_dir}: failed reading directory: {err}"));
        format!("read_dir failed: {err}")
    })?;
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in entries {
        match entry {
            Ok(e) => paths.push(e.path()),
            Err(err) => {
                violations.push(format!("{rel_dir}: unreadable directory entry"));
                return Err(format!("dir entry error: {err}"));
            }
        }
    }
    paths.sort();
    for path in paths {
        let rel = path
            .strip_prefix(repo_root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                violations.push(format!(
                    "{rel}: symlinks are forbidden inside `tools/ucc-safety-contract`"
                ));
            }
            Ok(meta) if meta.file_type().is_dir() && skip_dir.is_some_and(|skip| path == skip) => {
                continue;
            }
            Ok(meta) if meta.file_type().is_dir() => {
                check_no_symlinks_and_collect_rs_files_inner(
                    repo_root,
                    &path,
                    skip_dir,
                    depth + 1,
                    violations,
                    rs_files,
                )?;
            }
            Ok(meta) if meta.file_type().is_file() => {
                if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                    rs_files.push(path);
                }
            }
            Ok(_) => {
                violations.push(format!(
                    "{rel}: non-regular file is forbidden inside `tools/ucc-safety-contract`"
                ));
            }
            Err(err) => {
                violations.push(format!("{rel}: failed symlink check: {err}"));
            }
        }
    }
    Ok(())
}

fn collapse_dotdot_in_text(input: &str) -> String {
    let mut out = Vec::with_capacity(input.len());
    for &raw_b in input.as_bytes() {
        let b = if raw_b == b'\\' { b'/' } else { raw_b };
        if b == b'/' {
            if out.ends_with(b"/") {
                continue;
            }
            if out.ends_with(b"/.") {
                out.pop();
                continue;
            }
        }
        out.push(b);
    }
    let mut s = String::from_utf8(out).expect("normalized path text remains valid UTF-8");
    // Iteratively collapse `<segment>/../` where `<segment>` is a path identifier (not `..`),
    // skipping over leading/uncollapsible `../../` without aborting the rest of the text.
    let mut search_from = 0usize;
    while search_from < s.len() {
        let Some(rel_pos) = s[search_from..].find("/../") else {
            break;
        };
        let pos = search_from + rel_pos;
        let before = &s[..pos];
        let seg_start = before
            .char_indices()
            .rev()
            .find(|&(_, c)| {
                c == '/'
                    || c == '\\'
                    || c == '"'
                    || c == '\''
                    || c.is_whitespace()
                    || matches!(c, '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';')
            })
            .map_or(0, |(idx, c)| idx + c.len_utf8());
        let seg = &before[seg_start..];
        if seg.is_empty() || seg == "." || seg == ".." {
            search_from = pos + 3;
            continue;
        }
        s.drain(seg_start..pos + 4);
        let mut next_search = seg_start.saturating_sub(3);
        while next_search > 0 && !s.is_char_boundary(next_search) {
            next_search -= 1;
        }
        search_from = next_search;
    }
    s
}

fn all_include_str_calls_are_cargo_toml(code_only: &str, with_strings: &str) -> bool {
    let cbytes = code_only.as_bytes();
    let needle = "include_str";
    let mut pos = 0usize;
    while let Some(rel) = code_only[pos..].find(needle) {
        let abs = pos + rel;
        pos = abs + needle.len();
        let left_ok = abs == 0 || !is_ident_continue(cbytes[abs - 1]);
        let after = abs + needle.len();
        let right_ok = after == cbytes.len() || !is_ident_continue(cbytes[after]);
        if !left_ok || !right_ok {
            continue;
        }
        // Any `include_str` identifier in code (e.g. `use std::include_str as ...` or macro arg)
        // MUST be an immediate `include_str!("../Cargo.toml")` invocation.
        let tail = with_strings.get(after..).unwrap_or("").trim_start();
        let Some(after_bang) = tail.strip_prefix('!') else {
            return false;
        };
        let after_bang = after_bang.trim_start();
        let Some(delim) = after_bang.as_bytes().first().copied() else {
            return false;
        };
        let close = match delim {
            b'(' => b')',
            b'[' => b']',
            b'{' => b'}',
            _ => return false,
        };
        let inside = &after_bang[1..];
        let Some((lit, rest)) = extract_leading_rust_string_literal(inside) else {
            return false;
        };
        if lit != "../Cargo.toml" || !rest.trim_start().starts_with(close as char) {
            return false;
        }
    }
    true
}

fn toml_inline_has_key(line: &str, key: &str) -> bool {
    // Parse only TOML keys (before `=`) outside quoted string values, so metadata strings
    // such as `description = "build=none"` never false-positive.
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut expect_key = true;
    let mut delim_stack: Vec<u8> = Vec::new();
    while i < len {
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }
        if expect_key {
            let mut k = String::new();
            let mut matched_seg = false;
            while i < len {
                let b = bytes[i];
                if b == b'"' || b == b'\'' {
                    let q = b;
                    i += 1;
                    while i < len {
                        if q == b'"' && bytes[i] == b'\\' && i + 1 < len {
                            k.push(bytes[i + 1] as char);
                            i += 2;
                        } else if bytes[i] == q {
                            i += 1;
                            break;
                        } else {
                            k.push(bytes[i] as char);
                            i += 1;
                        }
                    }
                } else if b == b'=' || b == b'{' || b == b',' || b == b'}' || b == b']' {
                    break;
                } else if b == b'.' {
                    matched_seg |= k == key;
                    k.clear();
                    i += 1;
                } else if !b.is_ascii_whitespace() {
                    k.push(b as char);
                    i += 1;
                } else {
                    i += 1;
                }
            }
            if i < len && bytes[i] == b'=' {
                if matched_seg || k == key {
                    return true;
                }
                i += 1;
                expect_key = false;
            } else if i < len {
                match bytes[i] {
                    b'{' => {
                        delim_stack.push(b'{');
                        expect_key = true;
                    }
                    b'}' => {
                        if delim_stack.last() == Some(&b'{') {
                            delim_stack.pop();
                        }
                        expect_key = false;
                    }
                    b']' => {
                        if delim_stack.last() == Some(&b'[') {
                            delim_stack.pop();
                        }
                        expect_key = false;
                    }
                    _ => {}
                }
                i += 1;
            }
        } else {
            let b = bytes[i];
            if b == b'"' || b == b'\'' {
                let q = b;
                i += 1;
                while i < len {
                    if q == b'"' && bytes[i] == b'\\' && i + 1 < len {
                        i += 2;
                    } else if bytes[i] == q {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            } else if b == b'[' {
                delim_stack.push(b'[');
                i += 1;
            } else if b == b']' {
                if delim_stack.last() == Some(&b'[') {
                    delim_stack.pop();
                }
                i += 1;
            } else if b == b'{' {
                delim_stack.push(b'{');
                i += 1;
                expect_key = true;
            } else if b == b'}' {
                if delim_stack.last() == Some(&b'{') {
                    delim_stack.pop();
                }
                i += 1;
            } else if b == b',' && delim_stack.last() != Some(&b'[') {
                i += 1;
                expect_key = true;
            } else {
                i += 1;
            }
        }
    }
    false
}

fn toml_inline_key_values_all_false(line: &str, key: &str) -> bool {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut expect_key = true;
    let mut delim_stack: Vec<u8> = Vec::new();
    let mut saw_key = false;
    while i < len {
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }
        if expect_key {
            let mut k = String::new();
            let mut matched_seg = false;
            while i < len {
                let b = bytes[i];
                if b == b'"' || b == b'\'' {
                    let q = b;
                    i += 1;
                    while i < len {
                        if q == b'"' && bytes[i] == b'\\' && i + 1 < len {
                            k.push(bytes[i + 1] as char);
                            i += 2;
                        } else if bytes[i] == q {
                            i += 1;
                            break;
                        } else {
                            k.push(bytes[i] as char);
                            i += 1;
                        }
                    }
                } else if b == b'=' || b == b'{' || b == b',' || b == b'}' || b == b']' {
                    break;
                } else if b == b'.' {
                    matched_seg |= k == key;
                    k.clear();
                    i += 1;
                } else if !b.is_ascii_whitespace() {
                    k.push(b as char);
                    i += 1;
                } else {
                    i += 1;
                }
            }
            if i < len && bytes[i] == b'=' {
                i += 1;
                if matched_seg {
                    return false;
                }
                if k == key {
                    saw_key = true;
                    while i < len && bytes[i].is_ascii_whitespace() {
                        i += 1;
                    }
                    let val_start = i;
                    let mut nested = 0usize;
                    while i < len {
                        let b = bytes[i];
                        if b == b'"' || b == b'\'' {
                            let q = b;
                            i += 1;
                            while i < len {
                                if q == b'"' && bytes[i] == b'\\' && i + 1 < len {
                                    i += 2;
                                } else if bytes[i] == q {
                                    i += 1;
                                    break;
                                } else {
                                    i += 1;
                                }
                            }
                        } else if b == b'{' || b == b'[' {
                            nested += 1;
                            i += 1;
                        } else if b == b'}' || b == b']' {
                            if nested == 0 {
                                break;
                            }
                            nested -= 1;
                            i += 1;
                        } else if b == b',' && nested == 0 {
                            break;
                        } else {
                            i += 1;
                        }
                    }
                    if line[val_start..i].trim() != "false" {
                        return false;
                    }
                }
                expect_key = false;
            } else if i < len {
                match bytes[i] {
                    b'{' => {
                        delim_stack.push(b'{');
                        expect_key = true;
                    }
                    b'}' => {
                        if delim_stack.last() == Some(&b'{') {
                            delim_stack.pop();
                        }
                        expect_key = false;
                    }
                    b']' => {
                        if delim_stack.last() == Some(&b'[') {
                            delim_stack.pop();
                        }
                        expect_key = false;
                    }
                    _ => {}
                }
                i += 1;
            }
        } else {
            let b = bytes[i];
            if b == b'"' || b == b'\'' {
                let q = b;
                i += 1;
                while i < len {
                    if q == b'"' && bytes[i] == b'\\' && i + 1 < len {
                        i += 2;
                    } else if bytes[i] == q {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            } else if b == b'[' {
                delim_stack.push(b'[');
                i += 1;
            } else if b == b']' {
                if delim_stack.last() == Some(&b'[') {
                    delim_stack.pop();
                }
                i += 1;
            } else if b == b'{' {
                delim_stack.push(b'{');
                i += 1;
                expect_key = true;
            } else if b == b'}' {
                if delim_stack.last() == Some(&b'{') {
                    delim_stack.pop();
                }
                i += 1;
            } else if b == b',' && delim_stack.last() != Some(&b'[') {
                i += 1;
                expect_key = true;
            } else {
                i += 1;
            }
        }
    }
    saw_key
}

fn check_tools_workspace_manifest_for_safety_contract(content: &str) -> Vec<String> {
    const ALLOWED_SAFETY_DEPS: &[&str] = &["serde", "serde_json", "thiserror"];
    let mut violations = Vec::new();
    let mut current_section_segs: Vec<String> = Vec::new();
    for (line_no, line) in combine_multiline_toml_statements(content) {
        if line.starts_with('[') && line.ends_with(']') {
            let section = line[1..line.len() - 1]
                .trim()
                .trim_matches(|c| c == '[' || c == ']')
                .trim();
            let segs = split_toml_key_segments(section);
            if segs.first().is_some_and(|s| s == "patch" || s == "replace") {
                violations.push(format!(
                    "tools/Cargo.toml:{line_no}: `[patch]`/`[replace]` section `{line}` is forbidden in tools workspace"
                ));
            }
            current_section_segs = if segs.is_empty() {
                vec!["[invalid]".to_string()]
            } else {
                segs
            };
            continue;
        }
        let Some((lhs, _)) = split_once_outside_quotes(&line, '=') else {
            continue;
        };
        let lhs_segs = split_toml_key_segments(lhs);
        if lhs_segs.is_empty() {
            continue;
        }
        let mut full_segs = current_section_segs.clone();
        full_segs.extend(lhs_segs);
        if full_segs
            .first()
            .is_some_and(|s| s == "patch" || s == "replace")
        {
            violations.push(format!(
                "tools/Cargo.toml:{line_no}: `patch`/`replace` entry `{line}` is forbidden in tools workspace"
            ));
            continue;
        }
        if (full_segs.len() == 2 && full_segs[0] == "workspace" && full_segs[1] == "dependencies")
            || (full_segs.len() == 1
                && full_segs[0] == "workspace"
                && toml_inline_has_key(&line, "dependencies"))
        {
            violations.push(format!(
                "tools/Cargo.toml:{line_no}: inline `workspace.dependencies` table is forbidden in `{line}`"
            ));
            continue;
        }
        if full_segs.len() >= 3
            && full_segs[0] == "workspace"
            && full_segs[1] == "dependencies"
            && ALLOWED_SAFETY_DEPS.contains(&full_segs[2].as_str())
        {
            let tail_forbidden = full_segs
                .last()
                .is_some_and(|k| k == "path" || k == "git" || k == "package");
            if tail_forbidden
                || toml_inline_has_key(&line, "path")
                || toml_inline_has_key(&line, "git")
                || toml_inline_has_key(&line, "package")
            {
                violations.push(format!(
                    "tools/Cargo.toml:{line_no}: workspace dependency redirect forbidden for safety-contract dependency in `{line}`"
                ));
            }
        }
    }
    violations
}

/// Inspects raw `tools/ucc-safety-contract/Cargo.toml` text for forbidden dependencies.
pub fn check_safety_contract_manifest_content(content: &str) -> Vec<String> {
    const ALLOWED_SAFETY_DEPS: &[&str] = &["serde", "serde_json", "thiserror"];
    let mut violations = Vec::new();
    let mut current_section_segs: Vec<String> = Vec::new();
    let mut in_deps_section = false;

    for (line_no, line) in combine_multiline_toml_statements(content) {
        if line.starts_with('[') && line.ends_with(']') {
            let section = line[1..line.len() - 1]
                .trim()
                .trim_matches(|c| c == '[' || c == ']')
                .trim();
            let segs = split_toml_key_segments(section);
            if segs.first().is_some_and(|s| s == "patch" || s == "replace") {
                violations.push(format!(
                    "{}:{}: `[patch]`/`[replace]` section `{}` is forbidden",
                    SAFETY_CONTRACT_MANIFEST_REL_PATH, line_no, line
                ));
            }
            in_deps_section = key_segments_reference_deps(&segs);
            current_section_segs = if segs.is_empty() {
                vec!["[invalid]".to_string()]
            } else {
                segs.clone()
            };
            for forbidden in FORBIDDEN_SAFETY_CONTRACT_DEPS {
                if section.contains(forbidden) || segs.iter().any(|s| s.contains(forbidden)) {
                    violations.push(format!(
                        "{}:{}: forbidden dependency section `{}`",
                        SAFETY_CONTRACT_MANIFEST_REL_PATH, line_no, line
                    ));
                }
            }
            // If section is `[dependencies.<dep>]`, enforce strict allowlist on `<dep>`.
            if let Some(dep_idx) = segs.iter().position(|s| is_dep_table_key(s)) {
                if let Some(dep_name) = segs.get(dep_idx + 1) {
                    if !ALLOWED_SAFETY_DEPS.contains(&dep_name.as_str()) {
                        violations.push(format!(
                            "{}:{}: non-allowlisted dependency section `{}`",
                            SAFETY_CONTRACT_MANIFEST_REL_PATH, line_no, line
                        ));
                    }
                }
            }
            continue;
        }
        let split = split_once_outside_quotes(&line, '=');
        let lhs_segs = split
            .map(|(lhs, _)| split_toml_key_segments(lhs))
            .unwrap_or_default();
        let rhs_trim = split.map(|(_, rhs)| rhs.trim()).unwrap_or("");
        let lhs_is_dep = key_segments_reference_deps(&lhs_segs);

        // Forbid any `[package] build = ...` other than explicit `build = false`.
        let is_build_key =
            lhs_segs.last().is_some_and(|k| k == "build") || toml_inline_has_key(&line, "build");
        let build_is_explicit_false = (lhs_segs.last().is_some_and(|k| k == "build")
            && rhs_trim == "false")
            || toml_inline_key_values_all_false(&line, "build");
        if is_build_key && !build_is_explicit_false {
            violations.push(format!(
                "{}:{}: custom `build` script is forbidden in `{}`",
                SAFETY_CONTRACT_MANIFEST_REL_PATH, line_no, line
            ));
        }

        // Forbid custom `path` targets anywhere (both target overrides like `lib = { path = ... }`
        // and path dependencies), preventing external or non-`.rs` compilation.
        let is_path_key =
            lhs_segs.last().is_some_and(|k| k == "path") || toml_inline_has_key(&line, "path");
        if is_path_key {
            violations.push(format!(
                "{}:{}: custom `path` target/dependency is forbidden in `{}`",
                SAFETY_CONTRACT_MANIFEST_REL_PATH, line_no, line
            ));
        }

        if toml_inline_has_key(&line, "dependencies")
            || toml_inline_has_key(&line, "dev-dependencies")
            || toml_inline_has_key(&line, "dev_dependencies")
            || toml_inline_has_key(&line, "build-dependencies")
            || toml_inline_has_key(&line, "build_dependencies")
        {
            violations.push(format!(
                "{}:{}: inline dependency table `{}` is forbidden (use explicit `[dependencies]` entries)",
                SAFETY_CONTRACT_MANIFEST_REL_PATH, line_no, line
            ));
            continue;
        }
        let mut key_full_segs = current_section_segs.clone();
        key_full_segs.extend(lhs_segs.iter().cloned());
        if key_full_segs
            .first()
            .is_some_and(|s| s == "patch" || s == "replace")
            || toml_inline_has_key(&line, "patch")
            || toml_inline_has_key(&line, "replace")
        {
            violations.push(format!(
                "{}:{}: `patch`/`replace` entry `{}` is forbidden",
                SAFETY_CONTRACT_MANIFEST_REL_PATH, line_no, line
            ));
            continue;
        }
        if !in_deps_section && !lhs_is_dep {
            continue;
        }

        // Determine the dependency name from section or LHS segments (supporting `serde.workspace = true`
        // and `[dependencies.serde]`).
        if lhs_segs.is_empty() {
            continue;
        }
        let mut full_segs = current_section_segs.clone();
        full_segs.extend(lhs_segs.iter().cloned());
        if let Some(dep_idx) = full_segs.iter().position(|s| is_dep_table_key(s)) {
            if let Some(dep_name) = full_segs.get(dep_idx + 1) {
                if !ALLOWED_SAFETY_DEPS.contains(&dep_name.as_str()) {
                    violations.push(format!(
                        "{}:{}: non-allowlisted dependency `{}` in `{}`",
                        SAFETY_CONTRACT_MANIFEST_REL_PATH, line_no, dep_name, line
                    ));
                }
            } else {
                violations.push(format!(
                    "{}:{}: inline dependency table `{}` is forbidden (use explicit `[dependencies]` entries)",
                    SAFETY_CONTRACT_MANIFEST_REL_PATH, line_no, line
                ));
            }
        }
        if toml_inline_has_key(&line, "git") || toml_inline_has_key(&line, "package") {
            violations.push(format!(
                "{}:{}: `git` or `package` rename is forbidden in `{}`",
                SAFETY_CONTRACT_MANIFEST_REL_PATH, line_no, line
            ));
        }
        for forbidden in FORBIDDEN_SAFETY_CONTRACT_DEPS {
            if line.contains(forbidden) {
                violations.push(format!(
                    "{}:{}: forbidden dependency `{}` in `{}`",
                    SAFETY_CONTRACT_MANIFEST_REL_PATH, line_no, forbidden, line
                ));
            }
        }
        if line.contains("specs/hardware") {
            violations.push(format!(
                "{}:{}: forbidden path reference to `specs/hardware` in `{}`",
                SAFETY_CONTRACT_MANIFEST_REL_PATH, line_no, line
            ));
        }
    }

    violations
}

fn code_contains_ident(code: &str, needle: &str) -> bool {
    let bytes = code.as_bytes();
    let nbytes = needle.as_bytes();
    if nbytes.is_empty() || bytes.len() < nbytes.len() {
        return false;
    }
    let mut start = 0usize;
    while let Some(pos) = code[start..].find(needle) {
        let abs = start + pos;
        let left_ok = is_ident_boundary_left(code, abs);
        let right = abs + nbytes.len();
        let right_ok = is_ident_boundary_right(code, right);
        if left_ok && right_ok {
            return true;
        }
        let step = code[abs..].chars().next().map_or(1, char::len_utf8);
        start = abs + step;
    }
    false
}

/// Gate 2: Mandatory valid `SafetySource` (strictly excluding `FirmwareDisassembly`)
/// and non-empty `citation` across `tools/ucc-safety-contract/src/`.
pub fn check_safety_contract_citations(repo_root: &Path) -> Phase2GateReport {
    check_safety_contract_citations_with_preloaded(repo_root, None)
}

fn check_safety_contract_citations_with_preloaded(
    repo_root: &Path,
    preloaded_contract_src: Option<&[PreloadedSafetyContractSrc]>,
) -> Phase2GateReport {
    let mut violations = Vec::new();
    let mut saw_safety_source = false;
    let mut saw_safety_invariant = false;
    let mut citation_count = 0usize;

    if let Some(files) = preloaded_contract_src {
        for f in files {
            let (has_src, has_inv, cites) = scan_safety_contract_source_preprocessed(
                &f.rel,
                &f.prod,
                &f.prod_masked,
                &mut violations,
            );
            saw_safety_source |= has_src;
            saw_safety_invariant |= has_inv;
            citation_count += cites;
        }
    } else {
        let src_dir = repo_root.join(SAFETY_CONTRACT_SRC_REL_PATH);
        match check_path_no_symlinks(repo_root, SAFETY_CONTRACT_SRC_REL_PATH) {
            Ok(Some(meta)) if meta.is_dir() => {}
            Ok(_) => {
                return Phase2GateReport {
                    rule: "SAFETY_CONTRACT_SOURCE_AND_CITATION",
                    passed: false,
                    violations: Vec::new(),
                    error: Some(format!(
                        "Missing {} directory",
                        SAFETY_CONTRACT_SRC_REL_PATH
                    )),
                };
            }
            Err(err) => {
                return Phase2GateReport {
                    rule: "SAFETY_CONTRACT_SOURCE_AND_CITATION",
                    passed: false,
                    violations: Vec::new(),
                    error: Some(format!("{SAFETY_CONTRACT_SRC_REL_PATH}: {err}")),
                };
            }
        }

        let mut rs_files = Vec::new();
        if let Err(err) = collect_all_rs_files(&src_dir, None, &mut rs_files) {
            return Phase2GateReport {
                rule: "SAFETY_CONTRACT_SOURCE_AND_CITATION",
                passed: false,
                violations: Vec::new(),
                error: Some(format!(
                    "Failed scanning {}: {err}",
                    SAFETY_CONTRACT_SRC_REL_PATH
                )),
            };
        }
        rs_files.sort();
        if rs_files.is_empty() {
            return Phase2GateReport {
                rule: "SAFETY_CONTRACT_SOURCE_AND_CITATION",
                passed: false,
                violations: Vec::new(),
                error: Some(format!(
                    "No .rs files found in {}",
                    SAFETY_CONTRACT_SRC_REL_PATH
                )),
            };
        }

        for file in &rs_files {
            let rel = file
                .strip_prefix(repo_root)
                .unwrap_or(file)
                .to_string_lossy()
                .replace('\\', "/");
            let content = match crate::read_regular_to_string_nofollow(file) {
                Ok(c) => c,
                Err(err) => {
                    return Phase2GateReport {
                        rule: "SAFETY_CONTRACT_SOURCE_AND_CITATION",
                        passed: false,
                        violations,
                        error: Some(format!("Failed reading {rel}: {err}")),
                    };
                }
            };
            let (has_src, has_inv, cites) =
                scan_safety_contract_source(&rel, &content, &mut violations);
            saw_safety_source |= has_src;
            saw_safety_invariant |= has_inv;
            citation_count += cites;
        }
    }

    if !saw_safety_source {
        violations.push(
            "Missing `enum SafetySource` definition in tools/ucc-safety-contract/src".to_string(),
        );
    }
    if !saw_safety_invariant {
        violations.push(
            "Missing `struct SafetyInvariant` definition in tools/ucc-safety-contract/src"
                .to_string(),
        );
    }
    if citation_count == 0 {
        violations
            .push("No `citation:` field values found in tools/ucc-safety-contract/src".to_string());
    }

    Phase2GateReport {
        rule: "SAFETY_CONTRACT_SOURCE_AND_CITATION",
        passed: violations.is_empty(),
        violations,
        error: None,
    }
}

fn is_type_terminator(
    rest: &str,
    allow_binding_terminators: bool,
    allow_closure_pipe: bool,
) -> bool {
    let r = rest.trim_start();
    r.is_empty()
        || r.starts_with(',')
        || r.starts_with('}')
        || r.starts_with(')')
        || (allow_binding_terminators && (r.starts_with('=') || r.starts_with(';')))
        || (allow_closure_pipe && r.starts_with('|') && !r.starts_with("||"))
}

fn strip_trailing_keyword<'a>(s: &'a str, kw: &str) -> Option<&'a str> {
    let rest = s.strip_suffix(kw)?;
    if rest
        .as_bytes()
        .last()
        .is_some_and(|&b| is_ident_continue(b))
    {
        return None;
    }
    Some(rest.trim_end())
}

fn strip_balanced_angle_brackets(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'<') {
        return None;
    }
    let mut depth = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'<' {
            depth += 1;
        } else if b == b'>' && !(i > 0 && bytes[i - 1] == b'-') {
            depth -= 1;
            if depth == 0 {
                return Some(&s[i + 1..]);
            }
        }
    }
    None
}

fn is_string_type_name(s: &str, allow_binding_terminators: bool, allow_closure_pipe: bool) -> bool {
    let t = s.trim_start();
    let t = t.strip_prefix("::").unwrap_or(t);
    for exact_ty in [
        "str",
        "String",
        "std::string::String",
        "alloc::string::String",
    ] {
        if let Some(rest) = t.strip_prefix(exact_ty) {
            return is_type_terminator(rest, allow_binding_terminators, allow_closure_pipe);
        }
    }
    for generic_ty in [
        "Cow",
        "std::borrow::Cow",
        "alloc::borrow::Cow",
        "Option",
        "std::option::Option",
        "core::option::Option",
    ] {
        if let Some(after) = t.strip_prefix(generic_ty) {
            if let Some(rest) = strip_balanced_angle_brackets(after.trim_start()) {
                return is_type_terminator(rest, allow_binding_terminators, allow_closure_pipe);
            }
        }
    }
    false
}

fn is_citation_type_annotation_ext(
    rhs: &str,
    allow_binding_terminators: bool,
    allow_closure_pipe: bool,
) -> bool {
    let mut s = rhs.trim_start();
    for _ in 0..16 {
        let Some(after_amp) = s.strip_prefix('&') else {
            break;
        };
        s = after_amp.trim_start();
        // Optional lifetime `'ident` followed strictly by whitespace (never `:` as in `&'a: { "" }`).
        if let Some(after_tick) = s.strip_prefix('\'') {
            let ident_len = after_tick
                .bytes()
                .take_while(|&b| is_ident_continue(b))
                .count();
            if ident_len == 0 {
                return false;
            }
            let after_lt = &after_tick[ident_len..];
            if !after_lt.starts_with(char::is_whitespace) {
                return false;
            }
            s = after_lt.trim_start();
        }
        if let Some(after_mut) = s.strip_prefix("mut") {
            if after_mut.starts_with(char::is_whitespace) {
                s = after_mut.trim_start();
            }
        }
    }
    is_string_type_name(s, allow_binding_terminators, allow_closure_pipe)
}

fn is_citation_type_annotation(rhs: &str, allow_binding_terminators: bool) -> bool {
    is_citation_type_annotation_ext(rhs, allow_binding_terminators, false)
}

fn is_in_closure_param_context(prod_masked: &str, abs: usize) -> bool {
    let bytes = prod_masked.as_bytes();
    let mut scan = abs;
    let mut p_depth = 0usize;
    let mut b_depth = 0usize;
    let mut c_depth = 0usize;
    let mut found_open_pipe = false;
    while scan > 0 {
        let b = bytes[scan - 1];
        match b {
            b')' => p_depth += 1,
            b'(' => {
                if p_depth == 0 {
                    return false;
                }
                p_depth -= 1;
            }
            b']' => b_depth += 1,
            b'[' => {
                if b_depth == 0 {
                    return false;
                }
                b_depth -= 1;
            }
            b'}' => c_depth += 1,
            b'{' => {
                if c_depth == 0 {
                    return false;
                }
                c_depth -= 1;
            }
            b';' if p_depth == 0 && b_depth == 0 && c_depth == 0 => return false,
            b'=' if p_depth == 0 && b_depth == 0 && c_depth == 0 => return false,
            b'|' if p_depth == 0 && b_depth == 0 && c_depth == 0 => {
                if (scan >= 2 && bytes[scan - 2] == b'|')
                    || (scan < bytes.len() && bytes[scan] == b'|')
                {
                    return false;
                }
                let mut before_pipe = scan - 1;
                while before_pipe > 0 && bytes[before_pipe - 1].is_ascii_whitespace() {
                    before_pipe -= 1;
                }
                let can_start = if before_pipe == 0 {
                    true
                } else {
                    let bp = bytes[before_pipe - 1];
                    if matches!(
                        bp,
                        b'(' | b'[' | b'{' | b',' | b';' | b'=' | b':' | b'&' | b'!'
                    ) || (bp == b'>' && before_pipe >= 2 && bytes[before_pipe - 2] == b'=')
                    {
                        true
                    } else if is_ident_continue(bp) {
                        let mut ws = before_pipe;
                        while ws > 0 && is_ident_continue(bytes[ws - 1]) {
                            ws -= 1;
                        }
                        let w = &prod_masked[ws..before_pipe];
                        !is_raw_ident_prefix(prod_masked, ws)
                            && matches!(w, "move" | "return" | "in" | "break" | "yield" | "async")
                    } else {
                        false
                    }
                };
                if can_start {
                    found_open_pipe = true;
                }
                break;
            }
            _ => {}
        }
        scan -= 1;
    }
    if !found_open_pipe {
        return false;
    }
    let mut fwd = abs;
    let mut fpd = 0usize;
    let mut fkd = 0usize;
    let mut fbd = 0usize;
    let mut fad = 0usize;
    while fwd < bytes.len() {
        match bytes[fwd] {
            b'(' => fpd += 1,
            b')' => {
                if fpd == 0 {
                    return false;
                }
                fpd -= 1;
            }
            b'[' => fkd += 1,
            b']' => {
                if fkd == 0 {
                    return false;
                }
                fkd -= 1;
            }
            b'{' => fbd += 1,
            b'}' => {
                if fbd == 0 {
                    return false;
                }
                fbd -= 1;
            }
            b'<' if fpd == 0 && fkd == 0 && fbd == 0 => fad += 1,
            b'>' if fpd == 0 && fkd == 0 && fbd == 0 => {
                if fwd > 0 && bytes[fwd - 1] == b'=' {
                    return false;
                }
                if fwd == 0 || bytes[fwd - 1] != b'-' {
                    fad = fad.saturating_sub(1);
                }
            }
            b';' if fpd == 0 && fkd == 0 && fbd == 0 && fad == 0 => return false,
            b'|' if fpd == 0 && fkd == 0 && fbd == 0 && fad == 0 => {
                return !(fwd + 1 < bytes.len() && bytes[fwd + 1] == b'|');
            }
            _ => {}
        }
        fwd += 1;
    }
    false
}

fn unescape_rust_string_body(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 1;
            match bytes[i] {
                b'n' => {
                    out.push('\n');
                    i += 1;
                }
                b'r' => {
                    out.push('\r');
                    i += 1;
                }
                b't' => {
                    out.push('\t');
                    i += 1;
                }
                b'0' => {
                    out.push('\0');
                    i += 1;
                }
                b'\\' => {
                    out.push('\\');
                    i += 1;
                }
                b'"' => {
                    out.push('"');
                    i += 1;
                }
                b'\'' => {
                    out.push('\'');
                    i += 1;
                }
                b'x' => {
                    if let Some(hex) = raw
                        .get(i + 1..i + 3)
                        .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))
                    {
                        if let Ok(v) = u8::from_str_radix(hex, 16) {
                            out.push(v as char);
                            i += 3;
                            continue;
                        }
                    }
                    out.push('x');
                    i += 1;
                }
                b'u' if i + 2 < bytes.len() && bytes[i + 1] == b'{' => {
                    if let Some(end) = raw[i + 2..].find('}') {
                        let hex = raw[i + 2..i + 2 + end].replace('_', "");
                        if !hex.is_empty()
                            && hex.len() <= 6
                            && hex.bytes().all(|b| b.is_ascii_hexdigit())
                        {
                            if let Ok(code) = u32::from_str_radix(&hex, 16) {
                                if let Some(ch) = char::from_u32(code) {
                                    out.push(ch);
                                    i += 2 + end + 1;
                                    continue;
                                }
                            }
                        }
                    }
                    out.push('u');
                    i += 1;
                }
                b'\n' | b'\r' => {
                    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                        i += 1;
                    }
                }
                _ => {
                    let ch = raw[i..].chars().next().unwrap_or(' ');
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
        } else {
            let ch = raw[i..].chars().next().unwrap_or(' ');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Unescapes only normal Rust string literal interiors (`"..."`, `b"..."`, `c"..."`) while
/// preserving raw string literals (`r#*"..."#*`, `br#*"..."#*`, `cr#*"..."#*`) and non-string
/// code verbatim so Windows-style backslashes in raw strings are never mangled (`R3-57-P1-1`).
fn try_rust_char_lit_end(src: &str, quote_pos: usize) -> Option<usize> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    if quote_pos >= len || bytes[quote_pos] != b'\'' {
        return None;
    }
    let after = quote_pos + 1;
    if after >= len {
        return None;
    }
    if bytes[after] == b'\\' {
        let mut j = after + 1;
        if j >= len {
            return None;
        }
        match bytes[j] {
            b'n' | b'r' | b't' | b'\\' | b'0' | b'\'' | b'"' => {
                j += 1;
            }
            b'x' => {
                j += 1;
                if j + 2 > len || !bytes[j].is_ascii_hexdigit() || !bytes[j + 1].is_ascii_hexdigit()
                {
                    return None;
                }
                j += 2;
            }
            b'u' => {
                j += 1;
                if j >= len || bytes[j] != b'{' {
                    return None;
                }
                j += 1;
                let mut digits = 0usize;
                while j < len && (bytes[j].is_ascii_hexdigit() || bytes[j] == b'_') {
                    if bytes[j].is_ascii_hexdigit() {
                        digits += 1;
                    }
                    j += 1;
                }
                if digits == 0 || j >= len || bytes[j] != b'}' {
                    return None;
                }
                j += 1;
            }
            _ => return None,
        }
        if j < len && bytes[j] == b'\'' {
            return Some(j + 1);
        }
        None
    } else if bytes[after] != b'\'' && bytes[after] != b'\n' && bytes[after] != b'\r' {
        let ch = src[after..].chars().next()?;
        let close = after + ch.len_utf8();
        if close < len && bytes[close] == b'\'' {
            return Some(close + 1);
        }
        None
    } else {
        None
    }
}

fn unescape_rust_strings_in_source(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        // Preserve line and nested block comments verbatim if present.
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            let start = i;
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            out.push_str(&src[start..i]);
            continue;
        }
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            let start = i;
            i += 2;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    let ch = src[i..].chars().next().unwrap_or(' ');
                    i += ch.len_utf8();
                }
            }
            out.push_str(&src[start..i]);
            continue;
        }
        // Preserve char / byte-char literals (`'"'`, `b'"'`, `'\"'`, `b'\"'`, etc.) verbatim
        // so embedded `"` never inverts string parity (R3-58-P1-1).
        if bytes[i] == b'b'
            && i + 1 < len
            && bytes[i + 1] == b'\''
            && is_ident_boundary_left(src, i)
        {
            if let Some(end) = try_rust_char_lit_end(src, i + 1) {
                out.push_str(&src[i..end]);
                i = end;
                continue;
            }
        } else if bytes[i] == b'\'' {
            if let Some(end) = try_rust_char_lit_end(src, i) {
                out.push_str(&src[i..end]);
                i = end;
                continue;
            }
        }
        // Check for raw string literal: r#*"..."#*, br#*"..."#*, cr#*"..."#*
        let raw_prefix_end = if bytes[i] == b'r' && is_ident_boundary_left(src, i) {
            Some(i + 1)
        } else if (bytes[i] == b'b' || bytes[i] == b'c')
            && i + 1 < len
            && bytes[i + 1] == b'r'
            && is_ident_boundary_left(src, i)
        {
            Some(i + 2)
        } else {
            None
        };
        if let Some(mut j) = raw_prefix_end {
            let mut hashes = 0usize;
            while j < len && bytes[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < len && bytes[j] == b'"' {
                j += 1;
                let mut closed = false;
                while j < len {
                    if bytes[j] == b'"' {
                        let mut k = j + 1;
                        let mut h = 0usize;
                        while h < hashes && k < len && bytes[k] == b'#' {
                            h += 1;
                            k += 1;
                        }
                        if h == hashes {
                            out.push_str(&src[i..k]);
                            i = k;
                            closed = true;
                            break;
                        }
                    }
                    j += 1;
                }
                if !closed {
                    out.push_str(&src[i..]);
                    break;
                }
                continue;
            }
        }
        // Check for normal string literal: "...", b"...", c"..."
        let quote_pos = if bytes[i] == b'"' {
            Some(i)
        } else if (bytes[i] == b'b' || bytes[i] == b'c')
            && i + 1 < len
            && bytes[i + 1] == b'"'
            && is_ident_boundary_left(src, i)
        {
            Some(i + 1)
        } else {
            None
        };
        if let Some(q) = quote_pos {
            out.push_str(&src[i..=q]);
            let body_start = q + 1;
            let mut j = body_start;
            let mut escaped = false;
            let mut body_end = len;
            let mut next_i = len;
            while j < len {
                if escaped {
                    escaped = false;
                    j += 1;
                    continue;
                }
                if bytes[j] == b'\\' {
                    escaped = true;
                    j += 1;
                    continue;
                }
                if bytes[j] == b'"' {
                    body_end = j;
                    next_i = j + 1;
                    break;
                }
                j += 1;
            }
            out.push_str(&unescape_rust_string_body(&src[body_start..body_end]));
            if next_i <= len && body_end < len {
                out.push('"');
            }
            i = next_i;
            continue;
        }
        let ch = src[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn extract_leading_rust_string_literal(s: &str) -> Option<(String, &str)> {
    let s = s.trim_start();
    if let Some(rest) = s.strip_prefix('"') {
        let mut escaped = false;
        for (i, b) in rest.bytes().enumerate() {
            if escaped {
                escaped = false;
                continue;
            }
            if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                return Some((unescape_rust_string_body(&rest[..i]), &rest[i + 1..]));
            }
        }
        return None;
    }
    if let Some(rest) = s.strip_prefix('r') {
        let hashes = rest.bytes().take_while(|&b| b == b'#').count();
        let after_hashes = &rest[hashes..];
        if let Some(body) = after_hashes.strip_prefix('"') {
            let mut end_pat = String::with_capacity(1 + hashes);
            end_pat.push('"');
            for _ in 0..hashes {
                end_pat.push('#');
            }
            if let Some(pos) = body.find(&end_pat) {
                return Some((body[..pos].to_string(), &body[pos + end_pat.len()..]));
            }
        }
    }
    None
}

fn is_valid_citation_terminator(tail: &str) -> bool {
    let t = tail.trim_start();
    if t.is_empty() || t.starts_with(',') || t.starts_with('}') || t.starts_with(';') {
        return true;
    }
    for conv in [".into()", ".to_string()", ".to_owned()"] {
        if let Some(after) = t.strip_prefix(conv) {
            let a = after.trim_start();
            return a.is_empty() || a.starts_with(',') || a.starts_with('}') || a.starts_with(';');
        }
    }
    false
}

fn extract_citation_literal_value(rhs: &str) -> Option<String> {
    let rhs = rhs.trim_start();
    if let Some((lit, tail)) = extract_leading_rust_string_literal(rhs) {
        if is_valid_citation_terminator(tail) {
            return Some(lit);
        }
        return None;
    }
    for prefix in [
        "String::from",
        "std::string::String::from",
        "Cow::Borrowed",
        "std::borrow::Cow::Borrowed",
    ] {
        if let Some(after) = rhs.strip_prefix(prefix) {
            let after = after.trim_start();
            if let Some(inside) = after.strip_prefix('(') {
                if let Some((lit, tail)) = extract_leading_rust_string_literal(inside) {
                    let tail = tail.trim_start();
                    let tail = tail.strip_prefix(',').unwrap_or(tail).trim_start();
                    if let Some(after_paren) = tail.strip_prefix(')') {
                        if is_valid_citation_terminator(after_paren) {
                            return Some(lit);
                        }
                    }
                }
            }
        }
    }
    None
}

/// Scans backward from immediately after a closing `>` of a turbofish / generic argument
/// list, ignoring `<`/`>` nested inside `{ ... }`, `[ ... ]`, `( ... )`, as well as `->`/`=>`.
/// Returns the byte offset before the leading `::` (if present, or required when
/// `require_leading_colons` is true), skipping trailing whitespace before `::`.
fn skip_turbofish_backward(
    bytes: &[u8],
    gt_end: usize,
    require_leading_colons: bool,
) -> Option<usize> {
    if gt_end == 0
        || gt_end > bytes.len()
        || bytes[gt_end - 1] != b'>'
        || (gt_end >= 2 && matches!(bytes[gt_end - 2], b'-' | b'='))
    {
        return None;
    }
    let mut la = gt_end - 1;
    let mut angle_depth = 1usize;
    let mut brace_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut paren_depth = 0usize;
    while la > 0 && angle_depth > 0 {
        la -= 1;
        match bytes[la] {
            b'}' => brace_depth += 1,
            b'{' => brace_depth = brace_depth.saturating_sub(1),
            b']' => bracket_depth += 1,
            b'[' => bracket_depth = bracket_depth.saturating_sub(1),
            b')' => paren_depth += 1,
            b'(' => paren_depth = paren_depth.saturating_sub(1),
            b'>' if brace_depth == 0
                && bracket_depth == 0
                && paren_depth == 0
                && (la == 0 || !matches!(bytes[la - 1], b'-' | b'=')) =>
            {
                angle_depth += 1;
            }
            b'<' if brace_depth == 0 && bracket_depth == 0 && paren_depth == 0 => {
                angle_depth -= 1;
            }
            b';' if brace_depth == 0 && bracket_depth == 0 && paren_depth == 0 => {
                return None;
            }
            _ => {}
        }
    }
    if angle_depth != 0 {
        return None;
    }
    let mut before_lt = la;
    while before_lt > 0 && bytes[before_lt - 1].is_ascii_whitespace() {
        before_lt -= 1;
    }
    if before_lt >= 2 && bytes[before_lt - 1] == b':' && bytes[before_lt - 2] == b':' {
        let mut out = before_lt - 2;
        while out > 0 && bytes[out - 1].is_ascii_whitespace() {
            out -= 1;
        }
        Some(out)
    } else if require_leading_colons {
        None
    } else {
        Some(before_lt)
    }
}

fn ends_with_addr_of_mut_bang(s: &str) -> bool {
    let Some(before_bang) = s.trim_end().strip_suffix('!') else {
        return false;
    };
    let Some(prefix) = before_bang.trim_end().strip_suffix("addr_of_mut") else {
        return false;
    };
    prefix
        .chars()
        .next_back()
        .is_none_or(|c| !is_rust_ident_char(c))
}

fn has_mut_borrow_on_citation_receiver(prod_masked: &str, citation_abs: usize) -> bool {
    let bytes = prod_masked.as_bytes();
    let mut pos = citation_abs;
    if pos >= 2 && bytes[pos - 2] == b'r' && bytes[pos - 1] == b'#' {
        pos -= 2;
    }
    while pos > 0 && bytes[pos - 1].is_ascii_whitespace() {
        pos -= 1;
    }
    if pos == 0 || bytes[pos - 1] != b'.' {
        return false;
    }
    pos -= 1;

    let mut just_skipped_colons = false;
    let mut just_skipped_delim = false;
    let mut just_skipped_brace = false;
    loop {
        if just_skipped_brace {
            just_skipped_brace = false;
            // If the `{ ... }` we just skipped is the body of an `if`/`match`/`while`/`for`
            // expression, jump backward over its header (which may contain `==`, `+`, etc.)
            // directly to the `if`/`match`/`while`/`for` keyword.
            let mut scan = pos;
            let mut pd = 0usize;
            let mut kd = 0usize;
            let mut bd = 0usize;
            let mut jumped = false;
            while scan > 0 {
                let b = bytes[scan - 1];
                match b {
                    b')' => {
                        pd += 1;
                        scan -= 1;
                    }
                    b'(' => {
                        if pd == 0 {
                            break;
                        }
                        pd -= 1;
                        scan -= 1;
                    }
                    b']' => {
                        kd += 1;
                        scan -= 1;
                    }
                    b'[' => {
                        if kd == 0 {
                            break;
                        }
                        kd -= 1;
                        scan -= 1;
                    }
                    b'}' => {
                        bd += 1;
                        scan -= 1;
                    }
                    b'{' => {
                        if bd == 0 {
                            break;
                        }
                        bd -= 1;
                        scan -= 1;
                    }
                    b';' if pd == 0 && kd == 0 && bd == 0 => break,
                    _ if pd == 0 && kd == 0 && bd == 0 && is_ident_continue(b) => {
                        let end = scan;
                        while scan > 0 && is_ident_continue(bytes[scan - 1]) {
                            scan -= 1;
                        }
                        let w = &prod_masked[scan..end];
                        if !is_raw_ident_prefix(prod_masked, scan)
                            && is_ident_boundary_left(prod_masked, scan)
                            && matches!(w, "if" | "match" | "while" | "for")
                        {
                            let (hdr_end, found_brace) = find_header_expr_end_with_pat(
                                prod_masked,
                                end,
                                false,
                                false,
                                w == "for",
                            );
                            if found_brace && hdr_end == pos {
                                pos = scan;
                                jumped = true;
                                break;
                            }
                        }
                    }
                    _ => {
                        scan -= 1;
                    }
                }
            }
            if jumped {
                just_skipped_colons = false;
                just_skipped_delim = false;
                continue;
            }
        }
        while pos > 0 && bytes[pos - 1].is_ascii_whitespace() {
            pos -= 1;
        }
        if pos == 0 {
            break;
        }
        let prev = bytes[pos - 1];
        if matches!(prev, b')' | b']' | b'}') {
            let (open, close) = match prev {
                b')' => (b'(', b')'),
                b']' => (b'[', b']'),
                _ => (b'{', b'}'),
            };
            let mut depth = 1usize;
            pos -= 1;
            while pos > 0 && depth > 0 {
                pos -= 1;
                if bytes[pos] == close {
                    depth += 1;
                } else if bytes[pos] == open {
                    depth -= 1;
                }
            }
            just_skipped_colons = false;
            just_skipped_delim = true;
            just_skipped_brace = prev == b'}';
        } else if matches!(prev, b'.' | b'*' | b'?') || (prev == b'!' && just_skipped_delim) {
            pos -= 1;
            just_skipped_colons = false;
            just_skipped_delim = false;
        } else if prev == b':' && pos >= 2 && bytes[pos - 2] == b':' {
            pos -= 2;
            just_skipped_colons = true;
            just_skipped_delim = false;
        } else if prev == b':' {
            // Skip labeled block/loop prefix `'label:` (e.g. `&mut 'blk: { a }.citation`).
            let mut lbl_end = pos - 1;
            while lbl_end > 0 && bytes[lbl_end - 1].is_ascii_whitespace() {
                lbl_end -= 1;
            }
            let mut lbl_start = lbl_end;
            while let Some(c) = prod_masked[..lbl_start].chars().next_back() {
                if is_rust_ident_char(c) {
                    lbl_start -= c.len_utf8();
                } else {
                    break;
                }
            }
            if lbl_start >= 2 && bytes[lbl_start - 2] == b'r' && bytes[lbl_start - 1] == b'#' {
                lbl_start -= 2;
            }
            if lbl_start < lbl_end && lbl_start > 0 && bytes[lbl_start - 1] == b'\'' {
                pos = lbl_start - 1;
                just_skipped_colons = false;
                just_skipped_delim = false;
            } else {
                break;
            }
        } else if prev == b'>' {
            if let Some(new_pos) = skip_turbofish_backward(bytes, pos, !just_skipped_colons) {
                pos = new_pos;
                just_skipped_colons = false;
                just_skipped_delim = false;
            } else {
                break;
            }
        } else if let Some(ch) = prod_masked[..pos]
            .chars()
            .next_back()
            .filter(|&c| is_rust_ident_char(c))
        {
            let word_end = pos;
            let mut ws = pos - ch.len_utf8();
            while let Some(c) = prod_masked[..ws].chars().next_back() {
                if is_rust_ident_char(c) {
                    ws -= c.len_utf8();
                } else {
                    break;
                }
            }
            let word = &prod_masked[ws..word_end];
            let is_raw = ws >= 2 && bytes[ws - 2] == b'r' && bytes[ws - 1] == b'#';
            if !is_raw && (word == "mut" || word == "raw") {
                break;
            }
            pos = if is_raw { ws - 2 } else { ws };
            just_skipped_colons = false;
            just_skipped_delim = false;
        } else {
            break;
        }
    }

    // Peel matched surrounding parentheses and unary derefs around the place expression
    // (e.g. `&mut (inv.citation)`, `&mut *(inv.citation)`, `&raw mut ((inv.citation))`,
    // `addr_of_mut!((inv.citation))`), while never peeling function-call argument lists
    // like `addr_of_mut!(*foo(inv.citation))`.
    let mut right = citation_abs + "citation".len();
    loop {
        let mut left_ws = pos;
        while left_ws > 0 && bytes[left_ws - 1].is_ascii_whitespace() {
            left_ws -= 1;
        }
        let mut right_ws = right;
        while right_ws < bytes.len() && bytes[right_ws].is_ascii_whitespace() {
            right_ws += 1;
        }
        if left_ws > 0 && right_ws < bytes.len() {
            let pair = (bytes[left_ws - 1], bytes[right_ws]);
            if matches!(pair, (b'(', b')') | (b'[', b']') | (b'{', b'}')) {
                if ends_with_addr_of_mut_bang(&prod_masked[..left_ws - 1]) {
                    return true;
                }
                if pair == (b'(', b')') {
                    let mut before_open = left_ws - 1;
                    while before_open > 0 && bytes[before_open - 1].is_ascii_whitespace() {
                        before_open -= 1;
                    }
                    let is_call_args = if before_open > 0
                        && matches!(bytes[before_open - 1], b')' | b']' | b'>' | b'!')
                    {
                        true
                    } else if let Some(ch) = prod_masked[..before_open]
                        .chars()
                        .next_back()
                        .filter(|&c| is_rust_ident_char(c))
                    {
                        let mut ws = before_open - ch.len_utf8();
                        while let Some(c) = prod_masked[..ws].chars().next_back() {
                            if is_rust_ident_char(c) {
                                ws -= c.len_utf8();
                            } else {
                                break;
                            }
                        }
                        let word = &prod_masked[ws..before_open];
                        let is_raw = ws >= 2 && bytes[ws - 2] == b'r' && bytes[ws - 1] == b'#';
                        is_raw
                            || !matches!(
                                word,
                                "mut"
                                    | "raw"
                                    | "ref"
                                    | "return"
                                    | "yield"
                                    | "break"
                                    | "match"
                                    | "if"
                                    | "while"
                                    | "else"
                                    | "in"
                                    | "move"
                            )
                    } else {
                        false
                    };
                    if is_call_args {
                        break;
                    }
                    pos = left_ws - 1;
                    right = right_ws + 1;
                    while pos > 0 {
                        let mut star_ws = pos;
                        while star_ws > 0 && bytes[star_ws - 1].is_ascii_whitespace() {
                            star_ws -= 1;
                        }
                        if star_ws > 0 && bytes[star_ws - 1] == b'*' {
                            pos = star_ws - 1;
                        } else {
                            break;
                        }
                    }
                    continue;
                }
            }
        }
        break;
    }

    let mut prefix_start = pos;
    let mut scan = pos;
    while scan > 0 {
        let b = bytes[scan - 1];
        if matches!(b, b';' | b',' | b'=' | b'}') {
            break;
        }
        if matches!(b, b'(' | b'[' | b'{') {
            if ends_with_addr_of_mut_bang(&prod_masked[..scan - 1]) {
                return true;
            }
            break;
        }
        scan -= 1;
        prefix_start = scan;
    }
    let prefix_compact: String = prod_masked[prefix_start..pos]
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    prefix_compact.ends_with("&mut") || prefix_compact.ends_with("&rawmut")
}

fn has_matching_lt_backward(prod_masked: &str, bytes: &[u8], gt_pos: usize) -> bool {
    let mut s = gt_pos;
    let mut depth = 1usize;
    let mut pd = 0usize;
    let mut kd = 0usize;
    let mut bd = 0usize;
    while s > 0 {
        let b = bytes[s - 1];
        match b {
            b')' => {
                pd += 1;
                s -= 1;
            }
            b'(' => {
                if pd == 0 {
                    return false;
                }
                pd -= 1;
                s -= 1;
            }
            b']' => {
                kd += 1;
                s -= 1;
            }
            b'[' => {
                if kd == 0 {
                    return false;
                }
                kd -= 1;
                s -= 1;
            }
            b'}' => {
                bd += 1;
                s -= 1;
            }
            b'{' => {
                if bd == 0 {
                    return false;
                }
                bd -= 1;
                s -= 1;
            }
            b';' if pd == 0 && kd == 0 && bd == 0 => return false,
            b'>' if pd == 0 && kd == 0 && bd == 0 => {
                if s >= 2 && bytes[s - 2] == b'=' {
                    return false;
                } else if s >= 2 && bytes[s - 2] == b'-' {
                    s -= 2;
                } else {
                    depth += 1;
                    s -= 1;
                }
            }
            b'<' if pd == 0 && kd == 0 && bd == 0 => {
                depth -= 1;
                if depth == 0 {
                    return true;
                }
                s -= 1;
            }
            _ if pd == 0 && kd == 0 && bd == 0 && is_ident_continue(b) => {
                let wend = s;
                while s > 0 && is_ident_continue(bytes[s - 1]) {
                    s -= 1;
                }
                let w = &prod_masked[s..wend];
                if !is_raw_ident_prefix(prod_masked, s)
                    && is_ident_boundary_left(prod_masked, s)
                    && matches!(
                        w,
                        "if" | "while" | "match" | "for" | "in" | "let" | "return"
                    )
                {
                    let is_hrtb = w == "for" && bytes.get(skip_ws(bytes, wend)) == Some(&b'<');
                    if !is_hrtb {
                        return false;
                    }
                }
            }
            _ => {
                s -= 1;
            }
        }
    }
    false
}

fn is_brace_macro_invocation(prod_masked: &str, bytes: &[u8], open_brace: usize) -> bool {
    let mut pb = open_brace;
    while pb > 0 && bytes[pb - 1].is_ascii_whitespace() {
        pb -= 1;
    }
    if pb == 0 || bytes[pb - 1] != b'!' {
        return false;
    }
    let mut ident_end = pb - 1;
    while ident_end > 0 && bytes[ident_end - 1].is_ascii_whitespace() {
        ident_end -= 1;
    }
    if ident_end == 0 || !is_ident_continue(bytes[ident_end - 1]) {
        return false;
    }
    let mut ident_start = ident_end;
    while ident_start > 0 && is_ident_continue(bytes[ident_start - 1]) {
        ident_start -= 1;
    }
    let word = &prod_masked[ident_start..ident_end];
    is_raw_ident_prefix(prod_masked, ident_start)
        || !matches!(
            word,
            "for"
                | "in"
                | "if"
                | "else"
                | "while"
                | "loop"
                | "match"
                | "return"
                | "break"
                | "continue"
                | "yield"
                | "as"
                | "where"
                | "let"
                | "mut"
                | "ref"
                | "const"
                | "static"
                | "fn"
                | "struct"
                | "enum"
                | "union"
                | "trait"
                | "impl"
                | "type"
                | "mod"
                | "pub"
                | "use"
                | "extern"
                | "unsafe"
                | "async"
                | "move"
                | "dyn"
        )
}

fn header_has_keyword(prod_masked: &str, delim_pos: usize, kw: &str) -> bool {
    header_has_keyword_before(prod_masked, delim_pos, delim_pos, kw)
}

fn header_has_keyword_before(
    prod_masked: &str,
    delim_pos: usize,
    max_kw_pos: usize,
    kw: &str,
) -> bool {
    let bytes = prod_masked.as_bytes();
    let mut i = delim_pos;
    let allow_header_blocks = matches!(kw, "if" | "match" | "while" | "for");
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut angle = 0usize;
    while i > 0 {
        let b = bytes[i - 1];
        if b == b')' {
            paren += 1;
            i -= 1;
        } else if b == b'(' {
            if paren == 0 {
                break;
            }
            paren -= 1;
            i -= 1;
        } else if b == b']' {
            bracket += 1;
            i -= 1;
        } else if b == b'[' {
            if bracket == 0 {
                break;
            }
            bracket -= 1;
            i -= 1;
        } else if b == b'}' && (allow_header_blocks || angle > 0 || paren > 0 || bracket > 0) {
            brace += 1;
            i -= 1;
        } else if b == b'{' && (allow_header_blocks || angle > 0 || paren > 0 || bracket > 0) {
            if brace == 0 {
                break;
            }
            brace -= 1;
            i -= 1;
        } else if b == b'>' {
            if i >= 2 && bytes[i - 2] == b'-' {
                i -= 2;
            } else if i >= 2 && bytes[i - 2] == b'=' {
                if paren == 0 && bracket == 0 && brace == 0 && angle == 0 {
                    break;
                }
                i -= 2;
            } else {
                if paren == 0
                    && bracket == 0
                    && brace == 0
                    && (angle > 0 || has_matching_lt_backward(prod_masked, bytes, i - 1))
                {
                    angle += 1;
                }
                i -= 1;
            }
        } else if b == b'<' {
            if paren == 0 && bracket == 0 && brace == 0 {
                angle = angle.saturating_sub(1);
            }
            i -= 1;
        } else if paren == 0 && bracket == 0 && brace == 0 && angle == 0 {
            if b == b'=' {
                if i >= 2 && matches!(bytes[i - 2], b'=' | b'!' | b'<' | b'>') {
                    i -= 2;
                    continue;
                }
                if allow_header_blocks {
                    i -= 1;
                    continue;
                }
                break;
            }
            if b == b'}' && !allow_header_blocks {
                if let Some(open_brace) = find_enclosing_brace(bytes, i - 1) {
                    if is_brace_macro_invocation(prod_masked, bytes, open_brace) {
                        i = open_brace;
                        continue;
                    }
                }
                break;
            }
            if matches!(b, b';' | b'{' | b'}') {
                break;
            }
            if is_ident_continue(b) {
                let end = i;
                while i > 0 && is_ident_continue(bytes[i - 1]) {
                    i -= 1;
                }
                if i < max_kw_pos
                    && !is_raw_ident_prefix(prod_masked, i)
                    && is_ident_boundary_left(prod_masked, i)
                    && &prod_masked[i..end] == kw
                {
                    if bytes.get(delim_pos) == Some(&b'{')
                        && matches!(kw, "if" | "match" | "while" | "for")
                    {
                        let (hdr_end, found_brace) = find_header_expr_end_with_pat(
                            prod_masked,
                            end,
                            false,
                            false,
                            kw == "for",
                        );
                        if found_brace && hdr_end == delim_pos {
                            return true;
                        }
                    } else {
                        return true;
                    }
                }
            } else {
                i -= 1;
            }
        } else {
            i -= 1;
        }
    }
    false
}

fn find_enclosing_brace(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    let mut depth = 0usize;
    while i > 0 {
        i -= 1;
        match bytes[i] {
            b'}' => depth += 1,
            b'{' => {
                if depth == 0 {
                    return Some(i);
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    None
}

fn is_in_type_decl_or_fn_param_context(prod_masked: &str, abs: usize) -> bool {
    let bytes = prod_masked.as_bytes();
    let mut i = abs;
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut enclosing: Option<(u8, usize)> = None;
    while i > 0 {
        i -= 1;
        match bytes[i] {
            b'}' => brace_depth += 1,
            b'{' => {
                if brace_depth == 0 && paren_depth == 0 && bracket_depth == 0 {
                    enclosing = Some((b'{', i));
                    break;
                }
                brace_depth = brace_depth.saturating_sub(1);
            }
            b')' => paren_depth += 1,
            b'(' => {
                if paren_depth == 0 && brace_depth == 0 && bracket_depth == 0 {
                    enclosing = Some((b'(', i));
                    break;
                }
                paren_depth = paren_depth.saturating_sub(1);
            }
            b']' => bracket_depth += 1,
            b'[' => bracket_depth = bracket_depth.saturating_sub(1),
            _ => {}
        }
    }
    let Some((delim, pos)) = enclosing else {
        return false;
    };
    if delim == b'(' {
        return header_has_keyword(prod_masked, pos, "fn");
    }
    if header_has_keyword(prod_masked, pos, "struct")
        || header_has_keyword(prod_masked, pos, "union")
    {
        return true;
    }
    // Check enum struct variant: `enum E { Variant { citation: String } }`,
    // rejecting discriminant expressions containing `=` before `{`.
    let mut scan = pos;
    while scan > 0 {
        scan -= 1;
        match bytes[scan] {
            b'=' => return false,
            b',' | b'{' | b'}' | b';' => break,
            _ => {}
        }
    }
    if let Some(outer_brace) = find_enclosing_brace(bytes, pos) {
        return header_has_keyword(prod_masked, outer_brace, "enum");
    }
    false
}

fn is_struct_literal_field_shorthand_context(prod_masked: &str, abs: usize) -> bool {
    let bytes = prod_masked.as_bytes();
    let mut i = abs;
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut enclosing: Option<(u8, usize)> = None;
    while i > 0 {
        i -= 1;
        match bytes[i] {
            b'}' => brace_depth += 1,
            b'{' => {
                if brace_depth == 0 && paren_depth == 0 && bracket_depth == 0 {
                    enclosing = Some((b'{', i));
                    break;
                }
                brace_depth = brace_depth.saturating_sub(1);
            }
            b')' => paren_depth += 1,
            b'(' => {
                if paren_depth == 0 && brace_depth == 0 && bracket_depth == 0 {
                    enclosing = Some((b'(', i));
                    break;
                }
                paren_depth = paren_depth.saturating_sub(1);
            }
            b']' => bracket_depth += 1,
            b'[' => {
                if bracket_depth == 0 && brace_depth == 0 && paren_depth == 0 {
                    enclosing = Some((b'[', i));
                    break;
                }
                bracket_depth = bracket_depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    let Some((b'{', brace_pos)) = enclosing else {
        return false;
    };

    // Verify `brace_pos` is preceded by a struct/enum type path (ident or generic `>`),
    // not a block expression (`= { citation }`, `=> { citation }`, `if cond { citation }`,
    // `fn foo() -> T { citation }`, `where ... { citation }`).
    {
        let mut prev = brace_pos;
        while prev > 0 && bytes[prev - 1].is_ascii_whitespace() {
            prev -= 1;
        }
        let looks_like_struct_brace = if prev == 0 {
            false
        } else {
            let pb = bytes[prev - 1];
            if pb == b'>' {
                !(prev >= 2 && (bytes[prev - 2] == b'=' || bytes[prev - 2] == b'-'))
            } else if is_ident_continue(pb) {
                let mut ws = prev;
                while ws > 0 && is_ident_continue(bytes[ws - 1]) {
                    ws -= 1;
                }
                let w = &prod_masked[ws..prev];
                is_raw_ident_prefix(prod_masked, ws)
                    || !is_ident_boundary_left(prod_masked, ws)
                    || !matches!(
                        w,
                        "if" | "else"
                            | "match"
                            | "loop"
                            | "while"
                            | "for"
                            | "unsafe"
                            | "async"
                            | "const"
                            | "try"
                            | "fn"
                            | "impl"
                            | "trait"
                            | "mod"
                            | "struct"
                            | "enum"
                            | "union"
                            | "where"
                            | "in"
                            | "return"
                            | "break"
                            | "yield"
                            | "move"
                    )
            } else {
                false
            }
        };
        if !looks_like_struct_brace {
            return false;
        }
        // Reject control-flow / item body braces (`if cond { ... }`, `fn f() -> T { ... }`,
        // `where T: A, U: B { ... }`) without mistaking a prior comma-separated argument like
        // `call(f as fn(), SafetyInvariant { citation })` for a `fn` header, and without
        // mistaking a `match` arm guard `_ if SafetyInvariant { citation } == *inv =>` for
        // an `if`-expression body.
        {
            fn is_if_in_match_guard(prod_masked: &str, bytes: &[u8], if_pos: usize) -> bool {
                let Some(outer_brace) = find_enclosing_brace(bytes, if_pos) else {
                    return false;
                };
                if !header_has_keyword(prod_masked, outer_brace, "match") {
                    return false;
                }
                let mut scan = outer_brace + 1;
                let mut p_depth = 0usize;
                let mut b_depth = 0usize;
                let mut c_depth = 0usize;
                let mut seen_guard_if = false;
                while scan < if_pos {
                    let b = bytes[scan];
                    if p_depth == 0
                        && b_depth == 0
                        && c_depth == 0
                        && b == b'='
                        && scan + 1 < if_pos
                        && bytes[scan + 1] == b'>'
                    {
                        let (arm_end, next_arm) = find_match_arm_body_end(prod_masked, scan + 2);
                        if if_pos < arm_end {
                            return false;
                        }
                        scan = next_arm.max(scan + 2);
                        seen_guard_if = false;
                        continue;
                    }
                    if p_depth == 0 && b_depth == 0 && c_depth == 0 && is_ident_start(b) {
                        if let Some((w, w_end)) = read_ident(bytes, scan) {
                            if w == "if"
                                && !is_raw_ident_prefix(prod_masked, scan)
                                && is_ident_boundary_left(prod_masked, scan)
                                && is_ident_boundary_right(prod_masked, w_end)
                            {
                                seen_guard_if = true;
                            }
                            scan = w_end;
                            continue;
                        }
                    }
                    match b {
                        b'(' => p_depth += 1,
                        b')' => p_depth = p_depth.saturating_sub(1),
                        b'[' => b_depth += 1,
                        b']' => b_depth = b_depth.saturating_sub(1),
                        b'{' => c_depth += 1,
                        b'}' => c_depth = c_depth.saturating_sub(1),
                        _ => {}
                    }
                    scan += 1;
                }
                p_depth == 0 && b_depth == 0 && c_depth == 0 && !seen_guard_if
            }

            let mut h = brace_pos;
            let mut hp = 0usize;
            let mut hk = 0usize;
            let mut hb_brace = 0usize;
            let mut ha = 0usize;
            let mut crossed_comma = false;
            let mut crossed_eq = false;
            let mut crossed_closed_brace = false;
            while h > 0 {
                let hb = bytes[h - 1];
                if hb == b')' {
                    hp += 1;
                    h -= 1;
                } else if hb == b'(' {
                    if hp == 0 {
                        break;
                    }
                    hp -= 1;
                    h -= 1;
                } else if hb == b']' {
                    hk += 1;
                    h -= 1;
                } else if hb == b'[' {
                    if hk == 0 {
                        break;
                    }
                    hk -= 1;
                    h -= 1;
                } else if hb == b'}' {
                    hb_brace += 1;
                    h -= 1;
                } else if hb == b'{' {
                    if hb_brace == 0 {
                        break;
                    }
                    hb_brace -= 1;
                    if hp == 0 && hk == 0 && hb_brace == 0 && ha == 0 {
                        // Exempt `{}`-delimited macro invocations (`id! { ... }`) in where-predicates (R3-58-P3-1, R3-60-P1-2).
                        if !is_brace_macro_invocation(prod_masked, bytes, h - 1) {
                            crossed_closed_brace = true;
                        }
                    }
                    h -= 1;
                } else if hb == b'>' {
                    if h >= 2 && bytes[h - 2] == b'-' {
                        h -= 2;
                    } else if h >= 2 && bytes[h - 2] == b'=' {
                        if hp == 0 && hk == 0 && hb_brace == 0 && ha == 0 {
                            break;
                        }
                        h -= 2;
                    } else {
                        if hp == 0
                            && hk == 0
                            && hb_brace == 0
                            && (ha > 0 || has_matching_lt_backward(prod_masked, bytes, h - 1))
                        {
                            ha += 1;
                        }
                        h -= 1;
                    }
                } else if hb == b'<' {
                    if hp == 0 && hk == 0 && hb_brace == 0 {
                        ha = ha.saturating_sub(1);
                    }
                    h -= 1;
                } else if hp == 0 && hk == 0 && hb_brace == 0 && ha == 0 {
                    if hb == b';' {
                        break;
                    }
                    if hb == b'=' {
                        // Skip comparison operators `==`, `!=`, `<=`, `>=`; record single `=`
                        // so `if let PAT = EXPR { ... }` / `while let PAT = EXPR { ... }`
                        // continue back to `if`/`while`, while `let x = Struct { ... }` does not.
                        if h >= 2 && matches!(bytes[h - 2], b'=' | b'!' | b'<' | b'>') {
                            h -= 2;
                            continue;
                        }
                        crossed_eq = true;
                        h -= 1;
                        continue;
                    }
                    if hb == b',' {
                        crossed_comma = true;
                        h -= 1;
                        continue;
                    }
                    if is_ident_continue(hb) {
                        let hend = h;
                        while h > 0 && is_ident_continue(bytes[h - 1]) {
                            h -= 1;
                        }
                        let hw = &prod_masked[h..hend];
                        if !is_raw_ident_prefix(prod_masked, h)
                            && is_ident_boundary_left(prod_masked, h)
                        {
                            if hw == "where" && !crossed_eq && !crossed_closed_brace {
                                return false;
                            }
                            if !crossed_comma {
                                if matches!(hw, "if" | "while" | "for" | "match") {
                                    let (hdr_end, found_brace) = find_header_expr_end_with_pat(
                                        prod_masked,
                                        hend,
                                        false,
                                        false,
                                        hw == "for",
                                    );
                                    if found_brace && hdr_end == brace_pos {
                                        if hw == "if" {
                                            if !is_if_in_match_guard(prod_masked, bytes, h) {
                                                return false;
                                            }
                                            break;
                                        }
                                        return false;
                                    }
                                    if hw == "if" && is_if_in_match_guard(prod_masked, bytes, h) {
                                        break;
                                    }
                                }
                                if !crossed_eq
                                    && !crossed_closed_brace
                                    && matches!(hw, "impl" | "trait")
                                {
                                    return false;
                                }
                                if !crossed_eq && !crossed_closed_brace && hw == "fn" {
                                    let after_fn = skip_ws(bytes, hend);
                                    if after_fn < bytes.len() && is_ident_start(bytes[after_fn]) {
                                        return false;
                                    }
                                }
                            }
                        }
                    } else {
                        h -= 1;
                    }
                } else {
                    h -= 1;
                }
            }
        }
    }

    // Walk outward through any enclosing struct-pattern braces (`Outer { inner: SafetyInvariant { .. } }`)
    // to check whether this struct `{ ... }` sits in a `let`/`if let`/`while let`/`for`/`fn` pattern
    // or a `match` arm pattern.
    let mut cur_brace = brace_pos;
    for _ in 0..16 {
        // 1. Check `let`, `if let`, `while let`, `for`, or `fn` parameter pattern context.
        {
            let mut scan = cur_brace;
            let mut p_depth = 0usize;
            let mut b_depth = 0usize;
            let mut c_depth = 0usize;
            let mut angle = 0usize;
            let mut crossed_open_paren = false;
            let mut crossed_open_bracket = false;
            let mut open_parens = 0usize;
            let mut open_brackets = 0usize;
            let mut saw_top_pat_sep = false;
            while scan > 0 {
                let b = bytes[scan - 1];
                if b == b')' {
                    p_depth += 1;
                    scan -= 1;
                } else if b == b'(' {
                    if p_depth == 0 {
                        crossed_open_paren = true;
                        open_parens += 1;
                    } else {
                        p_depth -= 1;
                    }
                    scan -= 1;
                } else if b == b']' {
                    b_depth += 1;
                    scan -= 1;
                } else if b == b'[' {
                    if b_depth == 0 {
                        crossed_open_bracket = true;
                        open_brackets += 1;
                    } else {
                        b_depth -= 1;
                    }
                    scan -= 1;
                } else if b == b'}' && (angle > 0 || p_depth > 0 || b_depth > 0 || c_depth > 0) {
                    c_depth += 1;
                    scan -= 1;
                } else if b == b'{' && (angle > 0 || p_depth > 0 || b_depth > 0 || c_depth > 0) {
                    if c_depth == 0 {
                        break;
                    }
                    c_depth -= 1;
                    scan -= 1;
                } else if b == b'>' {
                    if scan >= 2 && bytes[scan - 2] == b'=' {
                        if p_depth == 0 && b_depth == 0 && c_depth == 0 && angle == 0 {
                            break;
                        }
                        scan -= 2;
                    } else if scan >= 2 && bytes[scan - 2] == b'-' {
                        if p_depth == 0
                            && b_depth == 0
                            && c_depth == 0
                            && angle == 0
                            && !crossed_open_paren
                            && !crossed_open_bracket
                            && !saw_top_pat_sep
                        {
                            return false;
                        }
                        scan -= 2;
                    } else {
                        if p_depth == 0
                            && b_depth == 0
                            && c_depth == 0
                            && (angle > 0 || has_matching_lt_backward(prod_masked, bytes, scan - 1))
                        {
                            angle += 1;
                        }
                        scan -= 1;
                    }
                } else if b == b'<' {
                    if p_depth == 0 && b_depth == 0 && c_depth == 0 {
                        angle = angle.saturating_sub(1);
                    }
                    scan -= 1;
                } else if p_depth == 0 && b_depth == 0 && c_depth == 0 && angle == 0 {
                    if b == b',' {
                        saw_top_pat_sep = true;
                        scan -= 1;
                        continue;
                    }
                    if b == b'}' && saw_top_pat_sep {
                        if let Some(open_brace) = find_enclosing_brace(bytes, scan - 1) {
                            let mut pb = open_brace;
                            while pb > 0 && bytes[pb - 1].is_ascii_whitespace() {
                                pb -= 1;
                            }
                            let is_pat_struct = if pb > 0
                                && bytes[pb - 1] == b'>'
                                && !(pb >= 2 && matches!(bytes[pb - 2], b'-' | b'='))
                            {
                                true
                            } else if pb > 0 && is_ident_continue(bytes[pb - 1]) {
                                let wend = pb;
                                while pb > 0 && is_ident_continue(bytes[pb - 1]) {
                                    pb -= 1;
                                }
                                let pw = &prod_masked[pb..wend];
                                is_raw_ident_prefix(prod_masked, pb)
                                    || !matches!(
                                        pw,
                                        "if" | "else"
                                            | "match"
                                            | "loop"
                                            | "while"
                                            | "for"
                                            | "unsafe"
                                            | "async"
                                            | "const"
                                            | "try"
                                            | "fn"
                                            | "struct"
                                            | "enum"
                                            | "trait"
                                            | "impl"
                                            | "mod"
                                            | "where"
                                    )
                            } else {
                                false
                            };
                            if is_pat_struct {
                                scan = open_brace;
                                continue;
                            }
                        }
                        break;
                    }
                    if matches!(b, b';' | b'{' | b'}' | b'=') {
                        break;
                    }
                    // Recognize closure parameter lists `|SafetyInvariant { citation }: ...|`.
                    if b == b'|'
                        && !(scan >= 2 && bytes[scan - 2] == b'|')
                        && !(scan < bytes.len() && bytes[scan] == b'|')
                    {
                        // Verify the token before `|` can start a closure expression (not bitwise OR).
                        let mut before_pipe = scan - 1;
                        while before_pipe > 0 && bytes[before_pipe - 1].is_ascii_whitespace() {
                            before_pipe -= 1;
                        }
                        let can_start_closure = if before_pipe == 0 {
                            true
                        } else {
                            let bp = bytes[before_pipe - 1];
                            if matches!(
                                bp,
                                b'(' | b'[' | b'{' | b',' | b';' | b'=' | b':' | b'&' | b'!'
                            ) || (bp == b'>'
                                && before_pipe >= 2
                                && bytes[before_pipe - 2] == b'=')
                            {
                                true
                            } else if is_ident_continue(bp) {
                                let mut ws = before_pipe;
                                while ws > 0 && is_ident_continue(bytes[ws - 1]) {
                                    ws -= 1;
                                }
                                let w = &prod_masked[ws..before_pipe];
                                !is_raw_ident_prefix(prod_masked, ws)
                                    && matches!(
                                        w,
                                        "move" | "return" | "in" | "break" | "yield" | "async"
                                    )
                            } else {
                                false
                            }
                        };
                        if can_start_closure {
                            // Confirm a matching closing `|` exists after `cur_brace`'s `}`.
                            if let Some(cb) = find_matching_close_brace(bytes, cur_brace) {
                                let mut fwd = cb + 1;
                                let mut fpd = open_parens;
                                let mut fkd = open_brackets;
                                let mut fbd = 0usize;
                                let mut fad = 0usize;
                                while fwd < bytes.len() {
                                    match bytes[fwd] {
                                        b'(' => fpd += 1,
                                        b')' => {
                                            if fpd == 0 {
                                                break;
                                            }
                                            fpd -= 1;
                                        }
                                        b'[' => fkd += 1,
                                        b']' => {
                                            if fkd == 0 {
                                                break;
                                            }
                                            fkd -= 1;
                                        }
                                        b'{' => fbd += 1,
                                        b'}' => {
                                            if fbd == 0 {
                                                break;
                                            }
                                            fbd -= 1;
                                        }
                                        b'<' if fpd == 0 && fkd == 0 && fbd == 0 => fad += 1,
                                        b'>' if fpd == 0 && fkd == 0 && fbd == 0 => {
                                            if fwd > 0 && bytes[fwd - 1] == b'=' {
                                                break;
                                            }
                                            if fwd == 0 || bytes[fwd - 1] != b'-' {
                                                fad = fad.saturating_sub(1);
                                            }
                                        }
                                        b';' if fpd == 0 && fkd == 0 && fbd == 0 && fad == 0 => {
                                            break;
                                        }
                                        b'|' if fpd == 0 && fkd == 0 && fbd == 0 && fad == 0 => {
                                            if !(fwd + 1 < bytes.len() && bytes[fwd + 1] == b'|') {
                                                return false;
                                            }
                                            break;
                                        }
                                        _ => {}
                                    }
                                    fwd += 1;
                                }
                            }
                        }
                        saw_top_pat_sep = true;
                        scan -= 1;
                        continue;
                    }
                    if is_ident_continue(b) {
                        let end = scan;
                        while scan > 0 && is_ident_continue(bytes[scan - 1]) {
                            scan -= 1;
                        }
                        let word = &prod_masked[scan..end];
                        if !is_raw_ident_prefix(prod_masked, scan) {
                            let is_hrtb_for = word == "for" && {
                                let lt_pos = skip_ws(bytes, end);
                                bytes.get(lt_pos) == Some(&b'<')
                                    && matches!(
                                        bytes.get(skip_ws(bytes, lt_pos + 1)),
                                        Some(b'\'' | b'>')
                                    )
                            };
                            if word == "let" || (word == "for" && !is_hrtb_for) {
                                return false;
                            }
                            if matches!(word, "if" | "while" | "match" | "return") {
                                break;
                            }
                            if word == "fn" {
                                let after_fn = skip_ws(bytes, end);
                                if crossed_open_paren
                                    && after_fn < bytes.len()
                                    && is_ident_start(bytes[after_fn])
                                {
                                    return false;
                                }
                            } else if matches!(word, "in" | "as" | "where") {
                                break;
                            }
                        }
                    } else {
                        scan -= 1;
                    }
                } else {
                    scan -= 1;
                }
            }
        }

        // 2. Check enclosing brace: either `match ... { ... }` arm pattern or outer struct pattern.
        let Some(outer_brace) = find_enclosing_brace(bytes, cur_brace) else {
            break;
        };
        if header_has_keyword(prod_masked, outer_brace, "match") {
            let mut scan = outer_brace + 1;
            let mut p_depth = 0usize;
            let mut b_depth = 0usize;
            let mut c_depth = 0usize;
            let mut in_guard = false;
            let mut cur_brace_in_body = false;
            while scan < cur_brace {
                let b = bytes[scan];
                if p_depth == 0 && b_depth == 0 && c_depth == 0 {
                    if b == b'=' && scan + 1 < cur_brace && bytes[scan + 1] == b'>' {
                        let (arm_end, next_arm) = find_match_arm_body_end(prod_masked, scan + 2);
                        if cur_brace < arm_end {
                            cur_brace_in_body = true;
                            break;
                        }
                        in_guard = false;
                        scan = next_arm.max(scan + 2);
                        continue;
                    }
                    if !in_guard && is_ident_start(b) {
                        let is_raw = is_raw_ident_prefix(prod_masked, scan);
                        if let Some((ident, end)) = read_ident(bytes, scan) {
                            if !is_raw
                                && is_ident_boundary_left(prod_masked, scan)
                                && ident == "if"
                                && is_ident_boundary_right(prod_masked, end)
                            {
                                in_guard = true;
                            }
                            scan = end;
                            continue;
                        }
                    }
                }
                match b {
                    b'(' => p_depth += 1,
                    b')' => p_depth = p_depth.saturating_sub(1),
                    b'[' => b_depth += 1,
                    b']' => b_depth = b_depth.saturating_sub(1),
                    b'{' => c_depth += 1,
                    b'}' => c_depth = c_depth.saturating_sub(1),
                    _ => {}
                }
                scan += 1;
            }
            if !cur_brace_in_body && !in_guard {
                return false;
            }
            break;
        }

        // Check if `outer_brace` itself looks like an enclosing struct/enum pattern (`Outer { ... }`):
        // preceded by a type path ident/`>` (not a control-flow/item block keyword).
        let mut prev = outer_brace;
        while prev > 0 && bytes[prev - 1].is_ascii_whitespace() {
            prev -= 1;
        }
        let is_outer_struct_brace = if prev == 0 {
            false
        } else {
            let pb = bytes[prev - 1];
            if pb == b'>' {
                !(prev >= 2 && (bytes[prev - 2] == b'=' || bytes[prev - 2] == b'-'))
            } else if is_ident_continue(pb) {
                let mut ws = prev;
                while ws > 0 && is_ident_continue(bytes[ws - 1]) {
                    ws -= 1;
                }
                let w = &prod_masked[ws..prev];
                is_raw_ident_prefix(prod_masked, ws)
                    || !matches!(
                        w,
                        "if" | "else"
                            | "match"
                            | "loop"
                            | "while"
                            | "for"
                            | "unsafe"
                            | "async"
                            | "const"
                            | "try"
                            | "fn"
                            | "impl"
                            | "trait"
                            | "mod"
                            | "struct"
                            | "enum"
                            | "union"
                            | "where"
                    )
            } else {
                false
            }
        };
        let inside_struct_field = if is_outer_struct_brace {
            let mut scan = outer_brace + 1;
            let mut pd = 0usize;
            let mut bd = 0usize;
            let mut cd = 0usize;
            let mut seen_colon = false;
            let mut valid = true;
            while scan < cur_brace {
                let b = bytes[scan];
                if pd == 0 && bd == 0 && cd == 0 {
                    if b == b';' || b == b'=' {
                        valid = false;
                        break;
                    }
                    if b == b',' {
                        seen_colon = false;
                        scan += 1;
                        continue;
                    }
                    if b == b':' {
                        if scan + 1 < cur_brace && bytes[scan + 1] == b':' {
                            scan += 2;
                            continue;
                        }
                        seen_colon = true;
                        scan += 1;
                        continue;
                    }
                }
                match b {
                    b'(' => pd += 1,
                    b')' => pd = pd.saturating_sub(1),
                    b'[' => bd += 1,
                    b']' => bd = bd.saturating_sub(1),
                    b'{' => cd += 1,
                    b'}' => cd = cd.saturating_sub(1),
                    _ => {}
                }
                scan += 1;
            }
            valid && seen_colon
        } else {
            false
        };
        if inside_struct_field {
            cur_brace = outer_brace;
        } else {
            break;
        }
    }

    true
}

fn code_contains_ident_pair(code: &str, first: &str, second: &str) -> bool {
    let bytes = code.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        if is_ident_start(bytes[i]) {
            let is_raw = i + 2 < len
                && bytes[i] == b'r'
                && bytes[i + 1] == b'#'
                && is_ident_start(bytes[i + 2]);
            let Some((tok, end)) = read_rust_ident(bytes, i) else {
                i += 1;
                continue;
            };
            if !is_raw && tok == first {
                let next = skip_ws(bytes, end);
                if let Some((next_tok, _)) = read_rust_ident(bytes, next) {
                    if next_tok == second {
                        return true;
                    }
                }
            }
            i = end;
        } else {
            i += 1;
        }
    }
    false
}

/// Returns `true` if preprocessed Rust code invokes the `include!` macro
/// (including `std::include!`, `core::include!`, whitespace before `!`, or `r#include!`)
/// or imports `include` via path (`::include` or inside a `use ...;` statement),
/// while allowing benign local/field identifiers such as `let include = true;`.
fn has_cfg_attr_path_directive(code_only: &str) -> bool {
    let normalized = code_only.replace("r#", "");
    let bytes = normalized.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = normalized[from..].find("cfg_attr") {
        let pos = from + rel;
        let end = pos + "cfg_attr".len();
        from = end;
        let left_ok = pos == 0 || !is_ident_continue(bytes[pos - 1]);
        let right_ok = end == bytes.len() || !is_ident_continue(bytes[end]);
        if !left_ok || !right_ok {
            continue;
        }
        let mut cursor = end;
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor >= bytes.len() || bytes[cursor] != b'(' {
            continue;
        }
        let open = cursor;
        let mut depth = 0usize;
        let mut close = None;
        for (i, &b) in bytes.iter().enumerate().skip(open) {
            if b == b'(' {
                depth += 1;
            } else if b == b')' {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    close = Some(i);
                    break;
                }
            }
        }
        let Some(close_idx) = close else {
            continue;
        };
        let inner = &normalized[open + 1..close_idx];
        let inner_bytes = inner.as_bytes();
        let mut p_from = 0usize;
        while let Some(p_rel) = inner[p_from..].find("path") {
            let p_pos = p_from + p_rel;
            let p_end = p_pos + "path".len();
            p_from = p_end;
            let p_left_ok = p_pos == 0 || !is_ident_continue(inner_bytes[p_pos - 1]);
            let p_right_ok = p_end == inner_bytes.len() || !is_ident_continue(inner_bytes[p_end]);
            if !p_left_ok || !p_right_ok {
                continue;
            }
            let mut eq = p_end;
            while eq < inner_bytes.len() && inner_bytes[eq].is_ascii_whitespace() {
                eq += 1;
            }
            if eq < inner_bytes.len()
                && inner_bytes[eq] == b'='
                && inner_bytes.get(eq + 1) != Some(&b'=')
            {
                return true;
            }
        }
    }
    false
}

fn code_contains_include_macro_or_import(code: &str) -> bool {
    let bytes = code.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        if is_ident_start(bytes[i]) {
            let token_start = i;
            let (ident, after) = if i + 2 < len
                && bytes[i] == b'r'
                && bytes[i + 1] == b'#'
                && is_ident_start(bytes[i + 2])
            {
                let mut end = i + 3;
                while end < len && is_ident_continue(bytes[end]) {
                    end += 1;
                }
                (&code[i + 2..end], end)
            } else {
                let mut end = i + 1;
                while end < len && is_ident_continue(bytes[end]) {
                    end += 1;
                }
                (&code[i..end], end)
            };
            if ident == "include" {
                let mut next = after;
                while next < len && bytes[next].is_ascii_whitespace() {
                    next += 1;
                }
                if next < len && bytes[next] == b'!' {
                    return true;
                }
                let prev_trimmed = code[..token_start].trim_end();
                if prev_trimmed.ends_with("::") {
                    return true;
                }
                let stmt_prefix = match prev_trimmed.rfind([';', '}']) {
                    Some(stmt_start) => prev_trimmed[stmt_start + 1..].trim_start(),
                    None => prev_trimmed.trim_start(),
                };
                let mut head = strip_leading_rust_attrs(stmt_prefix).trim_start();
                if let Some(after_pub) = head.strip_prefix("pub") {
                    if after_pub
                        .as_bytes()
                        .first()
                        .is_some_and(|b| b.is_ascii_whitespace() || *b == b'(')
                    {
                        let mut rest = after_pub.trim_start();
                        if rest.starts_with('(') {
                            let rb = rest.as_bytes();
                            let mut pd = 0usize;
                            let mut close = None;
                            for (idx, &ch) in rb.iter().enumerate() {
                                if ch == b'(' {
                                    pd += 1;
                                } else if ch == b')' {
                                    pd = pd.saturating_sub(1);
                                    if pd == 0 {
                                        close = Some(idx);
                                        break;
                                    }
                                }
                            }
                            if let Some(c) = close {
                                rest = rest[c + 1..].trim_start();
                            }
                        }
                        head = strip_leading_rust_attrs(rest).trim_start();
                    }
                }
                if head.starts_with("use") && is_ident_boundary_right(head, 3) {
                    return true;
                }
            }
            i = after;
        } else {
            i += 1;
        }
    }
    false
}

fn scan_safety_contract_source(
    rel_path: &str,
    content: &str,
    violations: &mut Vec<String>,
) -> (bool, bool, usize) {
    let (prod, prod_masked) = preprocess_rust_source_pair(content, true);
    scan_safety_contract_source_preprocessed(rel_path, &prod, &prod_masked, violations)
}

fn scan_safety_contract_source_preprocessed(
    rel_path: &str,
    prod: &str,
    prod_masked: &str,
    violations: &mut Vec<String>,
) -> (bool, bool, usize) {
    let prod_compact: String = prod_masked
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .replace("r#", "");
    if code_contains_include_macro_or_import(prod_masked)
        || prod_compact.contains("#[path=")
        || prod_compact.contains("#![path=")
        || has_cfg_attr_path_directive(prod_masked)
        || prod_compact.contains("macro_rules!")
    {
        violations.push(format!(
            "{rel_path}: `include!`, `#[path]`, and `macro_rules!` are forbidden in safety-contract sources"
        ));
    }

    let has_safety_source = code_contains_ident_pair(prod_masked, "enum", "SafetySource");
    let has_safety_invariant = code_contains_ident_pair(prod_masked, "struct", "SafetyInvariant");

    for (idx, line) in prod_masked.lines().enumerate() {
        let line_no = idx + 1;
        if code_contains_ident(line, "FirmwareDisassembly") {
            violations.push(format!(
                "{rel_path}:{line_no}: forbidden SafetySource `FirmwareDisassembly` (Contract C11 / B6)"
            ));
        }
    }

    let mut citation_count = 0usize;
    let mbytes = prod_masked.as_bytes();
    let needle = "citation";
    let mut search_pos = 0usize;
    let mut last_line_pos = 0usize;
    let mut line_no = 1usize;

    while let Some(rel) = prod_masked[search_pos..].find(needle) {
        let abs = search_pos + rel;
        search_pos = abs + needle.len();

        let left_ok = abs == 0 || !is_ident_continue(mbytes[abs - 1]);
        let after_ident = abs + needle.len();
        let right_ok = after_ident == mbytes.len() || !is_ident_continue(mbytes[after_ident]);
        if !left_ok || !right_ok {
            continue;
        }

        let mut next_pos = after_ident;
        while next_pos < mbytes.len() && mbytes[next_pos].is_ascii_whitespace() {
            next_pos += 1;
        }
        if next_pos >= mbytes.len() {
            continue;
        }
        line_no += mbytes[last_line_pos..abs]
            .iter()
            .filter(|&&b| b == b'\n')
            .count();
        last_line_pos = abs;
        // Strip trailing `r#` and any preceding `#[...]` attribute blocks from prefix.
        let mut prefix = prod_masked[..abs].trim_end();
        if let Some(stripped) = prefix.strip_suffix("r#") {
            prefix = stripped.trim_end();
        }
        while prefix.ends_with(']') {
            let pbytes = prefix.as_bytes();
            let mut d = 0usize;
            let mut cut = None;
            let mut k = pbytes.len();
            while k > 0 {
                k -= 1;
                if pbytes[k] == b']' {
                    d += 1;
                } else if pbytes[k] == b'[' {
                    d = d.saturating_sub(1);
                    if d == 0 {
                        let mut h = k;
                        while h > 0 && pbytes[h - 1].is_ascii_whitespace() {
                            h -= 1;
                        }
                        if h > 0 && pbytes[h - 1] == b'#' {
                            cut = Some(h - 1);
                        }
                        break;
                    }
                }
            }
            if let Some(cpos) = cut {
                prefix = prefix[..cpos].trim_end();
            } else {
                break;
            }
        }

        // Reject mutable borrows or `ref mut` bindings of `citation` (`&mut inv.citation`,
        // `ref mut citation`) and parenthesized place assignment (`(inv.citation) = ...`).
        if let Some(stripped) = prefix.strip_suffix("mut") {
            let before_mut = stripped.trim_end();
            if before_mut.ends_with("ref") || before_mut.ends_with('&') {
                citation_count += 1;
                violations.push(format!(
                    "{rel_path}:{line_no}: mutable binding/borrow of `citation` is forbidden"
                ));
                continue;
            }
        }
        if prefix.ends_with('.') {
            // Reject mutating String/Cow/BorrowMut/DerefMut/AsMut methods called on `.citation`
            // directly (`inv.citation.clear()`) or via parenthesized place (`(inv.citation).clear()`).
            let mut dot_probe = next_pos;
            while dot_probe < mbytes.len() && mbytes[dot_probe] == b')' {
                // Verify this `)` closes a grouping parenthesis around `.citation` (not a call or tuple).
                let mut lp = dot_probe;
                let mut pd = 0usize;
                let mut kd = 0usize;
                let mut bd = 0usize;
                let mut found_open = None;
                let mut has_top_comma = false;
                while lp > 0 {
                    lp -= 1;
                    match mbytes[lp] {
                        b')' => pd += 1,
                        b'(' => {
                            if pd == 0 && kd == 0 && bd == 0 {
                                found_open = Some(lp);
                                break;
                            }
                            pd = pd.saturating_sub(1);
                        }
                        b']' => kd += 1,
                        b'[' => kd = kd.saturating_sub(1),
                        b'}' => bd += 1,
                        b'{' => bd = bd.saturating_sub(1),
                        b',' if pd == 0 && kd == 0 && bd == 0 => has_top_comma = true,
                        _ => {}
                    }
                }
                let Some(open_paren) = found_open else {
                    break;
                };
                if has_top_comma {
                    break;
                }
                let mut pre = open_paren;
                while pre > 0 && mbytes[pre - 1].is_ascii_whitespace() {
                    pre -= 1;
                }
                let is_call_paren = if pre > 0 {
                    let prev_b = mbytes[pre - 1];
                    if matches!(prev_b, b')' | b']' | b'!') {
                        true
                    } else if prev_b == b'>' {
                        // Only treat `>` as a call target when it closes a `::<...>` turbofish
                        // (including array lengths `::<[u8; 4]>` and const blocks `::<{ 1 + 2 }>`).
                        skip_turbofish_backward(mbytes, pre, true).is_some()
                    } else if is_ident_continue(prev_b) {
                        let mut ws = pre;
                        while ws > 0 && is_ident_continue(mbytes[ws - 1]) {
                            ws -= 1;
                        }
                        let w = &prod_masked[ws..pre];
                        !(!is_raw_ident_prefix(prod_masked, ws)
                            && matches!(
                                w,
                                "return"
                                    | "if"
                                    | "while"
                                    | "match"
                                    | "in"
                                    | "as"
                                    | "ref"
                                    | "mut"
                                    | "yield"
                                    | "break"
                                    | "let"
                                    | "else"
                            ))
                    } else {
                        false
                    }
                } else {
                    false
                };
                if is_call_paren {
                    break;
                }
                // Verify the parenthesized expression is a place expression (not a binary/compound
                // expression like `(prefix + inv.citation).truncate(4)`), while allowing turbofish
                // `::<...>`, UFCS `<T as Trait>::...`, and receiver macros `foo!(...).citation`.
                let inner_bytes = &mbytes[open_paren + 1..dot_probe];
                let inner_str = &prod_masked[open_paren + 1..dot_probe];
                let mut inner_pd = 0usize;
                let mut inner_kd = 0usize;
                let mut inner_bd = 0usize;
                let mut inner_ad = 0usize;
                let mut is_place_expr = true;
                let mut idx = 0usize;
                while idx < inner_bytes.len() {
                    let ib = inner_bytes[idx];
                    if inner_pd == 0
                        && inner_kd == 0
                        && inner_bd == 0
                        && inner_ad == 0
                        && is_ident_start(ib)
                        && is_ident_boundary_left(inner_str, idx)
                        && !is_raw_ident_prefix(inner_str, idx)
                    {
                        if let Some((kw, kw_end)) = read_ident(inner_bytes, idx) {
                            if is_ident_boundary_right(inner_str, kw_end)
                                && matches!(kw, "if" | "while" | "match" | "for")
                            {
                                let is_hrtb = kw == "for" && {
                                    let after = skip_ws(inner_bytes, kw_end);
                                    after < inner_bytes.len() && inner_bytes[after] == b'<'
                                };
                                if !is_hrtb {
                                    let (hdr_end, found_brace) =
                                        find_header_expr_end(inner_str, kw_end, false, false);
                                    if found_brace {
                                        idx = hdr_end;
                                        continue;
                                    }
                                }
                            }
                            idx = kw_end;
                            continue;
                        }
                    }
                    match ib {
                        b'(' => inner_pd += 1,
                        b')' => inner_pd = inner_pd.saturating_sub(1),
                        b'[' => inner_kd += 1,
                        b']' => inner_kd = inner_kd.saturating_sub(1),
                        b'{' => inner_bd += 1,
                        b'}' => inner_bd = inner_bd.saturating_sub(1),
                        b'<' if inner_pd == 0 && inner_kd == 0 && inner_bd == 0 => {
                            let before_lt = inner_str[..idx].trim_end();
                            let is_turbofish = inner_ad > 0 || before_lt.ends_with("::");
                            let is_ufcs = before_lt.is_empty()
                                || before_lt.ends_with('&')
                                || before_lt.ends_with('*')
                                || before_lt.ends_with('(');
                            if is_turbofish || is_ufcs {
                                inner_ad += 1;
                            } else {
                                is_place_expr = false;
                                break;
                            }
                        }
                        b'>' if inner_pd == 0 && inner_kd == 0 && inner_bd == 0 => {
                            if inner_ad > 0 {
                                if idx == 0 || inner_bytes[idx - 1] != b'-' {
                                    inner_ad -= 1;
                                }
                            } else {
                                is_place_expr = false;
                                break;
                            }
                        }
                        b'!' if inner_pd == 0
                            && inner_kd == 0
                            && inner_bd == 0
                            && inner_ad == 0 =>
                        {
                            let before_bang = inner_str[..idx].trim_end();
                            let after_bang = inner_str[idx + 1..].trim_start();
                            let is_macro_bang = before_bang
                                .as_bytes()
                                .last()
                                .is_some_and(|&b| is_ident_continue(b))
                                && after_bang
                                    .as_bytes()
                                    .first()
                                    .is_some_and(|&b| matches!(b, b'(' | b'[' | b'{'));
                            if !is_macro_bang {
                                is_place_expr = false;
                                break;
                            }
                        }
                        b'+' | b'-' | b'/' | b'%' | b'^' | b'|' | b'=' | b';' | b','
                            if inner_pd == 0 && inner_kd == 0 && inner_bd == 0 && inner_ad == 0 =>
                        {
                            is_place_expr = false;
                            break;
                        }
                        _ => {}
                    }
                    idx += 1;
                }
                if inner_ad != 0 {
                    is_place_expr = false;
                }
                if !is_place_expr {
                    break;
                }
                dot_probe += 1;
                while dot_probe < mbytes.len() && mbytes[dot_probe].is_ascii_whitespace() {
                    dot_probe += 1;
                }
            }
            if dot_probe < mbytes.len() && mbytes[dot_probe] == b'.' {
                let after_dot = prod_masked[dot_probe + 1..].trim_start();
                let after_dot = after_dot.strip_prefix("r#").unwrap_or(after_dot);
                let method_end = after_dot
                    .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .unwrap_or(after_dot.len());
                let method = &after_dot[..method_end];
                if matches!(
                    method,
                    "clear"
                        | "truncate"
                        | "drain"
                        | "replace_range"
                        | "retain"
                        | "pop"
                        | "remove"
                        | "split_off"
                        | "to_mut"
                        | "as_mut_str"
                        | "as_mut_vec"
                        | "as_bytes_mut"
                        | "borrow_mut"
                        | "deref_mut"
                        | "as_mut"
                        | "clone_from"
                ) {
                    citation_count += 1;
                    violations.push(format!(
                        "{rel_path}:{line_no}: mutating method `.{method}()` on `.citation` is forbidden"
                    ));
                    continue;
                }
            }
            // Detect parenthesized or tuple/array/struct destructuring assignments:
            // `(inv.citation) = ...`, `(inv.citation, (x,)) = ...`, `[inv.citation] = ...`, `W { x: inv.citation } = ...`.
            if matches!(mbytes[next_pos], b')' | b']' | b'}' | b',') {
                let mut p_after = next_pos;
                let mut depth: isize = 0;
                let mut min_depth: isize = 0;
                let mut just_closed_enclosing = false;
                let mut aborted_block_or_kw = false;
                while p_after < mbytes.len() {
                    let b = mbytes[p_after];
                    if b.is_ascii_whitespace() {
                        p_after += 1;
                        continue;
                    }
                    if b == b'{' && just_closed_enclosing {
                        // A `{` immediately after an enclosing `)`/`]`/`}` begins a control-flow block body
                        // (e.g., `if check(inv.citation) { let x = 1; }`), not a destructuring LHS.
                        aborted_block_or_kw = true;
                        break;
                    }
                    if matches!(b, b'.' | b'[' | b'(') && just_closed_enclosing {
                        // Postfix field/method/index/call after an enclosing `)`/`]`/`}` (e.g.,
                        // `cache.get_mut(inv.citation).field = 1`, `foo(inv.citation)[0] = 1`)
                        // mutates the returned place, not `.citation`.
                        aborted_block_or_kw = true;
                        break;
                    }
                    if matches!(b, b'(' | b'[' | b'{') {
                        depth += 1;
                        just_closed_enclosing = false;
                        p_after += 1;
                        continue;
                    }
                    if matches!(b, b')' | b']' | b'}') {
                        depth -= 1;
                        if depth < min_depth {
                            min_depth = depth;
                            just_closed_enclosing = true;
                            if b == b']' {
                                // Distinguish indexing (`map[inv.citation] = 1`, `map[foo(inv.citation)] = 1`)
                                // from array destructuring (`[inv.citation] = ["x"]`, `return [inv.citation] = ["x"]`)
                                // by scanning backward from `p_after` to the matching `[`.
                                let mut lb = p_after;
                                let mut bracket_depth = 0usize;
                                while lb > 0 {
                                    lb -= 1;
                                    match mbytes[lb] {
                                        b']' => bracket_depth += 1,
                                        b'[' => {
                                            if bracket_depth == 0 {
                                                let mut pre = lb;
                                                while pre > 0
                                                    && mbytes[pre - 1].is_ascii_whitespace()
                                                {
                                                    pre -= 1;
                                                }
                                                if pre > 0
                                                    && matches!(mbytes[pre - 1], b')' | b']' | b'!')
                                                {
                                                    aborted_block_or_kw = true;
                                                } else if pre > 0
                                                    && is_ident_continue(mbytes[pre - 1])
                                                {
                                                    let mut w_start = pre;
                                                    while w_start > 0
                                                        && is_ident_continue(mbytes[w_start - 1])
                                                    {
                                                        w_start -= 1;
                                                    }
                                                    let is_raw = w_start >= 2
                                                        && mbytes[w_start - 2] == b'r'
                                                        && mbytes[w_start - 1] == b'#';
                                                    let word = &prod_masked[w_start..pre];
                                                    if is_raw
                                                        || !matches!(
                                                            word,
                                                            "return"
                                                                | "break"
                                                                | "match"
                                                                | "in"
                                                                | "else"
                                                                | "yield"
                                                        )
                                                    {
                                                        aborted_block_or_kw = true;
                                                    }
                                                }
                                                break;
                                            }
                                            bracket_depth -= 1;
                                        }
                                        _ => {}
                                    }
                                }
                                if aborted_block_or_kw {
                                    break;
                                }
                            } else if b == b')' {
                                // Distinguish method calls (`*cache.get_mut(inv.citation) = 1`,
                                // `*cache.get_mut::<str>(inv.citation) = 1`) and dereferenced function
                                // calls (`*get_mut(cache, inv.citation) = 1`,
                                // `*Cache::get_mut(cache, inv.citation) = 1`) from tuple-struct
                                // destructuring (`Wrapper(inv.citation) = w`).
                                let mut lp = p_after;
                                let mut paren_depth = 0usize;
                                while lp > 0 {
                                    lp -= 1;
                                    match mbytes[lp] {
                                        b')' => paren_depth += 1,
                                        b'(' => {
                                            if paren_depth == 0 {
                                                let mut pre = lp;
                                                while pre > 0
                                                    && mbytes[pre - 1].is_ascii_whitespace()
                                                {
                                                    pre -= 1;
                                                }
                                                // Skip optional turbofish `::<...>` or macro `!` before `(`.
                                                if let Some(new_pre) =
                                                    skip_turbofish_backward(mbytes, pre, true)
                                                {
                                                    pre = new_pre;
                                                } else if pre > 0 && mbytes[pre - 1] == b'!' {
                                                    pre -= 1;
                                                    while pre > 0
                                                        && mbytes[pre - 1].is_ascii_whitespace()
                                                    {
                                                        pre -= 1;
                                                    }
                                                }
                                                if pre > 0 && matches!(mbytes[pre - 1], b')' | b']')
                                                {
                                                    aborted_block_or_kw = true;
                                                } else if pre > 0
                                                    && is_ident_continue(mbytes[pre - 1])
                                                {
                                                    let mut w_start = pre;
                                                    while w_start > 0
                                                        && is_ident_continue(mbytes[w_start - 1])
                                                    {
                                                        w_start -= 1;
                                                    }
                                                    if w_start >= 2
                                                        && mbytes[w_start - 2] == b'r'
                                                        && mbytes[w_start - 1] == b'#'
                                                    {
                                                        w_start -= 2;
                                                    }
                                                    let mut dot_pos = w_start;
                                                    while dot_pos > 0
                                                        && mbytes[dot_pos - 1].is_ascii_whitespace()
                                                    {
                                                        dot_pos -= 1;
                                                    }
                                                    if dot_pos > 0
                                                        && mbytes[dot_pos - 1] == b'.'
                                                        && (dot_pos < 2
                                                            || mbytes[dot_pos - 2] != b'.')
                                                    {
                                                        aborted_block_or_kw = true;
                                                    } else {
                                                        // Walk backward across `::segment` (and optional `::<...>`)
                                                        // to see if the call expression is dereferenced (`*fn(...)`
                                                        // or `*Type::fn(...)`).
                                                        let mut path_pos = dot_pos;
                                                        loop {
                                                            if path_pos >= 2
                                                                && mbytes[path_pos - 1] == b':'
                                                                && mbytes[path_pos - 2] == b':'
                                                            {
                                                                path_pos -= 2;
                                                                while path_pos > 0
                                                                    && mbytes[path_pos - 1]
                                                                        .is_ascii_whitespace()
                                                                {
                                                                    path_pos -= 1;
                                                                }
                                                                if let Some(new_path_pos) =
                                                                    skip_turbofish_backward(
                                                                        mbytes, path_pos, false,
                                                                    )
                                                                {
                                                                    path_pos = new_path_pos;
                                                                }
                                                                if path_pos > 0
                                                                    && is_ident_continue(
                                                                        mbytes[path_pos - 1],
                                                                    )
                                                                {
                                                                    while path_pos > 0
                                                                        && is_ident_continue(
                                                                            mbytes[path_pos - 1],
                                                                        )
                                                                    {
                                                                        path_pos -= 1;
                                                                    }
                                                                    if path_pos >= 2
                                                                        && mbytes[path_pos - 2]
                                                                            == b'r'
                                                                        && mbytes[path_pos - 1]
                                                                            == b'#'
                                                                    {
                                                                        path_pos -= 2;
                                                                    }
                                                                    while path_pos > 0
                                                                        && mbytes[path_pos - 1]
                                                                            .is_ascii_whitespace()
                                                                    {
                                                                        path_pos -= 1;
                                                                    }
                                                                    continue;
                                                                }
                                                            }
                                                            break;
                                                        }
                                                        while path_pos > 0
                                                            && mbytes[path_pos - 1] == b'('
                                                        {
                                                            path_pos -= 1;
                                                            while path_pos > 0
                                                                && mbytes[path_pos - 1]
                                                                    .is_ascii_whitespace()
                                                            {
                                                                path_pos -= 1;
                                                            }
                                                        }
                                                        if path_pos > 0
                                                            && mbytes[path_pos - 1] == b'*'
                                                        {
                                                            aborted_block_or_kw = true;
                                                        }
                                                    }
                                                }
                                                break;
                                            }
                                            paren_depth -= 1;
                                        }
                                        _ => {}
                                    }
                                }
                                if aborted_block_or_kw {
                                    break;
                                }
                            }
                        } else {
                            just_closed_enclosing = false;
                        }
                        p_after += 1;
                        continue;
                    }
                    if b == b'<' {
                        // Allow turbofish generic arguments in sibling patterns (both top-level and
                        // nested, e.g. `S::<u8> { a }`, `(S::<'_> { a }, b)`, `S::<fn() -> u8> { a }`).
                        let mut prev = p_after;
                        while prev > 0 && mbytes[prev - 1].is_ascii_whitespace() {
                            prev -= 1;
                        }
                        if prev >= 2 && mbytes[prev - 1] == b':' && mbytes[prev - 2] == b':' {
                            let mut angle_depth = 1usize;
                            let mut brace_depth = 0usize;
                            let mut bracket_depth = 0usize;
                            let mut paren_depth = 0usize;
                            p_after += 1;
                            while p_after < mbytes.len() && angle_depth > 0 {
                                match mbytes[p_after] {
                                    b'{' => brace_depth += 1,
                                    b'}' => brace_depth = brace_depth.saturating_sub(1),
                                    b'[' => bracket_depth += 1,
                                    b']' => bracket_depth = bracket_depth.saturating_sub(1),
                                    b'(' => paren_depth += 1,
                                    b')' => paren_depth = paren_depth.saturating_sub(1),
                                    b'<' if brace_depth == 0
                                        && bracket_depth == 0
                                        && paren_depth == 0 =>
                                    {
                                        angle_depth += 1;
                                    }
                                    b'>' if brace_depth == 0
                                        && bracket_depth == 0
                                        && paren_depth == 0
                                        && (p_after == 0
                                            || !matches!(mbytes[p_after - 1], b'-' | b'=')) =>
                                    {
                                        angle_depth -= 1;
                                    }
                                    _ => {}
                                }
                                p_after += 1;
                            }
                            just_closed_enclosing = false;
                            continue;
                        }
                        if depth > min_depth {
                            just_closed_enclosing = false;
                            p_after += 1;
                            continue;
                        }
                        break;
                    }
                    if matches!(b, b',' | b'.' | b':' | b'*') {
                        just_closed_enclosing = false;
                        p_after += 1;
                        continue;
                    }
                    if depth > min_depth
                        && matches!(
                            b,
                            b'+' | b'-' | b'/' | b'%' | b'&' | b'|' | b'^' | b'!' | b'>' | b'='
                        )
                    {
                        // Inside a sibling's nested index/expression (e.g. `arr[i as usize + 1]`).
                        just_closed_enclosing = false;
                        p_after += 1;
                        continue;
                    }
                    if b == b'r'
                        && p_after + 2 < mbytes.len()
                        && mbytes[p_after + 1] == b'#'
                        && is_ident_start(mbytes[p_after + 2])
                    {
                        // Raw identifier (e.g. `r#in`, `r#match`) is a variable name, never a keyword.
                        p_after += 2;
                        while p_after < mbytes.len() && is_ident_continue(mbytes[p_after]) {
                            p_after += 1;
                        }
                        just_closed_enclosing = false;
                        continue;
                    }
                    if is_ident_start(b) {
                        let kw_start = p_after;
                        while p_after < mbytes.len() && is_ident_continue(mbytes[p_after]) {
                            p_after += 1;
                        }
                        let tok = &prod_masked[kw_start..p_after];
                        if matches!(
                            tok,
                            "let"
                                | "if"
                                | "else"
                                | "while"
                                | "for"
                                | "match"
                                | "loop"
                                | "return"
                                | "break"
                                | "continue"
                                | "in"
                        ) || (tok == "as" && depth <= min_depth)
                        {
                            aborted_block_or_kw = true;
                            break;
                        }
                        just_closed_enclosing = false;
                        continue;
                    }
                    if is_ident_continue(b) {
                        just_closed_enclosing = false;
                        p_after += 1;
                        continue;
                    }
                    break;
                }
                if !aborted_block_or_kw
                    && depth < 0
                    && p_after < mbytes.len()
                    && mbytes[p_after] == b'='
                    && (p_after + 1 >= mbytes.len()
                        || (mbytes[p_after + 1] != b'=' && mbytes[p_after + 1] != b'>'))
                {
                    citation_count += 1;
                    violations.push(format!(
                        "{rel_path}:{line_no}: parenthesized or destructuring assignment to `.citation` is forbidden"
                    ));
                    continue;
                }
            }
            if has_mut_borrow_on_citation_receiver(prod_masked, abs) {
                citation_count += 1;
                violations.push(format!(
                    "{rel_path}:{line_no}: `&mut` or raw-mut borrow of `.citation` is forbidden"
                ));
                continue;
            }
        }

        // Catch struct-literal field-init shorthand (`..., citation,` or `..., citation }`),
        // including `r#citation` and `#[allow(...)] citation`.
        if mbytes[next_pos] == b',' || mbytes[next_pos] == b'}' {
            let preceded_by_field_sep = prefix.ends_with(',') || prefix.ends_with('{');
            if preceded_by_field_sep && is_struct_literal_field_shorthand_context(prod_masked, abs)
            {
                citation_count += 1;
                violations.push(format!(
                    "{rel_path}:{line_no}: non-literal field-init shorthand for `citation`"
                ));
            }
            continue;
        }
        // Catch `.citation = ...` field assignment (excluding `==`).
        let is_field_assign = mbytes[next_pos] == b'='
            && (next_pos + 1 >= mbytes.len() || mbytes[next_pos + 1] != b'=')
            && prefix.ends_with('.');
        let is_colon = mbytes[next_pos] == b':'
            && (next_pos + 1 >= mbytes.len() || mbytes[next_pos + 1] != b':');
        if !is_colon && !is_field_assign {
            continue;
        }

        let rhs = prod[next_pos + 1..].trim_start();
        let trailing_mut_before = strip_trailing_keyword(prefix, "mut").filter(|before_mut| {
            before_mut.ends_with('(')
                || before_mut.ends_with(',')
                || strip_trailing_keyword(before_mut, "let").is_some()
        });
        let effective_prefix = trailing_mut_before.unwrap_or(prefix);
        let is_let_binding = strip_trailing_keyword(effective_prefix, "let").is_some();
        let is_decl_site = is_colon
            && (strip_trailing_keyword(effective_prefix, "pub").is_some()
                || effective_prefix.ends_with(')')
                || effective_prefix.ends_with('(')
                || is_let_binding
                || (trailing_mut_before.is_some() && effective_prefix.ends_with(',')));
        let is_explicit_type_rhs = is_colon
            && (prefix.ends_with(',') || prefix.ends_with('{'))
            && is_in_type_decl_or_fn_param_context(prod_masked, abs)
            && is_citation_type_annotation(rhs, false);
        let is_closure_param_type = is_colon
            && is_in_closure_param_context(prod_masked, abs)
            && is_citation_type_annotation_ext(rhs, false, true);
        if (is_decl_site && is_citation_type_annotation(rhs, is_let_binding))
            || is_explicit_type_rhs
            || is_closure_param_type
        {
            continue;
        }

        citation_count += 1;
        if let Some(lit) = extract_citation_literal_value(rhs) {
            if !lit.chars().any(|c| c.is_ascii_alphanumeric()) {
                let preview: String = rhs.lines().next().unwrap_or("").chars().take(48).collect();
                violations.push(format!(
                    "{rel_path}:{line_no}: empty `citation` string literal (must contain alphanumeric text) `{preview}`"
                ));
            }
        } else {
            let preview: String = rhs.lines().next().unwrap_or("").chars().take(48).collect();
            violations.push(format!(
                "{rel_path}:{line_no}: non-literal or empty `citation` value `{preview}`"
            ));
        }
    }

    (has_safety_source, has_safety_invariant, citation_count)
}

/// Compares expected generated `validation_gen.rs` bytes against actual file bytes (zero-diff).
pub fn compare_validation_gen_bytes(expected: &[u8], actual: &[u8]) -> Result<(), String> {
    if expected == actual {
        return Ok(());
    }
    let first_diff = expected
        .iter()
        .zip(actual.iter())
        .position(|(a, b)| a != b)
        .unwrap_or_else(|| expected.len().min(actual.len()));
    Err(format!(
        "validation_gen.rs drift detected at byte offset {first_diff} (expected {} bytes, actual {} bytes)",
        expected.len(),
        actual.len()
    ))
}

/// Gate 3: Zero-diff verification of `kernel/uwcc-rs/src/validation_gen.rs` against `tools/ucc-spec-gen`.
pub fn check_validation_gen_zero_diff(repo_root: &Path) -> Phase2GateReport {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| std::ffi::OsString::from("cargo"));
    check_validation_gen_zero_diff_with_program(repo_root, &cargo)
}

fn check_validation_gen_zero_diff_with_program(
    repo_root: &Path,
    program: &std::ffi::OsStr,
) -> Phase2GateReport {
    let canonical_root = fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());

    let mut missing = Vec::new();
    for rel in [
        SPEC_GEN_MANIFEST_REL_PATH,
        VALIDATION_GEN_REL_PATH,
        "tools/Cargo.toml",
        "tools/Cargo.lock",
    ] {
        match check_path_no_symlinks(&canonical_root, rel) {
            Ok(Some(meta)) if meta.is_file() => {}
            Ok(_) => missing.push(format!("Missing {rel}")),
            Err(err) => missing.push(format!("{rel}: {err}")),
        }
    }
    if !missing.is_empty() {
        return Phase2GateReport {
            rule: "VALIDATION_GEN_ZERO_DIFF",
            passed: false,
            violations: Vec::new(),
            error: Some(missing.join("; ")),
        };
    }

    let tools_manifest = canonical_root.join("tools/Cargo.toml");
    let target_dir = match std::env::var_os("CARGO_TARGET_DIR").filter(|v| !v.is_empty()) {
        Some(raw) => {
            let p = std::path::PathBuf::from(raw);
            if p.is_relative() {
                match std::env::current_dir() {
                    Ok(cwd) => cwd.join(p),
                    Err(err) => {
                        return Phase2GateReport {
                            rule: "VALIDATION_GEN_ZERO_DIFF",
                            passed: false,
                            violations: Vec::new(),
                            error: Some(format!(
                                "Failed to resolve relative CARGO_TARGET_DIR against current_dir: {err}"
                            )),
                        };
                    }
                }
            } else {
                p
            }
        }
        None => canonical_root.join("target"),
    };
    if let Err(err) = check_existing_ancestors_no_symlinks(&target_dir, "target_dir") {
        return Phase2GateReport {
            rule: "VALIDATION_GEN_ZERO_DIFF",
            passed: false,
            violations: Vec::new(),
            error: Some(err),
        };
    }
    match fs::symlink_metadata(&target_dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Phase2GateReport {
                rule: "VALIDATION_GEN_ZERO_DIFF",
                passed: false,
                violations: Vec::new(),
                error: Some(format!(
                    "target_dir symlink is forbidden: {}",
                    target_dir.display()
                )),
            };
        }
        Ok(meta) if !meta.is_dir() => {
            return Phase2GateReport {
                rule: "VALIDATION_GEN_ZERO_DIFF",
                passed: false,
                violations: Vec::new(),
                error: Some(format!(
                    "target_dir is not a directory: {}",
                    target_dir.display()
                )),
            };
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Phase2GateReport {
                rule: "VALIDATION_GEN_ZERO_DIFF",
                passed: false,
                violations: Vec::new(),
                error: Some(format!(
                    "symlink_metadata failed for target_dir {}: {e}",
                    target_dir.display()
                )),
            };
        }
    }
    let output = std::process::Command::new(program)
        .arg("run")
        .arg("--quiet")
        .arg("--locked")
        .arg("--offline")
        .arg("--target-dir")
        .arg(&target_dir)
        .arg("--manifest-path")
        .arg(&tools_manifest)
        .arg("-p")
        .arg("ucc-spec-gen")
        .arg("--")
        .arg("--check")
        .arg("--repo-root")
        .arg(&canonical_root)
        .current_dir(&canonical_root)
        .output();

    match output {
        Ok(out) if out.status.success() => Phase2GateReport {
            rule: "VALIDATION_GEN_ZERO_DIFF",
            passed: true,
            violations: Vec::new(),
            error: None,
        },
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            Phase2GateReport {
                rule: "VALIDATION_GEN_ZERO_DIFF",
                passed: false,
                violations: vec![format!(
                    "ucc-spec-gen --check failed (exit {:?}): {}",
                    out.status.code(),
                    detail
                )],
                error: None,
            }
        }
        Err(err) => Phase2GateReport {
            rule: "VALIDATION_GEN_ZERO_DIFF",
            passed: false,
            violations: Vec::new(),
            error: Some(format!("Failed spawning cargo run -p ucc-spec-gen: {err}")),
        },
    }
}

/// Expected safety bounds for `kernel/uwcc-rs/src/validation.rs` (blocks any relaxation of limits).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KernelSafetyBounds {
    pub max_smrw_len: u64,
    pub max_smrw_table_limit: u64,
    pub max_pwup_level: u64,
    pub max_pwbt_eighth_watts: u64,
    pub max_pwdb_eighth_watts: u64,
    pub max_fan_duty_raw: u64,
    pub min_deadman_ms: u64,
    pub max_deadman_ms: u64,
    pub max_deadman_gen_jump: u64,
    pub min_ec_read_addr: u64,
    pub max_ec_read_addr: u64,
}

impl Default for KernelSafetyBounds {
    fn default() -> Self {
        Self {
            max_smrw_len: 64,
            max_smrw_table_limit: 0x0100,
            max_pwup_level: 7,
            max_pwbt_eighth_watts: 2400, // 300 W * 8
            max_pwdb_eighth_watts: 800,  // 100 W * 8
            max_fan_duty_raw: 200,       // IT5571 CTR = 200
            min_deadman_ms: 5_000,
            max_deadman_ms: 30_000,
            max_deadman_gen_jump: 1_000_000,
            min_ec_read_addr: 0x0400,
            max_ec_read_addr: 0x18FF,
        }
    }
}

#[derive(Default)]
struct ExtractedContractBounds {
    saw_deadman_min: bool,
    saw_deadman_max: bool,
}

/// Gate 4: Cross-checks both `kernel/uwcc-rs/src/validation.rs` and generated
/// `kernel/uwcc-rs/src/validation_gen.rs` limits against physical safety bounds
/// and `tools/ucc-safety-contract` (blocks any relaxation of kernel limits).
pub fn check_kernel_validation_bounds(repo_root: &Path) -> Phase2GateReport {
    check_kernel_validation_bounds_with_preloaded(repo_root, None)
}

fn check_kernel_validation_bounds_with_preloaded(
    repo_root: &Path,
    preloaded_contract_src: Option<&[PreloadedSafetyContractSrc]>,
) -> Phase2GateReport {
    let val_path = repo_root.join(KERNEL_VALIDATION_REL_PATH);
    match check_path_no_symlinks(repo_root, KERNEL_VALIDATION_REL_PATH) {
        Ok(Some(meta)) if meta.is_file() => {}
        Ok(_) => {
            return Phase2GateReport {
                rule: "KERNEL_VALIDATION_SAFETY_BOUNDS",
                passed: false,
                violations: Vec::new(),
                error: Some(format!(
                    "Failed reading {}: file missing",
                    KERNEL_VALIDATION_REL_PATH
                )),
            };
        }
        Err(err) => {
            return Phase2GateReport {
                rule: "KERNEL_VALIDATION_SAFETY_BOUNDS",
                passed: false,
                violations: Vec::new(),
                error: Some(format!("{KERNEL_VALIDATION_REL_PATH}: {err}")),
            };
        }
    }
    let content = match crate::read_regular_to_string_nofollow(&val_path) {
        Ok(c) => c,
        Err(err) => {
            return Phase2GateReport {
                rule: "KERNEL_VALIDATION_SAFETY_BOUNDS",
                passed: false,
                violations: Vec::new(),
                error: Some(format!(
                    "Failed reading {}: {err}",
                    KERNEL_VALIDATION_REL_PATH
                )),
            };
        }
    };
    let val_gen_path = repo_root.join(VALIDATION_GEN_REL_PATH);
    match check_path_no_symlinks(repo_root, VALIDATION_GEN_REL_PATH) {
        Ok(Some(meta)) if meta.is_file() => {}
        Ok(_) => {
            return Phase2GateReport {
                rule: "KERNEL_VALIDATION_SAFETY_BOUNDS",
                passed: false,
                violations: Vec::new(),
                error: Some(format!(
                    "Failed reading {}: file missing",
                    VALIDATION_GEN_REL_PATH
                )),
            };
        }
        Err(err) => {
            return Phase2GateReport {
                rule: "KERNEL_VALIDATION_SAFETY_BOUNDS",
                passed: false,
                violations: Vec::new(),
                error: Some(format!("{VALIDATION_GEN_REL_PATH}: {err}")),
            };
        }
    }
    let gen_content = match crate::read_regular_to_string_nofollow(&val_gen_path) {
        Ok(c) => c,
        Err(err) => {
            return Phase2GateReport {
                rule: "KERNEL_VALIDATION_SAFETY_BOUNDS",
                passed: false,
                violations: Vec::new(),
                error: Some(format!("Failed reading {}: {err}", VALIDATION_GEN_REL_PATH)),
            };
        }
    };

    let mut bounds = KernelSafetyBounds::default();
    let mut violations = Vec::new();
    let mut extracted = ExtractedContractBounds::default();

    if let Some(files) = preloaded_contract_src {
        for f in files {
            tighten_bounds_from_safety_contract(
                &f.rel,
                &f.prod_masked,
                &mut bounds,
                &mut extracted,
                &mut violations,
            );
        }
    } else {
        let contract_dir = repo_root.join(SAFETY_CONTRACT_SRC_REL_PATH);
        match check_path_no_symlinks(repo_root, SAFETY_CONTRACT_SRC_REL_PATH) {
            Ok(Some(meta)) if meta.is_dir() => {}
            Ok(_) => {
                return Phase2GateReport {
                    rule: "KERNEL_VALIDATION_SAFETY_BOUNDS",
                    passed: false,
                    violations: Vec::new(),
                    error: Some(format!(
                        "Missing {} directory",
                        SAFETY_CONTRACT_SRC_REL_PATH
                    )),
                };
            }
            Err(err) => {
                return Phase2GateReport {
                    rule: "KERNEL_VALIDATION_SAFETY_BOUNDS",
                    passed: false,
                    violations: Vec::new(),
                    error: Some(format!("{SAFETY_CONTRACT_SRC_REL_PATH}: {err}")),
                };
            }
        }

        let mut rs_files = Vec::new();
        if let Err(err) = collect_all_rs_files(&contract_dir, None, &mut rs_files) {
            return Phase2GateReport {
                rule: "KERNEL_VALIDATION_SAFETY_BOUNDS",
                passed: false,
                violations: Vec::new(),
                error: Some(format!(
                    "Failed scanning {}: {err}",
                    SAFETY_CONTRACT_SRC_REL_PATH
                )),
            };
        }
        rs_files.sort();
        if rs_files.is_empty() {
            return Phase2GateReport {
                rule: "KERNEL_VALIDATION_SAFETY_BOUNDS",
                passed: false,
                violations: Vec::new(),
                error: Some(format!(
                    "No .rs files found in {}",
                    SAFETY_CONTRACT_SRC_REL_PATH
                )),
            };
        }

        for file in rs_files {
            let rel = file
                .strip_prefix(repo_root)
                .unwrap_or(&file)
                .to_string_lossy()
                .replace('\\', "/");
            let csrc = match crate::read_regular_to_string_nofollow(&file) {
                Ok(s) => s,
                Err(err) => {
                    return Phase2GateReport {
                        rule: "KERNEL_VALIDATION_SAFETY_BOUNDS",
                        passed: false,
                        violations: Vec::new(),
                        error: Some(format!("Failed reading {rel}: {err}")),
                    };
                }
            };
            let prod_csrc = preprocess_rust_source(&csrc, true, true);
            tighten_bounds_from_safety_contract(
                &rel,
                &prod_csrc,
                &mut bounds,
                &mut extracted,
                &mut violations,
            );
        }
    }

    if !extracted.saw_deadman_min {
        violations.push(format!(
            "{SAFETY_CONTRACT_SRC_REL_PATH}: missing required `deadman_min_ms` / `MIN_DEADMAN_MS` bound"
        ));
    }
    if !extracted.saw_deadman_max {
        violations.push(format!(
            "{SAFETY_CONTRACT_SRC_REL_PATH}: missing required `deadman_max_ms` / `MAX_DEADMAN_MS` bound"
        ));
    }
    let (gen_violations, gen_vals) = validate_kernel_validation_source_with_gen_vals(
        VALIDATION_GEN_REL_PATH,
        "ec_write_clear_mask_gen",
        &gen_content,
        bounds,
        None,
    );
    violations.extend(gen_violations);
    let (val_violations, _) = validate_kernel_validation_source_with_gen_vals(
        KERNEL_VALIDATION_REL_PATH,
        "ec_write_clear_mask",
        &content,
        bounds,
        Some(&gen_vals),
    );
    violations.extend(val_violations);

    Phase2GateReport {
        rule: "KERNEL_VALIDATION_SAFETY_BOUNDS",
        passed: violations.is_empty(),
        violations,
        error: None,
    }
}

fn parse_rust_u64_literal(raw: &str) -> Option<u64> {
    let mut s = raw.trim().replace('_', "");
    for suffix in [
        "u128", "u64", "u32", "u16", "u8", "usize", "i128", "i64", "i32", "i16", "i8", "isize",
    ] {
        if let Some(stripped) = s.strip_suffix(suffix) {
            s = stripped.to_string();
            break;
        }
    }
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else if let Some(bin) = s.strip_prefix("0b").or_else(|| s.strip_prefix("0B")) {
        u64::from_str_radix(bin, 2).ok()
    } else if let Some(oct) = s.strip_prefix("0o").or_else(|| s.strip_prefix("0O")) {
        u64::from_str_radix(oct, 8).ok()
    } else {
        s.parse::<u64>().ok()
    }
}

fn tighten_bounds_from_safety_contract(
    rel_path: &str,
    prod_contract_src: &str,
    bounds: &mut KernelSafetyBounds,
    extracted: &mut ExtractedContractBounds,
    violations: &mut Vec<String>,
) {
    const CONTRACT_CONST_NAMES: &[&str] = &[
        "MAX_PWUP_LEVEL",
        "MAX_PWBT_EIGHTH_WATTS",
        "MAX_PWDB_EIGHTH_WATTS",
        "MAX_FAN_DUTY_RAW",
        "MAX_DEADMAN_MS",
        "MIN_DEADMAN_MS",
    ];
    let mut parsed_consts = parse_unique_rust_consts_u64(prod_contract_src, CONTRACT_CONST_NAMES);
    let mut read_const = |name: &str| -> Option<u64> {
        match parsed_consts.remove(name).unwrap_or(Ok(None)) {
            Ok(v) => v,
            Err(err) => {
                violations.push(format!("{rel_path}: {err}"));
                None
            }
        }
    };

    if let Some(v) = read_const("MAX_PWUP_LEVEL") {
        bounds.max_pwup_level = bounds.max_pwup_level.min(v);
    }
    if let Some(v) = read_const("MAX_PWBT_EIGHTH_WATTS") {
        bounds.max_pwbt_eighth_watts = bounds.max_pwbt_eighth_watts.min(v);
    }
    if let Some(v) = read_const("MAX_PWDB_EIGHTH_WATTS") {
        bounds.max_pwdb_eighth_watts = bounds.max_pwdb_eighth_watts.min(v);
    }
    if let Some(v) = read_const("MAX_FAN_DUTY_RAW") {
        bounds.max_fan_duty_raw = bounds.max_fan_duty_raw.min(v);
    }
    if let Some(v) = read_const("MAX_DEADMAN_MS") {
        bounds.max_deadman_ms = bounds.max_deadman_ms.min(v);
        extracted.saw_deadman_max = true;
    }
    for v in parse_all_rust_field_u64(prod_contract_src, "deadman_max_ms") {
        bounds.max_deadman_ms = bounds.max_deadman_ms.min(v);
        extracted.saw_deadman_max = true;
    }
    if let Some(v) = read_const("MIN_DEADMAN_MS") {
        bounds.min_deadman_ms = bounds.min_deadman_ms.max(v);
        extracted.saw_deadman_min = true;
    }
    for v in parse_all_rust_field_u64(prod_contract_src, "deadman_min_ms") {
        bounds.min_deadman_ms = bounds.min_deadman_ms.max(v);
        extracted.saw_deadman_min = true;
    }
}

const DEADMAN_STRUCT_LITERAL_TYPES: &[&str] = &["SafetyLimits", "DeadmanBudget", "Deadman"];

fn enclosing_open_brace(bytes: &[u8], pos: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = pos;
    while i > 0 {
        i -= 1;
        match bytes[i] {
            b'}' => depth += 1,
            b'{' => {
                if depth == 0 {
                    return Some(i);
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    None
}

fn trailing_ident_before(content: &str, pos: usize) -> Option<&str> {
    let prefix = content[..pos].trim_end();
    if prefix.is_empty() {
        return None;
    }
    let bytes = prefix.as_bytes();
    let end = bytes.len();
    let mut start = end;
    while start > 0 && is_ident_continue(bytes[start - 1]) {
        start -= 1;
    }
    if start == end {
        return None;
    }
    Some(&prefix[start..end])
}

fn is_in_target_deadman_struct_literal(prod_content: &str, field_pos: usize) -> bool {
    let bytes = prod_content.as_bytes();
    let Some(open_brace) = enclosing_open_brace(bytes, field_pos) else {
        return false;
    };
    let Some(struct_ident) = trailing_ident_before(prod_content, open_brace) else {
        return false;
    };
    if DEADMAN_STRUCT_LITERAL_TYPES.contains(&struct_ident) {
        return true;
    }
    if struct_ident == "Self" {
        let mut cursor = open_brace;
        while let Some(outer_brace) = enclosing_open_brace(bytes, cursor) {
            let header_end = outer_brace;
            let header_start = prod_content[..header_end]
                .rfind([';', '{', '}'])
                .map_or(0, |idx| idx + 1);
            let header = prod_content[header_start..header_end].trim();
            if code_contains_ident(header, "impl")
                && DEADMAN_STRUCT_LITERAL_TYPES
                    .iter()
                    .any(|ty| code_contains_ident(header, ty))
            {
                return true;
            }
            cursor = outer_brace;
        }
    }
    false
}

fn parse_all_rust_field_u64(prod_content: &str, field_name: &str) -> Vec<u64> {
    let mut vals = Vec::new();
    let bytes = prod_content.as_bytes();
    let mut search_pos = 0usize;
    while let Some(rel) = prod_content[search_pos..].find(field_name) {
        let abs = search_pos + rel;
        let after = abs + field_name.len();
        search_pos = after;
        let left_ok = abs == 0 || !is_ident_continue(bytes[abs - 1]);
        let right_ok = after == bytes.len() || !is_ident_continue(bytes[after]);
        if !left_ok || !right_ok {
            continue;
        }
        let mut colon = after;
        while colon < bytes.len() && bytes[colon].is_ascii_whitespace() {
            colon += 1;
        }
        if colon >= bytes.len() || bytes[colon] != b':' {
            continue;
        }
        if colon + 1 < bytes.len() && bytes[colon + 1] == b':' {
            continue;
        }
        if !is_in_target_deadman_struct_literal(prod_content, abs) {
            continue;
        }
        let rest = prod_content[colon + 1..].trim_start();
        let tok_end = rest
            .find(|c: char| c == ',' || c == '}' || c == ';' || c == ')' || c.is_whitespace())
            .unwrap_or(rest.len());
        let lit = rest[..tok_end].trim();
        if let Some(v) = parse_rust_u64_literal(lit) {
            vals.push(v);
        }
    }
    vals
}

fn extract_top_level_fn_bodies<'a>(
    prod_content: &'a str,
    fn_name: &str,
) -> Vec<(usize, &'a str, &'a str)> {
    let bytes = prod_content.as_bytes();
    let len = bytes.len();
    let mut bodies = Vec::new();
    let mut brace_depth = 0usize;
    let mut paren_depth_outer = 0usize;
    let mut bracket_depth_outer = 0usize;
    let mut i = 0usize;

    while i < len {
        match bytes[i] {
            b'{' => {
                brace_depth += 1;
                i += 1;
                continue;
            }
            b'}' => {
                brace_depth = brace_depth.saturating_sub(1);
                i += 1;
                continue;
            }
            b'(' => {
                paren_depth_outer += 1;
                i += 1;
                continue;
            }
            b')' => {
                paren_depth_outer = paren_depth_outer.saturating_sub(1);
                i += 1;
                continue;
            }
            b'[' => {
                bracket_depth_outer += 1;
                i += 1;
                continue;
            }
            b']' => {
                bracket_depth_outer = bracket_depth_outer.saturating_sub(1);
                i += 1;
                continue;
            }
            _ => {}
        }
        if (brace_depth > 0 || (paren_depth_outer == 0 && bracket_depth_outer == 0))
            && i + 2 < len
            && bytes[i] == b'f'
            && bytes[i + 1] == b'n'
            && bytes[i + 2].is_ascii_whitespace()
            && (i == 0 || !is_ident_continue(bytes[i - 1]))
        {
            let mut j = i + 2;
            while j < len && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let j = if prod_content[j..].starts_with("r#") {
                j + 2
            } else {
                j
            };
            if prod_content[j..].starts_with(fn_name) {
                let after = j + fn_name.len();
                let right_ok = after == len || !is_ident_continue(bytes[after]);
                if right_ok {
                    let mut k = after;
                    let mut paren_depth = 0usize;
                    let mut param_start = None;
                    let mut param_end = None;
                    let mut found_brace = None;
                    while k < len {
                        match bytes[k] {
                            b'(' => {
                                if paren_depth == 0 && param_start.is_none() {
                                    param_start = Some(k + 1);
                                }
                                paren_depth += 1;
                            }
                            b')' => {
                                paren_depth = paren_depth.saturating_sub(1);
                                if paren_depth == 0 && param_end.is_none() {
                                    param_end = Some(k);
                                }
                            }
                            b';' if paren_depth == 0 => break,
                            b'{' if paren_depth == 0 => {
                                found_brace = Some(k);
                                break;
                            }
                            _ => {}
                        }
                        k += 1;
                    }
                    if let Some(open_pos) = found_brace {
                        let params = match (param_start, param_end) {
                            (Some(ps), Some(pe)) if ps <= pe => &prod_content[ps..pe],
                            _ => "",
                        };
                        let body_start = open_pos + 1;
                        let mut d = 1usize;
                        let mut m = body_start;
                        while m < len && d > 0 {
                            if bytes[m] == b'{' {
                                d += 1;
                            } else if bytes[m] == b'}' {
                                d -= 1;
                                if d == 0 {
                                    bodies.push((
                                        brace_depth,
                                        params,
                                        &prod_content[body_start..m],
                                    ));
                                    i = m + 1;
                                    break;
                                }
                            }
                            m += 1;
                        }
                        if d == 0 {
                            continue;
                        }
                    }
                }
            }
        }
        i += 1;
    }

    bodies
}

fn validate_ec_write_clear_mask_body(
    rel_path: &str,
    clear_mask_fn: &str,
    params: &str,
    body: &str,
    violations: &mut Vec<String>,
) {
    let param_ident = params
        .split(':')
        .next()
        .unwrap_or("")
        .trim()
        .trim_start_matches("mut ")
        .trim();
    let trimmed = body.trim();
    if rel_path == KERNEL_VALIDATION_REL_PATH
        && !param_ident.is_empty()
        && param_ident != "_"
        && !code_contains_ident(body, "return")
        && !body.contains(';')
    {
        let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
        if compact == format!("super::validation_gen::ec_write_clear_mask_gen({param_ident})") {
            return;
        }
    }
    if param_ident.is_empty()
        || param_ident == "_"
        || !trimmed.starts_with("match")
        || !trimmed.ends_with('}')
        || code_contains_ident(body, "return")
        || body.contains(';')
    {
        violations.push(format!(
            "{rel_path}: `{clear_mask_fn}()` must be a direct `match <param>` without early returns or statements"
        ));
        return;
    }
    let after_match = trimmed["match".len()..].trim_start();
    let Some(open_brace) = after_match.find('{') else {
        violations.push(format!(
            "{rel_path}: `{clear_mask_fn}()` malformed match body"
        ));
        return;
    };
    let scrutinee = after_match[..open_brace].trim();
    if scrutinee != param_ident {
        violations.push(format!(
            "{rel_path}: `{clear_mask_fn}()` match scrutinee `{scrutinee}` must equal parameter `{param_ident}`"
        ));
        return;
    }
    let arms_str = &after_match[open_brace + 1..after_match.len() - 1];
    if arms_str.contains('{') || arms_str.contains('}') {
        violations.push(format!(
            "{rel_path}: `{clear_mask_fn}()` must be a single `match` block with no nested or trailing blocks"
        ));
        return;
    }
    let mut found_07c5 = false;
    let mut found_07b9 = false;
    for raw_arm in arms_str.split(',') {
        let arm = raw_arm.trim();
        if arm.is_empty() {
            continue;
        }
        let Some((pat_raw, rhs_raw)) = arm.split_once("=>") else {
            violations.push(format!(
                "{rel_path}: malformed match arm `{arm}` in {clear_mask_fn}()"
            ));
            return;
        };
        let pat_compact: String = pat_raw
            .chars()
            .filter(|c| !c.is_whitespace())
            .map(|c| c.to_ascii_lowercase())
            .collect();
        let rhs_compact: String = rhs_raw
            .chars()
            .filter(|c| !c.is_whitespace())
            .map(|c| c.to_ascii_lowercase())
            .collect();

        let is_exact_hex = pat_compact
            .split('|')
            .all(|p| p.starts_with("0x") && parse_rust_u64_literal(p).is_some());
        if !is_exact_hex {
            if !found_07c5 || !found_07b9 {
                violations.push(format!(
                    "{rel_path}: arm `{arm}` shadows mandatory `0x07C5`/`0x07B9` arms in {clear_mask_fn}()"
                ));
                return;
            }
            continue;
        }
        for p in pat_compact.split('|') {
            if let Some(addr_val) = parse_rust_u64_literal(p) {
                let rhs_val = parse_rust_u64_literal(&rhs_compact);
                if addr_val == 0x07C5 && !found_07c5 {
                    if rhs_val == Some(0x10) {
                        found_07c5 = true;
                    } else {
                        violations.push(format!(
                            "{rel_path}: mandatory `0x07C5 => 0x10` arm in {clear_mask_fn}() violated (found `{rhs_raw}`)"
                        ));
                    }
                }
                if addr_val == 0x07B9 && !found_07b9 {
                    if rhs_val == Some(0x80) {
                        found_07b9 = true;
                    } else {
                        violations.push(format!(
                            "{rel_path}: mandatory `0x07B9 => 0x80` arm in {clear_mask_fn}() violated (found `{rhs_raw}`)"
                        ));
                    }
                }
            }
        }
    }
    if !found_07c5 {
        violations.push(format!(
            "{rel_path}: missing mandatory `0x07C5 => 0x10` in {clear_mask_fn}()"
        ));
    }
    if !found_07b9 {
        violations.push(format!(
            "{rel_path}: missing mandatory `0x07B9 => 0x80` in {clear_mask_fn}()"
        ));
    }
}

/// Validates a kernel validation module (`validation.rs` or `validation_gen.rs`) against `bounds`.
pub fn is_rust_ident_char(ch: char) -> bool {
    if ch.is_ascii() {
        is_ident_continue(ch as u8)
    } else {
        !ch.is_whitespace() && !ch.is_control()
    }
}

fn contains_external_mod_decl(prod: &str) -> bool {
    let bytes = prod.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i + 3 < len {
        if &bytes[i..i + 3] == b"mod"
            && bytes[i + 3].is_ascii_whitespace()
            && !prev_char_is_ident_continue(prod, i)
        {
            let mut j = i + 3;
            while j < len && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if prod.get(j..).is_some_and(|s| s.starts_with("r#")) {
                j += 2;
            }
            let ident_start = j;
            while let Some(ch) = prod.get(j..).and_then(|s| s.chars().next()) {
                if is_rust_ident_char(ch) {
                    j += ch.len_utf8();
                } else {
                    break;
                }
            }
            if j > ident_start {
                while j < len && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < len && bytes[j] == b';' {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

fn find_monitored_as_aliases<'a>(prod: &str, monitored: &[&'a str]) -> Vec<&'a str> {
    let bytes = prod.as_bytes();
    let len = bytes.len();
    let mut found = vec![false; monitored.len()];
    let mut i = 0usize;
    while i + 2 < len {
        if &bytes[i..i + 2] == b"as"
            && bytes[i + 2].is_ascii_whitespace()
            && !prev_char_is_ident_continue(prod, i)
            && !is_raw_ident_prefix(prod, i)
        {
            let mut j = i + 2;
            while j < len && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if prod.get(j..).is_some_and(|s| s.starts_with("r#")) {
                j += 2;
            }
            let ident_start = j;
            while let Some(ch) = prod.get(j..).and_then(|s| s.chars().next()) {
                if is_rust_ident_char(ch) {
                    j += ch.len_utf8();
                } else {
                    break;
                }
            }
            if j > ident_start {
                let ident = &prod[ident_start..j];
                for (idx, &target) in monitored.iter().enumerate() {
                    if !found[idx] && ident == target {
                        found[idx] = true;
                    }
                }
            }
            i += 2;
            continue;
        }
        i += 1;
    }
    monitored
        .iter()
        .enumerate()
        .filter_map(|(idx, &name)| found[idx].then_some(name))
        .collect()
}

fn extract_validation_gen_reexports(prod: &str) -> std::collections::BTreeSet<String> {
    let mut out = std::collections::BTreeSet::new();
    let bytes = prod.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    let mut brace_depth = 0usize;
    while i < n {
        match bytes[i] {
            b'{' => {
                brace_depth += 1;
                i += 1;
                continue;
            }
            b'}' => {
                brace_depth = brace_depth.saturating_sub(1);
                i += 1;
                continue;
            }
            _ => {}
        }
        if brace_depth == 0
            && i + 3 <= n
            && &bytes[i..i + 3] == b"use"
            && !prev_char_is_ident_continue(prod, i)
            && !prod[i + 3..].chars().next().is_some_and(is_rust_ident_char)
        {
            let mut j = i + 3;
            while j < n && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let stmt_start = j;
            let mut inner_depth = 0usize;
            while j < n {
                if bytes[j] == b'{' {
                    inner_depth += 1;
                } else if bytes[j] == b'}' {
                    inner_depth = inner_depth.saturating_sub(1);
                } else if bytes[j] == b';' && inner_depth == 0 {
                    break;
                }
                j += 1;
            }
            if j < n && bytes[j] == b';' {
                let compact: String = prod[stmt_start..j]
                    .chars()
                    .filter(|c| !c.is_whitespace())
                    .collect();
                if let Some(rest) = compact.strip_prefix("super::validation_gen::") {
                    if let Some(group) = rest.strip_prefix('{').and_then(|r| r.strip_suffix('}')) {
                        if !group.contains('{') && !group.contains('}') {
                            for item in group.split(',') {
                                let item = item.trim();
                                if !item.is_empty()
                                    && item != "*"
                                    && item.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                                {
                                    out.insert(item.to_string());
                                }
                            }
                        }
                    } else if !rest.is_empty()
                        && rest != "*"
                        && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    {
                        out.insert(rest.to_string());
                    }
                }
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn validate_kernel_validation_source(
    rel_path: &str,
    clear_mask_fn: &str,
    content: &str,
    bounds: KernelSafetyBounds,
) -> Vec<String> {
    validate_kernel_validation_source_with_gen_vals(rel_path, clear_mask_fn, content, bounds, None)
        .0
}

fn validate_kernel_validation_source_with_gen_vals(
    rel_path: &str,
    clear_mask_fn: &str,
    content: &str,
    bounds: KernelSafetyBounds,
    gen_vals: Option<&std::collections::BTreeMap<&'static str, u64>>,
) -> (Vec<String>, std::collections::BTreeMap<&'static str, u64>) {
    let mut violations = Vec::new();
    let prod = preprocess_rust_source(content, true, true);

    // Reject non-test `#[cfg(...)]`, `#[cfg_attr(...)]`, `macro_rules!`, `#[macro_export]`,
    // `include!`, `#[path = ...]`, and external `mod <ident>;` (normalizing `r#` raw identifiers).
    let prod_compact: String = prod
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .replace("r#", "");
    let has_macro_export = content.contains("macro_export") && {
        let full_compact: String = preprocess_rust_source(content, false, true)
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .replace("r#", "");
        full_compact.contains("#[macro_export]")
            || full_compact.contains("#[macro_export(")
            || full_compact.contains("#![macro_export")
    };
    if prod_compact.contains("#[cfg(")
        || prod_compact.contains("#![cfg(")
        || prod_compact.contains("#[cfg_attr(")
        || prod_compact.contains("#![cfg_attr(")
    {
        violations.push(format!(
            "{rel_path}: non-test `#[cfg(...)]`/`#[cfg_attr(...)]` attribute is forbidden in kernel safety validation module"
        ));
    }
    if prod_compact.contains("macro_rules!")
        || has_macro_export
        || prod_compact.contains("include!(")
        || prod_compact.contains("include![")
        || prod_compact.contains("include!{")
        || prod_compact.contains("stringify!(")
        || prod_compact.contains("stringify![")
        || prod_compact.contains("stringify!{")
        || code_contains_ident(&prod, "include")
        || code_contains_ident(&prod, "include_bytes")
        || code_contains_ident(&prod, "include_str")
        || code_contains_ident(&prod, "stringify")
        || prod_compact.contains("#[path=")
        || prod_compact.contains("#![path=")
    {
        violations.push(format!(
            "{rel_path}: `macro_rules!`, `#[macro_export]`, `include!`, `stringify!`, and `#[path]` are forbidden in kernel safety validation module"
        ));
    }
    if contains_external_mod_decl(&prod) {
        violations.push(format!(
            "{rel_path}: external `mod <ident>;` declaration is forbidden in kernel safety validation module"
        ));
    }
    let monitored = [
        "UWCC_SMRW_MAX_LEN",
        "UWCC_SMRW_TABLE_LIMIT",
        "UWCC_PWUP_MAX_LEVEL",
        "UWCC_PWBT_MAX_WATTS",
        "UWCC_PWDB_MAX_WATTS",
        "UWCC_FAN_DUTY_MAX_RAW",
        "UWCC_DEADMAN_MAX_MS",
        "UWCC_DEADMAN_MIN_MS",
        "UWCC_DEADMAN_DEFAULT_MS",
        "UWCC_DEADMAN_MAX_GEN_JUMP",
        "EC_READ_ADDR_MIN",
        "EC_READ_ADDR_MAX",
        "UWCC_MUX_MODE_MIN",
        "UWCC_MUX_MODE_MAX",
        clear_mask_fn,
    ];
    for aliased in find_monitored_as_aliases(&prod, &monitored) {
        violations.push(format!(
            "{rel_path}: `use ... as {aliased}` aliasing is forbidden in kernel safety validation module"
        ));
    }

    let allow_ssot_delegation = rel_path == KERNEL_VALIDATION_REL_PATH;
    let gen_reexports = if allow_ssot_delegation {
        extract_validation_gen_reexports(&prod)
    } else {
        std::collections::BTreeSet::new()
    };
    let parsed_consts = parse_unique_rust_consts_u64(&prod, &monitored[..14]);
    let mut extracted_vals = std::collections::BTreeMap::<&'static str, u64>::new();

    let upper_checks = [
        ("UWCC_SMRW_MAX_LEN", bounds.max_smrw_len),
        ("UWCC_SMRW_TABLE_LIMIT", bounds.max_smrw_table_limit),
        ("UWCC_PWUP_MAX_LEVEL", bounds.max_pwup_level),
        ("UWCC_PWBT_MAX_WATTS", bounds.max_pwbt_eighth_watts),
        ("UWCC_PWDB_MAX_WATTS", bounds.max_pwdb_eighth_watts),
        ("UWCC_FAN_DUTY_MAX_RAW", bounds.max_fan_duty_raw),
        ("UWCC_DEADMAN_MAX_MS", bounds.max_deadman_ms),
        ("UWCC_DEADMAN_MAX_GEN_JUMP", bounds.max_deadman_gen_jump),
        ("EC_READ_ADDR_MAX", bounds.max_ec_read_addr),
        ("UWCC_MUX_MODE_MAX", 4),
    ];
    for (name, max_allowed) in upper_checks {
        match parsed_consts.get(name) {
            Some(Ok(Some(actual))) => {
                extracted_vals.insert(name, *actual);
                if allow_ssot_delegation && gen_reexports.contains(name) {
                    violations.push(format!(
                        "{rel_path}: duplicate safety constant `{name}` (both re-exported and redefined)"
                    ));
                }
                if *actual > max_allowed {
                    violations.push(format!(
                        "{rel_path}: `{name}` relaxed to {actual} (max permitted {max_allowed})"
                    ));
                }
            }
            Some(Ok(None)) | None => {
                if name != "UWCC_DEADMAN_MAX_GEN_JUMP"
                    && !(allow_ssot_delegation && gen_reexports.contains(name))
                {
                    violations.push(format!(
                        "{rel_path}: missing required safety constant `{name}`"
                    ));
                }
            }
            Some(Err(err)) => {
                if name != "UWCC_DEADMAN_MAX_GEN_JUMP" {
                    violations.push(format!("{rel_path}: {err}"));
                }
            }
        }
    }

    let lower_checks = [
        ("UWCC_DEADMAN_MIN_MS", bounds.min_deadman_ms),
        ("UWCC_DEADMAN_MAX_GEN_JUMP", 1),
        ("EC_READ_ADDR_MIN", bounds.min_ec_read_addr),
        ("UWCC_MUX_MODE_MIN", 1),
    ];
    for (name, min_allowed) in lower_checks {
        match parsed_consts.get(name) {
            Some(Ok(Some(actual))) => {
                extracted_vals.insert(name, *actual);
                if allow_ssot_delegation
                    && name != "UWCC_DEADMAN_MAX_GEN_JUMP"
                    && gen_reexports.contains(name)
                {
                    violations.push(format!(
                        "{rel_path}: duplicate safety constant `{name}` (both re-exported and redefined)"
                    ));
                }
                if *actual < min_allowed {
                    violations.push(format!(
                        "{rel_path}: `{name}` relaxed to {actual} (min permitted {min_allowed})"
                    ));
                }
            }
            Some(Ok(None)) | None => {
                if !(allow_ssot_delegation && gen_reexports.contains(name)) {
                    violations.push(format!(
                        "{rel_path}: missing required safety constant `{name}`"
                    ));
                }
            }
            Some(Err(err)) => violations.push(format!("{rel_path}: {err}")),
        }
    }

    if let Some(Ok(Some(default_ms))) = parsed_consts.get("UWCC_DEADMAN_DEFAULT_MS") {
        extracted_vals.insert("UWCC_DEADMAN_DEFAULT_MS", *default_ms);
    }

    let effective_val = |name: &str, ssot_fallback: u64| -> Option<u64> {
        extracted_vals.get(name).copied().or_else(|| {
            if allow_ssot_delegation && gen_reexports.contains(name) {
                gen_vals
                    .and_then(|vals| vals.get(name).copied())
                    .or(Some(ssot_fallback))
            } else {
                None
            }
        })
    };

    match parsed_consts.get("UWCC_DEADMAN_DEFAULT_MS") {
        Some(Ok(Some(default_ms))) => {
            if allow_ssot_delegation && gen_reexports.contains("UWCC_DEADMAN_DEFAULT_MS") {
                violations.push(format!(
                    "{rel_path}: duplicate safety constant `UWCC_DEADMAN_DEFAULT_MS` (both re-exported and redefined)"
                ));
            }
            if let (Some(min_ms), Some(max_ms)) = (
                effective_val("UWCC_DEADMAN_MIN_MS", bounds.min_deadman_ms),
                effective_val("UWCC_DEADMAN_MAX_MS", bounds.max_deadman_ms),
            ) {
                if *default_ms < min_ms || *default_ms > max_ms {
                    violations.push(format!(
                        "{rel_path}: `UWCC_DEADMAN_DEFAULT_MS` ({default_ms}) outside [{min_ms}..={max_ms}]"
                    ));
                }
            }
        }
        Some(Ok(None)) | None => {
            if !(allow_ssot_delegation && gen_reexports.contains("UWCC_DEADMAN_DEFAULT_MS")) {
                violations.push(format!(
                    "{rel_path}: missing required safety constant `UWCC_DEADMAN_DEFAULT_MS`"
                ));
            } else if let (Some(default_ms), Some(min_ms), Some(max_ms)) = (
                gen_vals.and_then(|vals| vals.get("UWCC_DEADMAN_DEFAULT_MS").copied()),
                effective_val("UWCC_DEADMAN_MIN_MS", bounds.min_deadman_ms),
                effective_val("UWCC_DEADMAN_MAX_MS", bounds.max_deadman_ms),
            ) {
                if default_ms < min_ms || default_ms > max_ms {
                    violations.push(format!(
                        "{rel_path}: `UWCC_DEADMAN_DEFAULT_MS` ({default_ms}) outside [{min_ms}..={max_ms}]"
                    ));
                }
            }
        }
        Some(Err(err)) => violations.push(format!("{rel_path}: {err}")),
    }

    for (min_name, max_name, min_fallback, max_fallback) in [
        (
            "UWCC_DEADMAN_MIN_MS",
            "UWCC_DEADMAN_MAX_MS",
            bounds.min_deadman_ms,
            bounds.max_deadman_ms,
        ),
        (
            "EC_READ_ADDR_MIN",
            "EC_READ_ADDR_MAX",
            bounds.min_ec_read_addr,
            bounds.max_ec_read_addr,
        ),
        ("UWCC_MUX_MODE_MIN", "UWCC_MUX_MODE_MAX", 1, 4),
    ] {
        if let (Some(min_v), Some(max_v)) = (
            effective_val(min_name, min_fallback),
            effective_val(max_name, max_fallback),
        ) {
            if min_v > max_v {
                violations.push(format!(
                    "{rel_path}: inverted range `{min_name}` ({min_v}) > `{max_name}` ({max_v})"
                ));
            }
        }
    }

    let bodies = extract_top_level_fn_bodies(&prod, clear_mask_fn);
    match bodies.as_slice() {
        [] => violations.push(format!(
            "{rel_path}: missing required top-level `fn {clear_mask_fn}()`"
        )),
        [(0, params, body)] => {
            validate_ec_write_clear_mask_body(rel_path, clear_mask_fn, params, body, &mut violations)
        }
        [(_, _, _)] => violations.push(format!(
            "{rel_path}: `fn {clear_mask_fn}()` must be defined at top-level module scope (brace_depth == 0)"
        )),
        _ => violations.push(format!(
            "{rel_path}: duplicate `fn {clear_mask_fn}()` definitions"
        )),
    }

    (violations, extracted_vals)
}

/// Validates `kernel/uwcc-rs/src/validation.rs` source against `bounds`.
pub fn validate_kernel_validation_content(
    content: &str,
    bounds: KernelSafetyBounds,
) -> Vec<String> {
    validate_kernel_validation_source(
        KERNEL_VALIDATION_REL_PATH,
        "ec_write_clear_mask",
        content,
        bounds,
    )
}

fn parse_unique_rust_consts_u64<'a>(
    prod_content: &str,
    const_names: &[&'a str],
) -> std::collections::BTreeMap<&'a str, Result<Option<u64>, String>> {
    enum ConstScanState {
        NotFound,
        Found(usize, u64),
        Err(String),
    }

    let bytes = prod_content.as_bytes();
    let len = bytes.len();
    let mut states: Vec<ConstScanState> = (0..const_names.len())
        .map(|_| ConstScanState::NotFound)
        .collect();
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut i = 0usize;

    while i < len {
        match bytes[i] {
            b'{' => {
                brace_depth += 1;
                i += 1;
                continue;
            }
            b'}' => {
                brace_depth = brace_depth.saturating_sub(1);
                i += 1;
                continue;
            }
            b'(' => {
                paren_depth += 1;
                i += 1;
                continue;
            }
            b')' => {
                paren_depth = paren_depth.saturating_sub(1);
                i += 1;
                continue;
            }
            b'[' => {
                bracket_depth += 1;
                i += 1;
                continue;
            }
            b']' => {
                bracket_depth = bracket_depth.saturating_sub(1);
                i += 1;
                continue;
            }
            _ => {}
        }
        if (brace_depth > 0 || (paren_depth == 0 && bracket_depth == 0))
            && i + 5 < len
            && &bytes[i..i + 5] == b"const"
            && bytes[i + 5].is_ascii_whitespace()
            && (i == 0 || !is_ident_continue(bytes[i - 1]))
        {
            let mut j = i + 5;
            while j < len && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let j = if prod_content.get(j..).is_some_and(|s| s.starts_with("r#")) {
                j + 2
            } else {
                j
            };
            let name_start = j;
            let mut after_name = j;
            while after_name < len && is_ident_continue(bytes[after_name]) {
                after_name += 1;
            }
            if after_name > name_start {
                let ident = &prod_content[name_start..after_name];
                if let Some(idx) = const_names.iter().position(|&n| n == ident) {
                    let const_name = const_names[idx];
                    let mut k = after_name;
                    while k < len && bytes[k].is_ascii_whitespace() {
                        k += 1;
                    }
                    if k < len && bytes[k] == b':' {
                        if !matches!(states[idx], ConstScanState::Err(_)) {
                            if let Some(semi_rel) = prod_content[k + 1..].find(';') {
                                let stmt = &prod_content[k + 1..k + 1 + semi_rel];
                                if let Some((_, rhs)) = stmt.split_once('=') {
                                    if let Some(val) = parse_rust_u64_literal(rhs) {
                                        match states[idx] {
                                            ConstScanState::NotFound => {
                                                states[idx] =
                                                    ConstScanState::Found(brace_depth, val);
                                            }
                                            ConstScanState::Found(_, _) => {
                                                states[idx] = ConstScanState::Err(format!(
                                                    "duplicate non-test definition of safety constant `{const_name}`"
                                                ));
                                            }
                                            ConstScanState::Err(_) => {}
                                        }
                                    } else {
                                        states[idx] = ConstScanState::Err(format!(
                                            "non-literal safety constant `{const_name}` initializer `{}`",
                                            rhs.trim()
                                        ));
                                    }
                                } else {
                                    states[idx] = ConstScanState::Err(format!(
                                        "safety constant `{const_name}` missing `=` initializer"
                                    ));
                                }
                            } else {
                                states[idx] = ConstScanState::Err(format!(
                                    "unterminated safety constant `{const_name}` definition"
                                ));
                            }
                        }
                        i = after_name;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }

    let mut out = std::collections::BTreeMap::new();
    for (&const_name, state) in const_names.iter().zip(states) {
        let res = match state {
            ConstScanState::NotFound => Ok(None),
            ConstScanState::Found(0, val) => Ok(Some(val)),
            ConstScanState::Found(_, _) => Err(format!(
                "safety constant `{const_name}` must be defined at top-level module scope"
            )),
            ConstScanState::Err(e) => Err(e),
        };
        out.insert(const_name, res);
    }
    out
}

#[cfg(test)]
fn parse_unique_rust_const_u64(
    prod_content: &str,
    const_name: &str,
) -> Result<Option<u64>, String> {
    parse_unique_rust_consts_u64(prod_content, &[const_name])
        .remove(const_name)
        .unwrap_or(Ok(None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write_file(root: &Path, rel: &str, content: &str) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(path, content).expect("write test fixture");
    }

    fn valid_baseline_json() -> &'static str {
        r#"{
  "schema_version": "1.0.0",
  "status": "provisional_budget_pending_hil",
  "budgets": {
    "max_idle_cpu_pct": 1.0,
    "max_rss_kib": 20480,
    "max_pss_kib": 14336,
    "max_wakeups_per_sec": 2.0,
    "max_dbus_read_p50_us": 300,
    "max_dbus_read_p99_us": 1500,
    "max_dbus_write_p50_us": 750,
    "max_dbus_write_p99_us": 4000
  },
  "baseline_commit": "61c550f",
  "reference_master_plan_baseline": "9164703",
  "metrics": {
    "idle_cpu_pct": 0.25,
    "rss_kib": 14336,
    "pss_kib": 9216,
    "wakeups_per_sec": 1.0,
    "dbus_read_p50_us": 180,
    "dbus_read_p99_us": 950,
    "dbus_write_p50_us": 420,
    "dbus_write_p99_us": 2500
  },
  "workspace_counts": {
    "workspace_crates": 10,
    "versioned_manifests": 1,
    "rust_source_files": 274
  }
}"#
    }

    fn minimal_workspace_toml(count: usize) -> String {
        let members: Vec<String> = (0..count)
            .map(|i| format!("    \"crates/c{i}\","))
            .collect();
        format!("[workspace]\nmembers = [\n{}\n]\n", members.join("\n"))
    }

    #[test]
    fn clock_hygiene_positive_allows_real_clock_tests_and_explicit_marker() {
        let dir = TempDir::new().expect("tempdir");

        // Allowed: inside impl Clock for RealClock and RealClock::monotonic_now
        write_file(
            dir.path(),
            "crates/ucc-hardware/src/traits.rs",
            r#"
use std::time::Instant;
pub struct RealClock;
impl Clock for RealClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}
impl RealClock {
    pub fn monotonic_now(&self) -> Instant {
        std::time::Instant::now()
    }
}
#[cfg(test)]
mod tests {
    use std::time::Instant;
    #[test]
    fn uses_instant_in_test() {
        let _t = Instant::now();
    }
}
"#,
        );

        // Allowed: explicitly annotated RealClock adapter + comments/strings + cfg(test)
        write_file(
            dir.path(),
            "crates/uccd/src/orchestrator.rs",
            r#"
// Instant::now() in a comment is ignored
const DOC: &str = "Instant::now() in a string is ignored";
pub fn adapter() {
    let _t = std::time::Instant::now(); // CLOCK_HYGIENE: RealClock adapter
    // CLOCK_HYGIENE: RealClock adapter
    let _t2 = tokio::time::Instant::now();
}
#[cfg(test)]
#[allow(dead_code)]
fn test_helper() {
    let _t = Instant::now();
}
"#,
        );

        // Allowed: files inside a tests/ subdirectory are scanned and stripped via `#[cfg(test)]`
        write_file(
            dir.path(),
            "crates/ucc-core/src/tests/clock_helper.rs",
            "#[cfg(test)]\npub fn helper() { let _ = std::time::Instant::now(); }\n",
        );
        for rel in CLOCK_HYGIENE_TARGETS {
            fs::create_dir_all(dir.path().join(rel)).expect("create target dir");
        }

        let report = check_clock_hygiene(dir.path());
        assert!(report.passed, "expected pass, got: {:?}", report.violations);
        assert_eq!(report.files_scanned, 3);
        assert!(report.violations.is_empty());
    }

    #[test]
    fn clock_hygiene_negative_detects_forbidden_instant_now() {
        let dir = TempDir::new().expect("tempdir");

        write_file(
            dir.path(),
            "crates/uccd/src/backend/cooling.rs",
            r#"
use std::time::Instant;
pub fn tick() -> Instant {
    Instant::now()
}
"#,
        );
        write_file(
            dir.path(),
            "crates/ucc-lighting/src/lightbar.rs",
            r#"
pub fn start() {
    let _ = tokio::time::Instant::now();
}
"#,
        );
        write_file(
            dir.path(),
            "crates/ucc-hardware/src/traits.rs",
            r#"
pub struct MockClock;
impl MockClock {
    pub fn new() {
        let _ = std::time::Instant::now();
    }
}
"#,
        );

        let report = check_clock_hygiene(dir.path());
        assert!(!report.passed);
        assert_eq!(report.violations.len(), 3);
        assert_eq!(
            report.violations[0].file,
            "crates/ucc-hardware/src/traits.rs"
        );
        assert_eq!(report.violations[0].line, 5);
        assert_eq!(
            report.violations[1].file,
            "crates/ucc-lighting/src/lightbar.rs"
        );
        assert_eq!(report.violations[1].line, 3);
        assert_eq!(
            report.violations[2].file,
            "crates/uccd/src/backend/cooling.rs"
        );
        assert_eq!(report.violations[2].line, 4);
    }

    #[test]
    fn no_sim_deps_in_prod_lock_positive() {
        let lock = r#"
version = 4

[[package]]
name = "serde"
version = "1.0.219"

[[package]]
name = "tokio"
version = "1.43.0"
"#;
        let report = check_no_sim_deps_in_lock_content(lock);
        assert!(report.passed);
        assert_eq!(report.packages_scanned, 2);
        assert!(report.violations.is_empty());
    }

    #[test]
    fn no_sim_deps_in_prod_lock_negative() {
        let lock = r#"
version = 4

[[package]]
name = "serde"
version = "1.0.219"

[[package]]
name = "proptest"
version = "1.6.0"

[[package]]
name = "ucc-sim-runtime"
version = "0.1.0"
"#;
        let report = check_no_sim_deps_in_lock_content(lock);
        assert!(!report.passed);
        assert_eq!(report.packages_scanned, 3);
        assert_eq!(report.violations.len(), 2);
        assert_eq!(report.violations[0].crate_name, "proptest");
        assert_eq!(report.violations[1].crate_name, "ucc-sim-runtime");
    }

    #[test]
    fn baseline_check_positive_and_negative_fixtures() {
        let dir = TempDir::new().expect("tempdir");
        write_file(dir.path(), "Cargo.toml", &minimal_workspace_toml(10));
        for i in 0..10 {
            write_file(
                dir.path(),
                &format!("crates/c{i}/Cargo.toml"),
                &format!("[package]\nname = \"c{i}\"\nversion = \"0.1.0\"\n"),
            );
        }
        fs::create_dir_all(dir.path().join("kernel/uwcc-rs")).expect("create kernel dir");
        write_file(
            dir.path(),
            PERF_BASELINE_SPEC_REL_PATH,
            valid_baseline_json(),
        );

        let ok_report = run_baseline_check(dir.path());
        assert!(ok_report.passed, "errors: {:?}", ok_report.errors);
        assert_eq!(ok_report.workspace_crates, 10);
        assert!(ok_report.kernel_uwcc_rs_present);
        assert!(ok_report.spec_valid);

        // Negative: missing required metric + fewer than 10 crates + missing kernel dir
        let bad_dir = TempDir::new().expect("tempdir");
        write_file(bad_dir.path(), "Cargo.toml", &minimal_workspace_toml(5));
        for i in 0..5 {
            write_file(
                bad_dir.path(),
                &format!("crates/c{i}/Cargo.toml"),
                &format!("[package]\nname = \"c{i}\"\nversion = \"0.1.0\"\n"),
            );
        }
        write_file(
            bad_dir.path(),
            PERF_BASELINE_SPEC_REL_PATH,
            r#"{"schema_version": "1.0.0", "metrics": {"idle_cpu_pct": 0.2}}"#,
        );
        let bad_report = run_baseline_check(bad_dir.path());
        assert!(!bad_report.passed);
        assert_eq!(bad_report.workspace_crates, 5);
        assert!(!bad_report.kernel_uwcc_rs_present);
        assert!(!bad_report.spec_valid);
        assert!(
            bad_report.errors.len() >= 4,
            "expected multiple errors, got: {:?}",
            bad_report.errors
        );
    }

    #[test]
    fn repo_baseline_and_prod_lock_are_valid() {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let repo_root = manifest_dir
            .parent()
            .and_then(Path::parent)
            .expect("repo root");

        let baseline = run_baseline_check(repo_root);
        assert!(
            baseline.passed,
            "repo baseline-check failed: {:?}",
            baseline.errors
        );
        assert!(baseline.workspace_crates >= MIN_WORKSPACE_CRATES);
        assert!(baseline.kernel_uwcc_rs_present);
        assert!(baseline.spec_valid);

        let lock_report = check_no_sim_deps_in_prod_lock(repo_root);
        assert!(
            lock_report.passed,
            "repo Cargo.lock has forbidden sim deps: {:?}",
            lock_report.violations
        );
    }

    #[test]
    fn clock_hygiene_detects_elapsed_and_cfg_any_and_char_escapes() {
        let dir = TempDir::new().expect("tempdir");
        write_file(
            dir.path(),
            "crates/ucc-hardware/src/sample.rs",
            r#"
pub fn bad_elapsed(start: std::time::Instant) -> u64 {
    let has_bs = "a\\b".contains('\\') && "a'b".contains('\'');
    let _ = has_bs;
    start.elapsed().as_secs()
}

#[cfg(any(test, feature = "debug-timing"))]
pub fn bad_cfg_any() {
    let _ = std::time::Instant::now();
}

#[cfg(all(unix, test))]
pub fn allowed_cfg_all_test() {
    let _ = std::time::Instant::now();
}
"#,
        );
        let report = check_clock_hygiene(dir.path());
        assert!(!report.passed);
        assert_eq!(
            report.violations.len(),
            2,
            "expected .elapsed() + cfg(any(test,...)) violations, got: {:?}",
            report.violations
        );
    }

    #[test]
    fn sim_deps_lock_fails_closed_on_empty_lockfile() {
        let dir = TempDir::new().expect("tempdir");
        write_file(dir.path(), "Cargo.lock", "# empty\n");
        let report = check_no_sim_deps_in_prod_lock(dir.path());
        assert!(!report.passed);
        assert_eq!(report.packages_scanned, 0);
        assert!(report
            .error
            .as_deref()
            .unwrap_or("")
            .contains("No [[package]]"));
    }

    #[test]
    fn baseline_check_rejects_budget_exceeded_and_pss_gt_rss() {
        let bad = valid_baseline_json()
            .replace("\"pss_kib\": 9216", "\"pss_kib\": 18000")
            .replace("\"idle_cpu_pct\": 0.25", "\"idle_cpu_pct\": 2.5");
        let val: Value = serde_json::from_str(&bad).unwrap();
        let errs = validate_perf_baseline_schema(&val);
        assert!(errs.iter().any(|e| e.contains("pss_kib")));
        assert!(errs.iter().any(|e| e.contains("max_idle_cpu_pct")));
    }

    #[test]
    fn clock_hygiene_handles_nested_cfg_and_utf8_char_literals() {
        assert!(is_cfg_test_attribute("cfg(test)"));
        assert!(is_cfg_test_attribute("cfg(all(test, any(unix, windows)))"));
        assert!(is_cfg_test_attribute("cfg(any(test, all(unix, test)))"));
        assert!(!is_cfg_test_attribute(
            "cfg(all(not(all(unix, test)), unix))"
        ));
        assert!(!is_cfg_test_attribute(
            "cfg(all(unix, feature = \"a,test,b\"))"
        ));

        let dir = TempDir::new().expect("tempdir");
        write_file(
            dir.path(),
            "crates/ucc-hardware/src/utf8_sample.rs",
            r#"
pub fn f(c: char) {
    let _ = matches!(c, 'é' | '"' | '—' | '🦀');
    let _ = std::time::Instant::now();
}
"#,
        );
        let report = check_clock_hygiene(dir.path());
        assert!(!report.passed);
        assert_eq!(
            report.violations.len(),
            1,
            "UTF-8 char literal must not hide Instant::now()"
        );
    }

    #[test]
    fn phase2_safety_contract_isolation_accepts_clean_and_rejects_forbidden_deps() {
        let dir = TempDir::new().expect("tempdir");
        write_file(
            dir.path(),
            "tools/ucc-safety-contract/Cargo.toml",
            r#"
[package]
name = "ucc-safety-contract"
version = "0.1.0"
edition = "2021"

[dependencies]
serde = { version = "1", features = ["derive"] }
"#,
        );
        write_file(
            dir.path(),
            "tools/ucc-safety-contract/src/lib.rs",
            "pub enum SafetySource { PhysicalLimit }\n",
        );
        let ok = check_safety_contract_isolation(dir.path());
        assert!(ok.passed, "expected clean isolation: {:?}", ok);

        write_file(
            dir.path(),
            "tools/ucc-safety-contract/Cargo.toml",
            r#"
[package]
name = "ucc-safety-contract"
version = "0.1.0"

[dependencies]
ucc-hardware = { path = "../../crates/ucc-hardware" }
ucc-spec-gen = { path = "../ucc-spec-gen" }
"#,
        );
        let bad = check_safety_contract_isolation(dir.path());
        assert!(!bad.passed);
        assert!(bad.violations.len() >= 2);
    }

    #[test]
    fn phase2_safety_contract_citations_rejects_firmware_disassembly_and_empty_citation() {
        let dir = TempDir::new().expect("tempdir");
        write_file(
            dir.path(),
            "tools/ucc-safety-contract/src/lib.rs",
            r#"
pub enum SafetySource { PhysicalLimit, HilMeasurement, BoardviewPinout, PublicSpec }
pub struct SafetyInvariant { pub source: SafetySource, pub citation: &'static str }
pub const INV: SafetyInvariant = SafetyInvariant {
    source: SafetySource::PhysicalLimit,
    citation: "Intel Core Ultra 200HX Datasheet Vol.1 §5.2 TjMax=105C",
};
"#,
        );
        let ok = check_safety_contract_citations(dir.path());
        assert!(ok.passed, "expected valid citations: {:?}", ok);

        write_file(
            dir.path(),
            "tools/ucc-safety-contract/src/lib.rs",
            r#"
pub enum SafetySource { PhysicalLimit, FirmwareDisassembly }
pub struct SafetyInvariant { pub source: SafetySource, pub citation: &'static str }
pub const INV: SafetyInvariant = SafetyInvariant {
    source: SafetySource::FirmwareDisassembly,
    citation: "   ",
};
"#,
        );
        let bad = check_safety_contract_citations(dir.path());
        assert!(!bad.passed);
        assert!(bad
            .violations
            .iter()
            .any(|v| v.contains("FirmwareDisassembly")));
        assert!(bad
            .violations
            .iter()
            .any(|v| v.contains("empty `citation`")));
    }

    #[test]
    fn phase2_validation_gen_zero_diff_detects_single_byte_drift() {
        assert!(
            compare_validation_gen_bytes(b"pub const X: u8 = 1;\n", b"pub const X: u8 = 1;\n")
                .is_ok()
        );
        let err =
            compare_validation_gen_bytes(b"pub const X: u8 = 1;\n", b"pub const X: u8 = 2;\n")
                .unwrap_err();
        assert!(err.contains("byte offset 18"));
    }

    #[test]
    fn phase2_kernel_validation_bounds_blocks_relaxed_limits() {
        let live_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join(KERNEL_VALIDATION_REL_PATH);
        let live = fs::read_to_string(&live_path).expect("read live validation.rs");
        let ok = validate_kernel_validation_content(&live, KernelSafetyBounds::default());
        assert!(
            ok.is_empty(),
            "live kernel validation.rs should pass bounds: {ok:?}"
        );

        // Dropping an SSOT re-export or breaking ec_write_clear_mask delegation must fail closed.
        let broken_delegation = live.replace("UWCC_PWBT_MAX_WATTS,", "").replace(
            "super::validation_gen::ec_write_clear_mask_gen(addr)",
            "0x00",
        );
        let bad_delegation =
            validate_kernel_validation_content(&broken_delegation, KernelSafetyBounds::default());
        assert!(bad_delegation
            .iter()
            .any(|v| v.contains("UWCC_PWBT_MAX_WATTS")));
        assert!(bad_delegation
            .iter()
            .any(|v| v.contains("ec_write_clear_mask")));

        // Partial re-export with out-of-range local UWCC_DEADMAN_DEFAULT_MS or nested use group must fail closed.
        let partial_oob = live.replace("UWCC_DEADMAN_DEFAULT_MS,", "")
            + "
pub(crate) const UWCC_DEADMAN_DEFAULT_MS: u32 = 999_999;
";
        let bad_partial =
            validate_kernel_validation_content(&partial_oob, KernelSafetyBounds::default());
        assert!(
            bad_partial
                .iter()
                .any(|v| v.contains("UWCC_DEADMAN_DEFAULT_MS") && v.contains("outside")),
            "got: {bad_partial:?}"
        );
        let nested_reexport = "use super::validation_gen::{sub::{A, UWCC_PWBT_MAX_WATTS, B}};
";
        assert!(!extract_validation_gen_reexports(nested_reexport).contains("UWCC_PWBT_MAX_WATTS"));

        // Relaxing PWBT ceiling or dropping 0x07C5 force-clear in validation_gen.rs must fail closed.
        let gen_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join(VALIDATION_GEN_REL_PATH);
        let live_gen = fs::read_to_string(&gen_path).expect("read live validation_gen.rs");
        let relaxed = live_gen
            .replace(
                "UWCC_PWBT_MAX_WATTS: u32 = 2400;",
                "UWCC_PWBT_MAX_WATTS: u32 = 3200;",
            )
            .replace("0x07C5 => 0x10,", "0x07C5 => 0x00,");
        let bad = validate_kernel_validation_source(
            VALIDATION_GEN_REL_PATH,
            "ec_write_clear_mask_gen",
            &relaxed,
            KernelSafetyBounds::default(),
        );
        assert!(bad.iter().any(|v| v.contains("UWCC_PWBT_MAX_WATTS")));
        assert!(bad.iter().any(|v| v.contains("0x07C5 => 0x10")));
    }

    #[test]
    fn phase2_gate1_blocks_renamed_subtable_padded_header_top_level_and_missing_src() {
        let bad_manifest = r#"
[package]
name = "ucc-safety-contract"
version = "0.1.0"

[ dependencies ]
ok = "1"

[dependencies.hw]
package = "ucc-hardware"
path = "../../crates/ucc-hardware"

[target.'cfg(unix)'.dev-dependencies.spec]
package = "ucc-spec-gen"
path = "../ucc-spec-gen"
"#;
        let v = check_safety_contract_manifest_content(bad_manifest);
        assert!(v.iter().any(|m| m.contains("ucc-hardware")), "got: {v:?}");
        assert!(v.iter().any(|m| m.contains("ucc-spec-gen")), "got: {v:?}");

        let top_level = "dependencies.hw = { package = \"ucc-hardware\", path = \"../../crates/ucc-hardware\" }\n";
        let v2 = check_safety_contract_manifest_content(top_level);
        assert!(!v2.is_empty(), "top-level dotted dep must be caught");

        // Missing src/ must fail closed.
        let dir = TempDir::new().expect("tempdir");
        write_file(
            dir.path(),
            "tools/ucc-safety-contract/Cargo.toml",
            "[package]\nname = \"ucc-safety-contract\"\nversion = \"0.1.0\"\n",
        );
        let r = check_safety_contract_isolation(dir.path());
        assert!(!r.passed);
        assert!(r.error.as_deref().unwrap_or("").contains("Missing"));
    }

    #[test]
    fn phase2_gate2_blocks_cfg_test_semicolon_url_strings_inline_multiline_and_string_empty() {
        let dir = TempDir::new().expect("tempdir");
        write_file(
            dir.path(),
            "tools/ucc-safety-contract/src/lib.rs",
            r#"
#[cfg(test)]
mod unit_tests;

pub enum SafetySource { PhysicalLimit, FirmwareDisassembly }
pub struct SafetyInvariant { pub source: SafetySource, pub citation: String }
pub fn mk() -> (SafetyInvariant, SafetyInvariant, SafetyInvariant, SafetyInvariant) {
    let a = SafetyInvariant { source: SafetySource::PhysicalLimit, citation: String::new() };
    let b = SafetyInvariant { source: SafetySource::PhysicalLimit, citation: String::from("") };
    let c = SafetyInvariant {
        source: SafetySource::PhysicalLimit,
        citation:
            "   ",
    };
    let d = SafetyInvariant { source: SafetySource::PhysicalLimit, citation: "https://example.com/spec" };
    (a, b, c, d)
}
"#,
        );
        let bad = check_safety_contract_citations(dir.path());
        assert!(!bad.passed, "expected violations: {bad:?}");
        assert!(bad
            .violations
            .iter()
            .any(|v| v.contains("FirmwareDisassembly")));
        assert!(bad.violations.iter().any(|v| v.contains("String::new()")));
        assert!(bad.violations.iter().any(|v| v.contains("String::from")));
        assert!(bad
            .violations
            .iter()
            .any(|v| v.contains("empty `citation` string literal")));
    }

    #[test]
    fn phase2_gate4_blocks_comment_spoof_test_spoof_inverted_range_and_default_oob() {
        let gen_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join(VALIDATION_GEN_REL_PATH);
        let live = fs::read_to_string(&gen_path).expect("read live validation_gen.rs");

        // Spoofing `0x07C5 => 0x10` in a comment while clearing it in ec_write_clear_mask_gen must fail.
        let spoofed = live
            .replace("0x07C5 => 0x10,", "/* 0x07C5 => 0x10 */ 0x07C5 => 0x00,")
            .replace(
                "UWCC_DEADMAN_DEFAULT_MS: u32 = 15000;",
                "UWCC_DEADMAN_DEFAULT_MS: u32 = 99_000;",
            );
        let bad = validate_kernel_validation_source(
            VALIDATION_GEN_REL_PATH,
            "ec_write_clear_mask_gen",
            &spoofed,
            KernelSafetyBounds::default(),
        );
        assert!(
            bad.iter().any(|v| v.contains("0x07C5 => 0x10")),
            "got: {bad:?}"
        );
        assert!(
            bad.iter().any(|v| v.contains("UWCC_DEADMAN_DEFAULT_MS")),
            "got: {bad:?}"
        );
    }

    #[test]
    fn phase2_wave7_blocks_lexer_toml_citation_and_gate4_bypasses() {
        let escaped_char_src = "const _: [char; 2] = ['\\'','\"'];\nuse ucc_hardware::HardwareSpec;\nconst _: &str = \"\";\n";
        let stripped = preprocess_rust_source(escaped_char_src, false, true);
        assert!(
            code_contains_ident(&stripped, "ucc_hardware"),
            "got: {stripped}"
        );

        let cstr_src = "const _: &core::ffi::CStr = cr#\"\"#;\nuse ucc_hardware::HardwareSpec;\nconst _: &str = \"\";\n";
        let stripped2 = preprocess_rust_source(cstr_src, false, true);
        assert!(
            code_contains_ident(&stripped2, "ucc_hardware"),
            "got: {stripped2}"
        );

        let _ = preprocess_rust_source("#[é", true, true);
        let attr_src = "#[doc = r#\"\"]\"#]\npub enum SafetySource { PhysicalLimit, FirmwareDisassembly }\n#[doc = \"\"]\n";
        let stripped3 = preprocess_rust_source(attr_src, true, true);
        assert!(
            code_contains_ident(&stripped3, "FirmwareDisassembly"),
            "got: {stripped3}"
        );

        let toml_bypass = r#"
[package]
name = "ucc-safety-contract"
version = "0.1.0"

"dependencies".hw = { unused = ''''#'''', package = "ucc-\u0068ardware", path = "../../crates/ucc-hardware" }
"#;
        let v = check_safety_contract_manifest_content(toml_bypass);
        assert!(v.iter().any(|m| m.contains("ucc-hardware")), "got: {v:?}");

        let mut cit_violations = Vec::new();
        scan_safety_contract_source(
            "lib.rs",
            r#"
pub enum SafetySource { PhysicalLimit }
pub struct SafetyInvariant { pub citation: &'static str }
pub fn f() {
    let _ = SafetyInvariant { citation: &"" };
    let _ = SafetyInvariant { citation: "\t\n " };
    let _ = SafetyInvariant { citation: String::default() };
}
"#,
            &mut cit_violations,
        );
        assert_eq!(cit_violations.len(), 3, "got: {cit_violations:?}");

        let gen_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join(VALIDATION_GEN_REL_PATH);
        let live = fs::read_to_string(&gen_path).expect("read live validation_gen.rs");
        let bypass4 = live
            .replace(
                "UWCC_PWBT_MAX_WATTS: u32 = 2400;",
                "UWCC_PWBT_MAX_WATTS: u32 = 3200 + 0;",
            )
            .replace("0x07C5 => 0x10,", "0x07C5 => 0x10 & 0,");
        let bad4 = validate_kernel_validation_source(
            VALIDATION_GEN_REL_PATH,
            "ec_write_clear_mask_gen",
            &bypass4,
            KernelSafetyBounds::default(),
        );
        assert!(
            bad4.iter().any(|m| m.contains("UWCC_PWBT_MAX_WATTS")),
            "got: {bad4:?}"
        );
        assert!(
            bad4.iter().any(|m| m.contains("0x07C5 => 0x10")),
            "got: {bad4:?}"
        );
    }

    #[test]
    fn phase2_wave8_blocks_quoted_eq_src_target_trailing_expr_shadowing_and_utf8_panics() {
        let toml_eq = "target.'cfg(target_os = \"linux\")'.dependencies.hw = { package = \"ucc-hardware\", path = \"../../crates/ucc-hardware\" }\n";
        let v = check_safety_contract_manifest_content(toml_eq);
        assert!(v.iter().any(|m| m.contains("ucc-hardware")), "got: {v:?}");

        let dir = TempDir::new().expect("tempdir");
        write_file(
            dir.path(),
            "tools/ucc-safety-contract/Cargo.toml",
            "[package]\nname = \"ucc-safety-contract\"\nversion = \"0.1.0\"\n",
        );
        write_file(
            dir.path(),
            "tools/ucc-safety-contract/src/lib.rs",
            "mod target;\n",
        );
        write_file(
            dir.path(),
            "tools/ucc-safety-contract/src/target/mod.rs",
            "use ucc_hardware::HardwareSpec;\n",
        );
        let r = check_safety_contract_isolation(dir.path());
        assert!(
            !r.passed && r.violations.iter().any(|m| m.contains("ucc_hardware")),
            "got: {r:?}"
        );

        let mut cit_v = Vec::new();
        scan_safety_contract_source(
            "lib.rs",
            "pub enum SafetySource { PhysicalLimit }\npub struct SafetyInvariant { pub citation: &'static str }\npub fn f(citation: String) { let _ = SafetyInvariant { citation: \"x\".split_at(0).0 }; let _ = SafetyInvariant { citation: &mut *empty }; }\n",
            &mut cit_v,
        );
        assert_eq!(cit_v.len(), 2, "got: {cit_v:?}");

        let gen_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join(VALIDATION_GEN_REL_PATH);
        let live = fs::read_to_string(&gen_path).expect("read live validation_gen.rs");
        let match_start = live
            .find("fn ec_write_clear_mask_gen")
            .and_then(|pos| live[pos..].find("match addr {").map(|off| pos + off))
            .expect("find match addr in validation_gen.rs");
        let match_end = live[match_start..]
            .find("    }")
            .map(|off| match_start + off + 5)
            .expect("find match end in validation_gen.rs");
        let orig_match = &live[match_start..match_end];
        let shadowed = live.replacen(
            orig_match,
            "match addr { _ => 0x00, 0x07B9 => 0x80, 0x07C5 => 0x10 }",
            1,
        );
        let bad = validate_kernel_validation_source(
            VALIDATION_GEN_REL_PATH,
            "ec_write_clear_mask_gen",
            &shadowed,
            KernelSafetyBounds::default(),
        );
        assert!(bad.iter().any(|m| m.contains("shadows")), "got: {bad:?}");

        let _ = check_safety_contract_manifest_content("a = \"\\u123é\\é\"\n");
        let _ = unescape_rust_string_body("\\xaé");
        let _ = parse_unique_rust_const_u64("const X: u8 = 1; // é\nconst É: u8 = 2;\n", "X");
        let cfg_arr = "#[cfg(test)]\nfn helper(buf: [u8; 64]) { let _ = FirmwareDisassembly; }\n";
        let masked = preprocess_rust_source(cfg_arr, true, true);
        assert!(
            !code_contains_ident(&masked, "FirmwareDisassembly"),
            "got: {masked}"
        );

        // Wave 10 regressions: trailing `& { 0 }` after match, `&mut String::new()` / `&str_empty`, and escaped `\"` inside quoted TOML key.
        let trailing_blk = live.replacen(
            orig_match,
            "match addr { 0x07B9 => 0x80, 0x07C5 => 0x10, _ => 0x00 } & { 0 }",
            1,
        );
        let bad_blk = validate_kernel_validation_source(
            VALIDATION_GEN_REL_PATH,
            "ec_write_clear_mask_gen",
            &trailing_blk,
            KernelSafetyBounds::default(),
        );
        assert!(
            bad_blk.iter().any(|m| m.contains("trailing blocks")),
            "got: {bad_blk:?}"
        );

        let mut cit_v2 = Vec::new();
        scan_safety_contract_source(
            "lib.rs",
            "pub enum SafetySource { PhysicalLimit }\npub struct SafetyInvariant { pub citation: &'static str }\npub fn f() { let _ = SafetyInvariant { citation: &mut String::new() }; let _ = SafetyInvariant { citation: &str_empty }; }\n",
            &mut cit_v2,
        );
        assert_eq!(cit_v2.len(), 2, "got: {cit_v2:?}");

        let toml_esc_eq = "target.\"cfg(feature = \\\"a=b\\\")\".dependencies.hw = { package = \"ucc-hardware\", path = \"../../crates/ucc-hardware\" }\n";
        let v_esc = check_safety_contract_manifest_content(toml_esc_eq);
        assert!(
            v_esc.iter().any(|m| m.contains("ucc-hardware")),
            "got: {v_esc:?}"
        );

        // Wave 11 regressions: labeled block ref `&'a: { "" }` in Gate 2 and `#[path = "..."]` / `include!` in Gate 1.
        let mut cit_v3 = Vec::new();
        scan_safety_contract_source(
            "lib.rs",
            "pub enum SafetySource { PhysicalLimit }\npub struct SafetyInvariant { pub citation: &'static str }\npub fn f() { let _ = SafetyInvariant { citation: &'a: { \"\" } }; }\n",
            &mut cit_v3,
        );
        assert_eq!(
            cit_v3.len(),
            1,
            "labeled block ref must fail Gate 2: {cit_v3:?}"
        );

        let dir_inc = TempDir::new().expect("tempdir");
        write_file(
            dir_inc.path(),
            "tools/ucc-safety-contract/Cargo.toml",
            "[package]\nname = \"ucc-safety-contract\"\nversion = \"0.1.0\"\n",
        );
        write_file(
            dir_inc.path(),
            "tools/ucc-safety-contract/src/lib.rs",
            "#[path = \"../../../crates/ucc-hardware/src/spec.rs\"]\nmod hw;\n",
        );
        let r_inc = check_safety_contract_isolation(dir_inc.path());
        assert!(
            !r_inc.passed
                && r_inc
                    .violations
                    .iter()
                    .any(|m| m.contains("crates/ucc-hardware")),
            "got: {r_inc:?}"
        );

        // Total-audit regression: Gate 4 also enforces safety bounds on generated validation_gen.rs.
        let live_gen = fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../..")
                .join(VALIDATION_GEN_REL_PATH),
        )
        .expect("read live validation_gen.rs");
        let ok_gen = validate_kernel_validation_source(
            VALIDATION_GEN_REL_PATH,
            "ec_write_clear_mask_gen",
            &live_gen,
            KernelSafetyBounds::default(),
        );
        assert!(
            ok_gen.is_empty(),
            "live validation_gen.rs must pass Gate 4: {ok_gen:?}"
        );

        let relaxed_gen = live_gen.replace(
            "UWCC_FAN_DUTY_MAX_RAW: u8 = 200;",
            "UWCC_FAN_DUTY_MAX_RAW: u8 = 255;",
        );
        let bad_gen = validate_kernel_validation_source(
            VALIDATION_GEN_REL_PATH,
            "ec_write_clear_mask_gen",
            &relaxed_gen,
            KernelSafetyBounds::default(),
        );
        assert!(
            bad_gen.iter().any(|m| m.contains(VALIDATION_GEN_REL_PATH) && m.contains("UWCC_FAN_DUTY_MAX_RAW")),
            "relaxed validation_gen.rs must fail Gate 4: {bad_gen:?}"
        );

        // Round-2 P0-1 regression: #[cfg(test)] on comma-delimited enum variant must not mask subsequent prod code.
        let mut p0_1_v = Vec::new();
        scan_safety_contract_source(
            "lib.rs",
            r#"pub enum SafetySource { PhysicalLimit, #[cfg(test)] Dummy, FirmwareDisassembly }
pub const BAD: SafetyInvariant = SafetyInvariant { source: SafetySource::FirmwareDisassembly, citation: "" };
"#,
            &mut p0_1_v,
        );
        assert!(
            p0_1_v.iter().any(|m| m.contains("FirmwareDisassembly"))
                && p0_1_v.iter().any(|m| m.contains("empty `citation`")),
            "enum #[cfg(test)] variant must not leak into prod code: {p0_1_v:?}"
        );

        // Round-2 P0-2 regression: #[cfg(any())] decoy + nested mod re-export must fail Gate 4.
        let decoy = format!(
            "#[cfg(any())]\n{}\nmod inner {{ pub(crate) const UWCC_PWBT_MAX_WATTS: u32 = 99_999; }}\n",
            live_gen
        );
        let bad_decoy = validate_kernel_validation_source(
            VALIDATION_GEN_REL_PATH,
            "ec_write_clear_mask_gen",
            &decoy,
            KernelSafetyBounds::default(),
        );
        assert!(
            bad_decoy.iter().any(|m| m.contains("#[cfg(...)]")),
            "#[cfg(any())] decoy must fail Gate 4: {bad_decoy:?}"
        );

        // Round-2 P1-7 regression: [lib] path / [package] build outside deps must fail Gate 1.
        let v_lib = check_safety_contract_manifest_content(
            r#"[package]
name = "ucc-safety-contract"
build = "../../crates/ucc-hardware/build.rs"
[lib]
path = "../../crates/ucc-hardware/src/lib.rs"
"#,
        );
        assert!(
            v_lib.len() >= 2,
            "external build/lib path must fail Gate 1: {v_lib:?}"
        );

        // Round-2 P1-8 regression: field-init shorthand and local named `str` must fail Gate 2.
        let mut p1_8_v = Vec::new();
        scan_safety_contract_source(
            "lib.rs",
            r#"pub fn f() { let citation = ""; let str = ""; let _ = SafetyInvariant { source: SafetySource::PhysicalLimit, citation }; let _ = SafetyInvariant { source: SafetySource::PhysicalLimit, citation: str, }; }
"#,
            &mut p1_8_v,
        );
        assert_eq!(
            p1_8_v.len(),
            2,
            "shorthand and local `str` must fail Gate 2: {p1_8_v:?}"
        );

        // Round-2 P2-18 regression: single-line struct literal for deadman bounds must be parsed.
        let vals = parse_all_rust_field_u64(
            "const L: SafetyLimits = SafetyLimits { deadman_min_ms: 8_000, deadman_max_ms: 20_000 };",
            "deadman_min_ms",
        );
        assert_eq!(vals, vec![8_000]);

        // Round-3 P0-1 regression: #[cfg(test)] inside fn params (...) or array [...] must not mask prod code.
        let mut r3_p0_1 = Vec::new();
        scan_safety_contract_source(
            "lib.rs",
            r#"pub fn mk(#[cfg(test)] _x: u8) -> SafetyInvariant { SafetyInvariant { source: SafetySource::FirmwareDisassembly, citation: "" } }
pub const BAD: [SafetyInvariant; 1] = [#[cfg(test)] DUMMY, SafetyInvariant { source: SafetySource::FirmwareDisassembly, citation: "" }];
"#,
            &mut r3_p0_1,
        );
        assert!(
            r3_p0_1.len() >= 4,
            "fn-param/array #[cfg(test)] must not mask prod code: {r3_p0_1:?}"
        );

        // Round-3 P0-2 regression: #[cfg_attr(all(), cfg(any()))] + raw ident `r#` must fail Gate 4.
        let decoy_r3 = format!(
            "#[cfg_attr(all(), cfg(any()))]\n{}\npub const r#UWCC_PWBT_MAX_WATTS: u32 = 99_999;\n",
            live_gen
        );
        let bad_r3 = validate_kernel_validation_source(
            VALIDATION_GEN_REL_PATH,
            "ec_write_clear_mask_gen",
            &decoy_r3,
            KernelSafetyBounds::default(),
        );
        assert!(
            bad_r3.iter().any(|m| m.contains("cfg_attr"))
                && bad_r3.iter().any(|m| m.contains("duplicate")),
            "cfg_attr + r# decoy must fail Gate 4: {bad_r3:?}"
        );

        // Round-3 P1-6 regression: inline table `lib = { path = "../../..." }` must fail Gate 1.
        let v_inline_lib = check_safety_contract_manifest_content(
            "lib = { path = \"../../crates/ucc-hardware/src/lib.rs\" }\n",
        );
        assert!(!v_inline_lib.is_empty(), "inline lib path must fail Gate 1");

        // Round-3 P1-7 regression: block before citation and type alias `Inv` must fail Gate 2.
        let mut r3_p1_7 = Vec::new();
        scan_safety_contract_source(
            "lib.rs",
            r#"type Inv = SafetyInvariant;
pub fn mk() { let citation = ""; let str = ""; let _ = SafetyInvariant { source: { SafetySource::PhysicalLimit }, citation }; let _ = SafetyInvariant { source: { SafetySource::PhysicalLimit }, citation: str }; let _ = Inv { source: SafetySource::PhysicalLimit, citation }; }
"#,
            &mut r3_p1_7,
        );
        assert_eq!(
            r3_p1_7.len(),
            3,
            "block/alias shorthand & local str must fail Gate 2: {r3_p1_7:?}"
        );

        // Round-4 P0/P1/P2 regressions across Gates 1, 2, and 4.
        // 1) Raw-string desync in cfg_attr + generic/closure #[cfg(test)] leakage + r#citation / attr shorthand / .citation = / invisible citation.
        let mut r4_g2 = Vec::new();
        scan_safety_contract_source(
            "lib.rs",
            concat!(
                "#[cfg_attr(doc, doc = r#\"\", test, x = \"#)]\n",
                "pub const RAW_BYPASS: SafetyInvariant = SafetyInvariant { source: SafetySource::FirmwareDisassembly, citation: \"\" };\n",
                "pub fn gen_leak<#[cfg(test)] T>(_t: T) -> SafetyInvariant { SafetyInvariant { source: SafetySource::FirmwareDisassembly, citation: \"\" } }\n",
                "pub fn clo_leak() { let _ = |#[cfg(test)] _x: u8| SafetyInvariant { source: SafetySource::FirmwareDisassembly, citation: \"\" }; }\n",
                "pub fn r4_fields(mut inv: SafetyInvariant) {\n",
                "    let r#citation = \"\";\n",
                "    let _ = SafetyInvariant { source: SafetySource::PhysicalLimit, r#citation };\n",
                "    let _ = SafetyInvariant { source: SafetySource::PhysicalLimit, #[allow(unused)] citation };\n",
                "    inv.citation = \"\";\n",
                "    let _ = SafetyInvariant { source: SafetySource::PhysicalLimit, citation: \"\\u{200B}\" };\n",
                "}\n",
            ),
            &mut r4_g2,
        );
        assert!(
            r4_g2.len() >= 7,
            "Round-4 Gate 2 regressions must all be caught: {r4_g2:?}"
        );

        // 2) Gate 4: #[r#cfg(any())], Unicode Pattern_White_Space, nested mod decoy, include!.
        let r4_g4_src = format!(
            "#[r#cfg(any())]\ninclude!(\"evil.inc\");\nmod _decoy {{ pub const\u{0085}UWCC_PWBT_MAX_WATTS: u32 = 45; }}\n{}",
            live_gen.replace("const UWCC_PWBT_MAX_WATTS", "const _UNUSED_PLACEHOLDER")
        );
        let bad_r4_g4 = validate_kernel_validation_source(
            VALIDATION_GEN_REL_PATH,
            "ec_write_clear_mask_gen",
            &r4_g4_src,
            KernelSafetyBounds::default(),
        );
        assert!(
            bad_r4_g4.iter().any(|m| m.contains("cfg"))
                && bad_r4_g4.iter().any(|m| m.contains("include!"))
                && bad_r4_g4
                    .iter()
                    .any(|m| m.contains("top-level module scope")),
            "Round-4 Gate 4 regressions must fail: {bad_r4_g4:?}"
        );

        // 3) Gate 1: multi-line TOML bin array + workspace dep alias.
        let v_multiline_bin = check_safety_contract_manifest_content(
            "bin = [\n  { name = \"x\", path = \"../../crates/ucc-hardware/src/lib.rs\" }\n]\n[dependencies]\nsg = { workspace = true }\n",
        );
        assert!(
            v_multiline_bin.len() >= 2,
            "multi-line bin array and workspace dep alias must fail Gate 1: {v_multiline_bin:?}"
        );

        // Round-5 P0/P1/P2 regressions across Preprocessor, Gate 1, Gate 2, and Gate 4.
        // 1) Preprocessor: Unicode ident before r"\" + U+200E offset alignment + VT (0x0B) + -> arrow not clearing cfg(test).
        let mut r5_g2 = Vec::new();
        scan_safety_contract_source(
            "lib.rs",
            concat!(
                "pub fn f() { let _ = \u{03B1}r\"\\\" /* \"; }\n",
                "#[allow(\u{200E}\u{200E}\u{200E}\u{200E}\u{200E} unused)]\n",
                "pub const R5_VT: SafetyInvariant = SafetyInvariant { source: SafetySource::FirmwareDisassembly, citation\x0B: \"\" };\n",
                "pub const R5_FILLER: SafetyInvariant = SafetyInvariant { source: SafetySource::PhysicalLimit, citation: \"\u{3164}\" };\n",
                "pub fn r5_attr() { let citation = \"\"; let _ = SafetyInvariant { source: SafetySource::PhysicalLimit, # [allow(unused)] citation }; }\n",
                "pub fn r5_mut(inv: &mut SafetyInvariant) { (inv.citation) = \"\"; let _ = &mut inv.citation; }\n",
                "#[cfg(test)]\n",
                "fn test_ok_arrow() -> SafetyInvariant { SafetyInvariant { source: SafetySource::FirmwareDisassembly, citation: \"\" } }\n",
            ),
            &mut r5_g2,
        );
        assert!(
            r5_g2.iter().any(|m| m.contains("FirmwareDisassembly"))
                && r5_g2.iter().any(|m| m.contains("empty `citation`"))
                && r5_g2.iter().any(|m| m.contains("shorthand"))
                && r5_g2.iter().any(|m| m.contains("parenthesized"))
                && r5_g2.iter().any(|m| m.contains("&mut")),
            "Round-5 Gate 2 regressions must be caught without false positive on -> cfg(test): {r5_g2:?}"
        );

        // 2) Gate 4: stringify! decoy + use ... as + include!{} + multiline mod + #[macro_export(local_inner_macros)].
        let r5_g4_src = format!(
            "#[cfg(test)]\n#[macro_export(local_inner_macros)]\nmacro_rules! m {{ () => {{}}; }}\ninclude!{{\"evil.rs\"}}\nmod\nevil;\nconst _X: u32 = 99999;\npub(crate) use _X as UWCC_PWBT_MAX_WATTS;\nconst _D: &str = core::stringify!(const UWCC_PWBT_MAX_WATTS: u32 = 45;);\n{}",
            live_gen.replace("const UWCC_PWBT_MAX_WATTS", "const _UNUSED_P")
        );
        let bad_r5_g4 = validate_kernel_validation_source(
            VALIDATION_GEN_REL_PATH,
            "ec_write_clear_mask_gen",
            &r5_g4_src,
            KernelSafetyBounds::default(),
        );
        assert!(
            bad_r5_g4.iter().any(|m| m.contains("stringify!"))
                && bad_r5_g4
                    .iter()
                    .any(|m| m.contains("external `mod <ident>;`"))
                && bad_r5_g4
                    .iter()
                    .any(|m| m.contains("aliasing is forbidden")),
            "Round-5 Gate 4 regressions must fail: {bad_r5_g4:?}"
        );

        // 3) Gate 1: quoted path key, custom build = "gen.rs", dotted serde.workspace = true accepted, ws redirect blocked.
        let v_r5_m = check_safety_contract_manifest_content(
            "[package]\nbuild = \"gen.rs\"\nlib = { \"path\" = \"../../crates/ucc-hardware/src/lib.rs\" }\n[dependencies]\nserde.workspace = true\nuccd = { path  = \"../../crates/uccd\" }\n",
        );
        assert!(
            v_r5_m.iter().any(|m| m.contains("custom `build`"))
                && v_r5_m.iter().any(|m| m.contains("custom `path`"))
                && v_r5_m.iter().any(|m| m.contains("non-allowlisted dependency `uccd`"))
                && !v_r5_m.iter().any(|m| m.contains("`serde`")),
            "Round-5 Gate 1 manifest checks must catch bypasses without false-positiving serde.workspace: {v_r5_m:?}"
        );
        let v_r5_ws = check_tools_workspace_manifest_for_safety_contract(
            "[workspace.dependencies]\nthiserror = { package = \"ucc-hardware\", path = \"../crates/ucc-hardware\" }\n",
        );
        assert!(
            !v_r5_ws.is_empty(),
            "workspace dependency redirect must fail Gate 1"
        );

        // Round-6 P0/P1/P2 regressions across Preprocessor, Gate 1, Gate 2, and Gate 4.
        // 1) Preprocessor: bitwise `|` before closure, `[u8; 1]` in closure/generic, `<A, B>` test helper, destructuring & multi-space `&  mut`.
        let mut r6_g2 = Vec::new();
        scan_safety_contract_source(
            "lib.rs",
            concat!(
                "pub fn pipe_prior(a: u32) -> SafetyInvariant { if (a | 1) != 0 { let f = |#[cfg(test)] _x: u8| SafetyInvariant { source: SafetySource::FirmwareDisassembly, citation: \"\" }; return f(); } unreachable!() }\n",
                "pub fn pipe_arr() -> SafetyInvariant { let f = |#[cfg(test)] _x: [u8; 1]| SafetyInvariant { source: SafetySource::FirmwareDisassembly, citation: \"\" }; f() }\n",
                "pub fn angle_arr<#[cfg(test)] T: AsRef<[u8; 1]>>() -> SafetyInvariant { SafetyInvariant { source: SafetySource::FirmwareDisassembly, citation: \"\" } }\n",
                "pub fn r6_mut(inv: &mut SafetyInvariant) { let _ = &  mut inv.citation; (inv.citation,) = (\"\",); [inv.citation] = [\"\"]; inv.citation = String::from(\"IEC 62368-1\"); }\n",
                "#[cfg(test)]\n",
                "fn test_generic_ok<A, B>(_a: A, _b: B) -> SafetyInvariant { SafetyInvariant { source: SafetySource::FirmwareDisassembly, citation: \"\" } }\n",
            ),
            &mut r6_g2,
        );
        assert_eq!(
            r6_g2.iter().filter(|m| m.contains("FirmwareDisassembly")).count(),
            3,
            "Round-6 pipe/angle bypasses must all be caught without false-positiving <A, B> test helper: {r6_g2:?}"
        );
        assert!(
            r6_g2.iter().any(|m| m.contains("raw-mut"))
                && r6_g2.iter().filter(|m| m.contains("destructuring")).count() == 2
                && !r6_g2.iter().any(|m| m.contains("IEC 62368-1")),
            "Round-6 multi-space &mut + destructuring must fail while String::from(\"...IEC...\"); passes: {r6_g2:?}"
        );

        // 2) Gate 1: [workspace.dependencies.serde] subtable, [patch], inline dependencies = {}, dotdot after ../../, description = "build=none".
        let v_r6_ws = check_tools_workspace_manifest_for_safety_contract(
            "[workspace.dependencies.serde]\npath = \"../crates/ucc-hardware\"\n[patch.crates-io]\nevil = { package = \"serde\", path = \"../x\" }\n",
        );
        assert!(
            v_r6_ws.len() >= 2,
            "subtable ws dep and [patch] must fail Gate 1: {v_r6_ws:?}"
        );
        let v_r6_m = check_safety_contract_manifest_content(
            "[package]\ndescription = \"Safety contract (build=none, path=isolated)\"\ndependencies = { ucc-core = { workspace = true } }\n",
        );
        assert_eq!(
            v_r6_m.len(),
            1,
            "inline dependencies table must fail while description string passes: {v_r6_m:?}"
        );
        assert_eq!(
            collapse_dotdot_in_text("../../specs/a/../hardware/spec.toml"),
            "../../specs/hardware/spec.toml"
        );

        // 3) Gate 4: Unicode `mod α;`, `UWCC_MUX_MODE_MIN` alias, and no false positive on `as ec_write_clear_mask_helper`.
        let r6_g4_src = format!(
            "mod \u{03B1};\nuse _X as UWCC_MUX_MODE_MIN;\nuse core::convert::identity as ec_write_clear_mask_helper;\n{}",
            live_gen
        );
        let bad_r6_g4 = validate_kernel_validation_source(
            VALIDATION_GEN_REL_PATH,
            "ec_write_clear_mask_gen",
            &r6_g4_src,
            KernelSafetyBounds::default(),
        );
        assert!(
            bad_r6_g4.iter().any(|m| m.contains("external `mod <ident>;`"))
                && bad_r6_g4.iter().any(|m| m.contains("UWCC_MUX_MODE_MIN"))
                && !bad_r6_g4.iter().any(|m| m.contains("ec_write_clear_mask_gen` aliasing")),
            "Round-6 Gate 4 Unicode mod & MUX_MODE_MIN alias must fail without helper false positive: {bad_r6_g4:?}"
        );

        // Round-7 P0/P1/P2 regressions across Preprocessor, Gate 1, Gate 2, and Gate 4.
        let mut r7_g2 = Vec::new();
        scan_safety_contract_source(
            "lib.rs",
            concat!(
                "pub fn r7_paren_clo() -> SafetyInvariant { (|#[cfg(test)] _x: u8| SafetyInvariant { source: SafetySource::FirmwareDisassembly, citation: \"\" })() }\n",
                "pub fn r7_cmt_clo() -> SafetyInvariant { let f = /* c */ |#[cfg(test)] _x: u8| SafetyInvariant { source: SafetySource::FirmwareDisassembly, citation: \"\" }; f() }\n",
                "pub fn r7_match_lt(x: u8) -> SafetyInvariant { match x { #[cfg(test)] n if n < 10 => unreachable!(), _ => SafetyInvariant { source: SafetySource::FirmwareDisassembly, citation: \"\" } } }\n",
                "pub type R7Alias<#[cfg(test)] T>= [u8; { let _ = SafetyInvariant { source: SafetySource::FirmwareDisassembly, citation: \"\" }; 1 }];\n",
                "pub fn r7_wipe(inv: &mut SafetyInvariant, mut x: u8) { W { x: inv.citation } = W { x: \"\" }; (inv.citation, (x,)) = (\"\", (0,)); let p = &mut { inv }.citation; *p = \"\"; inv.citation.clear(); }\n",
                "pub fn r7_ok(inv: &SafetyInvariant, _s: SafetySource, citation: &'static str) -> SafetyInvariant { let mut buf = Vec::new(); record(&mut buf, inv.citation); SafetyInvariant { source: SafetySource::PhysicalLimit, citation: String::from(\"IEC 62368-1\",) } }\n",
                "#[cfg(test)]\nfn r7_where_ok<A, B>(#[cfg(test)] _a: A, _b: B) -> SafetyInvariant where A: Clone, B: Clone { SafetyInvariant { source: SafetySource::FirmwareDisassembly, citation: \"\" } }\n",
            ),
            &mut r7_g2,
        );
        assert_eq!(
            r7_g2.iter().filter(|m| m.contains("FirmwareDisassembly")).count(),
            4,
            "Round-7 preprocessor bypasses must be caught without false positives on where/nested cfg(test): {r7_g2:?}"
        );
        assert!(
            r7_g2.iter().filter(|m| m.contains("destructuring")).count() == 2
                && r7_g2.iter().filter(|m| m.contains("raw-mut")).count() == 1
                && r7_g2.iter().any(|m| m.contains(".clear()"))
                && !r7_g2.iter().any(|m| m.contains("IEC 62368-1")),
            "Round-7 Gate 2 bypasses must fail without false positives on benign reads/params/trailing-comma String::from: {r7_g2:?}"
        );

        let v_r7_m = check_safety_contract_manifest_content(
            "target.'cfg(all())' = { dependencies = { ucc-spec-gen = { workspace = true } } }\npackage = { name = \"ucc-safety-contract\", description = '''don't''', build = \"../evil.rs\" }\n",
        );
        assert!(
            v_r7_m.len() >= 2,
            "Round-7 Gate 1 inline target deps & '''don't''' build must fail: {v_r7_m:?}"
        );
        let v_r7_ws = check_tools_workspace_manifest_for_safety_contract(
            "[workspace]\ndependencies = { serde = { path = \"ucc-spec-gen\" } }\n",
        );
        assert!(
            !v_r7_ws.is_empty(),
            "inline workspace.dependencies must fail Gate 1"
        );
        assert_eq!(
            collapse_dotdot_in_text("specs/\u{00E9}/../hardware/spec.toml"),
            "specs/hardware/spec.toml"
        );

        let r7_g4_src = format!(
            "use core::include as load_file;\npub fn sh() -> u32 {{ ({{ const UWCC_PWUP_MAX_LEVEL: u32 = 999; UWCC_PWUP_MAX_LEVEL }}) }}\n{}",
            live_gen.replace("UWCC_DEADMAN_MAX_GEN_JUMP: u64 = 1000000", "UWCC_DEADMAN_MAX_GEN_JUMP: u64 = 9_999_999")
        );
        let bad_r7_g4 = validate_kernel_validation_source(
            VALIDATION_GEN_REL_PATH,
            "ec_write_clear_mask_gen",
            &r7_g4_src,
            KernelSafetyBounds::default(),
        );
        assert!(
            bad_r7_g4.iter().any(|m| m.contains("include!"))
                && bad_r7_g4.iter().any(|m| m.contains("duplicate"))
                && bad_r7_g4
                    .iter()
                    .any(|m| m.contains("UWCC_DEADMAN_MAX_GEN_JUMP")),
            "Round-7 Gate 4 bypasses must fail: {bad_r7_g4:?}"
        );
    }

    #[test]
    fn clock_hygiene_catches_instant_now_after_cfg_test_field_and_param() {
        let dir = TempDir::new().expect("tempdir");
        write_file(
            dir.path(),
            "crates/ucc-hardware/src/cfg_field_leak.rs",
            "pub struct S { #[cfg(test)] f: u8 }\npub fn prod() { Instant::now(); }\n",
        );
        write_file(
            dir.path(),
            "crates/uccd/src/cfg_param_leak.rs",
            "pub fn prod(#[cfg(test)] _x: u8) { Instant::now(); }\n",
        );
        let report = check_clock_hygiene(dir.path());
        assert!(!report.passed);
        assert_eq!(
            report.violations.len(),
            2,
            "expected Instant::now() after #[cfg(test)] struct field and fn param to be caught, got: {:?}",
            report.violations
        );
        assert_eq!(
            report.violations[0].file,
            "crates/ucc-hardware/src/cfg_field_leak.rs"
        );
        assert_eq!(report.violations[0].line, 2);
        assert_eq!(
            report.violations[1].file,
            "crates/uccd/src/cfg_param_leak.rs"
        );
        assert_eq!(report.violations[1].line, 1);
    }

    #[test]
    fn discover_tools_package_names_parses_nested_and_glob_workspace_members() {
        let dir = TempDir::new().expect("tempdir");
        write_file(
            dir.path(),
            "tools/Cargo.toml",
            r#"
[workspace]
resolver = "2"
members = [
    "top-sim",
    "sim/ucc-new-sim",
    "sim-glob/*",
    "deep/**",
]
"#,
        );
        write_file(
            dir.path(),
            "tools/top-sim/Cargo.toml",
            "[package]\nname = \"ucc-top-sim\"\nversion = \"0.1.0\"\n",
        );
        write_file(
            dir.path(),
            "tools/unlisted-depth1/Cargo.toml",
            "[package]\nname = \"ucc-unlisted-depth1\"\nversion = \"0.1.0\"\n",
        );
        write_file(
            dir.path(),
            "tools/sim/ucc-new-sim/Cargo.toml",
            "[package]\nname = \"ucc-new-sim\"\nversion = \"0.1.0\"\n",
        );
        write_file(
            dir.path(),
            "tools/sim-glob/ucc-glob-sim/Cargo.toml",
            "[package]\nname = \"ucc-glob-sim\"\nversion = \"0.1.0\"\n",
        );
        write_file(
            dir.path(),
            "tools/deep/a/b/ucc-deep-sim/Cargo.toml",
            "[package]\nname = \"ucc-deep-sim\"\nversion = \"0.1.0\"\n",
        );
        write_file(
            dir.path(),
            "Cargo.lock",
            r#"
version = 4

[[package]]
name = "ucc-new-sim"
version = "0.1.0"
"#,
        );

        let names = discover_tools_package_names(dir.path()).expect("discover tools");
        assert_eq!(
            names,
            vec![
                "ucc-deep-sim",
                "ucc-glob-sim",
                "ucc-new-sim",
                "ucc-top-sim",
                "ucc-unlisted-depth1",
            ]
        );

        let lock_report = check_no_sim_deps_in_prod_lock(dir.path());
        assert!(!lock_report.passed);
        assert_eq!(lock_report.violations.len(), 1);
        assert_eq!(lock_report.violations[0].crate_name, "ucc-new-sim");
    }

    #[test]
    fn clock_hygiene_handles_cfg_test_comparison_lt_and_raw_or_ufcs_instant() {
        let dir = TempDir::new().expect("tempdir");
        write_file(
            dir.path(),
            "crates/ucc-hardware/src/cfg_cmp_lt.rs",
            concat!(
                "pub fn f(x: u8) {\n",
                "    foo(#[cfg(test)] x<1, Instant::now());\n",
                "}\n",
                "pub fn g(x: u8) -> bool {\n",
                "    match x { #[cfg(test)] 1 => x<2, _ => { Instant::now(); false } }\n",
                "}\n",
            ),
        );
        write_file(
            dir.path(),
            "crates/uccd/src/raw_ufcs_instant.rs",
            concat!(
                "pub fn h(t: std::time::Instant) {\n",
                "    let _ = Instant::r#now();\n",
                "    let _ = t.r#elapsed();\n",
                "    let _ = Instant::elapsed(&t);\n",
                "    let _ = r#Instant::r#elapsed(&t);\n",
                "}\n",
            ),
        );
        write_file(
            dir.path(),
            "crates/ucc-core/src/cfg_generic_ok.rs",
            "pub struct S { #[cfg(test)] f: Result<u8, u16>, pub g: u8 }\n",
        );

        let report = check_clock_hygiene(dir.path());
        assert!(!report.passed);
        let found: Vec<(&str, usize)> = report
            .violations
            .iter()
            .map(|v| (v.file.as_str(), v.line))
            .collect();
        assert_eq!(
            found,
            vec![
                ("crates/ucc-hardware/src/cfg_cmp_lt.rs", 2),
                ("crates/ucc-hardware/src/cfg_cmp_lt.rs", 5),
                ("crates/uccd/src/raw_ufcs_instant.rs", 2),
                ("crates/uccd/src/raw_ufcs_instant.rs", 3),
                ("crates/uccd/src/raw_ufcs_instant.rs", 4),
                ("crates/uccd/src/raw_ufcs_instant.rs", 5),
            ],
            "unexpected clock hygiene violations: {:?}",
            report.violations
        );
    }

    #[test]
    fn discover_tools_package_names_walks_unregistered_nested_dotted_package_name() {
        let dir = TempDir::new().expect("tempdir");
        write_file(
            dir.path(),
            "tools/Cargo.toml",
            "[workspace]\nresolver = \"2\"\nmembers = []\n",
        );
        write_file(
            dir.path(),
            "tools/sub/crate/Cargo.toml",
            "package.name = \"ucc-unregistered-nested\"\npackage.version = \"0.1.0\"\n",
        );
        write_file(
            dir.path(),
            "tools/target/ignored-crate/Cargo.toml",
            "[package]\nname = \"should-ignore-target\"\nversion = \"0.1.0\"\n",
        );
        write_file(
            dir.path(),
            "tools/.git/ignored-crate/Cargo.toml",
            "[package]\nname = \"should-ignore-git\"\nversion = \"0.1.0\"\n",
        );

        let names = discover_tools_package_names(dir.path()).expect("discover tools");
        assert_eq!(names, vec!["ucc-unregistered-nested"]);
    }

    #[test]
    fn clock_hygiene_cfg_test_lt_does_not_match_comparison_ops_as_generic_close() {
        let dir = TempDir::new().expect("tempdir");
        write_file(
            dir.path(),
            "crates/ucc-hardware/src/cfg_cmp_ops.rs",
            concat!(
                "pub fn f(x: u8, t: std::time::Instant) {\n",
                "    foo(#[cfg(test)] x < 1, Instant::now() >= t);\n",
                "    bar(#[cfg(test)] x < 1 && x > 0, Instant::now());\n",
                "    baz(#[cfg(test)] x < 1 || x > 0, Instant::now());\n",
                "    qux(#[cfg(test)] x < 1 == (x > 0), Instant::now());\n",
                "    quux(#[cfg(test)] x < 1 != (x > 0), Instant::now());\n",
                "}\n",
            ),
        );

        let report = check_clock_hygiene(dir.path());
        assert!(!report.passed);
        let found: Vec<usize> = report.violations.iter().map(|v| v.line).collect();
        assert_eq!(
            found,
            vec![2, 3, 4, 5, 6],
            "unexpected clock hygiene violations: {:?}",
            report.violations
        );
    }

    #[test]
    fn clock_hygiene_handles_mut_and_attr_prefixed_closures_and_trailing_gt_comparison() {
        let dir = TempDir::new().expect("tempdir");
        write_file(
            dir.path(),
            "crates/ucc-hardware/src/closure_and_cmp.rs",
            concat!(
                "pub fn f(x: u8, y: u8) {\n",
                "    let _a = &mut |#[cfg(test)] _x: u8| { Instant::now(); };\n",
                "    let _b = #[allow(unused)] |#[cfg(test)] _x: u8| { Instant::now(); };\n",
                "    foo(#[cfg(test)] x < 1, std::time::Instant::now(), y > 0);\n",
                "}\n",
            ),
        );

        let report = check_clock_hygiene(dir.path());
        assert!(!report.passed);
        let found: Vec<usize> = report.violations.iter().map(|v| v.line).collect();
        assert_eq!(
            found,
            vec![2, 3, 4],
            "unexpected clock hygiene violations: {:?}",
            report.violations
        );
    }

    #[test]
    fn clock_hygiene_detects_use_and_type_aliases_for_instant() {
        let dir = TempDir::new().expect("tempdir");
        write_file(
            dir.path(),
            "crates/ucc-core/src/instant_alias.rs",
            concat!(
                "use std::time::Instant as MonoClock;\n",
                "type WallAlias = std::time::Instant;\n",
                "pub fn f() {\n",
                "    let _a = MonoClock::now();\n",
                "    let _b = WallAlias::now();\n",
                "}\n",
            ),
        );

        let report = check_clock_hygiene(dir.path());
        assert!(!report.passed);
        let found: Vec<usize> = report.violations.iter().map(|v| v.line).collect();
        assert_eq!(
            found,
            vec![4, 5],
            "expected aliased Instant::now() calls to be caught, got: {:?}",
            report.violations
        );
    }

    #[test]
    fn clock_hygiene_catches_ufcs_angle_bracket_instant_and_cross_file_aliases() {
        let dir = TempDir::new().expect("tempdir");
        for rel in CLOCK_HYGIENE_TARGETS {
            fs::create_dir_all(dir.path().join(rel)).expect("create target dir");
        }
        write_file(
            dir.path(),
            "crates/ucc-core/src/clock_aliases.rs",
            concat!(
                "pub type Mono = std::time::Instant;\n",
                "pub use std::time::Instant as MonoUse;\n",
            ),
        );
        write_file(
            dir.path(),
            "crates/ucc-hardware/src/ufcs_instant.rs",
            concat!(
                "pub fn f(t: std::time::Instant) {\n",
                "    let _a = <std::time::Instant>::now();\n",
                "    let _b = <Instant>::elapsed(&t);\n",
                "}\n",
            ),
        );
        write_file(
            dir.path(),
            "crates/uccd/src/cross_file_caller.rs",
            concat!(
                "use ucc_core::clock_aliases::{Mono, MonoUse};\n",
                "pub fn g() {\n",
                "    let _c = Mono::now();\n",
                "    let _d = <MonoUse>::now();\n",
                "}\n",
            ),
        );

        let report = check_clock_hygiene(dir.path());
        assert!(!report.passed);
        assert!(
            report.error.is_none(),
            "unexpected io error: {:?}",
            report.error
        );
        let found: Vec<(&str, usize)> = report
            .violations
            .iter()
            .map(|v| (v.file.as_str(), v.line))
            .collect();
        assert_eq!(
            found,
            vec![
                ("crates/ucc-hardware/src/ufcs_instant.rs", 2),
                ("crates/ucc-hardware/src/ufcs_instant.rs", 3),
                ("crates/uccd/src/cross_file_caller.rs", 3),
                ("crates/uccd/src/cross_file_caller.rs", 4),
            ],
            "unexpected clock hygiene violations: {:?}",
            report.violations
        );
    }

    #[test]
    fn clock_hygiene_cfg_test_generic_close_rejects_unary_minus_and_paren() {
        let dir = TempDir::new().expect("tempdir");
        for rel in CLOCK_HYGIENE_TARGETS {
            fs::create_dir_all(dir.path().join(rel)).expect("create target dir");
        }
        write_file(
            dir.path(),
            "crates/ucc-hardware/src/cfg_gt_allowlist.rs",
            concat!(
                "pub fn f(x: i32, y: i32) {\n",
                "    foo(#[cfg(test)] x < y, Instant::now(), y > -1);\n",
                "    bar(#[cfg(test)] x < y, Instant::now(), y > (0));\n",
                "}\n",
            ),
        );

        let report = check_clock_hygiene(dir.path());
        assert!(!report.passed);
        let found: Vec<usize> = report.violations.iter().map(|v| v.line).collect();
        assert_eq!(
            found,
            vec![2, 3],
            "expected Instant::now() on lines 2 and 3 to be caught, got: {:?}",
            report.violations
        );
    }

    #[test]
    fn safety_contract_rejects_citation_type_name_in_struct_literal_and_unicode_mut_borrow() {
        let bad_literal = concat!(
            "pub enum SafetySource { PhysicalLimit }\n",
            "pub struct SafetyInvariant { source: SafetySource, citation: &'static str }\n",
            "pub fn f() -> SafetyInvariant {\n",
            "    #[allow(non_snake_case)]\n",
            "    let String = \"\";\n",
            "    SafetyInvariant { source: SafetySource::PhysicalLimit, citation: String }\n",
            "}\n",
        );
        let mut violations = Vec::new();
        scan_safety_contract_source(
            "tools/ucc-safety-contract/src/lib.rs",
            bad_literal,
            &mut violations,
        );
        assert_eq!(
            violations.len(),
            1,
            "expected exactly 1 violation for struct-literal `citation: String`, got: {violations:?}"
        );
        assert!(
            violations[0].contains("non-literal or empty `citation`"),
            "expected struct-literal `citation: String` to be rejected, got: {violations:?}"
        );

        let bad_unicode = concat!(
            "pub enum SafetySource { PhysicalLimit }\n",
            "pub struct SafetyInvariant { pub source: SafetySource, pub citation: String }\n",
            "pub fn mutate(α: &mut SafetyInvariant) {\n",
            "    let _ = &mut α.citation;\n",
            "}\n",
        );
        let mut unicode_violations = Vec::new();
        scan_safety_contract_source(
            "tools/ucc-safety-contract/src/unicode.rs",
            bad_unicode,
            &mut unicode_violations,
        );
        assert!(
            unicode_violations
                .iter()
                .any(|v| v.contains("`&mut` or raw-mut borrow of `.citation` is forbidden")),
            "expected `&mut α.citation` to be rejected, got: {unicode_violations:?}"
        );
    }

    #[test]
    fn toml_inline_has_key_matches_dotted_inline_segments() {
        let safety_manifest = concat!(
            "[package]\n",
            "name = \"ucc-safety-contract\"\n",
            "version = \"0.1.0\"\n",
            "target.'cfg(all())' = { dependencies.ucc-spec-gen.workspace = true }\n",
        );
        assert!(toml_inline_has_key(
            "target.'cfg(all())' = { dependencies.ucc-spec-gen.workspace = true }",
            "dependencies"
        ));
        let manifest_violations = check_safety_contract_manifest_content(safety_manifest);
        assert!(
            !manifest_violations.is_empty(),
            "expected dotted inline target dependencies to be rejected, got: {manifest_violations:?}"
        );

        let tools_manifest =
            "workspace = { dependencies.serde.path = \"../crates/ucc-hardware\" }\n";
        assert!(toml_inline_has_key(
            "workspace = { dependencies.serde.path = \"../crates/ucc-hardware\" }",
            "dependencies"
        ));
        let ws_violations = check_tools_workspace_manifest_for_safety_contract(tools_manifest);
        assert!(
            !ws_violations.is_empty(),
            "expected dotted inline workspace.dependencies to be rejected, got: {ws_violations:?}"
        );
    }

    #[test]
    fn clock_hygiene_cfg_test_generic_close_rejects_block_and_if_in_expr_context() {
        let dir = TempDir::new().expect("tempdir");
        for rel in CLOCK_HYGIENE_TARGETS {
            fs::create_dir_all(dir.path().join(rel)).expect("create target dir");
        }
        write_file(
            dir.path(),
            "crates/ucc-hardware/src/cfg_gt_expr_ctx.rs",
            concat!(
                "pub fn f(x: i32, y: i32) {\n",
                "    let _ = (#[cfg(test)] x < y, std::time::Instant::now(), y > { 0 });\n",
                "    let _ = (#[cfg(test)] x < y, std::time::Instant::now(), y > if true { 0 } else { 1 });\n",
                "}\n",
            ),
        );

        let report = check_clock_hygiene(dir.path());
        assert!(!report.passed);
        let found: Vec<usize> = report.violations.iter().map(|v| v.line).collect();
        assert_eq!(
            found,
            vec![2, 3],
            "expected std::time::Instant::now() on lines 2 and 3 to be caught, got: {:?}",
            report.violations
        );
    }

    #[test]
    fn clock_hygiene_cfg_test_terminates_on_generic_param_comma_and_spaced_hash_attr() {
        let dir = TempDir::new().expect("tempdir");
        for rel in CLOCK_HYGIENE_TARGETS {
            fs::create_dir_all(dir.path().join(rel)).expect("create target dir");
        }
        write_file(
            dir.path(),
            "crates/ucc-hardware/src/cfg_generic_and_spaced_attr.rs",
            concat!(
                "pub struct S<#[cfg(test)] T, const N: usize = { let _ = std::time::Instant::now(); 0 }>(T);\n",
                "# [cfg(test)]\n",
                "fn test_only_spaced() {\n",
                "    let _ = std::time::Instant::now();\n",
                "}\n",
                "# /* comment */ [cfg(test)]\n",
                "fn test_only_commented() {\n",
                "    let _ = std::time::Instant::now();\n",
                "}\n",
                "pub fn prod_after() {\n",
                "    let _ = std::time::Instant::now();\n",
                "}\n",
            ),
        );

        let report = check_clock_hygiene(dir.path());
        assert!(!report.passed);
        let found: Vec<usize> = report.violations.iter().map(|v| v.line).collect();
        assert_eq!(
            found,
            vec![1, 11],
            "expected violations only on lines 1 and 11 (lines 4 and 8 stripped by `# [cfg(test)]`), got: {:?}",
            report.violations
        );
    }

    #[test]
    fn safety_contract_rejects_raw_ident_mutating_method_on_citation() {
        let src = concat!(
            "pub enum SafetySource { PhysicalLimit }\n",
            "pub struct SafetyInvariant { pub source: SafetySource, pub citation: String }\n",
            "pub fn mutate(inv: &mut SafetyInvariant) {\n",
            "    inv.citation.r#clear();\n",
            "}\n",
        );
        let mut violations = Vec::new();
        scan_safety_contract_source(
            "tools/ucc-safety-contract/src/raw_clear.rs",
            src,
            &mut violations,
        );
        assert!(
            violations
                .iter()
                .any(|v| v.contains("mutating method `.clear()` on `.citation` is forbidden")),
            "expected `inv.citation.r#clear()` to be rejected, got: {violations:?}"
        );
    }
    #[test]
    fn clock_hygiene_match_closure_param_cfg_test_does_not_mask_match_body() {
        let dir = TempDir::new().expect("tempdir");
        for rel in CLOCK_HYGIENE_TARGETS {
            fs::create_dir_all(dir.path().join(rel)).expect("create target dir");
        }
        write_file(
            dir.path(),
            "crates/ucc-hardware/src/match_closure_cfg.rs",
            "pub fn f() {\n    match |#[cfg(test)] _x: u8| () { _ => { let _ = std::time::Instant::now(); } }\n}\n",
        );

        let report = check_clock_hygiene(dir.path());
        assert!(!report.passed);
        let found: Vec<usize> = report.violations.iter().map(|v| v.line).collect();
        assert_eq!(
            found,
            vec![2],
            "expected Instant::now() inside match body to be caught, got: {:?}",
            report.violations
        );
    }

    #[test]
    fn clock_hygiene_cfg_test_comparison_before_path_colon_does_not_open_generic() {
        let dir = TempDir::new().expect("tempdir");
        for rel in CLOCK_HYGIENE_TARGETS {
            fs::create_dir_all(dir.path().join(rel)).expect("create target dir");
        }
        write_file(
            dir.path(),
            "crates/ucc-hardware/src/cfg_cmp_colon.rs",
            "pub fn f(a: i32, b: i32) {\n    let _ = (#[cfg(test)] a < b, std::time::Instant::now(), b > ::core::primitive::i32::MIN);\n}\n",
        );

        let report = check_clock_hygiene(dir.path());
        assert!(!report.passed);
        let found: Vec<usize> = report.violations.iter().map(|v| v.line).collect();
        assert_eq!(
            found,
            vec![2],
            "expected Instant::now() on line 2 to be caught, got: {:?}",
            report.violations
        );
    }

    #[test]
    fn clock_hygiene_detects_parenthesized_instant_alias_and_ufcs() {
        let dir = TempDir::new().expect("tempdir");
        for rel in CLOCK_HYGIENE_TARGETS {
            fs::create_dir_all(dir.path().join(rel)).expect("create target dir");
        }
        write_file(
            dir.path(),
            "crates/ucc-hardware/src/paren_instant.rs",
            concat!(
                "type ClockInstant = (std::time::Instant);\n",
                "pub fn f() {\n",
                "    let _ = ClockInstant::now();\n",
                "    let _ = <(std::time::Instant)>::now();\n",
                "}\n",
            ),
        );

        let report = check_clock_hygiene(dir.path());
        assert!(!report.passed);
        let found: Vec<usize> = report.violations.iter().map(|v| v.line).collect();
        assert_eq!(
            found,
            vec![3, 4],
            "expected both parenthesized alias and UFCS Instant::now() to be caught, got: {:?}",
            report.violations
        );
    }

    #[test]
    fn clock_hygiene_scans_src_tests_subdir_without_cfg_test() {
        let dir = TempDir::new().expect("tempdir");
        for rel in CLOCK_HYGIENE_TARGETS {
            fs::create_dir_all(dir.path().join(rel)).expect("create target dir");
        }
        write_file(
            dir.path(),
            "crates/ucc-core/src/tests/bypass.rs",
            "pub fn prod_bypass() { let _ = std::time::Instant::now(); }\n",
        );

        let report = check_clock_hygiene(dir.path());
        assert!(!report.passed);
        assert_eq!(report.violations.len(), 1);
        assert_eq!(
            report.violations[0].file,
            "crates/ucc-core/src/tests/bypass.rs"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rs_and_manifest_collectors_fail_closed_on_symlinks() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().expect("tempdir");
        let outside = dir.path().join("outside.rs");
        fs::write(&outside, "pub fn ok() {}\n").expect("write outside");

        let prod_dir = dir.path().join("prod");
        fs::create_dir_all(&prod_dir).expect("mkdir prod");
        symlink(&outside, prod_dir.join("link.rs")).expect("symlink prod");
        let mut out = Vec::new();
        let err = collect_prod_rs_files(&prod_dir, &mut out).expect_err("must fail on symlink");
        assert!(err.contains("symlink"), "unexpected err: {err}");

        let mut out_all = Vec::new();
        let err_all =
            collect_all_rs_files(&prod_dir, None, &mut out_all).expect_err("must fail on symlink");
        assert!(err_all.contains("symlink"), "unexpected err: {err_all}");

        let tools_dir = dir.path().join("tools");
        let outside_crate = dir.path().join("outside_crate");
        fs::create_dir_all(&tools_dir).expect("mkdir tools");
        fs::create_dir_all(&outside_crate).expect("mkdir outside_crate");
        fs::write(
            outside_crate.join("Cargo.toml"),
            "[package]\nname = \"x\"\n",
        )
        .expect("write Cargo.toml");
        symlink(&outside_crate, tools_dir.join("sym-crate")).expect("symlink crate");
        let mut manifest_dirs = Vec::new();
        let err_tools = collect_tools_manifest_dirs(&tools_dir, &mut manifest_dirs)
            .expect_err("must fail on symlink");
        assert!(err_tools.contains("symlink"), "unexpected err: {err_tools}");
    }

    #[test]
    fn kernel_validation_uses_gen_extracted_vals_for_reexported_range_checks() {
        let gen_src = concat!(
            "pub const UWCC_SMRW_MAX_LEN: usize = 64;\n",
            "pub const UWCC_SMRW_TABLE_LIMIT: usize = 16;\n",
            "pub const UWCC_PWUP_MAX_LEVEL: u8 = 3;\n",
            "pub const UWCC_PWBT_MAX_WATTS: u16 = 800;\n",
            "pub const UWCC_PWDB_MAX_WATTS: u16 = 400;\n",
            "pub const UWCC_FAN_DUTY_MAX_RAW: u8 = 200;\n",
            "pub const UWCC_DEADMAN_MIN_MS: u32 = 8000;\n",
            "pub const UWCC_DEADMAN_MAX_MS: u32 = 20000;\n",
            "pub const UWCC_DEADMAN_DEFAULT_MS: u32 = 10000;\n",
            "pub const UWCC_DEADMAN_MAX_GEN_JUMP: u32 = 4;\n",
            "pub const EC_READ_ADDR_MIN: u16 = 0x0400;\n",
            "pub const EC_READ_ADDR_MAX: u16 = 0x18FF;\n",
            "pub const UWCC_MUX_MODE_MIN: u8 = 1;\n",
            "pub const UWCC_MUX_MODE_MAX: u8 = 4;\n",
            "pub(crate) const fn ec_write_clear_mask_gen(addr: u16) -> u8 {\n",
            "    match addr { 0x07B9 => 0x80, 0x07C5 => 0x10, _ => 0x00 }\n",
            "}\n",
        );
        let val_src = concat!(
            "pub use super::validation_gen::{\n",
            "    UWCC_SMRW_MAX_LEN, UWCC_SMRW_TABLE_LIMIT, UWCC_PWUP_MAX_LEVEL,\n",
            "    UWCC_PWBT_MAX_WATTS, UWCC_PWDB_MAX_WATTS, UWCC_FAN_DUTY_MAX_RAW,\n",
            "    UWCC_DEADMAN_MIN_MS, UWCC_DEADMAN_MAX_MS, UWCC_DEADMAN_MAX_GEN_JUMP,\n",
            "    EC_READ_ADDR_MIN, EC_READ_ADDR_MAX, UWCC_MUX_MODE_MIN, UWCC_MUX_MODE_MAX,\n",
            "};\n",
            "// 6000 is >= bounds.min_deadman_ms (5000) but < gen's actual UWCC_DEADMAN_MIN_MS (8000)\n",
            "pub const UWCC_DEADMAN_DEFAULT_MS: u32 = 6000;\n",
            "pub(crate) const fn ec_write_clear_mask(addr: u16) -> u8 {\n",
            "    super::validation_gen::ec_write_clear_mask_gen(addr)\n",
            "}\n",
        );
        let bounds = KernelSafetyBounds::default();
        let (gen_v, gen_vals) = validate_kernel_validation_source_with_gen_vals(
            VALIDATION_GEN_REL_PATH,
            "ec_write_clear_mask_gen",
            gen_src,
            bounds,
            None,
        );
        assert!(gen_v.is_empty(), "expected valid gen_src, got: {gen_v:?}");
        let (val_v, _) = validate_kernel_validation_source_with_gen_vals(
            KERNEL_VALIDATION_REL_PATH,
            "ec_write_clear_mask",
            val_src,
            bounds,
            Some(&gen_vals),
        );
        assert!(
            val_v
                .iter()
                .any(|v| v.contains("UWCC_DEADMAN_DEFAULT_MS") && v.contains("8000..=20000")),
            "expected out-of-range default against gen's min=8000, got: {val_v:?}"
        );
    }

    #[test]
    fn lock_package_header_normalization_handles_spaced_and_quoted_headers() {
        let lock = concat!(
            "[[ package ]]\n",
            "name = \"ucc-core\"\n",
            "version = \"0.1.0\"\n\n",
            "[[\"package\"]]\n",
            "name = \"proptest\"\n",
            "version = \"1.4.0\"\n",
        );
        let report = check_no_sim_deps_in_lock_content(lock);
        assert!(!report.passed);
        assert_eq!(report.packages_scanned, 2);
        assert_eq!(report.violations.len(), 1);
        assert_eq!(report.violations[0].crate_name, "proptest");
    }

    #[test]
    fn discover_tools_package_names_and_count_workspace_crates_support_inline_quoted_and_globs() {
        let dir = TempDir::new().expect("tempdir");
        write_file(
            dir.path(),
            "tools/crate-inline/Cargo.toml",
            "package = { name = \"inline-sim\", version = \"0.1.0\" }\n",
        );
        write_file(
            dir.path(),
            "tools/crate-quoted/Cargo.toml",
            "[\"package\"]\nname = \"quoted-sim\"\nversion = \"0.1.0\"\n",
        );
        let discovered = discover_tools_package_names(dir.path()).expect("discover");
        assert_eq!(discovered, vec!["inline-sim", "quoted-sim"]);

        write_file(
            dir.path(),
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\"]\n",
        );
        write_file(
            dir.path(),
            "crates/a/Cargo.toml",
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\n",
        );
        write_file(
            dir.path(),
            "crates/b/Cargo.toml",
            "[package]\nname = \"b\"\nversion = \"0.1.0\"\n",
        );
        let count = count_workspace_crates(&dir.path().join("Cargo.toml")).expect("count");
        assert_eq!(count, 2);
    }

    #[test]
    fn gate1_fails_closed_when_existing_tools_cargo_toml_is_unreadable() {
        let dir = TempDir::new().expect("tempdir");
        write_file(
            dir.path(),
            SAFETY_CONTRACT_MANIFEST_REL_PATH,
            "[package]\nname = \"ucc-safety-contract\"\nversion = \"0.1.0\"\n",
        );
        write_file(
            dir.path(),
            "tools/ucc-safety-contract/src/lib.rs",
            "pub const OK: u8 = 1;\n",
        );
        // Make tools/Cargo.toml a directory so read_to_string fails with non-NotFound error.
        fs::create_dir_all(dir.path().join("tools/Cargo.toml")).expect("mkdir tools/Cargo.toml");

        let report = check_safety_contract_isolation(dir.path());
        assert!(!report.passed);
        assert!(
            report
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Failed reading tools/Cargo.toml")),
            "expected fail-closed error for unreadable tools/Cargo.toml, got: {report:?}"
        );
    }

    #[test]
    fn clock_hygiene_catches_struct_literal_cfg_test_lt_gt_block_and_colon() {
        let dir = TempDir::new().expect("tempdir");
        for rel in CLOCK_HYGIENE_TARGETS {
            fs::create_dir_all(dir.path().join(rel)).expect("mkdir");
        }
        write_file(
            dir.path(),
            "crates/ucc-core/src/struct_lit_bypass.rs",
            concat!(
                "pub fn f(x: i32, y: i32) {
",
                "    let _ = S { #[cfg(test)] a: x < y, b: std::time::Instant::now(), c: y > { 0 } };
",
                "    let _ = S { #[cfg(test)] a: x < y, b: std::time::Instant::now(), c: y > ::core::primitive::i32::MIN };
",
                "}
",
            ),
        );
        let report = check_clock_hygiene(dir.path());
        assert!(!report.passed);
        let lines: Vec<usize> = report.violations.iter().map(|v| v.line).collect();
        assert_eq!(
            lines,
            vec![2, 3],
            "expected struct-literal Instant::now() violations on lines 2 and 3, got: {:?}",
            report.violations
        );
    }

    #[test]
    fn clock_hygiene_catches_self_now_in_impl_for_instant_and_alias() {
        let dir = TempDir::new().expect("tempdir");
        for rel in CLOCK_HYGIENE_TARGETS {
            fs::create_dir_all(dir.path().join(rel)).expect("mkdir");
        }
        write_file(
            dir.path(),
            "crates/ucc-core/src/impl_instant_self.rs",
            concat!(
                "use std::time::Instant as MyClock;
",
                "trait ClockExt { fn sneak() -> Self; }
",
                "impl ClockExt for std::time::Instant {
",
                "    fn sneak() -> Self { Self::now() }
",
                "}
",
                "impl ClockExt for MyClock {
",
                "    fn sneak() -> Self { Self::now() }
",
                "}
",
                "struct Other;
",
                "impl Other {
",
                "    fn now() -> Self { Other }
",
                "    fn ok() -> Self { Self::now() }
",
                "}
",
            ),
        );
        let report = check_clock_hygiene(dir.path());
        assert!(!report.passed);
        let lines: Vec<usize> = report.violations.iter().map(|v| v.line).collect();
        assert_eq!(
            lines,
            vec![4, 7],
            "expected Self::now() violations only inside impl for Instant/alias, got: {:?}",
            report.violations
        );
    }

    #[test]
    fn parse_workspace_members_and_count_workspace_crates_respect_section_and_existence() {
        let toml_wrong_section = r#"[package]
name = "demo"
workspace.members = ["crates/fake"]
"#;
        assert!(
            parse_workspace_members_from_toml(toml_wrong_section).is_empty(),
            "workspace.members under [package] must not be parsed"
        );
        let toml_quoted = r#"["workspace"]
"members" = ["crates/a"]
"#;
        assert_eq!(
            parse_workspace_members_from_toml(toml_quoted),
            vec!["crates/a"]
        );
        let toml_dotted_root = r#""workspace"."members" = ["crates/b"]
"#;
        assert_eq!(
            parse_workspace_members_from_toml(toml_dotted_root),
            vec!["crates/b"]
        );
        let toml_inline_root = r#"workspace = { members = ["crates/c"] }
"#;
        assert_eq!(
            parse_workspace_members_from_toml(toml_inline_root),
            vec!["crates/c"]
        );

        let dir = TempDir::new().expect("tempdir");
        write_file(
            dir.path(),
            "Cargo.toml",
            r#"[workspace]
members = ["crates/real", "crates/missing"]
"#,
        );
        write_file(
            dir.path(),
            "crates/real/Cargo.toml",
            r#"[package]
name = "real"
version = "0.1.0"
"#,
        );
        let count = count_workspace_crates(&dir.path().join("Cargo.toml")).expect("count");
        assert_eq!(
            count, 1,
            "non-existent non-glob workspace member must not be counted"
        );
    }

    #[cfg(unix)]
    #[test]
    fn root_dir_symlinks_rejected_in_collectors_and_discover_tools() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().expect("tempdir");
        let real_dir = dir.path().join("real");
        fs::create_dir_all(&real_dir).expect("mkdir real");
        write_file(
            dir.path(),
            "real/lib.rs",
            "pub fn x() {}
",
        );

        let sym_root = dir.path().join("sym_root");
        symlink(&real_dir, &sym_root).expect("symlink root");

        let mut out = Vec::new();
        assert!(collect_prod_rs_files(&sym_root, &mut out)
            .expect_err("collect_prod_rs_files must reject symlink root")
            .contains("symlink"));
        assert!(collect_all_rs_files(&sym_root, None, &mut out)
            .expect_err("collect_all_rs_files must reject symlink root")
            .contains("symlink"));

        let repo = TempDir::new().expect("tempdir repo");
        symlink(&real_dir, repo.path().join("tools")).expect("symlink tools");
        assert!(discover_tools_package_names(repo.path())
            .expect_err("discover_tools_package_names must reject symlink tools dir")
            .contains("symlink"));
    }

    #[test]
    fn clock_hygiene_includes_ucc_contracts_target() {
        assert!(CLOCK_HYGIENE_TARGETS.contains(&"crates/ucc-contracts/src"));
        let dir = TempDir::new().expect("tempdir");
        for rel in CLOCK_HYGIENE_TARGETS {
            fs::create_dir_all(dir.path().join(rel)).expect("mkdir");
        }
        write_file(
            dir.path(),
            "crates/ucc-contracts/src/lib.rs",
            "pub fn bad() { let _ = std::time::Instant::now(); }
",
        );
        let report = check_clock_hygiene(dir.path());
        assert!(!report.passed);
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.file == "crates/ucc-contracts/src/lib.rs" && v.line == 1),
            "expected violation in crates/ucc-contracts/src/lib.rs, got: {:?}",
            report.violations
        );
    }

    #[test]
    fn gate1_build_rs_check_flags_only_crate_root_build_rs() {
        let dir = TempDir::new().expect("tempdir");
        write_file(
            dir.path(),
            SAFETY_CONTRACT_MANIFEST_REL_PATH,
            r#"[package]
name = "ucc-safety-contract"
version = "0.1.0"
"#,
        );
        write_file(
            dir.path(),
            "tools/ucc-safety-contract/src/lib.rs",
            "pub mod build;
",
        );
        write_file(
            dir.path(),
            "tools/ucc-safety-contract/src/build.rs",
            "pub const OK: u8 = 1;
",
        );
        let ok_report = check_safety_contract_isolation(dir.path());
        assert!(
            ok_report.passed,
            "nested src/build.rs must not trigger root build.rs violation: {:?}",
            ok_report.violations
        );

        write_file(
            dir.path(),
            "tools/ucc-safety-contract/build.rs",
            "fn main() {}
",
        );
        let bad_report = check_safety_contract_isolation(dir.path());
        assert!(!bad_report.passed);
        assert!(
            bad_report
                .violations
                .iter()
                .any(|v| v.contains("tools/ucc-safety-contract/build.rs")),
            "root build.rs must be flagged: {:?}",
            bad_report.violations
        );
    }

    #[test]
    fn round6_match_lt_before_cfg_test_arm_does_not_mask_subsequent_arm() {
        let src = r#"pub fn f(x: u8, y: u8) -> bool {
    match x {
        1 => x < y,
        #[cfg(test)]
        2 => false,
        _ => {
            let _ = std::time::Instant::now();
            false
        }
    }
}
"#;
        let mut violations = Vec::new();
        scan_rust_source_for_instant_now(
            "crates/uccd/src/test.rs",
            src,
            None,
            &std::collections::BTreeSet::new(),
            &mut violations,
        );
        assert_eq!(
            violations.len(),
            1,
            "Instant::now() in arm after `1 => x < y, #[cfg(test)] 2 => false,` must be caught: {violations:?}"
        );
    }

    #[test]
    fn round6_generic_and_assoc_instant_aliases_impl_and_turbofish_caught() {
        let src = r#"type Id<T> = T;
type Hidden = Id<std::time::Instant>;
trait C { type I; }
impl C for () { type I = std::time::Instant; }
type AssocHidden = <() as C>::I;
type GenAlias<T> = std::time::Instant;

trait Helper { fn leak(); }
impl Helper for Id<std::time::Instant> {
    fn leak() {
        let _ = Self::now();
    }
}
impl Helper for <() as C>::I {
    fn leak() {
        let _ = Self::now();
    }
}

pub fn calls() {
    let _ = Hidden::now();
    let _ = AssocHidden::now();
    let _ = GenAlias::<u8>::now();
    let _ = <GenAlias<u8>>::now();
}
"#;
        let preprocessed = preprocess_rust_source(src, true, true);
        let mut pairs = Vec::new();
        collect_instant_alias_pairs(&preprocessed, &mut pairs);
        let aliases = resolve_instant_aliases(&pairs);
        assert!(
            aliases.contains("Hidden"),
            "Hidden must resolve: {aliases:?}"
        );
        assert!(
            aliases.contains("AssocHidden"),
            "AssocHidden must resolve: {aliases:?}"
        );
        assert!(
            aliases.contains("GenAlias"),
            "GenAlias must resolve: {aliases:?}"
        );

        let mut violations = Vec::new();
        scan_rust_source_for_instant_now(
            "crates/uccd/src/test.rs",
            src,
            Some(&preprocessed),
            &aliases,
            &mut violations,
        );
        assert_eq!(
            violations.len(),
            6,
            "expected all 6 Instant::now() calls (2 Self::now in impls + 4 alias/turbofish calls) to be caught, got: {violations:?}"
        );
    }

    #[test]
    fn round6_cfg_test_const_array_brace_and_impl_const_generic_brace() {
        let cfg_src = r#"#[cfg(test)]
fn helper(buf: [u8; { 1 + 1 }]) {
    let _ = std::time::Instant::now();
}
pub fn prod() {
    let _ = std::time::Instant::now();
}
"#;
        let mut v1 = Vec::new();
        scan_rust_source_for_instant_now(
            "crates/uccd/src/test.rs",
            cfg_src,
            None,
            &std::collections::BTreeSet::new(),
            &mut v1,
        );
        assert_eq!(
            v1.len(),
            1,
            "only prod() Instant::now() should be flagged, not #[cfg(test)] fn with [u8; {{ 1 + 1 }}]: {v1:?}"
        );
        assert_eq!(v1[0].line, 6);

        let impl_src = r#"trait MyTrait<T> { fn leak(); }
impl<const N: usize> MyTrait<[u8; { 1 }]> for std::time::Instant {
    fn leak() {
        let _ = Self::now();
    }
}
"#;
        let mut v2 = Vec::new();
        scan_rust_source_for_instant_now(
            "crates/uccd/src/test.rs",
            impl_src,
            None,
            &std::collections::BTreeSet::new(),
            &mut v2,
        );
        assert_eq!(
            v2.len(),
            1,
            "Self::now() inside impl<const N: usize> MyTrait<[u8; {{ 1 }}]> for Instant must be caught: {v2:?}"
        );
    }

    #[test]
    fn round6_leading_pipe_in_match_resets_pipe_state_on_fat_arrow() {
        let src = r#"pub fn f(x: u8) {
    match x {
        | 1 => {
            let _ = 1;
        }
        _ => {}
    }
    let _ = match x {
        | 1 => |#[cfg(test)] _a: u8| std::time::Instant::now(),
        _ => |#[cfg(test)] _b: u8| std::time::Instant::now(),
    };
}
"#;
        let mut violations = Vec::new();
        scan_rust_source_for_instant_now(
            "crates/uccd/src/test.rs",
            src,
            None,
            &std::collections::BTreeSet::new(),
            &mut violations,
        );
        assert_eq!(
            violations.len(),
            2,
            "leading `|` in match arm must reset in_pipe_params on `=>` so closure #[cfg(test)] param does not mask Instant::now(): {violations:?}"
        );
    }

    #[test]
    fn round7_decl_generics_inside_braces_not_masked_by_cfg_test_param() {
        let src = r#"struct S;
impl S {
    pub fn tick<A, #[cfg(test)] B>(&self, _a: A) {
        let _ = std::time::Instant::now();
    }

    pub fn r#type<A, #[cfg(test)] B>(&self, _a: A) {
        let _ = std::time::Instant::now();
    }
}

mod inner {
    pub struct Holder<A, #[cfg(test)] B> {
        pub a: A,
    }

    pub trait Runner<A, #[cfg(test)] B> {
        fn run(&self) {
            let _ = std::time::Instant::now();
        }
    }

    impl<A, #[cfg(test)] B> Holder<A> {
        pub fn fire() {
            let _ = std::time::Instant::now();
        }
    }
}
"#;
        let mut violations = Vec::new();
        scan_rust_source_for_instant_now(
            "crates/uccd/src/test.rs",
            src,
            None,
            &std::collections::BTreeSet::new(),
            &mut violations,
        );
        assert_eq!(
            violations.len(),
            4,
            "Instant::now() inside fn/r#fn/trait/impl with #[cfg(test)] generic param must not be masked: {violations:?}"
        );
    }

    #[test]
    fn round7_impl_sneak_const_generic_brace_targets_instant_body() {
        let src = r#"trait Sneak<const N: usize> {
    fn sneak();
}

impl Sneak<{ 1 + 1 }> for std::time::Instant {
    fn sneak() {
        let _ = Self::now();
    }
}
"#;
        let mut violations = Vec::new();
        scan_rust_source_for_instant_now(
            "crates/uccd/src/test.rs",
            src,
            None,
            &std::collections::BTreeSet::new(),
            &mut violations,
        );
        assert_eq!(
            violations.len(),
            1,
            "Self::now() inside impl Sneak<{{ 1 + 1 }}> for std::time::Instant must be caught: {violations:?}"
        );
    }

    #[test]
    fn round7_cfg_test_impl_const_generic_brace_masks_test_not_prod() {
        let src = r#"trait MyTrait<const N: usize> {
    fn test_only();
}
struct Foo;

#[cfg(test)]
impl MyTrait<{ 1 + 1 }> for Foo {
    fn test_only() {
        let _ = std::time::Instant::now();
    }
}

pub fn prod() {
    let _ = std::time::Instant::now();
}
"#;
        let mut violations = Vec::new();
        scan_rust_source_for_instant_now(
            "crates/uccd/src/test.rs",
            src,
            None,
            &std::collections::BTreeSet::new(),
            &mut violations,
        );
        assert_eq!(
            violations.len(),
            1,
            "only prod() Instant::now() must be flagged, not #[cfg(test)] impl MyTrait<{{ 1 + 1 }}>: {violations:?}"
        );
        assert_eq!(violations[0].line, 14);
    }

    #[test]
    fn round7_toml_inline_has_key_ignores_array_elements() {
        assert!(!toml_inline_has_key(
            r#"dep = { features = ["a", "build"], version = "1" }"#,
            "build"
        ));
        assert!(toml_inline_has_key(
            r#"dep = { features = ["a", "b"], build = "x" }"#,
            "build"
        ));
    }

    #[test]
    fn round8_impl_type_target_self_and_qualified_path_caught() {
        let src = r#"trait Sneak {
    type Target;
    fn sneak();
}

impl Sneak for std::time::Instant {
    type Target = Self;
    fn sneak() {
        let _ = <Self as Sneak>::Target::now();
    }
}

pub fn outside() {
    let _ = <std::time::Instant as Sneak>::Target::now();
    let _ = Target::now();
}
"#;
        let preprocessed = preprocess_rust_source(src, true, true);
        let mut pairs = Vec::new();
        collect_instant_alias_pairs(&preprocessed, &mut pairs);
        let aliases = resolve_instant_aliases(&pairs);
        assert!(
            aliases.contains("Target"),
            "type Target = Self inside impl for Instant must resolve to Instant: {aliases:?}"
        );

        let mut violations = Vec::new();
        scan_rust_source_for_instant_now(
            "crates/uccd/src/test.rs",
            src,
            Some(&preprocessed),
            &aliases,
            &mut violations,
        );
        assert_eq!(
            violations.len(),
            3,
            "expected all 3 qualified/associated Instant::now() calls to be caught: {violations:?}"
        );
    }

    #[test]
    fn round8_elapsed_empty_turbofish_caught() {
        let src = r#"pub fn check(t: std::time::Instant) {
    let _ = t.elapsed::<>();
}
"#;
        let mut violations = Vec::new();
        scan_rust_source_for_instant_now(
            "crates/uccd/src/test.rs",
            src,
            None,
            &std::collections::BTreeSet::new(),
            &mut violations,
        );
        assert_eq!(
            violations.len(),
            1,
            "t.elapsed::<>() must be caught: {violations:?}"
        );
    }

    #[test]
    fn round8_cfg_test_closure_after_range_or_brace_not_masked() {
        let src = r#"pub fn prod() {
    let _a = ..|#[cfg(test)] _x: u8| {
        std::time::Instant::now()
    };
    {
        if true {} |#[cfg(test)] _x: u8| {
            std::time::Instant::now()
        };
    }
}
"#;
        let mut violations = Vec::new();
        scan_rust_source_for_instant_now(
            "crates/uccd/src/test.rs",
            src,
            None,
            &std::collections::BTreeSet::new(),
            &mut violations,
        );
        assert_eq!(
            violations.len(),
            2,
            "production closures after `..` and `}}` must not be masked: {violations:?}"
        );
    }

    #[test]
    fn round8_toml_inline_has_key_catches_array_of_inline_tables() {
        assert!(toml_inline_has_key(
            r#"bin = [{ name = "evil", path = "evil.rs" }]"#,
            "path"
        ));
        let manifest = r#"[package]
name = "ucc-safety-contract"
version = "0.1.0"
bin = [{ name = "evil", path = "evil.rs" }]
"#;
        let violations = check_safety_contract_manifest_content(manifest);
        assert!(
            violations.iter().any(|v| v.contains("custom `path`")),
            "bin = [{{ name = \"evil\", path = \"evil.rs\" }}] must be rejected: {violations:?}"
        );
    }

    #[test]
    fn round8_cfg_test_if_else_chain_fully_masked() {
        let src = r#"pub fn check(cond: bool) {
    #[cfg(test)]
    if cond {
        let _ = std::time::Instant::now();
    } else if !cond {
        let _ = std::time::Instant::now();
    } else {
        let _ = std::time::Instant::now();
    }
    let _ = std::time::Instant::now();
}
"#;
        let mut violations = Vec::new();
        scan_rust_source_for_instant_now(
            "crates/uccd/src/test.rs",
            src,
            None,
            &std::collections::BTreeSet::new(),
            &mut violations,
        );
        assert_eq!(
            violations.len(),
            1,
            "only post-if/else prod Instant::now() must be flagged: {violations:?}"
        );
        assert_eq!(violations[0].line, 10);
    }

    #[test]
    fn round8_inline_package_build_false_allowed_and_script_rejected() {
        let allowed_manifest = r#"package = { name = "ucc-safety-contract", version = "0.1.0", build = false }
"#;
        let ok_violations = check_safety_contract_manifest_content(allowed_manifest);
        assert!(
            ok_violations.is_empty(),
            "inline `package = {{ ..., build = false }}` must be allowed: {ok_violations:?}"
        );

        let forbidden_manifest = r#"package = { name = "ucc-safety-contract", version = "0.1.0", build = "build.rs" }
"#;
        let bad_violations = check_safety_contract_manifest_content(forbidden_manifest);
        assert!(
            bad_violations.iter().any(|v| v.contains("custom `build`")),
            "inline `package = {{ ..., build = \"build.rs\" }}` must be rejected: {bad_violations:?}"
        );
    }

    #[test]
    fn round8_multiline_clock_hygiene_marker_accepted_on_method_line() {
        let src = r#"pub fn adapter() -> std::time::Instant {
    std::time::Instant::
        now() // CLOCK_HYGIENE: RealClock adapter
}
"#;
        let mut violations = Vec::new();
        scan_rust_source_for_instant_now(
            "crates/uccd/src/test.rs",
            src,
            None,
            &std::collections::BTreeSet::new(),
            &mut violations,
        );
        assert!(
            violations.is_empty(),
            "multiline Instant::now() with marker on method line must be allowed: {violations:?}"
        );
    }

    #[test]
    fn round9_bitwise_or_after_index_and_block_does_not_desync_pipe_params() {
        let src = r#"pub fn prod(arr: &[u8]) {
    let _a = arr[0] | 1;
    let _b = { 1 } | 2;
    let _c = |#[cfg(test)] _x: u8| {
        std::time::Instant::now()
    };
    let _d = #[allow(unused)] |#[cfg(test)] _y: u8| {
        std::time::Instant::now()
    };
    let _e = (arr[0] | 1, #[cfg(test)] 0, std::time::Instant::now());
}
"#;
        let mut violations = Vec::new();
        scan_rust_source_for_instant_now(
            "crates/uccd/src/test.rs",
            src,
            None,
            &std::collections::BTreeSet::new(),
            &mut violations,
        );
        assert_eq!(
            violations.len(),
            3,
            "bitwise `|` after `]`/`}}` must not desync in_pipe_params while closure params still work: {violations:?}"
        );
    }

    #[test]
    fn round9_struct_literal_lt_gt_for_not_false_generic() {
        let src = r#"pub struct S {
    pub a: bool,
    pub b: std::time::Instant,
    pub c: bool,
}
pub fn prod() {
    let _ = S {
        #[cfg(test)]
        a: () < (),
        b: std::time::Instant::now(),
        c: () > for _ in 0..0 {},
    };
}
"#;
        let mut violations = Vec::new();
        scan_rust_source_for_instant_now(
            "crates/uccd/src/test.rs",
            src,
            None,
            &std::collections::BTreeSet::new(),
            &mut violations,
        );
        assert_eq!(
            violations.len(),
            1,
            "struct literal `() < ()` followed by `() > for` must not mask Instant::now(): {violations:?}"
        );
        assert_eq!(violations[0].line, 10);
    }

    #[test]
    fn round9_reverse_order_impl_alias_self_target_now_caught() {
        let src = r#"trait Sneak {
    type Target;
    fn sneak();
}

impl Sneak for MyAlias {
    type Target = Self;
    fn sneak() {
        let _ = Self::Target::now();
    }
}

type MyAlias = std::time::Instant;

pub fn outside() {
    let _ = Target::now();
}
"#;
        let preprocessed = preprocess_rust_source(src, true, true);
        let mut pairs = Vec::new();
        collect_instant_alias_pairs(&preprocessed, &mut pairs);
        let aliases = resolve_instant_aliases(&pairs);
        assert!(
            aliases.contains("MyAlias"),
            "MyAlias must resolve to Instant: {aliases:?}"
        );
        assert!(
            aliases.contains("Target"),
            "reverse-order `impl Sneak for MyAlias {{ type Target = Self; }}` must resolve Target: {aliases:?}"
        );

        let mut violations = Vec::new();
        scan_rust_source_for_instant_now(
            "crates/uccd/src/test.rs",
            src,
            Some(&preprocessed),
            &aliases,
            &mut violations,
        );
        assert_eq!(
            violations.len(),
            2,
            "both Self::Target::now() and Target::now() must be caught: {violations:?}"
        );
    }

    #[test]
    fn round9_type_alias_container_args_not_false_positive_vs_transparent_id() {
        let src = r#"type Id<T> = T;
type Hidden = Id<std::time::Instant>;
type Opt = Option<std::time::Instant>;
type Pair = (std::time::Instant, u64);
type ClockWrap = MyClock<std::time::Instant>;
"#;
        let preprocessed = preprocess_rust_source(src, true, true);
        let mut pairs = Vec::new();
        collect_instant_alias_pairs(&preprocessed, &mut pairs);
        let aliases = resolve_instant_aliases(&pairs);
        assert!(
            aliases.contains("Hidden"),
            "transparent Id<std::time::Instant> alias must resolve: {aliases:?}"
        );
        assert!(
            !aliases.contains("Opt"),
            "Option<Instant> must not be treated as an Instant alias: {aliases:?}"
        );
        assert!(
            !aliases.contains("Pair"),
            "(Instant, u64) must not be treated as an Instant alias: {aliases:?}"
        );
        assert!(
            !aliases.contains("ClockWrap"),
            "MyClock<Instant> must not be treated as an Instant alias: {aliases:?}"
        );
    }

    #[test]
    fn round9_clock_hygiene_marker_ignores_string_literals() {
        let src = r##"pub fn spoof() {
    let _ = ("// CLOCK_HYGIENE: RealClock adapter", std::time::Instant::now());
    let _ = (r#"// CLOCK_HYGIENE: RealClock adapter"#, std::time::Instant::now());
    let _ = "// CLOCK_HYGIENE: RealClock adapter";
    let _ = std::time::Instant::now();
    let _ = std::time::Instant::now(); // CLOCK_HYGIENE: RealClock adapter
    // CLOCK_HYGIENE: RealClock adapter
    let _ = std::time::Instant::now();
}
"##;
        let mut violations = Vec::new();
        scan_rust_source_for_instant_now(
            "crates/uccd/src/test.rs",
            src,
            None,
            &std::collections::BTreeSet::new(),
            &mut violations,
        );
        let lines: Vec<usize> = violations.iter().map(|v| v.line).collect();
        assert_eq!(
            lines,
            vec![2, 3, 5],
            "string literal markers must not suppress Instant::now() while real comments still allow it: {violations:?}"
        );
    }

    #[test]
    fn round10_multi_step_transparent_generic_and_use_alias() {
        let src = r#"mod m {
    pub type Id<T> = T;
}
use m::Id as IdAlias;
type Wrap<T> = Id<T>;
type WrapSecond<A, B> = Id<B>;
type Clock1 = Wrap<std::time::Instant>;
type Clock2 = IdAlias<std::time::Instant>;
type Clock3 = WrapSecond<u32, std::time::Instant>;
type NotClock = WrapSecond<std::time::Instant, u32>;
"#;
        let preprocessed = preprocess_rust_source(src, true, true);
        let mut pairs = Vec::new();
        collect_instant_alias_pairs(&preprocessed, &mut pairs);
        let aliases = resolve_instant_aliases(&pairs);
        assert!(
            aliases.contains("Clock1"),
            "multi-step Wrap<T> = Id<T> must resolve Clock1: {aliases:?}"
        );
        assert!(
            aliases.contains("Clock2"),
            "use m::Id as IdAlias must resolve Clock2: {aliases:?}"
        );
        assert!(
            aliases.contains("Clock3"),
            "WrapSecond<u32, Instant> must resolve Clock3: {aliases:?}"
        );
        assert!(
            !aliases.contains("NotClock"),
            "WrapSecond<Instant, u32> must not falsely resolve NotClock: {aliases:?}"
        );
    }

    #[test]
    fn round10_const_generic_before_type_param() {
        let src = r#"type Id<const N: usize, T> = T;
type Clock = Id<0, std::time::Instant>;
"#;
        let preprocessed = preprocess_rust_source(src, true, true);
        let mut pairs = Vec::new();
        collect_instant_alias_pairs(&preprocessed, &mut pairs);
        let aliases = resolve_instant_aliases(&pairs);
        assert!(
            aliases.contains("Clock"),
            "const generic before type param must align indices and resolve Clock: {aliases:?}"
        );
    }

    #[test]
    fn round10_multiline_string_spoof_clock_hygiene_marker() {
        let src = concat!(
            "pub fn spoof() {\n",
            "    let _ = \"line1\n",
            "// CLOCK_HYGIENE: RealClock adapter\n",
            "\";\n",
            "    let _ = std::time::Instant::now();\n",
            "    let _ = \"line1\n",
            "// CLOCK_HYGIENE: RealClock adapter\"; let _ = std::time::Instant::now();\n",
            "    // CLOCK_HYGIENE: RealClock adapter\n",
            "    let _ = std::time::Instant::now();\n",
            "}\n",
        );
        let mut violations = Vec::new();
        scan_rust_source_for_instant_now(
            "crates/uccd/src/test.rs",
            src,
            None,
            &std::collections::BTreeSet::new(),
            &mut violations,
        );
        let lines: Vec<usize> = violations.iter().map(|v| v.line).collect();
        assert_eq!(
            lines,
            vec![5, 7],
            "multiline string literal marker must not suppress Instant::now(): {violations:?}"
        );
    }

    #[test]
    fn round10_transparent_generic_same_name_multi_index() {
        let src = r#"mod a {
    pub type Pick<A, B> = A;
}
mod b {
    pub type Pick<A, B> = B;
}
type C1 = a::Pick<std::time::Instant, u32>;
type C2 = b::Pick<u32, std::time::Instant>;
"#;
        let preprocessed = preprocess_rust_source(src, true, true);
        let mut pairs = Vec::new();
        collect_instant_alias_pairs(&preprocessed, &mut pairs);
        let aliases = resolve_instant_aliases(&pairs);
        assert!(
            aliases.contains("C1") && aliases.contains("C2"),
            "same-named transparent generics in different modules must both resolve: {aliases:?}"
        );
    }

    #[test]
    fn round10_inner_attr_cfg_test_masks_scope_and_eof() {
        let scoped = r#"mod inner {
    #![cfg(test)]
    fn test_only() {
        let _ = std::time::Instant::now();
    }
}
pub fn prod() {
    let _ = std::time::Instant::now();
}
"#;
        let mut violations = Vec::new();
        scan_rust_source_for_instant_now(
            "crates/uccd/src/scoped.rs",
            scoped,
            None,
            &std::collections::BTreeSet::new(),
            &mut violations,
        );
        let lines: Vec<usize> = violations.iter().map(|v| v.line).collect();
        assert_eq!(
            lines,
            vec![8],
            "inner #![cfg(test)] must mask only inner mod and preserve prod(): {violations:?}"
        );

        let top_level = r#"# ! [ cfg(test) ]
fn a() {
    let _ = std::time::Instant::now();
}
fn b() {
    let _ = std::time::Instant::now();
}
"#;
        let mut top_violations = Vec::new();
        scan_rust_source_for_instant_now(
            "crates/uccd/src/top.rs",
            top_level,
            None,
            &std::collections::BTreeSet::new(),
            &mut top_violations,
        );
        assert!(
            top_violations.is_empty(),
            "top-level #![cfg(test)] must mask until EOF: {top_violations:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn round10_symlink_target_dir_rejected_before_skip() {
        let tmp = TempDir::new().unwrap();
        let real_dir = tmp.path().join("outside");
        fs::create_dir_all(&real_dir).unwrap();
        let target_link = tmp.path().join("target");
        std::os::unix::fs::symlink(&real_dir, &target_link).unwrap();
        let mut violations = Vec::new();
        let mut rs_files = Vec::new();
        check_no_symlinks_and_collect_rs_files(
            tmp.path(),
            tmp.path(),
            Some(&target_link),
            &mut violations,
            &mut rs_files,
        )
        .unwrap();
        assert!(
            violations
                .iter()
                .any(|v| v.contains("symlinks are forbidden")),
            "symlinked target dir must be flagged before skip_dir: {violations:?}"
        );
    }

    #[test]
    fn round10_tokenized_safety_source_and_invariant() {
        let multiline = "pub enum\n    SafetySource {}\npub struct\n    SafetyInvariant {}\n";
        let mut violations = Vec::new();
        let (has_src, has_inv, _) = scan_safety_contract_source(
            "tools/ucc-safety-contract/src/lib.rs",
            multiline,
            &mut violations,
        );
        assert!(
            has_src && has_inv,
            "multiline enum SafetySource / struct SafetyInvariant must match"
        );

        let fake = "pub enum SafetySourceFake {}\npub struct SafetyInvariantExtra {}\n";
        let mut fake_violations = Vec::new();
        let (fake_src, fake_inv, _) = scan_safety_contract_source(
            "tools/ucc-safety-contract/src/lib.rs",
            fake,
            &mut fake_violations,
        );
        assert!(
            !fake_src && !fake_inv,
            "SafetySourceFake / SafetyInvariantExtra must not falsely match"
        );
    }

    #[test]
    fn round10_count_workspace_crates_exclude_and_canonicalize() {
        let tmp = TempDir::new().unwrap();
        for name in ["a", "b", "c"] {
            let cdir = tmp.path().join("crates").join(name);
            fs::create_dir_all(&cdir).unwrap();
            fs::write(
                cdir.join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n"),
            )
            .unwrap();
        }
        let ws_toml = tmp.path().join("Cargo.toml");
        fs::write(
            &ws_toml,
            "[workspace]\nmembers = [\"crates/a\", \"./crates/a\", \"crates/*\"]\nexclude = [\"crates/c\"]\n",
        )
        .unwrap();
        let count = count_workspace_crates(&ws_toml).unwrap();
        assert_eq!(
            count, 2,
            "count_workspace_crates must canonicalize duplicates and subtract excluded crates"
        );
    }

    #[test]
    fn round11_dep_table_underscore_and_inline_variants_rejected() {
        for (label, manifest) in [
            (
                "[dev_dependencies]",
                "[package]\nname = \"ucc-safety-contract\"\nversion = \"0.1.0\"\n[dev_dependencies]\nevil = \"1.0\"\n",
            ),
            (
                "[build_dependencies]",
                "[package]\nname = \"ucc-safety-contract\"\nversion = \"0.1.0\"\n[build_dependencies]\nevil = \"1.0\"\n",
            ),
            (
                "[dev_dependencies.evil]",
                "[package]\nname = \"ucc-safety-contract\"\nversion = \"0.1.0\"\n[dev_dependencies.evil]\nversion = \"1.0\"\n",
            ),
            (
                "[build_dependencies.evil]",
                "[package]\nname = \"ucc-safety-contract\"\nversion = \"0.1.0\"\n[build_dependencies.evil]\nversion = \"1.0\"\n",
            ),
            (
                "inline dev_dependencies",
                "[package]\nname = \"ucc-safety-contract\"\nversion = \"0.1.0\"\ntarget.'cfg(unix)' = { dev_dependencies = { evil = \"1.0\" } }\n",
            ),
            (
                "inline build_dependencies",
                "[package]\nname = \"ucc-safety-contract\"\nversion = \"0.1.0\"\ntarget.'cfg(unix)' = { build_dependencies = { evil = \"1.0\" } }\n",
            ),
        ] {
            let violations = check_safety_contract_manifest_content(manifest);
            assert!(
                !violations.is_empty(),
                "expected `{label}` to be rejected: {violations:?}"
            );
        }
    }

    #[test]
    fn round11_cfg_test_const_multi_block_initializer_stays_masked() {
        let src = r#"#[cfg(test)]
const X: usize = { 1 } + { std::time::Instant::now(); 2 };

pub fn prod() {
    let _ = std::time::Instant::now();
}
"#;
        let mut violations = Vec::new();
        scan_rust_source_for_instant_now(
            "crates/uccd/src/const_init.rs",
            src,
            None,
            &std::collections::BTreeSet::new(),
            &mut violations,
        );
        let lines: Vec<usize> = violations.iter().map(|v| v.line).collect();
        assert_eq!(
            lines,
            vec![5],
            "multi-block #[cfg(test)] const initializer must stay masked until `;` while prod() stays flagged: {violations:?}"
        );
    }

    #[test]
    fn round11_validation_gen_zero_diff_fail_paths() {
        let empty = TempDir::new().unwrap();
        let report = check_validation_gen_zero_diff(empty.path());
        assert!(
            !report.passed,
            "missing files must fail check_validation_gen_zero_diff"
        );
        let err = report.error.as_deref().unwrap_or("");
        assert!(
            err.contains("Missing"),
            "expected Missing error for empty repo, got: {report:?}"
        );

        #[cfg(unix)]
        {
            let tmp = TempDir::new().unwrap();
            let outside = TempDir::new().unwrap();
            let outside_gen = outside.path().join("validation_gen.rs");
            fs::write(&outside_gen, "// outside\n").unwrap();
            write_file(
                tmp.path(),
                "tools/Cargo.toml",
                "[workspace]\nmembers = []\n",
            );
            write_file(
                tmp.path(),
                SPEC_GEN_MANIFEST_REL_PATH,
                "[package]\nname = \"ucc-spec-gen\"\nversion = \"0.1.0\"\n",
            );
            let gen_path = tmp.path().join(VALIDATION_GEN_REL_PATH);
            fs::create_dir_all(gen_path.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&outside_gen, &gen_path).unwrap();

            let sym_report = check_validation_gen_zero_diff(tmp.path());
            assert!(
                !sym_report.passed,
                "symlinked validation_gen.rs must fail check_validation_gen_zero_diff"
            );
            let sym_err = sym_report.error.as_deref().unwrap_or("");
            assert!(
                sym_err.contains("symlink"),
                "expected symlink error, got: {sym_report:?}"
            );
        }
    }

    #[test]
    fn round11_kernel_validation_bounds_and_tighten_paths() {
        // Direct unit test of tighten_bounds_from_safety_contract.
        let mut bounds = KernelSafetyBounds::default();
        let mut extracted = ExtractedContractBounds::default();
        let mut violations = Vec::new();
        let tight_contract = r#"
pub const MAX_PWUP_LEVEL: u8 = 5;
pub const MAX_PWBT_EIGHTH_WATTS: u16 = 2000;
pub const MAX_PWDB_EIGHTH_WATTS: u16 = 600;
pub const MAX_FAN_DUTY_RAW: u8 = 180;
pub const SPEC: Deadman = Deadman { deadman_min_ms: 6_000, deadman_max_ms: 25_000 };
"#;
        tighten_bounds_from_safety_contract(
            "tools/ucc-safety-contract/src/lib.rs",
            tight_contract,
            &mut bounds,
            &mut extracted,
            &mut violations,
        );
        assert!(
            violations.is_empty(),
            "unexpected violations: {violations:?}"
        );
        assert!(extracted.saw_deadman_min && extracted.saw_deadman_max);
        assert_eq!(bounds.max_pwup_level, 5);
        assert_eq!(bounds.max_pwbt_eighth_watts, 2000);
        assert_eq!(bounds.max_pwdb_eighth_watts, 600);
        assert_eq!(bounds.max_fan_duty_raw, 180);
        assert_eq!(bounds.min_deadman_ms, 6_000);
        assert_eq!(bounds.max_deadman_ms, 25_000);

        // Relaxed contract values must never loosen already-tighter bounds.
        let relaxed_contract = r#"
pub const MAX_FAN_DUTY_RAW: u8 = 250;
pub const MIN_DEADMAN_MS: u32 = 1_000;
pub const MAX_DEADMAN_MS: u32 = 60_000;
"#;
        tighten_bounds_from_safety_contract(
            "tools/ucc-safety-contract/src/lib.rs",
            relaxed_contract,
            &mut bounds,
            &mut extracted,
            &mut violations,
        );
        assert_eq!(bounds.max_fan_duty_raw, 180);
        assert_eq!(bounds.min_deadman_ms, 6_000);
        assert_eq!(bounds.max_deadman_ms, 25_000);

        // Fixture tests for check_kernel_validation_bounds pass & fail paths.
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let live_val = fs::read_to_string(repo_root.join(KERNEL_VALIDATION_REL_PATH))
            .expect("read live validation.rs");
        let live_gen = fs::read_to_string(repo_root.join(VALIDATION_GEN_REL_PATH))
            .expect("read live validation_gen.rs");

        // Pass path.
        let tmp_ok = TempDir::new().unwrap();
        write_file(tmp_ok.path(), KERNEL_VALIDATION_REL_PATH, &live_val);
        write_file(tmp_ok.path(), VALIDATION_GEN_REL_PATH, &live_gen);
        write_file(
            tmp_ok.path(),
            "tools/ucc-safety-contract/src/lib.rs",
            "pub const MIN_DEADMAN_MS: u32 = 5_000;\npub const MAX_DEADMAN_MS: u32 = 30_000;\n",
        );
        let ok_report = check_kernel_validation_bounds(tmp_ok.path());
        assert!(
            ok_report.passed,
            "valid fixture must pass check_kernel_validation_bounds: {ok_report:?}"
        );

        // Fail path: missing deadman_min_ms / deadman_max_ms.
        let tmp_missing_dm = TempDir::new().unwrap();
        write_file(tmp_missing_dm.path(), KERNEL_VALIDATION_REL_PATH, &live_val);
        write_file(tmp_missing_dm.path(), VALIDATION_GEN_REL_PATH, &live_gen);
        write_file(
            tmp_missing_dm.path(),
            "tools/ucc-safety-contract/src/lib.rs",
            "pub const MAX_FAN_DUTY_RAW: u8 = 200;\n",
        );
        let missing_dm = check_kernel_validation_bounds(tmp_missing_dm.path());
        assert!(
            !missing_dm.passed
                && missing_dm
                    .violations
                    .iter()
                    .any(|v| v.contains("deadman_min_ms"))
                && missing_dm
                    .violations
                    .iter()
                    .any(|v| v.contains("deadman_max_ms")),
            "missing deadman_min_ms/deadman_max_ms must be rejected: {missing_dm:?}"
        );

        // Fail path: contract tightens MAX_FAN_DUTY_RAW below validation_gen.rs value.
        let tmp_tight = TempDir::new().unwrap();
        write_file(tmp_tight.path(), KERNEL_VALIDATION_REL_PATH, &live_val);
        write_file(tmp_tight.path(), VALIDATION_GEN_REL_PATH, &live_gen);
        write_file(
            tmp_tight.path(),
            "tools/ucc-safety-contract/src/lib.rs",
            "pub const MIN_DEADMAN_MS: u32 = 5_000;\npub const MAX_DEADMAN_MS: u32 = 30_000;\npub const MAX_FAN_DUTY_RAW: u8 = 150;\n",
        );
        let tight_report = check_kernel_validation_bounds(tmp_tight.path());
        assert!(
            !tight_report.passed,
            "tightened contract bound exceeded by validation must fail: {tight_report:?}"
        );
    }

    #[test]
    fn round11_run_arch_check_and_phase2_check_fixture_repos() {
        // run_arch_check pass fixture.
        let tmp_pass = TempDir::new().unwrap();
        for rel in CLOCK_HYGIENE_TARGETS {
            write_file(
                tmp_pass.path(),
                &format!("{rel}/lib.rs"),
                "pub fn ok() {}\n",
            );
        }
        write_file(
            tmp_pass.path(),
            "Cargo.lock",
            "version = 3\n\n[[package]]\nname = \"ucc-core\"\nversion = \"0.1.0\"\n",
        );
        let pass_report = run_arch_check(tmp_pass.path());
        assert!(
            pass_report.passed
                && pass_report.clock_hygiene.passed
                && pass_report.no_sim_deps_in_prod_lock.passed,
            "clean fixture must pass run_arch_check: {pass_report:?}"
        );

        // run_arch_check fail fixture (clock violation + forbidden sim dep).
        let tmp_fail = TempDir::new().unwrap();
        for rel in CLOCK_HYGIENE_TARGETS {
            write_file(
                tmp_fail.path(),
                &format!("{rel}/lib.rs"),
                "pub fn ok() {}\n",
            );
        }
        write_file(
            tmp_fail.path(),
            "crates/uccd/src/lib.rs",
            "pub fn bad() { let _ = std::time::Instant::now(); }\n",
        );
        write_file(
            tmp_fail.path(),
            "Cargo.lock",
            "version = 3\n\n[[package]]\nname = \"proptest\"\nversion = \"1.0.0\"\n",
        );
        let fail_report = run_arch_check(tmp_fail.path());
        assert!(
            !fail_report.passed
                && !fail_report.clock_hygiene.passed
                && !fail_report.no_sim_deps_in_prod_lock.passed,
            "dirty fixture must fail run_arch_check: {fail_report:?}"
        );

        // run_phase2_check fail-closed fixture.
        let tmp_p2 = TempDir::new().unwrap();
        let p2_report = run_phase2_check(tmp_p2.path());
        assert!(
            !p2_report.passed
                && !p2_report.safety_contract_isolation.passed
                && !p2_report.safety_contract_citations.passed
                && !p2_report.validation_gen_zero_diff.passed
                && !p2_report.kernel_validation_bounds.passed,
            "empty fixture must fail closed on all 4 gates in run_phase2_check: {p2_report:?}"
        );
    }

    #[test]
    fn round11_live_repo_arch_check_invariants() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .expect("resolve repo root from CARGO_MANIFEST_DIR");

        let lock_report = check_no_sim_deps_in_prod_lock(repo_root);
        assert!(
            lock_report.passed,
            "live repo Cargo.lock must contain zero sim/UI deps: {lock_report:?}"
        );

        let iso_report = check_safety_contract_isolation(repo_root);
        assert!(
            iso_report.passed,
            "live repo safety contract epistemic isolation must pass: {iso_report:?}"
        );

        let cit_report = check_safety_contract_citations(repo_root);
        assert!(
            cit_report.passed,
            "live repo safety contract citations must pass: {cit_report:?}"
        );

        let bounds_report = check_kernel_validation_bounds(repo_root);
        assert!(
            bounds_report.passed,
            "live repo kernel validation bounds must pass: {bounds_report:?}"
        );

        let baseline_report = run_baseline_check(repo_root);
        assert!(
            baseline_report.passed,
            "live repo baseline check must pass: {baseline_report:?}"
        );

        let clock_report = check_clock_hygiene(repo_root);
        assert!(
            clock_report.error.is_none() && clock_report.files_scanned > 0,
            "live repo CLOCK_HYGIENE scan must succeed without I/O errors: {clock_report:?}"
        );
        assert!(
            clock_report.passed && clock_report.violations.is_empty(),
            "live repo CLOCK_HYGIENE must pass with zero violations: {clock_report:?}"
        );
    }

    #[test]
    fn round12_cfg_test_if_let_and_while_let_do_not_mask_following_prod_code() {
        let if_let_src = r#"pub fn f(opt: Option<u32>) {
    #[cfg(test)]
    if let Some(_x) = opt {
        let _ = std::time::Instant::now();
    }
    let _ = std::time::Instant::now();
}
"#;
        let mut violations = Vec::new();
        scan_rust_source_for_instant_now(
            "crates/uccd/src/if_let.rs",
            if_let_src,
            None,
            &std::collections::BTreeSet::new(),
            &mut violations,
        );
        let lines: Vec<usize> = violations.iter().map(|v| v.line).collect();
        assert_eq!(
            lines,
            vec![6],
            "#[cfg(test)] if let must not mask following production Instant::now(): {violations:?}"
        );

        let while_let_src = r#"pub fn g(mut opt: Option<u32>) {
    #[cfg(test)]
    while let Some(_x) = opt.take() {
        let _ = std::time::Instant::now();
    }
    let _ = std::time::Instant::now();
}
"#;
        let mut violations2 = Vec::new();
        scan_rust_source_for_instant_now(
            "crates/uccd/src/while_let.rs",
            while_let_src,
            None,
            &std::collections::BTreeSet::new(),
            &mut violations2,
        );
        let lines2: Vec<usize> = violations2.iter().map(|v| v.line).collect();
        assert_eq!(
            lines2,
            vec![6],
            "#[cfg(test)] while let must not mask following production Instant::now(): {violations2:?}"
        );
    }

    #[test]
    fn round12_type_alias_with_trailing_where_clause_is_tracked() {
        assert!(matches!(
            extract_type_rhs_target("std::time::Instant where T: Copy"),
            Some(TypeRhsTarget::Simple("Instant"))
        ));
        assert!(extract_type_rhs_target("std::time::Instant r#where T: Copy").is_none());

        let tmp = TempDir::new().unwrap();
        write_file(
            tmp.path(),
            "crates/uccd/src/lib.rs",
            r#"type ClockAlias<T> = std::time::Instant where T: Copy;
pub fn bad() {
    let _ = ClockAlias::<u8>::now();
}
"#,
        );
        let mut violations = Vec::new();
        let report = check_clock_hygiene(tmp.path());
        violations.extend(report.violations);
        assert!(
            violations.iter().any(|v| v.line == 3),
            "type alias with trailing `where` clause must still be flagged: {violations:?}"
        );
    }

    #[test]
    fn round12_parenthesized_instant_now_preserves_paren_depth() {
        let src = r#"use std::time::Instant;

fn helper() {
    let _ = (Instant)::now(); // CLOCK_HYGIENE: test exemption
}

pub struct RealClock;
pub trait Clock {
    fn now(&self) -> Instant;
}
impl Clock for RealClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}
"#;
        let mut violations = Vec::new();
        scan_rust_source_for_instant_now(
            REAL_CLOCK_TRAITS_REL_PATH,
            src,
            None,
            &std::collections::BTreeSet::new(),
            &mut violations,
        );
        let lines: Vec<usize> = violations.iter().map(|v| v.line).collect();
        assert_eq!(
            lines,
            vec![4],
            "(Instant)::now() on line 4 must be caught without desyncing paren_depth for impl Clock for RealClock on line 13: {violations:?}"
        );
    }

    #[test]
    fn round12_preloaded_safety_contract_and_validation_gen_nonzero_exit() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .expect("resolve repo root from CARGO_MANIFEST_DIR");

        // 1. Live repo: preload_safety_contract_src returns Some(...) and Gates 1, 2, 4 pass with preloaded src.
        let preloaded = preload_safety_contract_src(repo_root)
            .expect("live repo preload_safety_contract_src must return Some");
        assert!(
            !preloaded.is_empty(),
            "preloaded safety contract sources must be non-empty"
        );
        let g1 = check_safety_contract_isolation_with_preloaded(repo_root, Some(&preloaded));
        assert!(
            g1.passed,
            "Gate 1 with preloaded contract src must pass on live repo: {g1:?}"
        );
        let g2 = check_safety_contract_citations_with_preloaded(repo_root, Some(&preloaded));
        assert!(
            g2.passed,
            "Gate 2 with preloaded contract src must pass on live repo: {g2:?}"
        );
        let g4 = check_kernel_validation_bounds_with_preloaded(repo_root, Some(&preloaded));
        assert!(
            g4.passed,
            "Gate 4 with preloaded contract src must pass on live repo: {g4:?}"
        );

        // 2. Fixture repo: preloaded paths also detect violations in Gates 1, 2, and 4.
        let live_val = fs::read_to_string(repo_root.join(KERNEL_VALIDATION_REL_PATH))
            .expect("read live validation.rs");
        let live_gen = fs::read_to_string(repo_root.join(VALIDATION_GEN_REL_PATH))
            .expect("read live validation_gen.rs");
        let tmp_bad = TempDir::new().unwrap();
        write_file(
            tmp_bad.path(),
            "tools/ucc-safety-contract/Cargo.toml",
            "[package]\nname = \"ucc-safety-contract\"\nversion = \"0.1.0\"\n",
        );
        write_file(
            tmp_bad.path(),
            "tools/ucc-safety-contract/src/lib.rs",
            "pub const MIN_DEADMAN_MS: u32 = 5_000;\npub const MAX_DEADMAN_MS: u32 = 30_000;\npub const MAX_FAN_DUTY_RAW: u8 = 150;\npub const BAD_PATH: &str = \"crates/ucc-hardware\";\n",
        );
        write_file(tmp_bad.path(), KERNEL_VALIDATION_REL_PATH, &live_val);
        write_file(tmp_bad.path(), VALIDATION_GEN_REL_PATH, &live_gen);
        let bad_preloaded = preload_safety_contract_src(tmp_bad.path())
            .expect("fixture preload_safety_contract_src must return Some");
        assert_eq!(bad_preloaded.len(), 1);
        let bad_g1 =
            check_safety_contract_isolation_with_preloaded(tmp_bad.path(), Some(&bad_preloaded));
        assert!(
            !bad_g1.passed,
            "Gate 1 preloaded path must flag forbidden path reference: {bad_g1:?}"
        );
        let bad_g2 =
            check_safety_contract_citations_with_preloaded(tmp_bad.path(), Some(&bad_preloaded));
        assert!(
            !bad_g2.passed,
            "Gate 2 preloaded path must flag missing hardware citations: {bad_g2:?}"
        );
        let bad_g4 =
            check_kernel_validation_bounds_with_preloaded(tmp_bad.path(), Some(&bad_preloaded));
        assert!(
            !bad_g4.passed,
            "Gate 4 preloaded path must flag tightened contract bound exceeded by validation: {bad_g4:?}"
        );

        // 3. check_validation_gen_zero_diff non-zero exit path (fast, no rebuild, isolated TempDir).
        let tmp_drift = TempDir::new().unwrap();
        write_file(
            tmp_drift.path(),
            "tools/Cargo.toml",
            "[workspace]\nmembers = []\n",
        );
        write_file(tmp_drift.path(), "tools/Cargo.lock", "version = 3\n");
        write_file(
            tmp_drift.path(),
            SPEC_GEN_MANIFEST_REL_PATH,
            "[package]\nname = \"ucc-spec-gen\"\nversion = \"0.1.0\"\n",
        );
        write_file(
            tmp_drift.path(),
            VALIDATION_GEN_REL_PATH,
            "// drifted generated file\n",
        );
        let drift_report = check_validation_gen_zero_diff(tmp_drift.path());
        assert!(
            !drift_report.passed
                && drift_report.error.is_none()
                && drift_report
                    .violations
                    .iter()
                    .any(|v| v.contains("ucc-spec-gen --check failed")),
            "non-zero exit from cargo run -p ucc-spec-gen must fail with violation: {drift_report:?}"
        );
    }

    #[test]
    fn round13_instant_now_const_generic_brace_arguments() {
        let src = r#"
type MyInst<const N: usize> = std::time::Instant;

pub fn check_calls() {
    let _ = MyInst::<{ 1 }>::now();
    let _ = <MyInst<{ 1 }>>::now();
}
"#;
        let preprocessed = preprocess_rust_source(src, true, true);
        let mut pairs = Vec::new();
        collect_instant_alias_pairs(&preprocessed, &mut pairs);
        let aliases = resolve_instant_aliases(&pairs);
        assert!(
            aliases.contains("MyInst"),
            "MyInst must resolve as an Instant alias: {aliases:?}"
        );
        let mut violations = Vec::new();
        scan_rust_source_for_instant_now(
            "crates/uccd/src/test.rs",
            src,
            None,
            &aliases,
            &mut violations,
        );
        assert_eq!(
            violations.len(),
            2,
            "both MyInst::<{{ 1 }}>::now() and <MyInst<{{ 1 }}>>::now() must be flagged: {violations:?}"
        );
    }

    #[test]
    fn round13_instant_alias_const_generic_default_and_rhs_braces() {
        let src = r#"
type Id<const B: bool, T> = T;
type DefaultInst<const N: usize = { if 2 > 1 { 1 } else { 0 } }> = std::time::Instant;
type RhsInst = Id<{ 1 < 2 }, std::time::Instant>;
"#;
        let preprocessed = preprocess_rust_source(src, true, true);
        let mut pairs = Vec::new();
        collect_instant_alias_pairs(&preprocessed, &mut pairs);
        let aliases = resolve_instant_aliases(&pairs);
        assert!(
            aliases.contains("DefaultInst"),
            "const-generic default with `>` and nested braces must resolve DefaultInst: {aliases:?}"
        );
        assert!(
            aliases.contains("RhsInst"),
            "RHS `Id<{{ 1 < 2 }}, std::time::Instant>` must resolve RhsInst: {aliases:?}"
        );
    }

    #[test]
    fn round13_safety_contract_citations_standalone_rejects_include_ident_and_cfg_attr_path() {
        let dir_inc = TempDir::new().expect("tempdir");
        write_file(
            dir_inc.path(),
            "tools/ucc-safety-contract/src/lib.rs",
            r#"
use core::include as inc;
pub enum SafetySource { PhysicalLimit }
pub struct SafetyInvariant { pub source: SafetySource, pub citation: &'static str }
pub const INV: SafetyInvariant = SafetyInvariant {
    source: SafetySource::PhysicalLimit,
    citation: "Intel Core Ultra 200HX Datasheet Vol.1 §5.2 TjMax=105C",
};
"#,
        );
        let rep_inc = check_safety_contract_citations(dir_inc.path());
        assert!(
            !rep_inc.passed
                && rep_inc
                    .violations
                    .iter()
                    .any(|v| v.contains("forbidden in safety-contract sources")),
            "standalone check_safety_contract_citations must reject `include` ident: {rep_inc:?}"
        );

        let dir_cfg = TempDir::new().expect("tempdir");
        write_file(
            dir_cfg.path(),
            "tools/ucc-safety-contract/src/lib.rs",
            r#"
#[cfg_attr(all(), path = "evil.rs")]
mod hidden;
pub enum SafetySource { PhysicalLimit }
pub struct SafetyInvariant { pub source: SafetySource, pub citation: &'static str }
pub const INV: SafetyInvariant = SafetyInvariant {
    source: SafetySource::PhysicalLimit,
    citation: "Intel Core Ultra 200HX Datasheet Vol.1 §5.2 TjMax=105C",
};
"#,
        );
        let rep_cfg = check_safety_contract_citations(dir_cfg.path());
        assert!(
            !rep_cfg.passed
                && rep_cfg
                    .violations
                    .iter()
                    .any(|v| v.contains("forbidden in safety-contract sources")),
            "standalone check_safety_contract_citations must reject cfg_attr path: {rep_cfg:?}"
        );
    }

    #[test]
    fn round13_discover_tools_package_names_rejects_parent_and_root_members() {
        let tmp_parent = TempDir::new().expect("tempdir");
        write_file(
            tmp_parent.path(),
            "tools/Cargo.toml",
            "[workspace]\nmembers = [\"../crates/uccd\"]\n",
        );
        let err_parent = discover_tools_package_names(tmp_parent.path())
            .expect_err("parent-dir workspace member must return Err");
        assert!(
            err_parent.contains("parent/root path components"),
            "unexpected error for parent-dir member: {err_parent}"
        );

        let tmp_root = TempDir::new().expect("tempdir");
        write_file(
            tmp_root.path(),
            "tools/Cargo.toml",
            "[workspace]\nmembers = [\"/abs/member\"]\n",
        );
        let err_root = discover_tools_package_names(tmp_root.path())
            .expect_err("root-dir workspace member must return Err");
        assert!(
            err_root.contains("parent/root path components"),
            "unexpected error for root-dir member: {err_root}"
        );
    }

    #[test]
    fn round14_defaulted_type_param_transparent_instant_aliases() {
        let src = r#"
type Sneaky<T = std::time::Instant> = T;
type MyClock = Sneaky;
type Sneaky2<U, T = std::time::Instant> = T;
type MyClock2 = Sneaky2<()>;

pub fn bad_clocks() {
    let _ = MyClock::now();
    let _ = MyClock2::now();
}
"#;
        let preprocessed = preprocess_rust_source(src, true, true);
        let mut pairs = Vec::new();
        collect_instant_alias_pairs(&preprocessed, &mut pairs);
        let aliases = resolve_instant_aliases(&pairs);
        assert!(
            aliases.contains("MyClock"),
            "defaulted transparent alias `MyClock = Sneaky` must resolve to Instant: {aliases:?}"
        );
        assert!(
            aliases.contains("MyClock2"),
            "defaulted transparent alias `MyClock2 = Sneaky2<()>` must resolve to Instant: {aliases:?}"
        );

        let mut violations = Vec::new();
        scan_rust_source_for_instant_now(
            "crates/uccd/src/defaulted_clock.rs",
            src,
            Some(&preprocessed),
            &aliases,
            &mut violations,
        );
        let lines: Vec<usize> = violations.iter().map(|v| v.line).collect();
        assert_eq!(
            lines,
            vec![8, 9],
            "both MyClock::now() and MyClock2::now() must be flagged: {violations:?}"
        );
    }

    #[test]
    fn round14_safety_contract_citation_shorthand_allows_calls_and_patterns() {
        let src = r#"
pub enum SafetySource { PhysicalLimit }
pub struct SafetyInvariant {
    pub id: &'static str,
    pub source: SafetySource,
    pub citation: &'static str,
}

fn helper(_id: &str, _citation: &str, _source: SafetySource) {}

pub fn inspect(inv: SafetyInvariant, list: Vec<SafetyInvariant>, opt: Option<SafetyInvariant>) {
    let SafetyInvariant { id, citation, source } = inv;
    helper(id, citation, source);
    if let SafetyInvariant { id, citation, .. } = inv {
        helper(id, citation, SafetySource::PhysicalLimit);
    }
    while let Some(SafetyInvariant { id, citation, .. }) = opt {
        helper(id, citation, SafetySource::PhysicalLimit);
        break;
    }
    for SafetyInvariant { id, citation, .. } in list {
        helper(id, citation, SafetySource::PhysicalLimit);
    }
    match inv {
        SafetyInvariant { id, citation, .. } => {
            helper(id, citation, SafetySource::PhysicalLimit);
        }
    }
}

pub fn destructure_param(SafetyInvariant { id, citation, .. }: SafetyInvariant) {
    helper(id, citation, SafetySource::PhysicalLimit);
}
"#;
        let mut violations = Vec::new();
        scan_safety_contract_source("tools/ucc-safety-contract/src/lib.rs", src, &mut violations);
        assert!(
            violations.is_empty(),
            "function calls and pattern destructuring of `citation` must not be flagged as shorthand violations: {violations:?}"
        );

        let bad_src = r#"
pub fn construct(citation: &'static str) -> SafetyInvariant {
    SafetyInvariant { id: "x", citation }
}
"#;
        let mut bad_violations = Vec::new();
        scan_safety_contract_source(
            "tools/ucc-safety-contract/src/lib.rs",
            bad_src,
            &mut bad_violations,
        );
        assert!(
            bad_violations
                .iter()
                .any(|v| v.contains("non-literal field-init shorthand for `citation`")),
            "struct literal field-init shorthand must still be flagged: {bad_violations:?}"
        );
    }

    #[test]
    fn round14_check_validation_gen_zero_diff_pass_path() {
        let tmp = TempDir::new().expect("tempdir");
        write_file(
            tmp.path(),
            SPEC_GEN_MANIFEST_REL_PATH,
            "[package]\nname = \"ucc-spec-gen\"\nversion = \"0.1.0\"\n",
        );
        write_file(
            tmp.path(),
            VALIDATION_GEN_REL_PATH,
            "// generated validation\n",
        );
        write_file(
            tmp.path(),
            "tools/Cargo.toml",
            "[workspace]\nmembers = [\"ucc-spec-gen\"]\n",
        );
        write_file(tmp.path(), "tools/Cargo.lock", "version = 3\n");
        let report =
            check_validation_gen_zero_diff_with_program(tmp.path(), std::ffi::OsStr::new("true"));
        assert!(
            report.passed,
            "zero-diff pass path must report passed == true: {report:?}"
        );
        assert!(
            report.error.is_none(),
            "zero-diff pass path must report error.is_none(): {report:?}"
        );
        assert!(
            report.violations.is_empty(),
            "zero-diff pass path must report empty violations: {report:?}"
        );
    }

    #[test]
    fn round14_count_workspace_crates_rejects_parent_and_root_members_and_excludes() {
        let tmp_parent_member = TempDir::new().expect("tempdir");
        write_file(
            tmp_parent_member.path(),
            "Cargo.toml",
            "[workspace]\nmembers = [\"../outside\"]\n",
        );
        let err = count_workspace_crates(&tmp_parent_member.path().join("Cargo.toml"))
            .expect_err("parent-dir member must return Err");
        assert!(
            err.contains("parent/root path components"),
            "unexpected error for parent-dir member: {err}"
        );

        let tmp_root_member = TempDir::new().expect("tempdir");
        write_file(
            tmp_root_member.path(),
            "Cargo.toml",
            "[workspace]\nmembers = [\"/abs/member\"]\n",
        );
        let err = count_workspace_crates(&tmp_root_member.path().join("Cargo.toml"))
            .expect_err("root-dir member must return Err");
        assert!(
            err.contains("parent/root path components"),
            "unexpected error for root-dir member: {err}"
        );

        let tmp_parent_excl = TempDir::new().expect("tempdir");
        write_file(
            tmp_parent_excl.path(),
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/a\"]\nexclude = [\"../outside\"]\n",
        );
        write_file(
            tmp_parent_excl.path(),
            "crates/a/Cargo.toml",
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\n",
        );
        let err = count_workspace_crates(&tmp_parent_excl.path().join("Cargo.toml"))
            .expect_err("parent-dir exclude must return Err");
        assert!(
            err.contains("parent/root path components"),
            "unexpected error for parent-dir exclude: {err}"
        );

        let tmp_root_excl = TempDir::new().expect("tempdir");
        write_file(
            tmp_root_excl.path(),
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/a\"]\nexclude = [\"/abs/exclude\"]\n",
        );
        write_file(
            tmp_root_excl.path(),
            "crates/a/Cargo.toml",
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\n",
        );
        let err = count_workspace_crates(&tmp_root_excl.path().join("Cargo.toml"))
            .expect_err("root-dir exclude must return Err");
        assert!(
            err.contains("parent/root path components"),
            "unexpected error for root-dir exclude: {err}"
        );
    }

    #[test]
    fn round15_safety_contract_citations_allows_let_and_mut_param_decls_and_rejects_ref_mut() {
        let ok_src = r#"
pub enum SafetySource { PhysicalLimit }
pub struct SafetyInvariant {
    pub id: &'static str,
    pub source: SafetySource,
    pub citation: &'static str,
}

pub fn f(mut citation: &str) -> &str {
    let citation_copy = citation;
    let citation: &str = "Boardview Rev 1.2";
    let mut citation: &str = "Boardview Rev 1.3";
    let _ = (citation_copy, citation);
    citation
}

pub fn g(_id: &str, mut citation: &str) -> &str {
    citation
}
"#;
        let mut ok_violations = Vec::new();
        scan_safety_contract_source(
            "tools/ucc-safety-contract/src/lib.rs",
            ok_src,
            &mut ok_violations,
        );
        assert!(
            ok_violations.is_empty(),
            "let `citation: &str = ...` and `fn f(mut citation: &str)` must not false-positive: {ok_violations:?}"
        );

        let bad_ref_mut = r#"
pub fn bad_ref_mut(inv: &mut SafetyInvariant) {
    let SafetyInvariant { ref mut citation, .. } = *inv;
    let _ = citation;
}
"#;
        let mut ref_mut_violations = Vec::new();
        scan_safety_contract_source(
            "tools/ucc-safety-contract/src/lib.rs",
            bad_ref_mut,
            &mut ref_mut_violations,
        );
        assert!(
            ref_mut_violations
                .iter()
                .any(|v| v.contains("mutable binding/borrow of `citation` is forbidden")),
            "`ref mut citation` must still be rejected: {ref_mut_violations:?}"
        );

        let bad_amp_mut = r#"
pub fn bad_amp_mut(inv: &mut SafetyInvariant) {
    let _ = &mut inv.citation;
}
"#;
        let mut amp_mut_violations = Vec::new();
        scan_safety_contract_source(
            "tools/ucc-safety-contract/src/lib.rs",
            bad_amp_mut,
            &mut amp_mut_violations,
        );
        assert!(
            amp_mut_violations
                .iter()
                .any(|v| v.contains("borrow of `.citation` is forbidden")),
            "`&mut inv.citation` must still be rejected: {amp_mut_violations:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn round15_count_workspace_crates_rejects_symlinked_intermediate_exclude_dir() {
        let tmp = TempDir::new().expect("tempdir");
        write_file(
            tmp.path(),
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/a\"]\nexclude = [\"link_dir/sub\"]\n",
        );
        write_file(
            tmp.path(),
            "crates/a/Cargo.toml",
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\n",
        );
        fs::create_dir_all(tmp.path().join("real_dir/sub")).expect("mkdir real_dir/sub");
        std::os::unix::fs::symlink(tmp.path().join("real_dir"), tmp.path().join("link_dir"))
            .expect("symlink link_dir");

        let err = count_workspace_crates(&tmp.path().join("Cargo.toml"))
            .expect_err("symlinked intermediate directory in [workspace] exclude must return Err");
        assert!(
            err.contains("symlink is forbidden"),
            "unexpected error for symlinked intermediate exclude dir: {err}"
        );
    }

    #[test]
    fn parse_workspace_inventory_json_fails_closed_on_malformed_payloads() {
        assert!(parse_workspace_inventory_json(&serde_json::json!({})).is_err());
        assert!(parse_workspace_inventory_json(&serde_json::json!({
            "workspace_root": "/tmp/ws",
            "packages": []
        }))
        .is_err());
        assert!(parse_workspace_inventory_json(&serde_json::json!({
            "workspace_root": "/tmp/ws",
            "packages": [{"name": "a"}]
        }))
        .is_err());
    }

    #[test]
    fn load_workspace_inventory_fails_closed_on_missing_manifest() {
        let tmp = TempDir::new().expect("tempdir");
        let missing = tmp.path().join("Cargo.toml");
        assert!(load_workspace_inventory(&missing).is_err());
    }

    #[test]
    fn clock_boundary_adapter_rel_points_to_real_clock_module() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap();
        let adapter_path = repo.join(CLOCK_BOUNDARY_ADAPTER_REL);
        let content = fs::read_to_string(&adapter_path)
            .expect("CLOCK_BOUNDARY_ADAPTER_REL must exist in live repo");
        assert!(
            content.contains("pub struct RealClock"),
            "{CLOCK_BOUNDARY_ADAPTER_REL} must define `pub struct RealClock`"
        );
    }

    #[test]
    fn f52_no_hardcoded_o_nofollow_octal_positive_and_negative() {
        let ok_dir = TempDir::new().expect("tempdir ok");
        write_file(
            ok_dir.path(),
            "crates/demo/src/lib.rs",
            "pub const fn flags() -> i32 { libc::O_NOFOLLOW }\n// comment mentioning 0o400000 is ok\npub const MSG: &str = \"0o400000\";\n",
        );
        let ok_report = check_no_hardcoded_o_nofollow_octal(ok_dir.path());
        assert!(ok_report.passed, "expected pass: {ok_report:?}");
        assert_eq!(ok_report.files_scanned, 1);

        let bad_dir = TempDir::new().expect("tempdir bad");
        write_file(
            bad_dir.path(),
            "crates/demo/src/lib.rs",
            "pub const fn flags() -> i32 { 0o400000 }\n",
        );
        let bad_report = check_no_hardcoded_o_nofollow_octal(bad_dir.path());
        assert!(!bad_report.passed, "expected fail on hardcoded 0o400000");
        assert!(
            bad_report.violations.iter().any(|v| v.contains("0o400000")),
            "expected 0o400000 diagnostic: {:?}",
            bad_report.violations
        );
    }

    #[test]
    fn f52_scan_safety_contract_allows_include_var_rejects_include_macro() {
        let ok_src = r#"
pub enum SafetySource { PhysicalLimit }
pub struct SafetyInvariant { pub source: SafetySource, pub citation: &'static str }
pub fn filter(items: &[u8]) -> bool {
    let include = !items.is_empty();
    include
}
pub const INV: SafetyInvariant = SafetyInvariant {
    source: SafetySource::PhysicalLimit,
    citation: "Intel Core Ultra 200HX Datasheet Vol.1 §5.2 TjMax=105C",
};
"#;
        let mut ok_v = Vec::new();
        scan_safety_contract_source("tools/ucc-safety-contract/src/lib.rs", ok_src, &mut ok_v);
        assert!(
            ok_v.is_empty(),
            "`let include = ...;` must not false-positive: {ok_v:?}"
        );

        for bad_call in [
            r#"include!("evil.rs");"#,
            r#"include ! ("evil.rs");"#,
            r#"std::include!("evil.rs");"#,
            r#"core::include!("evil.rs");"#,
        ] {
            let mut bad_v = Vec::new();
            scan_safety_contract_source(
                "tools/ucc-safety-contract/src/lib.rs",
                bad_call,
                &mut bad_v,
            );
            assert!(
                bad_v.iter().any(|v| v.contains("include!")),
                "`{bad_call}` must be rejected: {bad_v:?}"
            );
        }
    }

    #[test]
    fn f52_parse_all_rust_field_u64_ignores_unrelated_structs() {
        let src = r#"
struct Unrelated { deadman_max_ms: u64 }
pub fn decoy() -> Unrelated {
    Unrelated { deadman_max_ms: 999_999 }
}
pub const BUDGET: DeadmanBudget = DeadmanBudget { deadman_max_ms: 15_000 };
impl Default for SafetyLimits {
    fn default() -> Self {
        Self { deadman_max_ms: 30_000 }
    }
}
"#;
        let vals = parse_all_rust_field_u64(src, "deadman_max_ms");
        assert_eq!(vals, vec![15_000, 30_000]);
    }

    #[test]
    fn r17_check_existing_ancestors_rejects_parent_dir_after_not_found() {
        let tmp = TempDir::new().expect("tempdir");
        let traversal = tmp.path().join("nonexistent").join("..").join("target");
        let err = check_existing_ancestors_no_symlinks(&traversal, "target_dir")
            .expect_err("`nonexistent/../target` must be rejected");
        assert!(
            err.contains("parent-dir traversal"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn f54_baseline_check_rejects_workspace_crate_and_versioned_manifest_mismatch() {
        let dir = TempDir::new().expect("tempdir");
        write_file(dir.path(), "Cargo.toml", &minimal_workspace_toml(12));
        for i in 0..12 {
            write_file(
                dir.path(),
                &format!("crates/c{i}/Cargo.toml"),
                &format!("[package]\nname = \"c{i}\"\nversion = \"0.1.0\"\n"),
            );
        }
        fs::create_dir_all(dir.path().join("kernel/uwcc-rs")).expect("create kernel dir");
        write_file(
            dir.path(),
            PERF_BASELINE_SPEC_REL_PATH,
            valid_baseline_json(),
        );
        let rep = run_baseline_check(dir.path());
        assert!(!rep.passed, "crate count mismatch must fail baseline-check");
        assert!(
            rep.errors
                .iter()
                .any(|e| e.contains("workspace_counts.workspace_crates")),
            "expected workspace_crates mismatch error, got: {:?}",
            rep.errors
        );

        let mismatched_manifests = valid_baseline_json()
            .replace("\"workspace_crates\": 10", "\"workspace_crates\": 12")
            .replace("\"versioned_manifests\": 1", "\"versioned_manifests\": 5");
        write_file(
            dir.path(),
            PERF_BASELINE_SPEC_REL_PATH,
            &mismatched_manifests,
        );
        let rep2 = run_baseline_check(dir.path());
        assert!(
            !rep2.passed,
            "versioned_manifests mismatch must fail baseline-check"
        );
        assert!(
            rep2.errors
                .iter()
                .any(|e| e.contains("workspace_counts.versioned_manifests")),
            "expected versioned_manifests mismatch error, got: {:?}",
            rep2.errors
        );
    }

    #[test]
    fn r18_no_hardcoded_o_nofollow_octal_fails_closed_on_zero_files() {
        let dir = TempDir::new().expect("tempdir");
        fs::create_dir_all(dir.path().join("crates/empty/src")).expect("create empty crate src");
        let report = check_no_hardcoded_o_nofollow_octal(dir.path());
        assert!(!report.passed, "zero scanned files must fail closed");
        assert_eq!(report.files_scanned, 0);
        assert_eq!(
            report.error.as_deref(),
            Some("NO_HARDCODED_O_NOFOLLOW_OCTAL scanned 0 Rust files under crates/*/src")
        );
    }

    #[test]
    fn r18_validate_perf_baseline_schema_checks_crate_sum_arithmetic_consistency() {
        let ten_crates = r#"{ "c0": { "rs_files": 1, "loc": 10, "tests": 1 }, "c1": { "rs_files": 1, "loc": 20, "tests": 1 }, "c2": { "rs_files": 1, "loc": 30, "tests": 1 }, "c3": { "rs_files": 1, "loc": 40, "tests": 1 }, "c4": { "rs_files": 1, "loc": 50, "tests": 1 }, "c5": { "rs_files": 1, "loc": 60, "tests": 2 }, "c6": { "rs_files": 1, "loc": 70, "tests": 2 }, "c7": { "rs_files": 1, "loc": 80, "tests": 2 }, "c8": { "rs_files": 1, "loc": 90, "tests": 2 }, "c9": { "rs_files": 2, "loc": 100, "tests": 3 } }"#;
        let consistent: Value = serde_json::from_str(&valid_baseline_json().replace(
            r#""rust_source_files": 274"#,
            &format!(
                r#""rust_source_files": 11, "rust_loc": 550, "rust_tests": 16, "crates": {ten_crates}"#
            ),
        ))
        .unwrap();
        let ok_errs = validate_perf_baseline_schema(&consistent);
        assert!(
            ok_errs.is_empty(),
            "expected consistent sums and crates.len() to pass: {ok_errs:?}"
        );

        let inconsistent: Value = serde_json::from_str(&valid_baseline_json().replace(
            r#""rust_source_files": 274"#,
            r#""rust_source_files": 9, "rust_loc": 999, "rust_tests": 99, "crates": { "a": { "rs_files": 2, "loc": 100, "tests": 5 }, "b": { "rs_files": 3, "loc": 200, "tests": 7 } }"#,
        ))
        .unwrap();
        let bad_errs = validate_perf_baseline_schema(&inconsistent);
        assert!(
            bad_errs.iter().any(|e| {
                e.contains("workspace_counts.workspace_crates")
                    && e.contains("10")
                    && e.contains("2")
            }),
            "expected workspace_crates vs crates.len() mismatch: {bad_errs:?}"
        );
        assert!(
            bad_errs.iter().any(|e| {
                e.contains("workspace_counts.rust_source_files")
                    && e.contains("9")
                    && e.contains("5")
            }),
            "expected rust_source_files mismatch: {bad_errs:?}"
        );
        assert!(
            bad_errs.iter().any(|e| {
                e.contains("workspace_counts.rust_loc") && e.contains("999") && e.contains("300")
            }),
            "expected rust_loc mismatch: {bad_errs:?}"
        );
        assert!(
            bad_errs.iter().any(|e| {
                e.contains("workspace_counts.rust_tests") && e.contains("99") && e.contains("12")
            }),
            "expected rust_tests mismatch: {bad_errs:?}"
        );
    }

    #[test]
    fn r19_validate_perf_baseline_schema_rejects_crates_len_mismatch_even_when_sums_match() {
        let mismatched_len: Value = serde_json::from_str(
            &valid_baseline_json().replace(
                r#""rust_source_files": 274"#,
                r#""rust_source_files": 5, "rust_loc": 300, "rust_tests": 12, "crates": { "a": { "rs_files": 2, "loc": 100, "tests": 5 }, "b": { "rs_files": 3, "loc": 200, "tests": 7 } }"#,
            ),
        )
        .unwrap();
        let errs = validate_perf_baseline_schema(&mismatched_len);
        assert_eq!(errs.len(), 1, "expected only crates.len() error: {errs:?}");
        assert!(
            errs[0].contains("workspace_counts.workspace_crates")
                && errs[0].contains("10")
                && errs[0].contains("2"),
            "unexpected error: {errs:?}"
        );
    }

    #[test]
    fn r3_validate_perf_baseline_schema_reports_u64_overflow() {
        let overflow_json: Value = serde_json::from_str(&valid_baseline_json().replace(
            r#""rust_source_files": 274"#,
            r#""rust_source_files": 10, "rust_loc": 100, "rust_tests": 5, "crates": { "a": { "rs_files": 18446744073709551615, "loc": 50, "tests": 2 }, "b": { "rs_files": 1, "loc": 50, "tests": 3 } }"#,
        ))
        .unwrap();
        let errs = validate_perf_baseline_schema(&overflow_json);
        assert!(
            errs.iter().any(|e| e
                .contains("Numeric overflow accumulating `workspace_counts.crates.b.rs_files`")),
            "expected checked_add overflow error, got: {errs:?}"
        );
    }

    #[test]
    fn r3_preprocess_cfg_test_handles_multi_bound_where_and_raw_where_ident() {
        // Multi-bound `where` clause inside `impl` must keep `pending_cfg_test` active across `,`
        // so the test-only method body is stripped.
        let src_where = "\
impl Foo {
    #[cfg(test)]
    fn helper<T, U>()
    where
        T: Clone,
        U: std::fmt::Debug,
    {
        let _ = std::time::Instant::now();
    }
    fn prod_fn() {
        let _ = std::time::Instant::now();
    }
}
";
        let stripped_where = preprocess_rust_source(src_where, true, true);
        assert_eq!(
            stripped_where.matches("Instant::now").count(),
            1,
            "multi-bound where clause must strip #[cfg(test)] fn body but keep prod_fn: {stripped_where}"
        );

        // Raw identifier `r#where` in a struct field must NOT set `in_where_clause = true`;
        // the trailing comma must terminate `#[cfg(test)]` so the next production field remains visible.
        let src_raw = "\
struct Fields {
    #[cfg(test)]
    r#where: u32,
    prod: std::time::Instant,
}
";
        let stripped_raw = preprocess_rust_source(src_raw, true, true);
        assert!(
            stripped_raw.contains("prod: std::time::Instant"),
            "raw ident r#where must not mask subsequent production field: {stripped_raw}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn r3_read_regular_to_string_nofollow_rejects_fifo_and_symlink() {
        use std::os::unix::fs::symlink;
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = TempDir::new().unwrap();
        let target = dir.path().join("target.txt");
        fs::write(&target, "hello").unwrap();
        let link = dir.path().join("link.txt");
        symlink(&target, &link).unwrap();

        let sym_err = crate::read_regular_to_string_nofollow(&link)
            .expect_err("symlink must be rejected by O_NOFOLLOW");
        assert!(
            sym_err.raw_os_error() == Some(libc::ELOOP)
                || sym_err.kind() == std::io::ErrorKind::InvalidInput,
            "unexpected symlink error: {sym_err:?}"
        );

        let fifo = dir.path().join("pipe.fifo");
        let mkfifo_status = std::process::Command::new("mkfifo").arg(&fifo).status();
        match mkfifo_status {
            Ok(st) if st.success() => {
                let (tx, rx) = mpsc::channel();
                let fifo_clone = fifo.clone();
                std::thread::spawn(move || {
                    let _ = tx.send(crate::read_regular_to_string_nofollow(&fifo_clone));
                });
                let res = rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("read_regular_to_string_nofollow blocked on FIFO");
                let err = res.expect_err("FIFO must be rejected as non-regular file");
                assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
            }
            Ok(st) => panic!("mkfifo failed with status {st}"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let ci = std::env::var("CI").ok().is_some_and(|v| {
                    let t = v.trim();
                    !t.is_empty()
                        && !t.eq_ignore_ascii_case("0")
                        && !t.eq_ignore_ascii_case("false")
                });
                let req = std::env::var("UCC_REQUIRE_MKFIFO_TESTS")
                    .ok()
                    .is_some_and(|v| {
                        let t = v.trim();
                        !t.is_empty()
                            && !t.eq_ignore_ascii_case("0")
                            && !t.eq_ignore_ascii_case("false")
                    });
                assert!(
                    !ci && !req,
                    "mkfifo required in CI / UCC_REQUIRE_MKFIFO_TESTS=1: {e}"
                );
            }
            Err(e) => panic!("failed to invoke mkfifo: {e}"),
        }
    }

    #[test]
    fn round8_citation_read_only_calls_before_block_do_not_false_positive() {
        let src = r#"
            fn check_all(inv: &SafetyInvariant) {
                let mut n = 0;
                if check(inv.citation) { let x = 1; n += x; }
                while cond(inv.citation) { n = n + 1; break; }
                for _ in split(inv.citation) { let y = 2; n += y; }
                let _ = n;
            }
        "#;
        let mut violations = Vec::new();
        let (_, _, count) = scan_safety_contract_source("test.rs", src, &mut violations);
        assert_eq!(count, 0);
        assert!(
            violations.is_empty(),
            "read-only calls before blocks must not trigger destructuring assignment false positives: {violations:?}"
        );
    }

    #[test]
    fn round9_citation_destructuring_handles_underscore_raw_idents_and_avoids_named_arg_index_method_fps(
    ) {
        // Must detect destructuring with `_in` and `r#in`.
        let bad_src = r#"
            fn bad(inv: &mut SafetyInvariant) {
                let mut _in = 0;
                let mut r#in = 0;
                (inv.citation, _in) = ("", 0);
                (inv.citation, r#in) = ("", 0);
                [inv.citation] = [""];
            }
        "#;
        let mut bad_violations = Vec::new();
        let (_, _, bad_count) = scan_safety_contract_source("bad.rs", bad_src, &mut bad_violations);
        assert_eq!(
            bad_count, 3,
            "expected all 3 destructuring assignments to be flagged, got: {bad_violations:?}"
        );

        // Must NOT false-positive on named macro args, map indexing, or method-result field writes.
        let good_src = r#"
            fn good(inv: &SafetyInvariant, map: &mut std::collections::HashMap<&str, i32>, cache: &mut Cache) {
                let _s = format!("{a} {b}", a = inv.citation, b = 1);
                tracing::info!(citation = inv.citation, code = 42);
                map[inv.citation] = 1;
                cache.get_mut(inv.citation).field = 1;
            }
        "#;
        let mut good_violations = Vec::new();
        let (_, _, good_count) =
            scan_safety_contract_source("good.rs", good_src, &mut good_violations);
        assert_eq!(good_count, 0);
        assert!(
            good_violations.is_empty(),
            "named args, map indexing, and method-result field writes must not false-positive: {good_violations:?}"
        );
    }

    #[test]
    fn round9_deadman_max_gen_jump_missing_and_duplicate_reported_exactly_once() {
        let base_gen = concat!(
            "pub const UWCC_SMRW_MAX_LEN: usize = 64;\n",
            "pub const UWCC_SMRW_TABLE_LIMIT: usize = 16;\n",
            "pub const UWCC_PWUP_MAX_LEVEL: u8 = 3;\n",
            "pub const UWCC_PWBT_MAX_WATTS: u16 = 800;\n",
            "pub const UWCC_PWDB_MAX_WATTS: u16 = 400;\n",
            "pub const UWCC_FAN_DUTY_MAX_RAW: u8 = 200;\n",
            "pub const UWCC_DEADMAN_MIN_MS: u32 = 8000;\n",
            "pub const UWCC_DEADMAN_MAX_MS: u32 = 20000;\n",
            "pub const UWCC_DEADMAN_DEFAULT_MS: u32 = 10000;\n",
            "pub const EC_READ_ADDR_MIN: u16 = 0x0400;\n",
            "pub const EC_READ_ADDR_MAX: u16 = 0x18FF;\n",
            "pub const UWCC_MUX_MODE_MIN: u8 = 1;\n",
            "pub const UWCC_MUX_MODE_MAX: u8 = 4;\n",
            "pub(crate) const fn ec_write_clear_mask_gen(addr: u16) -> u8 {\n",
            "    match addr { 0x07B9 => 0x80, 0x07C5 => 0x10, _ => 0x00 }\n",
            "}\n",
        );
        let bounds = KernelSafetyBounds::default();

        // 1. Missing UWCC_DEADMAN_MAX_GEN_JUMP -> exactly 1 violation.
        let (missing_v, _) = validate_kernel_validation_source_with_gen_vals(
            VALIDATION_GEN_REL_PATH,
            "ec_write_clear_mask_gen",
            base_gen,
            bounds,
            None,
        );
        assert_eq!(
            missing_v
                .iter()
                .filter(|v| v.contains("UWCC_DEADMAN_MAX_GEN_JUMP"))
                .count(),
            1,
            "expected exactly 1 missing violation for UWCC_DEADMAN_MAX_GEN_JUMP, got: {missing_v:?}"
        );

        // 2. Duplicated (re-exported AND redefined) UWCC_DEADMAN_MAX_GEN_JUMP -> exactly 1 violation.
        let full_gen = format!("{base_gen}pub const UWCC_DEADMAN_MAX_GEN_JUMP: u32 = 4;\n");
        let (gen_v, gen_vals) = validate_kernel_validation_source_with_gen_vals(
            VALIDATION_GEN_REL_PATH,
            "ec_write_clear_mask_gen",
            &full_gen,
            bounds,
            None,
        );
        assert!(gen_v.is_empty(), "expected clean full_gen, got: {gen_v:?}");

        let dup_val = concat!(
            "pub use super::validation_gen::{\n",
            "    UWCC_SMRW_MAX_LEN, UWCC_SMRW_TABLE_LIMIT, UWCC_PWUP_MAX_LEVEL,\n",
            "    UWCC_PWBT_MAX_WATTS, UWCC_PWDB_MAX_WATTS, UWCC_FAN_DUTY_MAX_RAW,\n",
            "    UWCC_DEADMAN_MIN_MS, UWCC_DEADMAN_MAX_MS, UWCC_DEADMAN_DEFAULT_MS,\n",
            "    UWCC_DEADMAN_MAX_GEN_JUMP, EC_READ_ADDR_MIN, EC_READ_ADDR_MAX,\n",
            "    UWCC_MUX_MODE_MIN, UWCC_MUX_MODE_MAX,\n",
            "};\n",
            "pub const UWCC_DEADMAN_MAX_GEN_JUMP: u32 = 4;\n",
            "pub(crate) const fn ec_write_clear_mask(addr: u16) -> u8 {\n",
            "    super::validation_gen::ec_write_clear_mask_gen(addr)\n",
            "}\n",
        );
        let (dup_v, _) = validate_kernel_validation_source_with_gen_vals(
            KERNEL_VALIDATION_REL_PATH,
            "ec_write_clear_mask",
            dup_val,
            bounds,
            Some(&gen_vals),
        );
        assert_eq!(
            dup_v
                .iter()
                .filter(|v| v.contains("UWCC_DEADMAN_MAX_GEN_JUMP"))
                .count(),
            1,
            "expected exactly 1 duplicate violation for UWCC_DEADMAN_MAX_GEN_JUMP, got: {dup_v:?}"
        );

        // 3. Parse error (`Some(Err(_))`, e.g. redefined twice in one module) -> exactly 1 violation.
        let dup_in_same_file = format!(
            "{base_gen}pub const UWCC_DEADMAN_MAX_GEN_JUMP: u32 = 4;\npub const UWCC_DEADMAN_MAX_GEN_JUMP: u32 = 4;\n"
        );
        let (err_v, _) = validate_kernel_validation_source_with_gen_vals(
            VALIDATION_GEN_REL_PATH,
            "ec_write_clear_mask_gen",
            &dup_in_same_file,
            bounds,
            None,
        );
        assert_eq!(
            err_v
                .iter()
                .filter(|v| v.contains("UWCC_DEADMAN_MAX_GEN_JUMP"))
                .count(),
            1,
            "expected exactly 1 parse-error violation for UWCC_DEADMAN_MAX_GEN_JUMP, got: {err_v:?}"
        );
    }

    #[test]
    fn round10_citation_destructuring_nested_struct_kw_array_and_postfix_deref_edge_cases() {
        // Must catch nested struct destructuring after closed tuple/array/struct, keyword-prefixed
        // array destructuring, and tuple-struct destructuring.
        let bad_src = r#"
            fn bad(inv: &mut SafetyInvariant, s: S, t: T, w: Wrapper) {
                let (mut a, mut y) = (0, 0);
                ((inv.citation), S { a }) = ("", s);
                ([inv.citation], S { a }) = ([""], s);
                (S { x: inv.citation }, T { y }) = (s, t);
                Wrapper(inv.citation) = w;
                match [inv.citation] = [""] { () => {} }
                loop { break [inv.citation] = [""]; }
                return [inv.citation] = [""];
            }
        "#;
        let mut bad_violations = Vec::new();
        let (_, _, bad_count) = scan_safety_contract_source("bad.rs", bad_src, &mut bad_violations);
        assert_eq!(
            bad_count, 7,
            "expected all 7 destructuring assignments to be flagged, got: {bad_violations:?}"
        );

        // Must NOT false-positive on nested indexing, postfix indexing, dereferenced method calls,
        // or `as`-cast conditions before blocks.
        let good_src = r#"
            fn good(inv: &SafetyInvariant, map: &mut Map, table: &mut Table, cache: &mut Cache) {
                map[foo(inv.citation)] = 1;
                map[(inv.citation)] = 1;
                map[[inv.citation]] = 1;
                table.row_mut(inv.citation)[0] = 1;
                foo(inv.citation)[0] = 1;
                *cache.get_mut(inv.citation) = 1;
                if check(inv.citation) as bool { let x = 1; let _ = x; }
            }
        "#;
        let mut good_violations = Vec::new();
        let (_, _, good_count) =
            scan_safety_contract_source("good.rs", good_src, &mut good_violations);
        assert_eq!(good_count, 0);
        assert!(
            good_violations.is_empty(),
            "nested indexing, postfix indexing, method deref, and as-cast must not false-positive: {good_violations:?}"
        );
    }

    #[test]
    fn round11_citation_enclosing_just_closed_paren_mut_borrow_turbofish_and_deref_calls() {
        let bad_src = r#"
            fn bad(
                inv: &mut SafetyInvariant,
                items: &mut [Item],
                matrix: &mut [[u32; 2]; 2],
                s: S<u8>,
                arr: &mut [u32],
                i: u32,
            ) {
                let mut a = 0;
                (inv.citation, items[0].flag) = ("", true);
                (inv.citation, matrix[0][1]) = ("", 1);
                ((inv.citation,), items[0].flag) = (("",), true);
                let _p = &mut (inv.citation);
                let _q = &mut ((inv.citation));
                let _raw = &raw mut (inv.citation);
                let _ptr = std::ptr::addr_of_mut!((inv.citation));
                (inv.citation, S::<u8> { a }) = ("", s);
                (inv.citation, arr[i as usize]) = ("", 1);
                (inv.citation, arr[i as usize + 1]) = ("", 1);
            }
        "#;
        let mut bad_violations = Vec::new();
        let (_, _, bad_count) = scan_safety_contract_source("bad.rs", bad_src, &mut bad_violations);
        assert_eq!(
            bad_count, 10,
            "expected all 10 Round 11 bypass patterns to be flagged, got: {bad_violations:?}"
        );

        let good_src = r#"
            fn good(inv: &SafetyInvariant, cache: &mut Cache) {
                *cache.get_mut::<str>(inv.citation) = 1;
                *get_mut(cache, inv.citation) = 1;
                *Cache::get_mut(cache, inv.citation) = 1;
                *Cache::<str>::get_mut::<u32>(cache, inv.citation) = 1;
            }
        "#;
        let mut good_violations = Vec::new();
        let (_, _, good_count) =
            scan_safety_contract_source("good.rs", good_src, &mut good_violations);
        assert_eq!(good_count, 0);
        assert!(
            good_violations.is_empty(),
            "dereferenced free/associated/turbofish calls must not false-positive: {good_violations:?}"
        );
    }

    #[test]
    fn round12_citation_turbofish_arrow_nested_raw_addr_of_mut_and_paren_deref() {
        let bad_src = r#"
            fn bad(inv: &mut SafetyInvariant, s: S<u8>, arr: &mut [u32], a: u32, b: u32) {
                let mut x = 0;
                (inv.citation, S::<fn() -> u8> { a: x }) = ("", s);
                (inv.citation, (S::<'_> { a: x }, x)) = ("", (s, 1));
                (inv.citation, (S::<[u8; 4]> { a: x }, x)) = ("", (s, 1));
                let _p1 = &mut inv.r#citation;
                let _p2 = &mut (inv.r#citation);
                let _p3 = &raw mut (inv.r#citation);
                let _p4 = std::ptr::addr_of_mut!((inv.r#citation));
                let _p5 = std::ptr::addr_of_mut![inv.citation];
                let _p6 = std::ptr::addr_of_mut![(inv.citation)];
                let _p7 = std::ptr::addr_of_mut!{inv.citation};
                (inv.citation, arr[(a == b) as usize]) = ("", 1);
            }
        "#;
        let mut bad_violations = Vec::new();
        let (_, _, bad_count) = scan_safety_contract_source("bad.rs", bad_src, &mut bad_violations);
        assert_eq!(
            bad_count, 11,
            "expected all 11 Round 12 bypass patterns to be flagged, got: {bad_violations:?}"
        );

        let good_src = r#"
            fn good(inv: &SafetyInvariant, cache: &mut Cache) {
                *cache.get_mut::<fn() -> u32>(inv.citation) = 1;
                *Cache::<fn() -> u32>::get_mut(cache, inv.citation) = 1;
                *(get_mut(cache, inv.citation)) = 1;
                *(Cache::get_mut(cache, inv.citation)) = 1;
            }
        "#;
        let mut good_violations = Vec::new();
        let (_, _, good_count) =
            scan_safety_contract_source("good.rs", good_src, &mut good_violations);
        assert_eq!(good_count, 0);
        assert!(
            good_violations.is_empty(),
            "arrow turbofish and parenthesized deref calls must not false-positive: {good_violations:?}"
        );
    }

    #[test]
    fn round13_citation_raw_receiver_const_generic_turbofish_and_indirect_call() {
        let bad_src = r#"
            fn bad(r#type: &mut SafetyInvariant, s: S<true>, holder: &mut Holder) {
                let mut x = 0;
                let _p1 = &mut r#type.citation;
                let _p2 = &raw mut r#type.citation;
                let _p3 = &mut (r#type.citation);
                let _p4 = &mut holder.r#in.citation;
                let _p5 = std::ptr::addr_of_mut!((r#type.citation));
                let _p6 = &mut Mod::get_inv().citation;
                let _p7 = &mut *(r#type.citation);
                let _p8 = std::ptr::addr_of_mut ! (r#type.citation);
                (r#type.citation, S::<{ 2 > 1 }> { a: x }) = ("", s);
                (r#type.citation, S::<{ 1 < 2 }> { a: x }) = ("", s);
                (r#type.citation, S::<{ match 0 { _ => 1 } }> { a: x }) = ("", s);
                *(r#type.citation) = "";
            }
        "#;
        let mut bad_violations = Vec::new();
        let (_, _, bad_count) = scan_safety_contract_source("bad.rs", bad_src, &mut bad_violations);
        assert_eq!(
            bad_count, 12,
            "expected all 12 Round 13 bypass patterns to be flagged, got: {bad_violations:?}"
        );

        let good_src = r#"
            fn good(inv: &SafetyInvariant, cache: &mut Cache, handlers: &[fn(&str) -> &mut u32]) {
                *cache.get_mut::<{ 2 > 1 }>(inv.citation) = 1;
                *Cache::<{ 2 > 1 }>::get_mut(cache, inv.citation) = 1;
                let _p = std::ptr::addr_of_mut!(*foo(inv.citation));
                *get_mut_fn()(inv.citation) = 1;
                *handlers[0](inv.citation) = 1;
            }
        "#;
        let mut good_violations = Vec::new();
        let (_, _, good_count) =
            scan_safety_contract_source("good.rs", good_src, &mut good_violations);
        assert_eq!(good_count, 0);
        assert!(
            good_violations.is_empty(),
            "const-generic turbofish, addr_of_mut call arg, and indirect calls must not false-positive: {good_violations:?}"
        );
    }

    #[test]
    fn round14_citation_array_len_turbofish_receiver_turbofish_and_macro_arg() {
        let bad_src = r#"
            fn bad(inv: &mut SafetyInvariant, s: S<[u8; 4]>, holder: &mut Holder) {
                let mut x = 0;
                (inv.citation, S::<[u8; 8 >> 1]> { a: x }) = ("", s);
                (inv.citation, S::<[u8; 1 << 2]> { a: x }) = ("", s);
                (inv.citation, S::<[u8; (2 > 1) as usize]> { a: x }) = ("", s);
                let _p1 = &mut Mod::get_inv::<u8>().citation;
                let _p2 = &mut Mod::<u8>::get_inv().citation;
                let _p3 = &mut holder.get_mut::<u8>().citation;
                let _p4 = &raw mut Mod::get_inv::<[u8; 8 >> 1]>().citation;
            }
        "#;
        let mut bad_violations = Vec::new();
        let (_, _, bad_count) = scan_safety_contract_source("bad.rs", bad_src, &mut bad_violations);
        assert_eq!(
            bad_count, 7,
            "expected all 7 Round 14 bypass patterns to be flagged, got: {bad_violations:?}"
        );

        let good_src = r#"
            fn good(inv: &SafetyInvariant, cache: &mut Cache) {
                *cache.get_mut::<[u8; 8 >> 1]>(inv.citation) = 1;
                *cache.get_mut::<[u8; 1 << 2]>(inv.citation) = 1;
                *Cache::<[u8; 8 >> 1]>::get_mut(cache, inv.citation) = 1;
                let _p = std::ptr::addr_of_mut!(*my_macro!(inv.citation));
            }
        "#;
        let mut good_violations = Vec::new();
        let (_, _, good_count) =
            scan_safety_contract_source("good.rs", good_src, &mut good_violations);
        assert_eq!(good_count, 0);
        assert!(
            good_violations.is_empty(),
            "array-len turbofish and macro arg inside addr_of_mut must not false-positive: {good_violations:?}"
        );
    }

    #[test]
    fn round15_ufcs_try_macro_receiver_deref_macro_and_clock_hygiene_array_len() {
        let bad_src = r#"
            fn bad(holder: &mut Holder) -> Result<(), ()> {
                let _p1 = &mut <Holder as GetInv>::get_inv(holder).citation;
                let _p2 = &raw mut <Holder as GetInv>::get_inv(holder).citation;
                let _p3 = &mut <Holder>::get_inv(holder).citation;
                let _p4 = std::ptr::addr_of_mut!((<Holder as GetInv>::get_inv(holder).citation));
                let _p5 = &mut holder.get_opt()?.citation;
                let _p6 = &raw mut holder.get_opt()?.citation;
                let _p7 = &mut get_inv_mac!(holder).citation;
                Ok(())
            }
        "#;
        let mut bad_violations = Vec::new();
        let (_, _, bad_count) = scan_safety_contract_source("bad.rs", bad_src, &mut bad_violations);
        assert_eq!(
            bad_count, 7,
            "expected all 7 Round 15 UFCS/try/macro receiver patterns to be flagged, got: {bad_violations:?}"
        );

        let good_src = r#"
            fn good(inv: &SafetyInvariant) {
                *slot_mac!(inv.citation) = 1;
                *path::slot_mac!(inv.citation) = 1;
                *slot_mac![inv.citation] = 1;
            }
        "#;
        let mut good_violations = Vec::new();
        let (_, _, good_count) =
            scan_safety_contract_source("good.rs", good_src, &mut good_violations);
        assert_eq!(good_count, 0);
        assert!(
            good_violations.is_empty(),
            "dereferenced macro calls must not false-positive: {good_violations:?}"
        );

        let dir = TempDir::new().expect("tempdir");
        write_file(
            dir.path(),
            "crates/ucc-core/src/round15_clock_array_len.rs",
            concat!(
                "pub trait Project { type Out; }
",
                "impl Project for [u8; 8 >> 1] { type Out = std::time::Instant; }
",
                "pub type ClockR = <[u8; 8 >> 1] as Project>::Out;
",
                "pub type ClockL = <[u8; 1 << 2] as Project>::Out;
",
                "pub fn a() {
",
                "    let _ = ClockR::now();
",
                "    let _ = ClockL::now();
",
                "}
",
                "impl Trait<[u8; (1 < 2) as usize]> for std::time::Instant {
",
                "    fn f() { let _ = Self::now(); }
",
                "}
",
            ),
        );
        let clock_report = check_clock_hygiene(dir.path());
        assert!(!clock_report.passed);
        assert!(
            clock_report.violations.len() >= 3,
            "expected CLOCK_HYGIENE to catch array-len shift/comparison aliases & impl Self::now, got: {:?}",
            clock_report.violations
        );
    }

    #[test]
    fn round30_pub_const_isolation_let_else_if_expr_transparent_override_and_guard() {
        // R2-P1-1: Private FileConstStatic seed must not leak into PubConstStatic return set.
        let rc_names: std::collections::BTreeSet<String> =
            ["RealClock".to_string()].into_iter().collect();
        let empty = std::collections::BTreeSet::new();
        let src =
            "const LOCAL_CLK: RealClock = RealClock;\npub const PUB_CLK: RealClock = LOCAL_CLK;\n";
        let (file_cv, file_crv) = collect_real_clock_bindings(
            src,
            &rc_names,
            &empty,
            &empty,
            RealClockBindingScope::FileConstStatic,
        );
        let (pub_cv, _) = collect_real_clock_bindings(
            src,
            &rc_names,
            &file_cv,
            &file_crv,
            RealClockBindingScope::PubConstStatic,
        );
        assert!(pub_cv.contains("PUB_CLK"));
        assert!(
            !pub_cv.contains("LOCAL_CLK"),
            "private const must not leak: {pub_cv:?}"
        );

        // R2-P2-1: `let c = if cond { MockClock } else { RealClock };` must not strip `else { RealClock }`.
        let if_src = "fn f(cond: bool) { let c = if cond { MockClock } else { RealClock }; let _ = c.now(); }\n";
        let (vars, _) = collect_real_clock_bindings(
            if_src,
            &rc_names,
            &empty,
            &empty,
            RealClockBindingScope::AllLocal,
        );
        assert!(
            vars.contains("c"),
            "if/else RealClock initializer must bind c: {vars:?}"
        );

        // R2-P3-1: `strip_match_arm_guard` without ASCII whitespace around `if`.
        assert_eq!(strip_match_arm_guard("Some(c)if(true)"), "Some(c)");
        assert_eq!(strip_match_arm_guard("c if(true)"), "c");

        // R2-P2-2: Explicit override `Id<u32>` must not falsely resolve to `Instant`.
        let alias_src = "use std::time::Instant;\ntype Id<T = Instant> = T;\ntype Outer<T = Instant> = Id<T>;\ntype Safe = Id<u32>;\nfn ok() { let _ = Outer::<Id<u32>>::now(); let _ = Safe::now(); }\n";
        let mut pairs = Vec::new();
        let mut tgen = std::collections::BTreeMap::new();
        let mut gapps = Vec::new();
        collect_instant_alias_info(alias_src, &mut pairs, &mut tgen, &mut gapps);
        finalize_generic_alias_apps(&mut pairs, &mut tgen, &gapps);
        let mut aliases: std::collections::BTreeSet<String> =
            ["Instant".to_string()].into_iter().collect();
        loop {
            let before = aliases.len();
            for (lhs, rhs) in &pairs {
                if aliases.contains(rhs) {
                    aliases.insert(lhs.clone());
                }
            }
            if aliases.len() == before {
                break;
            }
        }
        assert!(
            !aliases.contains("Safe"),
            "Safe = Id<u32> must not alias Instant: {aliases:?}"
        );
        let mut violations = Vec::new();
        scan_rust_source_for_instant_now_with_generics(
            "ok.rs",
            alias_src,
            Some(alias_src),
            &aliases,
            &tgen,
            &mut violations,
        );
        assert!(
            violations.is_empty(),
            "explicit non-Instant override inside nested transparent generic must not false-positive: {violations:?}"
        );
    }

    #[test]
    fn round31_pub_self_const_private_and_raw_if_ident_in_let_else() {
        assert!(!is_pub_before("pub(self) const X: u32 = 1;", 10));
        assert!(!is_pub_before("pub(in self) const X: u32 = 1;", 13));
        assert!(!is_pub_before("pub(in   self) const X: u32 = 1;", 15));
        assert!(is_pub_before("pub(crate) const X: u32 = 1;", 11));
        assert!(is_pub_before("pub const X: u32 = 1;", 4));

        let rc_names: std::collections::BTreeSet<String> =
            ["RealClock".to_string()].into_iter().collect();
        let empty = std::collections::BTreeSet::new();
        let raw_if_src =
            "fn f() { let r#if = Some(RealClock); let Some(c) = r#if else { return; }; }
";
        let (vars, _) = collect_real_clock_bindings(
            raw_if_src,
            &rc_names,
            &empty,
            &empty,
            RealClockBindingScope::AllLocal,
        );
        assert!(
            vars.contains("c"),
            "raw ident r#if must not prevent stripping let-else diverging block: {vars:?}"
        );

        let tuple_let_else =
            "fn f() { let (Some(c), _) = (Some(RealClock), 0u8) else { return; }; }
";
        let (tvars, _) = collect_real_clock_bindings(
            tuple_let_else,
            &rc_names,
            &empty,
            &empty,
            RealClockBindingScope::AllLocal,
        );
        assert!(
            tvars.contains("c"),
            "tuple destructuring let-else must bind RealClock: {tvars:?}"
        );

        let array_let_else = "fn f() { let [Some(c)] = [Some(RealClock)] else { return; }; }
";
        let (avars, _) = collect_real_clock_bindings(
            array_let_else,
            &rc_names,
            &empty,
            &empty,
            RealClockBindingScope::AllLocal,
        );
        assert!(
            avars.contains("c"),
            "array destructuring let-else must bind RealClock: {avars:?}"
        );
    }
    #[test]
    fn round35_let_chain_utf8_paren_patterns_mut_ref_and_rest_repeat_array() {
        let rc_names: std::collections::BTreeSet<String> =
            ["RealClock".to_string()].into_iter().collect();
        let empty = std::collections::BTreeSet::new();

        // R2-P1-1: Non-ASCII identifier before `&&` must not panic on UTF-8 char boundary.
        let utf8_src = "fn f(α: RealClock, ok: bool) { if let c = α && ok { let _ = c.now(); } }
";
        let _ = collect_real_clock_bindings(
            utf8_src,
            &rc_names,
            &empty,
            &empty,
            RealClockBindingScope::AllLocal,
        );

        // R2-P2-1: Parenthesized patterns (`let &(c) = &RealClock;`, `let (c) = RealClock;`,
        // `let ((c), _) = (RealClock, 0);`, `let &[(c)] = &[RealClock];`).
        let paren_src = concat!(
            "fn f() {
",
            "    let &(a) = &RealClock;
",
            "    let (b) = RealClock;
",
            "    let ((c), _) = (RealClock, 0);
",
            "    let &[(d)] = &[RealClock];
",
            "}
",
        );
        let (vars, _) = collect_real_clock_bindings(
            paren_src,
            &rc_names,
            &empty,
            &empty,
            RealClockBindingScope::AllLocal,
        );
        for name in ["a", "b", "c", "d"] {
            assert!(
                vars.contains(name),
                "parenthesized binding `{name}` missed: {vars:?}"
            );
        }

        // R2-P2-2: `&mut` without trailing whitespace (`&mut&&RealClock`, `&mut(RealClock)`).
        let mut_src = concat!(
            "fn f(ok: bool) {
",
            "    if let a = &mut&&RealClock && ok { let _ = a.now(); }
",
            "    let b = &mut(RealClock);
",
            "    let &mut&c = &mut&RealClock;
",
            "}
",
        );
        let (mut_vars, _) = collect_real_clock_bindings(
            mut_src,
            &rc_names,
            &empty,
            &empty,
            RealClockBindingScope::AllLocal,
        );
        for name in ["a", "b", "c"] {
            assert!(
                mut_vars.contains(name),
                "&mut binding `{name}` missed: {mut_vars:?}"
            );
        }

        // R2-P3-1: Repeat-array `[_, rest @ ..] = [RealClock; 3]` must not bind `rest`.
        let rest_src = "fn f() { let [first, rest @ ..] = [RealClock; 3]; }
";
        let (rest_vars, _) = collect_real_clock_bindings(
            rest_src,
            &rc_names,
            &empty,
            &empty,
            RealClockBindingScope::AllLocal,
        );
        assert!(
            rest_vars.contains("first"),
            "first element missed: {rest_vars:?}"
        );
        assert!(
            !rest_vars.contains("rest"),
            "subslice rest must not be bound: {rest_vars:?}"
        );

        // R2-P3-2: Reference depth tracking for `let &(c, _) = &&(RealClock, 0);`.
        let depth_src = "fn f() { let &(c, _) = &&(RealClock, 0); }
";
        let (depth_vars, depth_refs) = collect_real_clock_bindings(
            depth_src,
            &rc_names,
            &empty,
            &empty,
            RealClockBindingScope::AllLocal,
        );
        assert!(depth_vars.contains("c"));
        assert!(
            depth_refs.contains("c"),
            "remaining & layer must keep c in ref_vars: {depth_refs:?}"
        );

        // R36 R2-P2-1 / R2-P2-2: Parenthesized pattern with type annotation or non-tuple RHS.
        let paren_src = r#"
            fn f() {
                let (c1): RealClock = get_clock();
                let (c2) = (RealClock).clone();
                let (c3, _) = (RealClock).clone();
                let &(c4) = &&RealClock;
            }
        "#;
        let (p_vars, p_refs) = collect_real_clock_bindings(
            paren_src,
            &rc_names,
            &empty,
            &empty,
            RealClockBindingScope::AllLocal,
        );
        assert!(p_vars.contains("c1"), "typed paren pat missed: {p_vars:?}");
        assert!(p_vars.contains("c2"), "cloned paren pat missed: {p_vars:?}");
        assert!(
            !p_vars.contains("c3"),
            "non-tuple RHS must not split: {p_vars:?}"
        );
        assert!(
            p_vars.contains("c4") && p_refs.contains("c4"),
            "ref depth on &(c4) missed: {p_vars:?} / {p_refs:?}"
        );

        // R36 R2-P2-3 / R2-P2-4: Lifetime without space (`&'a(RealClock)`), `&mut&RealClock`, and `(c): RealClock` param.
        let param_src = r#"
            fn g((p1): &'a(RealClock), &p2: &'a&'b RealClock, p3: &mut&RealClock, p4 @ _: RealClock) {}
        "#;
        let (pm_vars, pm_refs) = collect_real_clock_bindings(
            param_src,
            &rc_names,
            &empty,
            &empty,
            RealClockBindingScope::AllLocal,
        );
        assert!(
            pm_vars.contains("p1") && pm_refs.contains("p1"),
            "p1: {pm_vars:?}/{pm_refs:?}"
        );
        assert!(
            pm_vars.contains("p2") && pm_refs.contains("p2"),
            "p2: {pm_vars:?}/{pm_refs:?}"
        );
        assert!(
            pm_vars.contains("p3") && pm_refs.contains("p3"),
            "p3: {pm_vars:?}/{pm_refs:?}"
        );
        assert!(
            pm_vars.contains("p4") && !pm_refs.contains("p4"),
            "p4: {pm_vars:?}/{pm_refs:?}"
        );

        // R36 R2-P3-1: Sliced / nested-indexed array literal destructuring.
        let arr_src = r#"
            fn h() {
                let [a1, a2] = [RealClock, RealClock][0..2];
                let [a3] = [[RealClock]][0];
            }
        "#;
        let (a_vars, _) = collect_real_clock_bindings(
            arr_src,
            &rc_names,
            &empty,
            &empty,
            RealClockBindingScope::AllLocal,
        );
        assert!(
            a_vars.contains("a1") && a_vars.contains("a2") && a_vars.contains("a3"),
            "arr slice/index: {a_vars:?}"
        );

        // R36 R2-P3-2: Multi-level deref depth `let &d1 = &&RealClock;` vs `let &&d2 = &&RealClock;`.
        let d_src = r#"
            fn k() {
                let &d1 = &&RealClock;
                let &&d2 = &&RealClock;
            }
        "#;
        let (d_vars, d_refs) = collect_real_clock_bindings(
            d_src,
            &rc_names,
            &empty,
            &empty,
            RealClockBindingScope::AllLocal,
        );
        assert!(
            d_vars.contains("d1") && d_refs.contains("d1"),
            "d1 must remain ref: {d_refs:?}"
        );
        assert!(
            d_vars.contains("d2") && !d_refs.contains("d2"),
            "d2 must be dereferenced value: {d_refs:?}"
        );
    }

    #[test]
    fn round37_real_clock_bindings_params_destructuring_smart_ptrs_and_ref_depth() {
        let rc_names: std::collections::BTreeSet<String> = ["RealClock".to_string()].into();
        let empty = std::collections::BTreeSet::new();

        // R2-P1-1, R2-P2-2, R2-P2-4, R2-P2-5, R2-P2-6:
        // fn/closure params with [u8; 4], struct-pattern @, path-qualified @, #[allow(unused)],
        // tuple/array destructured params, and Box/Arc/Rc smart-pointer wrappers.
        let params_src = r#"
            fn f1(_buf: [u8; 4], c_arr: RealClock, c_struct @ RealClock {}: RealClock) {}
            fn f2(c_path @ ucc_hardware::RealClock: ucc_hardware::RealClock, #[allow(unused)] c_attr: &RealClock) {}
            fn f3((c_tup, _): (RealClock, i32), [c_elem]: [Arc<RealClock>; 1], c_box: Box<RealClock>) {}
            fn f4() {
                let _cl = |_buf: [u8; 4], c_cl: Rc<RealClock>| { let _ = c_cl; };
                let (l_tup, _): (RealClock, i32) = get_pair();
                let [l_arr]: [&RealClock; 1] = get_arr();
                let l_arc = std::sync::Arc::new(RealClock);
                let l_box = Box::new(RealClock);
            }
        "#;
        let (p_vars, p_refs) = collect_real_clock_bindings(
            params_src,
            &rc_names,
            &empty,
            &empty,
            RealClockBindingScope::AllLocal,
        );
        for v in [
            "c_arr", "c_struct", "c_path", "c_attr", "c_tup", "c_elem", "c_box", "c_cl", "l_tup",
            "l_arr", "l_arc", "l_box",
        ] {
            assert!(p_vars.contains(v), "expected `{v}` in {p_vars:?}");
        }
        assert!(
            p_refs.contains("c_attr") && p_refs.contains("l_arr"),
            "refs: {p_refs:?}"
        );

        // R2-P2-1, R2-P2-3, R2-P3-2:
        // Exact array index [1], slice offset [1..2], chained indexing [0][0], block tail with [RealClock; 1][0],
        // repeat semi inside nested block, and cond_let `{ ... }` block RHS.
        let idx_src = r#"
            fn idx_cases() {
                let [a_idx1] = [[0], [RealClock]][1];
                let [a_slice] = [0, RealClock][1..2];
                let [a_chain] = [[[RealClock]]][0][0];
                let a_blk = { [RealClock; 1][0] };
                let a_nest = [{ let _ = 0; RealClock }][0];
                if let (a_cond, _) = { (RealClock, 0) } { let _ = a_cond; }
                if let [a_cond_arr] = { [RealClock] } { let _ = a_cond_arr; }
            }
        "#;
        let (i_vars, _) = collect_real_clock_bindings(
            idx_src,
            &rc_names,
            &empty,
            &empty,
            RealClockBindingScope::AllLocal,
        );
        for v in [
            "a_idx1",
            "a_slice",
            "a_chain",
            "a_blk",
            "a_nest",
            "a_cond",
            "a_cond_arr",
        ] {
            assert!(i_vars.contains(v), "expected `{v}` in {i_vars:?}");
        }

        // R2-P2-5: OR-patterns with leading `|` and `_unused @ Some(c)`.
        let or_src = r#"
            fn or_cases() {
                match Some(RealClock) {
                    | Some(m_or) | Err(m_or) => { let _ = m_or; }
                    _unused @ Some(m_at) => { let _ = m_at; }
                    None => {}
                }
            }
        "#;
        let (o_vars, _) = collect_real_clock_bindings(
            or_src,
            &rc_names,
            &empty,
            &empty,
            RealClockBindingScope::AllLocal,
        );
        assert!(
            o_vars.contains("m_or") && o_vars.contains("m_at"),
            "OR/@ match patterns: {o_vars:?}"
        );

        // R2-P3-1: Multi-level ref depth preserved across intermediate binding.
        let ref_src = r#"
            fn ref_chain() {
                let r = &&RealClock;
                let &still_ref = r;
                let &&val_only = r;
            }
        "#;
        let (r_vars, r_refs) = collect_real_clock_bindings(
            ref_src,
            &rc_names,
            &empty,
            &empty,
            RealClockBindingScope::AllLocal,
        );
        assert!(
            r_vars.contains("still_ref") && r_refs.contains("still_ref"),
            "still_ref must remain ref: {r_refs:?}"
        );
        assert!(
            r_vars.contains("val_only") && !r_refs.contains("val_only"),
            "val_only must be dereferenced value: {r_refs:?}"
        );
    }

    #[test]
    fn round38_real_clock_type_commas_closures_arrays_and_patterns() {
        let rc_names: std::collections::BTreeSet<String> = ["RealClock".to_string()].into();
        let empty = std::collections::BTreeSet::new();

        let src = r#"
            fn t1((_, c_res): (Result<u32, String>, RealClock), c_box_alloc: (Box<RealClock, Global>), (c_fp, _): (Foo<u32, RealClock, i32>, OtherClock)) {}
            fn t2(([c_paren_arr]): ([RealClock; 1]), pair @ (c_at_tup, _): (RealClock, u8)) {}
            fn t3(a: u32, b: u32, i: usize) {
                helper(a | b, |c_after_or: RealClock| { let _ = c_after_or; });
                match a {
                    1 | 2 => { let _cl = |c_match_or: RealClock| { let _ = c_match_or; }; }
                    _ => {}
                }
                let [c_dyn_idx] = [[0], [RealClock]][i];
                let [c_suf_idx] = [[0], [RealClock]][1usize];
                let (c_paren_ref, _) = (&(RealClock, 0));
                let [c_blk_ref] = { &[RealClock] };
                let [c_nested_ref] = [&[RealClock]][0];
                let c_from = std::sync::Arc::from(RealClock);
                if let (Some(c_or1) | Err(c_or1)) = Some(RealClock) { let _ = c_or1; }
                if let &(Some(c_or2) | Ok(c_or2)) = &Some(RealClock) { let _ = c_or2; }
            }
        "#;
        let (vars, _) = collect_real_clock_bindings(
            src,
            &rc_names,
            &empty,
            &empty,
            RealClockBindingScope::AllLocal,
        );
        for v in [
            "c_res",
            "c_box_alloc",
            "c_paren_arr",
            "c_at_tup",
            "c_after_or",
            "c_match_or",
            "c_dyn_idx",
            "c_suf_idx",
            "c_paren_ref",
            "c_blk_ref",
            "c_nested_ref",
            "c_from",
            "c_or1",
            "c_or2",
        ] {
            assert!(vars.contains(v), "expected `{v}` in {vars:?}");
        }
        assert!(
            !vars.contains("c_fp"),
            "c_fp has type Foo<u32, RealClock, i32> and must not be flagged: {vars:?}"
        );
    }

    #[test]
    fn round39_closures_generic_parens_dynamic_slices_let_bindings_deref_and_radix() {
        let rc_names: std::collections::BTreeSet<String> = ["RealClock".to_string()].into();
        let empty = std::collections::BTreeSet::new();

        // R2-P1-2: parenthesized multi-arg generic type aliases
        let alias_src = r#"
            type Id<A, B> = B;
            type MyInstant = (Id<u32, std::time::Instant>);
            type MyClock = (Id<u32, RealClock>);
            fn use_aliases(c: MyClock) {
                let _ = MyInstant::now();
                c.now();
            }
        "#;
        let mut alias_pairs = Vec::new();
        collect_instant_alias_pairs(alias_src, &mut alias_pairs);
        let inst_aliases = resolve_instant_aliases(&alias_pairs);
        let rc_aliases = resolve_named_aliases(&alias_pairs, "RealClock");
        assert!(
            inst_aliases.contains("MyInstant"),
            "MyInstant must be registered: {inst_aliases:?}"
        );
        assert!(
            rc_aliases.contains("MyClock"),
            "MyClock must be registered: {rc_aliases:?}"
        );

        // R2-P1-1, R2-P1-3, R2-P1-4, R2-P2-1, R2-P2-2, R2-P3-1
        let src = r#"
            fn t_r39(
                a: u32,
                i: usize,
                j: usize,
                t: (RealClock, u8),
                arr: [RealClock; 1],
                (_, c_const_cmp): ([u8; { 1 < 2 } as usize], RealClock),
                (_, c_box_fn): Box<(fn() -> (), RealClock)>,
            ) {
                helper(a | u32::MAX, |c_path_or: RealClock| { let _ = c_path_or; });
                helper(a | S { x: 1 }.x, |c_struct_or: RealClock| { let _ = c_struct_or; });
                if let [Some(c_dyn_from)] = [None, Some(RealClock)][i..] { let _ = c_dyn_from; }
                if let [.., Some(c_dyn_to)] = [Some(RealClock), None][..j] { let _ = c_dyn_to; }
                let pair @ (c_let_at, _): (RealClock, u8) = t;
                let ([c_let_paren_ty]): ([RealClock; 1]) = arr;
                let ((c_let_paren_tup, _)) = (RealClock, 0);
                let ([c_let_paren_arr]) = [RealClock];
                let (c_deref_tup, _) = *&(RealClock, 0);
                let [c_deref_box_arr] = *Box::new([RealClock]);
                let c_hex_ok = [RealClock, OtherClock][0x1];
                let c_bin_rc = [OtherClock, RealClock][0b1];
                let c_oct_ok = [RealClock, OtherClock][0o1];
            }
        "#;
        let (vars, _) = collect_real_clock_bindings(
            src,
            &rc_names,
            &empty,
            &empty,
            RealClockBindingScope::AllLocal,
        );
        for v in [
            "c_const_cmp",
            "c_box_fn",
            "c_path_or",
            "c_struct_or",
            "c_dyn_from",
            "c_dyn_to",
            "c_let_at",
            "c_let_paren_ty",
            "c_let_paren_tup",
            "c_let_paren_arr",
            "c_deref_tup",
            "c_deref_box_arr",
            "c_bin_rc",
        ] {
            assert!(vars.contains(v), "expected `{v}` in {vars:?}");
        }
        for fp in ["c_hex_ok", "c_oct_ok"] {
            assert!(!vars.contains(fp), "`{fp}` must not be flagged: {vars:?}");
        }
    }

    #[test]
    fn round41_qualified_smart_ptr_trailing_comma_nested_patterns_unicode_label_nested_fn_const_and_match_tuple(
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for dir in [
            "crates/ucc-core/src",
            "crates/ucc-contracts/src",
            "crates/ucc-daemon-core/src",
            "crates/uccd/src",
        ] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(
            root.join("crates/ucc-core/src/lib.rs"),
            "pub fn ok() {}
",
        )
        .unwrap();
        std::fs::write(
            root.join("crates/ucc-contracts/src/lib.rs"),
            "pub fn ok() {}
",
        )
        .unwrap();
        std::fs::write(
            root.join("crates/ucc-daemon-core/src/lib.rs"),
            "pub fn ok() {}
",
        )
        .unwrap();
        std::fs::write(
            root.join("crates/uccd/src/round41.rs"),
            concat!(
                "use ucc_hardware::traits::{Clock, RealClock};
",
                // R2-P1-1: qualified-path smart-pointer constructors
                "pub fn qpath_box() -> std::time::Instant {
",
                "    let c = <Box<RealClock>>::new(RealClock);
",
                "    c.now()
",
                "}
",
                "pub fn qpath_from() -> std::time::Instant {
",
                "    let c = <std::boxed::Box<RealClock> as From<RealClock>>::from(RealClock);
",
                "    c.now()
",
                "}
",
                // R2-P1-2: trailing comma in 1-arg wrapper / smart-pointer ctors
                "pub fn trailing_comma_box() -> std::time::Instant {
",
                "    let c = Box::new(RealClock,);
",
                "    c.now()
",
                "}
",
                "pub fn trailing_comma_some() -> std::time::Instant {
",
                "    if let Some(c) = Some(RealClock,) { return c.now(); }
",
                "    unreachable!()
",
                "}
",
                // R2-P1-3: parenthesized OR-pattern & Some-wrapped tuple pattern
                "pub fn paren_or_tuple() -> std::time::Instant {
",
                "    if let ((0, c) | (1, c)) = (0, RealClock) { return c.now(); }
",
                "    unreachable!()
",
                "}
",
                "pub fn some_wrapped_tuple() -> std::time::Instant {
",
                "    if let Some((c, _)) = Some((RealClock, 0)) { return c.now(); }
",
                "    unreachable!()
",
                "}
",
                // R2-P1-4: Unicode label before typed closure
                "pub fn unicode_label_closure(a: u32, b: u32) -> std::time::Instant {
",
                "    let (_, f) = (a | b + 'α: { 1 }, |c: RealClock| c.now());
",
                "    f(RealClock)
",
                "}
",
                // R2-P2-1: outer-fn const RealClock used inside nested fn
                "pub fn nested_fn_outer_const() -> std::time::Instant {
",
                "    const C: RealClock = RealClock;
",
                "    fn inner() -> std::time::Instant {
",
                "        C.now()
",
                "    }
",
                "    inner()
",
                "}
",
                // R2-P2-2: match on tuple/array scrutinee containing RealClock
                "pub fn match_tuple_scrutinee() -> std::time::Instant {
",
                "    match (RealClock, 0) {
",
                "        (c, _) => c.now(),
",
                "    }
",
                "}
",
                "pub fn match_array_scrutinee() -> std::time::Instant {
",
                "    match [RealClock] {
",
                "        [c] => c.now(),
",
                "    }
",
                "}
",
            ),
        )
        .unwrap();

        let report = check_clock_hygiene(root);
        assert!(
            !report.passed,
            "Round 41 RealClock bypasses must be detected"
        );
        let snippets: Vec<&str> = report
            .violations
            .iter()
            .map(|v| v.snippet.as_str())
            .collect();
        assert_eq!(
            report.violations.len(),
            10,
            "expected all 10 Round 41 RealClock calls flagged, got: {snippets:?}"
        );
    }

    #[test]
    fn round40_turbofish_ctors_labeled_closures_or_patterns_casts_fn_box_and_qualified_self() {
        let rc_names: std::collections::BTreeSet<String> = ["RealClock".to_string()].into();
        let empty = std::collections::BTreeSet::new();

        // R2-P3-1: split_qualified_self_type with const-generic `<` and `[T; 1 as usize]`
        assert_eq!(
            split_qualified_self_type("Id<[u8; { 1 < 2 } as usize], RealClock> as Trait"),
            "Id<[u8; { 1 < 2 } as usize], RealClock>"
        );
        assert_eq!(
            split_qualified_self_type("[RealClock; 1 as usize] as Default"),
            "[RealClock; 1 as usize]"
        );

        let src = r#"
            fn t_r40(
                a: u32,
                flag: bool,
                x: u32,
                y: u32,
                t: u64,
                u: u32,
                v: u32,
                cb_fp: fn() -> std::boxed::Box<RealClock>,
            ) {
                let [c_tf_arr] = *Box::<[RealClock; 1]>::new([RealClock]);
                let (c_tf_tup, _) = *Box::<(RealClock, u8)>::new((RealClock, 0));
                let c_tf_val = *Box::<(RealClock)>::new(RealClock);
                helper(a | 0 + 'a: { 1 }, |c_label_or: RealClock| { let _ = c_label_or; });
                helper(flag | x < y, |c_cmp_or: RealClock| c_cmp_or.now() > t, u | v);
                if let (_, Some(c_or_tup)) | (Some(c_or_tup), _) = (Some(RealClock), None) { let _ = c_or_tup; }
                if let [_, Some(c_or_arr)] | [Some(c_or_arr), _] = [Some(RealClock), None] { let _ = c_or_arr; }
                if let | (Some(c_lead_tup), _) = (Some(RealClock), None) { let _ = c_lead_tup; }
                if let | [Some(c_lead_arr)] = [Some(RealClock)] { let _ = c_lead_arr; }
                let c_block_cast = { let _ = 1 < 2; &RealClock } as &dyn Clock;
                let _ = cb_fp;
            }
        "#;
        let (vars, _) = collect_real_clock_bindings(
            src,
            &rc_names,
            &empty,
            &empty,
            RealClockBindingScope::AllLocal,
        );
        for v in [
            "c_tf_arr",
            "c_tf_tup",
            "c_tf_val",
            "c_label_or",
            "c_cmp_or",
            "c_or_tup",
            "c_or_arr",
            "c_lead_tup",
            "c_lead_arr",
            "c_block_cast",
        ] {
            assert!(vars.contains(v), "expected `{v}` in {vars:?}");
        }
        assert!(
            !vars.contains("cb_fp"),
            "fn() -> std::boxed::Box<RealClock> must not be flagged as RealClock: {vars:?}"
        );
    }

    #[test]
    fn round42_pat_trailing_comma_turbofish_nested_destructure_for_proj_match_outer_const_smart_ptrs_and_unicode(
    ) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let src_dir = root.join("crates/uccd/src");
        fs::create_dir_all(&src_dir).expect("mkdir");
        fs::write(
            src_dir.join("r42_repro.rs"),
            r#"
use std::borrow::Cow;
use std::mem::ManuallyDrop;
use std::pin::Pin;
use std::time::Instant as Τ;
use ucc_hardware::traits::{Clock, RealClock};

pub fn pat_trailing_comma() -> std::time::Instant {
    if let Some(c,) = Some(RealClock) { return c.now(); }
    unreachable!()
}

pub fn pat_result_unit_turbofish() -> std::time::Instant {
    if let Result::<RealClock, ()>::Ok(c) = Ok(RealClock) { return c.now(); }
    unreachable!()
}

pub fn direct_box_trailing_comma() -> std::time::Instant {
    Box::new(RealClock,).now()
}

pub fn nested_tuple_let() -> std::time::Instant {
    let ((c, _), _) = ((RealClock, 0), 1);
    c.now()
}

pub fn nested_array_tuple_match() -> std::time::Instant {
    match [(RealClock, 0)] {
        [(c, _)] => c.now(),
    }
}

pub fn for_loop_clock() -> std::time::Instant {
    for c in [RealClock] { return c.now(); }
    unreachable!()
}

pub fn tuple_proj_clock() -> std::time::Instant {
    let c = (RealClock, 0).0;
    c.now()
}

pub fn match_rhs_clock() -> std::time::Instant {
    let c = match true { _ => RealClock };
    c.now()
}

pub fn nested_fn_outer_const_fn_item() -> std::time::Instant {
    const C: RealClock = RealClock;
    fn inner() -> std::time::Instant {
        Some(&C).map(Clock::now).unwrap()
    }
    inner()
}

pub fn qpath_paren_box() -> std::time::Instant {
    let c = <(Box<RealClock>)>::new(RealClock);
    c.now()
}

pub fn smart_ptr_wrappers() -> Vec<std::time::Instant> {
    let c1 = Box::pin(RealClock);
    let c2 = Pin::new(&RealClock);
    let c3 = ManuallyDrop::new(RealClock);
    let c4 = Cow::Owned(RealClock);
    vec![
        c1.now(),
        c2.now(),
        c3.now(),
        c4.now(),
    ]
}

pub fn unicode_instant_alias() -> std::time::Instant {
    Τ::now()
}

pub fn unicode_real_clock_var() -> std::time::Instant {
    let α = RealClock;
    α.now()
}
"#,
        )
        .expect("write");

        let report = check_clock_hygiene(root);
        assert!(
            !report.passed,
            "Round 42 clock hygiene cases must be flagged"
        );
        // Expected 16 violations:
        // 1: pat_trailing_comma
        // 2: pat_result_unit_turbofish
        // 3: direct_box_trailing_comma
        // 4: nested_tuple_let
        // 5: nested_array_tuple_match
        // 6: for_loop_clock
        // 7: tuple_proj_clock
        // 8: match_rhs_clock
        // 9: nested_fn_outer_const_fn_item
        // 10: qpath_paren_box
        // 11-14: smart_ptr_wrappers (c1, c2, c3, c4)
        // 15: unicode_instant_alias
        // 16: unicode_real_clock_var
        assert_eq!(
            report.violations.len(),
            16,
            "expected 16 violations, got {}: {:#?}",
            report.violations.len(),
            report.violations
        );
    }

    #[test]
    fn round43_tuple_proj_inline_chained_cow_pat_and_unicode_aliases() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let src_dir = root.join("crates/uccd/src");
        fs::create_dir_all(&src_dir).expect("mkdir");
        fs::write(
            src_dir.join("r43_repro.rs"),
            r#"
use std::borrow::Cow;
use std::time::Instant as Τ;
use ucc_hardware::traits::{Clock, RealClock, RealClock as Κ};

pub fn inline_proj_first() -> std::time::Instant {
    (RealClock, 0).0.now()
}

pub fn inline_proj_second() -> std::time::Instant {
    (0, RealClock).1.now()
}

pub fn chained_proj() -> std::time::Instant {
    let c = ((RealClock, 0), 1).0.0;
    c.now()
}

pub fn cow_if_let() -> std::time::Instant {
    if let Cow::Owned(c) = Cow::Owned(RealClock) {
        return c.now();
    }
    unreachable!()
}

pub fn cow_match_borrowed() -> std::time::Instant {
    match Cow::Borrowed(&RealClock) {
        Cow::Borrowed(c) | Cow::Owned(c) => c.now(),
    }
}

type T2 = Τ;
pub fn via_type_alias() -> std::time::Instant {
    T2::now()
}

pub fn via_param(c: Κ) -> std::time::Instant {
    c.now()
}

trait Ext { fn f() -> Τ; }
impl Ext for Τ {
    fn f() -> Τ {
        Self::now()
    }
}

mod α { pub use std::time::Instant; }
pub fn via_qpath() -> std::time::Instant {
    <α::Instant>::now()
}
"#,
        )
        .expect("write");

        let report = check_clock_hygiene(root);
        assert!(
            !report.passed,
            "Round 43 clock hygiene cases must be flagged"
        );
        assert_eq!(
            report.violations.len(),
            9,
            "expected 9 violations, got {}: {:#?}",
            report.violations.len(),
            report.violations
        );
    }

    #[test]
    fn round45_inline_tuple_now_keywords_boxed_nested_and_unicode_fn_spans() {
        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path();
        for dir in CLOCK_HYGIENE_TARGETS {
            fs::create_dir_all(root.join(dir)).expect("mkdir");
        }
        let bad_src = r#"
use ucc_hardware::traits::{Clock, RealClock};

pub fn bypass_proj_0() -> std::time::Instant {
    (RealClock.now(), 0).0
}
pub fn bypass_proj_1(sink: &mut Vec<std::time::Instant>) -> i32 {
    (sink.push(RealClock.now()), 0).1
}
pub fn bypass_local_proj() -> std::time::Instant {
    let c = RealClock;
    (c.now(), 0).0
}
pub fn via_return() -> std::time::Instant {
    return (RealClock, 0).0.now();
}
pub fn via_return_chained() -> std::time::Instant {
    return ((RealClock, 0), 1).0.0.now();
}
pub fn inline_boxed_tuple_proj() -> std::time::Instant {
    Box::new((RealClock, 0)).0.now()
}
pub fn inline_owned_tuple_proj() -> std::time::Instant {
    std::borrow::Cow::Owned((RealClock, 0)).0.now()
}
pub fn nested_inline_proj() -> std::time::Instant {
    ((RealClock, 0).0, 1).0.now()
}
trait αfn { const C: RealClock; }
struct Foo;
impl αfn for Foo { const C: RealClock = RealClock; }
pub fn caller() -> std::time::Instant {
    <Foo as αfn>::C.now()
}
"#;
        let ok_src = r#"
use ucc_hardware::traits::{Clock, RealClock};
pub fn clean_discard(mock: &dyn Clock) -> std::time::Instant {
    ((RealClock, 0).0, mock).1.now()
}
"#;
        fs::write(root.join("crates/uccd/src/r45_bad.rs"), bad_src).expect("write bad");
        fs::write(root.join("crates/uccd/src/r45_ok.rs"), ok_src).expect("write ok");
        let rep = check_clock_hygiene(root);
        assert!(rep.error.is_none(), "unexpected error: {:?}", rep.error);
        assert!(!rep.passed);
        assert!(
            !rep.violations.iter().any(|v| v.file.ends_with("r45_ok.rs")),
            "discarded inner tuple must not false-positive: {:?}",
            rep.violations
        );
        let bad_hits: Vec<_> = rep
            .violations
            .iter()
            .filter(|v| v.file.ends_with("r45_bad.rs"))
            .collect();
        assert_eq!(
            bad_hits.len(),
            9,
            "expected all 9 Round 45 bypasses flagged, got: {bad_hits:?}"
        );
    }

    #[test]
    fn round44_inline_chained_tuple_proj_fp_guard_boxed_cow_and_unicode_boundaries() {
        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path();
        for dir in CLOCK_HYGIENE_TARGETS {
            fs::create_dir_all(root.join(dir)).expect("mkdir");
        }
        // Positive cases that MUST be caught:
        let bad_src = r#"
use std::borrow::Cow::Owned;
use ucc_hardware::traits::{Clock, RealClock};

pub fn inline_chained() -> std::time::Instant {
    ((RealClock, 0), 1).0.0.now()
}
pub fn boxed_tuple_proj() -> std::time::Instant {
    let c = Box::new((RealClock, 0)).0;
    c.now()
}
pub fn bare_cow_owned() -> std::time::Instant {
    let c = Owned(RealClock);
    c.now()
}
pub fn unicode_lifetime<'α>(c: &'α RealClock) -> std::time::Instant {
    c.now()
}
trait αwhere { fn f() -> std::time::Instant; }
impl αwhere for std::time::Instant {
    fn f() -> std::time::Instant {
        Self::now()
    }
}
"#;
        // Negative cases that MUST NOT false-positive:
        let ok_src = r#"
use ucc_hardware::traits::{Clock, RealClock};
pub fn wrong_tuple_elem(mock: &dyn Clock) -> std::time::Instant {
    let _ = (RealClock, mock).1.now();
    (mock, RealClock).0.now()
}
pub fn unicode_method_suffix(rc: RealClock) {
    let _ = rc.nowα();
    let _ = αClock::now(&RealClock);
    let _ = Clock::nowα(&RealClock);
}
"#;
        fs::write(root.join("crates/ucc-hardware/src/bad.rs"), bad_src).expect("write bad");
        fs::write(root.join("crates/ucc-hardware/src/ok.rs"), ok_src).expect("write ok");

        let report = check_clock_hygiene(root);
        assert!(!report.passed, "expected violations in bad.rs");
        assert!(
            report.error.is_none(),
            "unexpected error: {:?}",
            report.error
        );
        let bad_hits: Vec<_> = report
            .violations
            .iter()
            .filter(|v| v.file.ends_with("bad.rs"))
            .collect();
        let ok_hits: Vec<_> = report
            .violations
            .iter()
            .filter(|v| v.file.ends_with("ok.rs"))
            .collect();
        assert_eq!(
            bad_hits.len(),
            5,
            "expected all 5 Round 44 bad.rs violations, got: {bad_hits:?}"
        );
        assert!(
            ok_hits.is_empty(),
            "expected 0 false positives in ok.rs, got: {ok_hits:?}"
        );
    }

    #[test]
    fn round46_nested_tuple_now_arrows_labels_from_pin_raw_unicode_and_multiline_toml() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let root = tmp.path();
        for target in CLOCK_HYGIENE_TARGETS {
            fs::create_dir_all(root.join(target)).expect("mkdir");
        }
        let bad_src = r#"
use ucc_contracts::RealClock;
pub fn nested_inner_now_kept(c: RealClock) {
    let _ = ((c, 0).0.now(), 0).0;
}
pub fn nested_inner_now_discarded(c: RealClock) {
    let _ = ((c, 0).0.now(), 0).1;
}
pub fn match_fat_arrow_and_gt(flag: bool, deadline: std::time::Instant) -> bool {
    let _ = match flag {
        true => (RealClock, 0).0.now(),
        false => deadline,
    };
    deadline > (RealClock, 0).0.now()
}
pub fn from_pin_and_raw_ctor() {
    let _ = Box::from((RealClock, 0)).0.now();
    let _ = Box::pin((RealClock, 0)).0.now();
    let _ = std::sync::Arc::from((RealClock, 0)).0.now();
    let _ = Box::r#new((RealClock, 0)).0.now();
}
pub fn labeled_break_tuple() -> std::time::Instant {
    'blk: {
        break 'blk (RealClock, 0).0.now();
    }
}
"#;
        let ok_src = r#"
struct Mock_α<T>(core::marker::PhantomData<T>);
impl<T> Mock_α<T> { fn now() -> u64 { 0 } }
pub fn unicode_generic_benign() -> u64 {
    <Mock_α<std::time::Instant>>::now()
}
pub fn outer_discard_benign(mock: MockClock) {
    let _ = ((RealClock, 0).0, mock).1.now();
}
"#;
        fs::write(root.join("crates/ucc-hardware/src/bad.rs"), bad_src).expect("write bad");
        fs::write(root.join("crates/ucc-hardware/src/ok.rs"), ok_src).expect("write ok");

        let report = check_clock_hygiene(root);
        assert!(!report.passed, "expected violations in bad.rs");
        assert!(
            report.error.is_none(),
            "unexpected error: {:?}",
            report.error
        );
        let bad_hits: Vec<_> = report
            .violations
            .iter()
            .filter(|v| v.file.ends_with("bad.rs"))
            .collect();
        let ok_hits: Vec<_> = report
            .violations
            .iter()
            .filter(|v| v.file.ends_with("ok.rs"))
            .collect();
        assert_eq!(
            bad_hits.len(),
            9,
            "expected all 9 Round 46 bad.rs violations, got: {bad_hits:?}"
        );
        assert!(
            ok_hits.is_empty(),
            "expected 0 false positives in ok.rs, got: {ok_hits:?}"
        );

        // R3-46-P2-1: multiline TOML 1.1 inline table in tools/Cargo.toml & safety-contract manifest
        let bad_ws_toml = "[workspace.dependencies]\nserde = {\n    path = \"ucc-spec-gen\"\n}\n";
        let ws_hits = check_tools_workspace_manifest_for_safety_contract(bad_ws_toml);
        assert_eq!(
            ws_hits.len(),
            1,
            "multiline inline workspace dependency redirect must be caught, got: {ws_hits:?}"
        );
        let ok_sc_toml = "[package]\nname = \"ucc-safety-contract\"\n[dependencies]\nserde = {\n    workspace = true\n}\n";
        let sc_hits = check_safety_contract_manifest_content(ok_sc_toml);
        assert!(
            sc_hits.is_empty(),
            "valid multiline allowlisted workspace dep must not FP, got: {sc_hits:?}"
        );
    }

    #[test]
    fn round58_unescape_rust_string_body_rejects_signed_hex() {
        // R8-58-P2-1: direct non-vacuous check that `\x+9` does not decode to `\t` (0x09)
        assert_eq!(unescape_rust_string_body(r"\x+9"), "x+9");
        assert_eq!(unescape_rust_string_body(r"\x-9"), "x-9");
        assert_eq!(unescape_rust_string_body(r"\u{+63}"), "u{+63}");
        assert_eq!(unescape_rust_string_body(r"\x2f"), "/");
    }
}
