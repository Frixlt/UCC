// SPDX-License-Identifier: GPL-3.0-or-later

//! Workspace automation tasks for building assets, completions, manpages, dist bundles, and test fixtures.

#![forbid(unsafe_code)]

use clap_complete::Shell;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write as _};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use xtask::arch_check;
use xtask::maintenance::{
    self, CaptureGalleryArgs, DeploymentManager, DesktopTransition, PrepareDeploymentArgs,
    SystemCommandRunner,
};
use xtask::release;
use xtask::sha256_reader;

fn repo_root() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .map(Path::to_path_buf)
        .unwrap_or(manifest_dir)
}

fn cargo_target_dir() -> Result<PathBuf, String> {
    xtask::resolve_cargo_target_dir(&repo_root())
}

fn bin_filename(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

const RUNTIME_BINARIES: [(&str, &str); 7] = [
    ("uccd", "bin"),
    ("ucc-cli", "bin"),
    ("ucc-desktop-tray", "bin"),
    ("ucc-session-agent", "bin"),
    ("ucc-hardware", "lib/ucc"),
    ("ucc-sleep", "lib/ucc"),
    ("ucc-import-check", "lib/ucc"),
];

const USAGE: &str = "Usage: cargo xtask <dist [dir [bin-dir]]|install-runtime <dir> <bin-dir>|dist-cli|completions [dir]|manpages [dir]|build-fixtures|check-versions|release <ver> [--dry-run] [--tarball <path>|--sha256 <hex>]|import-offline|maintenance|capture-gallery|parser-check|arch-check|baseline-check|phase2-check|phase3-check|wiring-check [--enforce]|semantic-check [--inventory-only]|help>";

#[derive(Debug, Clone, PartialEq, Eq)]
struct SemanticCheckArgs {
    inventory_only: bool,
}

fn parse_semantic_check_args(args: &[String]) -> Result<SemanticCheckArgs, String> {
    let mut inventory_only = false;
    for arg in args {
        match arg.as_str() {
            "--inventory-only" => {
                if inventory_only {
                    return Err("Duplicate --inventory-only flag".to_string());
                }
                inventory_only = true;
            }
            other if other.starts_with('-') => {
                return Err(format!("Unknown semantic-check flag: {other}"));
            }
            other => {
                return Err(format!(
                    "semantic-check received unexpected argument '{other}'"
                ));
            }
        }
    }
    Ok(SemanticCheckArgs { inventory_only })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WiringCheckArgs {
    enforce: bool,
}

fn parse_wiring_check_args(args: &[String]) -> Result<WiringCheckArgs, String> {
    let mut enforce = false;
    for arg in args {
        match arg.as_str() {
            "--enforce" => {
                if enforce {
                    return Err("Duplicate --enforce flag".to_string());
                }
                enforce = true;
            }
            other if other.starts_with('-') => {
                return Err(format!("Unknown wiring-check flag: {other}"));
            }
            other => {
                return Err(format!(
                    "wiring-check received unexpected argument '{other}'"
                ));
            }
        }
    }
    Ok(WiringCheckArgs { enforce })
}

struct ReleaseTransactionOutcome {
    changed: Vec<PathBuf>,
    sha_updated: bool,
}

fn execute_release_transaction_with<F>(
    root: &Path,
    version: &str,
    dry_run: bool,
    resolved_sha: Option<&str>,
    pkgbuild_paths: &[PathBuf],
    rewrite_pkgbuild_fn: F,
) -> Result<ReleaseTransactionOutcome, Box<dyn std::error::Error>>
where
    F: FnMut(&Path, &str, &str) -> Result<String, String>,
{
    execute_release_transaction_with_writer(
        root,
        version,
        dry_run,
        resolved_sha,
        pkgbuild_paths,
        rewrite_pkgbuild_fn,
        |p, bytes| xtask::atomic_write_bytes(p, bytes, None),
    )
}

fn execute_release_transaction_with_writer<F, W>(
    root: &Path,
    version: &str,
    dry_run: bool,
    resolved_sha: Option<&str>,
    pkgbuild_paths: &[PathBuf],
    mut rewrite_pkgbuild_fn: F,
    write_fn: W,
) -> Result<ReleaseTransactionOutcome, Box<dyn std::error::Error>>
where
    F: FnMut(&Path, &str, &str) -> Result<String, String>,
    W: FnMut(&Path, &[u8]) -> io::Result<()>,
{
    let mut planned = plan_version_bumps(root, version)?;
    let mut sha_updated = false;
    if let Some(digest) = resolved_sha {
        for pkgbuild_path in pkgbuild_paths {
            if let Some(entry) = planned.iter_mut().find(|e| e.path == *pkgbuild_path) {
                let updated = rewrite_pkgbuild_fn(pkgbuild_path, &entry.rewritten, digest)?;
                if updated != entry.rewritten {
                    sha_updated = true;
                    entry.rewritten = updated;
                }
            } else {
                let original = xtask::read_regular_to_string_nofollow(pkgbuild_path)?;
                let updated = rewrite_pkgbuild_fn(pkgbuild_path, &original, digest)?;
                if updated != original {
                    sha_updated = true;
                }
                planned.push(PlannedManifestWrite {
                    path: pkgbuild_path.to_path_buf(),
                    original,
                    rewritten: updated,
                    version_changed: false,
                });
            }
        }
    }
    if !dry_run {
        commit_planned_writes_with(&planned, write_fn)?;
    }
    let changed = planned
        .into_iter()
        .filter(|e| e.version_changed)
        .map(|e| e.path)
        .collect();
    Ok(ReleaseTransactionOutcome {
        changed,
        sha_updated,
    })
}

fn is_help_command(task: &str) -> bool {
    matches!(task, "help" | "--help" | "-h")
}

/// Parses strictly positional arguments for subcommands that accept no flags.
/// Rejects arguments starting with `-` (unless preceded by `--`), rejects fewer than
/// `min_args`, and rejects unexpected trailing arguments beyond `max_args`.
fn parse_positional_args(
    subcommand: &str,
    args: impl IntoIterator<Item = OsString>,
    min_args: usize,
    max_args: usize,
) -> Result<Vec<OsString>, String> {
    let mut positionals = Vec::new();
    let mut after_double_dash = false;
    for arg in args {
        if !after_double_dash {
            if arg == "--" {
                after_double_dash = true;
                continue;
            }
            let lossy = arg.to_string_lossy();
            if lossy.starts_with('-') {
                return Err(format!("{subcommand} does not accept option '{lossy}'"));
            }
        }
        if arg.is_empty() {
            return Err(format!("{subcommand} does not accept an empty argument"));
        }
        if positionals.len() >= max_args {
            return Err(format!(
                "{subcommand} received unexpected trailing argument '{}'",
                arg.to_string_lossy()
            ));
        }
        positionals.push(arg);
    }
    if positionals.len() < min_args {
        return Err(format!(
            "{subcommand} requires at least {min_args} argument(s), got {}",
            positionals.len()
        ));
    }
    Ok(positionals)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let task = args
        .next()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "help".to_string());

    if is_help_command(task.as_str()) {
        println!("{USAGE}");
        return Ok(());
    }

    match task.as_str() {
        "dist" => {
            let pos = parse_positional_args("dist", args, 0, 2)?;
            let mut pos_iter = pos.into_iter();
            let target = cargo_target_dir()?;
            let dest = pos_iter
                .next()
                .map(PathBuf::from)
                .unwrap_or_else(|| target.join("dist"));
            let bins = pos_iter.next().map(PathBuf::from).unwrap_or_else(|| {
                let release = target.join("release");
                if release.join(bin_filename("uccd")).is_file() {
                    release
                } else {
                    target.join("debug")
                }
            });
            let precomputed = install_runtime_and_hash(&dest, &bins)?;
            stage_dist_assets(&dest, Some(&precomputed))?;
            println!("Distribution assets staged in {}", dest.display());
        }
        "install-runtime" => {
            let pos = parse_positional_args("install-runtime", args, 2, 2)?;
            let mut pos_iter = pos.into_iter();
            let dest = pos_iter
                .next()
                .ok_or("install-runtime requires a destination")?;
            let bins = pos_iter
                .next()
                .ok_or("install-runtime requires a binary directory")?;
            install_runtime(Path::new(&dest), Path::new(&bins))?;
            stage_uccd_manpage(Path::new(&dest))?;
        }
        "dist-cli" | "assets" => {
            parse_positional_args(task.as_str(), args, 0, 0)?;
            let target = cargo_target_dir()?;
            let completions_dir = target.join("completions");
            let man_dir = target.join("man");
            generate_all_completions(&completions_dir)?;
            generate_all_manpages(&man_dir)?;
            println!(
                "CLI assets successfully generated in {} and {}",
                completions_dir.display(),
                man_dir.display()
            );
        }
        "completions" => {
            let pos = parse_positional_args("completions", args, 0, 1)?;
            let out_dir = pos
                .into_iter()
                .next()
                .map(PathBuf::from)
                .map(Ok::<PathBuf, String>)
                .unwrap_or_else(|| Ok(cargo_target_dir()?.join("completions")))?;
            generate_all_completions(&out_dir)?;
            println!("Shell completions generated in {}", out_dir.display());
        }
        "manpages" => {
            let pos = parse_positional_args("manpages", args, 0, 1)?;
            let out_dir = pos
                .into_iter()
                .next()
                .map(PathBuf::from)
                .map(Ok::<PathBuf, String>)
                .unwrap_or_else(|| Ok(cargo_target_dir()?.join("man")))?;
            generate_all_manpages(&out_dir)?;
            println!("Man pages generated in {}", out_dir.display());
        }
        "build-fixtures" | "fixtures" => {
            parse_positional_args(task.as_str(), args, 0, 0)?;
            let base = build_fixtures()?;
            println!("Test fixtures compiled to {}", base.display());
        }
        "check-versions" => {
            parse_positional_args("check-versions", args, 0, 0)?;
            let root = repo_root();
            let versions = check_versions_in_root(&root)?;
            for (file, ver) in &versions {
                println!("{file}: {ver}");
            }
            println!(
                "All {} versioned manifests match {}",
                versions.len(),
                versions[0].1
            );
        }
        "release" => {
            let rest: Vec<String> = args
                .map(|s| {
                    s.into_string().map_err(|raw| {
                        format!(
                            "Non-UTF-8 argument not supported: {}",
                            raw.to_string_lossy()
                        )
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            let parsed = release::parse_release_args(&rest)?;
            validate_semver(&parsed.version)?;
            let root = repo_root();
            let pkgbuild_paths = [
                root.join("PKGBUILD"),
                root.join("kernel/uwcc-rs/packaging/arch/PKGBUILD"),
            ];
            // Resolve tarball/hash upfront; execute_release_transaction_with plans and validates
            // all manifest + PKGBUILD rewrites in memory before writing each changed file once.
            let resolved_sha = match &parsed.checksum {
                Some(src) => Some(release::resolve_release_sha256(src)?),
                None => None,
            };
            let ReleaseTransactionOutcome {
                changed,
                sha_updated,
            } = execute_release_transaction_with(
                &root,
                &parsed.version,
                parsed.dry_run,
                resolved_sha.as_deref(),
                &pkgbuild_paths,
                |_path, content, digest| release::rewrite_pkgbuild_sha256(content, digest),
            )?;
            if parsed.dry_run {
                println!(
                    "Dry-run complete for version {} ({} files would be updated):",
                    parsed.version,
                    changed.len()
                );
                for p in &changed {
                    println!("  would update {}", p.display());
                }
                if let Some(digest) = &resolved_sha {
                    if sha_updated {
                        println!("  would update PKGBUILD sha256sums to {digest}");
                    } else {
                        println!("  PKGBUILD sha256sums already matches {digest}");
                    }
                }
            } else {
                println!(
                    "Updated {} manifests to version {}:",
                    changed.len(),
                    parsed.version
                );
                for p in &changed {
                    println!("  {}", p.display());
                }
                if let Some(digest) = &resolved_sha {
                    if sha_updated {
                        println!("Updated PKGBUILD sha256sums to {digest}");
                    } else {
                        println!("PKGBUILD sha256sums already matches {digest}");
                    }
                }
                if !changed.is_empty() {
                    maybe_run_git_cliff(&root, &parsed.version);
                }
                println!("Next steps:");
                println!(
                    "  1. cargo update --workspace --offline && cargo update --manifest-path tools/Cargo.toml --workspace --offline"
                );
                println!(
                    "  2. cargo clippy --workspace --all-targets --locked --offline -- -D warnings && cargo clippy --manifest-path tools/Cargo.toml --workspace --all-targets --locked --offline -- -D warnings"
                );
                println!(
                    "  3. dbus-run-session -- cargo test --workspace --locked --offline --no-fail-fast && cargo test --manifest-path tools/Cargo.toml --workspace --locked --offline --no-fail-fast"
                );
                if resolved_sha.is_none() {
                    println!(
                        "  4. Update PKGBUILD sha256sums once the release tarball is ready: cargo xtask release {} --tarball <tar.gz>",
                        parsed.version
                    );
                    println!(
                        "  5. git commit -am \"chore(release): v{}\" && git tag -a v{} -m \"v{}\"",
                        parsed.version, parsed.version, parsed.version
                    );
                } else {
                    println!(
                        "  4. git commit -am \"chore(release): v{}\" && git tag -a v{} -m \"v{}\"",
                        parsed.version, parsed.version, parsed.version
                    );
                }
            }
        }
        "import-offline" => {
            let rest: Vec<String> = args
                .map(|s| {
                    s.into_string().map_err(|raw| {
                        format!(
                            "Non-UTF-8 argument not supported: {}",
                            raw.to_string_lossy()
                        )
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            let parsed = maintenance::parse_import_offline_args(&rest)?;
            let report = maintenance::run_import_offline(&parsed)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        "maintenance" => {
            let sub = args
                .next()
                .ok_or(
                    "Usage: cargo xtask maintenance <prepare-deployment|deploy|desktop-transition> ...",
                )?
                .into_string()
                .map_err(|raw| {
                    format!(
                        "Non-UTF-8 argument not supported: {}",
                        raw.to_string_lossy()
                    )
                })?;
            let rest: Vec<String> = args
                .map(|s| {
                    s.into_string().map_err(|raw| {
                        format!(
                            "Non-UTF-8 argument not supported: {}",
                            raw.to_string_lossy()
                        )
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            let runner = SystemCommandRunner;
            let root = repo_root();
            match sub.as_str() {
                "prepare-deployment" => {
                    let parsed = parse_prepare_deployment_args(&rest)?;
                    let out = maintenance::prepare_deployment(&parsed, &root, &runner, false)?;
                    println!("{}", serde_json::to_string(&out)?);
                }
                "deploy" => {
                    run_deploy_cli(&rest, &runner)?;
                }
                "desktop-transition" => {
                    run_desktop_transition_cli(&rest, &runner)?;
                }
                other => {
                    return Err(format!("Unknown maintenance subcommand: {other}").into());
                }
            }
        }
        "capture-gallery" => {
            let rest: Vec<String> = args
                .map(|s| {
                    s.into_string().map_err(|raw| {
                        format!(
                            "Non-UTF-8 argument not supported: {}",
                            raw.to_string_lossy()
                        )
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            let root = repo_root();
            let parsed = parse_capture_gallery_args(&rest, &root)?;
            let runner = SystemCommandRunner;
            let manifest = maintenance::capture_gallery(&parsed, &root, &runner)?;
            let count = manifest["files"].as_object().map_or(0, |m| m.len());
            println!(
                "Captured and verified {count} images at {}",
                parsed.output_dir.display()
            );
        }
        "parser-check" => {
            parse_positional_args("parser-check", args, 0, 0)?;
            let root = repo_root();
            let versions = check_versions_in_root(&root)?;
            let sbom = generate_sbom_json(&root, &versions[0].1)?;
            let report = maintenance::run_parser_check(&root, versions.len(), &sbom)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        "arch-check" => {
            parse_positional_args("arch-check", args, 0, 0)?;
            let root = repo_root();
            let report = arch_check::run_arch_check(&root);
            println!("{}", serde_json::to_string_pretty(&report)?);
            if !report.passed {
                return Err(format!(
                    "arch-check failed: CLOCK_HYGIENE violations={} error={:?}, NO_SIM_DEPS_IN_PROD_LOCK violations={} error={:?}, NO_HARDCODED_O_NOFOLLOW_OCTAL violations={} error={:?}",
                    report.clock_hygiene.violations.len(),
                    report.clock_hygiene.error,
                    report.no_sim_deps_in_prod_lock.violations.len(),
                    report.no_sim_deps_in_prod_lock.error,
                    report.no_hardcoded_o_nofollow_octal.violations.len(),
                    report.no_hardcoded_o_nofollow_octal.error,
                )
                .into());
            }
        }
        "baseline-check" => {
            parse_positional_args("baseline-check", args, 0, 0)?;
            let root = repo_root();
            let report = arch_check::run_baseline_check(&root);
            println!("{}", serde_json::to_string_pretty(&report)?);
            if !report.passed {
                return Err(
                    format!("baseline-check failed ({} error(s))", report.errors.len()).into(),
                );
            }
        }
        "phase2-check" => {
            parse_positional_args("phase2-check", args, 0, 0)?;
            let root = repo_root();
            let report = arch_check::run_phase2_check(&root);
            println!("{}", serde_json::to_string_pretty(&report)?);
            if !report.passed {
                return Err(
                    "phase2-check failed (one or more Phase 2 CI gates did not pass)".into(),
                );
            }
        }
        "phase3-check" => {
            parse_positional_args("phase3-check", args, 0, 0)?;
            let root = repo_root();
            let report = xtask::phase3_check::run_phase3_check(&root);
            println!("{}", serde_json::to_string_pretty(&report)?);
            if !report.passed {
                return Err(
                    "phase3-check failed (one or more Phase 3 CI gates did not pass)".into(),
                );
            }
        }
        "wiring-check" => {
            let rest: Vec<String> = args
                .map(|s| {
                    s.into_string().map_err(|raw| {
                        format!(
                            "Non-UTF-8 argument not supported: {}",
                            raw.to_string_lossy()
                        )
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            let parsed = parse_wiring_check_args(&rest)?;
            let root = repo_root();
            let report = xtask::phase3_check::run_wiring_check(&root);
            println!("{}", serde_json::to_string_pretty(&report)?);
            if parsed.enforce && !report.passed {
                let mut details: Vec<&str> = report.blockers.iter().map(String::as_str).collect();
                if let Some(err) = report.error.as_deref() {
                    details.push(err);
                }
                return Err(format!(
                    "wiring-check --enforce failed (status={}): {}",
                    report.status,
                    details.join("; ")
                )
                .into());
            }
        }
        "semantic-check" => {
            let rest: Vec<String> = args
                .map(|s| {
                    s.into_string().map_err(|raw| {
                        format!(
                            "Non-UTF-8 argument not supported: {}",
                            raw.to_string_lossy()
                        )
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            let parsed = parse_semantic_check_args(&rest)?;
            let root = repo_root();
            let root_inventory = arch_check::load_workspace_inventory(&root.join("Cargo.toml"))?;
            let tools_inventory = xtask::phase3_check::load_tools_workspace_inventory(&root)?;
            let clippy_result = if parsed.inventory_only {
                eprintln!(
                    "warning: semantic-check running with --inventory-only; Clippy `sim-mode-a` check skipped"
                );
                Ok(())
            } else {
                let target_dir = xtask::resolve_cargo_target_dir(&root)?;
                xtask::phase3_check::run_tools_semantic_clippy_check_with_inventory(
                    &root,
                    &tools_inventory,
                    &[
                        "--profile",
                        "sim-mode-a",
                        "--workspace",
                        "--all-targets",
                        "--locked",
                    ],
                    &target_dir,
                )
            };
            let summarize = |inv: &arch_check::WorkspaceInventory| {
                let packages: Vec<serde_json::Value> = inv
                    .packages
                    .iter()
                    .map(|pkg| {
                        let targets: Vec<serde_json::Value> = pkg
                            .targets
                            .iter()
                            .map(|t| {
                                serde_json::json!({
                                    "name": t.name,
                                    "kinds": t.kinds,
                                })
                            })
                            .collect();
                        serde_json::json!({
                            "name": pkg.name,
                            "features": pkg.features,
                            "targets": targets,
                        })
                    })
                    .collect();
                serde_json::json!({
                    "workspace_root": inv.workspace_root.display().to_string(),
                    "package_count": inv.packages.len(),
                    "target_count": inv.packages.iter().map(|p| p.targets.len()).sum::<usize>(),
                    "feature_count": inv.packages.iter().map(|p| p.features.len()).sum::<usize>(),
                    "packages": packages,
                })
            };
            let summary = serde_json::json!({
                "passed": clippy_result.is_ok(),
                "inventory_only": parsed.inventory_only,
                "clippy_checked": !parsed.inventory_only,
                "root_workspace": summarize(&root_inventory),
                "tools_workspace": summarize(&tools_inventory),
            });
            println!("{}", serde_json::to_string_pretty(&summary)?);
            if let Err(err) = clippy_result {
                return Err(err.into());
            }
        }
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(1);
        }
    }

    Ok(())
}

fn stage_cli_manpage_and_completions(dest: &Path) -> io::Result<()> {
    #[cfg(unix)]
    let mode = Some(0o644);
    #[cfg(not(unix))]
    let mode = None;

    let man_dir = dest.join("share/man/man1");
    fs::create_dir_all(&man_dir)?;
    xtask::atomic_write_with(&man_dir.join("ucc-cli.1"), mode, |f| {
        let mut man_writer = io::BufWriter::new(f);
        ucc_cli::cli::generate_manpage(&mut man_writer)?;
        man_writer.flush()
    })?;

    for (shell, rel) in [
        (Shell::Bash, "share/bash-completion/completions/ucc-cli"),
        (Shell::Zsh, "share/zsh/site-functions/_ucc-cli"),
        (Shell::Fish, "share/fish/vendor_completions.d/ucc-cli.fish"),
    ] {
        let out_path = dest.join(rel);
        let mut buf = Vec::new();
        ucc_cli::cli::generate_completions(shell, &mut buf);
        xtask::atomic_write_with(&out_path, mode, |f| f.write_all(&buf))?;
    }

    Ok(())
}

fn stage_uccd_manpage(dest: &Path) -> io::Result<()> {
    let man8_dir = dest.join("share/man/man8");
    fs::create_dir_all(&man8_dir)?;
    copy_repo_file_atomic(&repo_root().join("uccd/uccd.8"), &man8_dir.join("uccd.8"))
}

fn stage_cli_assets(dest: &Path) -> Result<(), Box<dyn std::error::Error>> {
    stage_cli_manpage_and_completions(dest)?;
    stage_uccd_manpage(dest)?;
    Ok(())
}

type BinaryDigest = (String, u64, String);

fn stage_dist_assets(
    dest: &Path,
    precomputed_hashes: Option<&[BinaryDigest]>,
) -> Result<(), Box<dyn std::error::Error>> {
    stage_cli_assets(dest)?;
    let root = repo_root();
    for (src_rel, dst_rel) in [
        ("uccd/uccd.service", "lib/systemd/system/uccd.service"),
        (
            "uccd/uccd-sleep.service",
            "lib/systemd/system/uccd-sleep.service",
        ),
        (
            "uccd/com.uniwill.uccd.conf",
            "share/dbus-1/system.d/com.uniwill.uccd.conf",
        ),
        (
            "uccd/com.uniwill.uccd.service",
            "share/dbus-1/system-services/com.uniwill.uccd.service",
        ),
        (
            "uccd/com.uniwill.uccd.policy",
            "share/polkit-1/actions/com.uniwill.uccd.policy",
        ),
    ] {
        let dst = dest.join(dst_rel);
        copy_repo_file_atomic(&root.join(src_rel), &dst)?;
    }
    let sleep_alias = dest.join("lib/systemd/system/uccd-pre-sleep.service");
    #[cfg(unix)]
    {
        xtask::atomic_symlink("uccd-sleep.service", &sleep_alias)?;
    }
    #[cfg(not(unix))]
    {
        copy_file_atomic(
            &dest.join("lib/systemd/system/uccd-sleep.service"),
            &sleep_alias,
        )?;
    }
    maintenance::install_user_systemd_units(&root, dest).map_err(io::Error::other)?;
    stage_release_metadata(&root, dest, precomputed_hashes)?;
    Ok(())
}

fn require_non_empty_path(flag_or_arg: &str, value: &str) -> Result<PathBuf, String> {
    if value.is_empty() {
        return Err(format!("{flag_or_arg} must not be empty"));
    }
    Ok(PathBuf::from(value))
}

fn parse_prepare_deployment_args(args: &[String]) -> Result<PrepareDeploymentArgs, String> {
    let mut build_dir = None;
    let mut data_dir = None;
    let mut tcc_dir = None;
    let mut tcc_archive = None;
    let mut normal_tests = None;
    let mut preview_tests = None;
    let mut sysfs_leds = None;
    let mut allow_gui_audit_failure = false;
    let mut output_dir = None;

    let mut after_double_dash = false;
    let mut i = 0;
    while i < args.len() {
        if after_double_dash {
            if output_dir.is_some() {
                return Err(format!("Unexpected extra argument: {}", args[i]));
            }
            output_dir = Some(require_non_empty_path("output directory", &args[i])?);
            i += 1;
            continue;
        }
        match args[i].as_str() {
            "--" => {
                after_double_dash = true;
            }
            "--build" => {
                if build_dir.is_some() {
                    return Err("Duplicate --build flag".to_string());
                }
                i += 1;
                build_dir = Some(require_non_empty_path(
                    "--build",
                    args.get(i).ok_or("--build requires a path")?,
                )?);
            }
            "--data" => {
                if data_dir.is_some() {
                    return Err("Duplicate --data flag".to_string());
                }
                i += 1;
                data_dir = Some(require_non_empty_path(
                    "--data",
                    args.get(i).ok_or("--data requires a path")?,
                )?);
            }
            "--tcc-dir" => {
                if tcc_dir.is_some() {
                    return Err("Duplicate --tcc-dir flag".to_string());
                }
                i += 1;
                tcc_dir = Some(require_non_empty_path(
                    "--tcc-dir",
                    args.get(i).ok_or("--tcc-dir requires a path")?,
                )?);
            }
            "--tcc-archive" => {
                if tcc_archive.is_some() {
                    return Err("Duplicate --tcc-archive flag".to_string());
                }
                i += 1;
                tcc_archive = Some(require_non_empty_path(
                    "--tcc-archive",
                    args.get(i).ok_or("--tcc-archive requires a path")?,
                )?);
            }
            "--normal-tests" => {
                if normal_tests.is_some() {
                    return Err("Duplicate --normal-tests flag".to_string());
                }
                i += 1;
                normal_tests = Some(require_non_empty_path(
                    "--normal-tests",
                    args.get(i).ok_or("--normal-tests requires a path")?,
                )?);
            }
            "--preview-tests" => {
                if preview_tests.is_some() {
                    return Err("Duplicate --preview-tests flag".to_string());
                }
                i += 1;
                preview_tests = Some(require_non_empty_path(
                    "--preview-tests",
                    args.get(i).ok_or("--preview-tests requires a path")?,
                )?);
            }
            "--sysfs-leds" => {
                if sysfs_leds.is_some() {
                    return Err("Duplicate --sysfs-leds flag".to_string());
                }
                i += 1;
                sysfs_leds = Some(require_non_empty_path(
                    "--sysfs-leds",
                    args.get(i).ok_or("--sysfs-leds requires a path")?,
                )?);
            }
            "--allow-gui-audit-failure" => allow_gui_audit_failure = true,
            other if other.starts_with('-') => {
                return Err(format!("Unknown prepare-deployment flag: {other}"));
            }
            other => {
                if output_dir.is_some() {
                    return Err(format!("Unexpected extra argument: {other}"));
                }
                output_dir = Some(require_non_empty_path("output directory", other)?);
            }
        }
        i += 1;
    }

    Ok(PrepareDeploymentArgs {
        build_dir: build_dir.ok_or("--build is required")?,
        data_dir: data_dir.ok_or("--data is required")?,
        tcc_dir: tcc_dir.unwrap_or_else(|| PathBuf::from("/etc/tcc")),
        tcc_archive: tcc_archive
            .unwrap_or_else(|| PathBuf::from("/opt/tuxedo-control-center/resources/app.asar")),
        normal_tests: normal_tests.ok_or("--normal-tests is required")?,
        preview_tests: preview_tests.ok_or("--preview-tests is required")?,
        sysfs_leds: sysfs_leds.unwrap_or_else(|| PathBuf::from("/sys/class/leds")),
        allow_gui_audit_failure,
        output_dir: output_dir.ok_or("output directory is required")?,
    })
}

fn run_deploy_cli(args: &[String], runner: &SystemCommandRunner) -> Result<(), String> {
    let mut install: Option<PathBuf> = None;
    let mut rollback: Option<PathBuf> = None;
    let mut root: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--install" => {
                if install.is_some() {
                    return Err("Duplicate --install flag".to_string());
                }
                i += 1;
                install = Some(require_non_empty_path(
                    "--install",
                    args.get(i).ok_or("--install requires a path")?,
                )?);
            }
            "--rollback" => {
                if rollback.is_some() {
                    return Err("Duplicate --rollback flag".to_string());
                }
                i += 1;
                rollback = Some(require_non_empty_path(
                    "--rollback",
                    args.get(i).ok_or("--rollback requires a path")?,
                )?);
            }
            "--root" => {
                if root.is_some() {
                    return Err("Duplicate --root flag".to_string());
                }
                i += 1;
                root = Some(require_non_empty_path(
                    "--root",
                    args.get(i).ok_or("--root requires a path")?,
                )?);
            }
            other => return Err(format!("Unknown deploy argument: {other}")),
        }
        i += 1;
    }

    if install.is_some() == rollback.is_some() {
        return Err("Specify exactly one of --install <bundle> or --rollback <backup>".to_string());
    }

    let root = root.unwrap_or_else(|| PathBuf::from("/"));
    let root = fs::canonicalize(&root)
        .map_err(|e| format!("Failed resolving root {}: {e}", root.display()))?;
    if root != Path::new("/") {
        return Err(format!(
            "Custom --root '{}' is not supported by deploy CLI (must resolve to '/')",
            root.display()
        ));
    }
    if !maintenance::current_euid_is_root() {
        return Err("System installation requires root (use pkexec)".to_string());
    }

    if let Some(bundle) = install {
        let mut mgr = DeploymentManager::new(&bundle, &root, runner);
        let backup = mgr.install()?;
        println!(
            "{}",
            serde_json::json!({ "installed": true, "backup": backup.display().to_string() })
        );
    } else if let Some(backup) = rollback {
        let resolved = fs::canonicalize(&backup)
            .map_err(|e| format!("Failed resolving backup {}: {e}", backup.display()))?;
        let mut mgr = DeploymentManager::from_backup(&resolved, &root, runner)?;
        mgr.rollback()?;
        println!(
            "{}",
            serde_json::json!({ "rolledBack": true, "backup": resolved.display().to_string() })
        );
    }
    Ok(())
}

fn run_desktop_transition_cli(args: &[String], runner: &SystemCommandRunner) -> Result<(), String> {
    let mut positional = Vec::new();
    let mut source: Option<PathBuf> = None;
    let mut preferences: Option<PathBuf> = None;
    let mut user_unit_dir: Option<PathBuf> = None;
    let mut home_flag: Option<PathBuf> = None;

    let mut after_double_dash = false;
    let mut i = 0;
    while i < args.len() {
        if after_double_dash {
            positional.push(args[i].clone());
            i += 1;
            continue;
        }
        match args[i].as_str() {
            "--" => {
                after_double_dash = true;
            }
            "--source" => {
                if source.is_some() {
                    return Err("Duplicate --source flag".to_string());
                }
                i += 1;
                source = Some(require_non_empty_path(
                    "--source",
                    args.get(i).ok_or("--source requires a path")?,
                )?);
            }
            "--preferences" => {
                if preferences.is_some() {
                    return Err("Duplicate --preferences flag".to_string());
                }
                i += 1;
                preferences = Some(require_non_empty_path(
                    "--preferences",
                    args.get(i).ok_or("--preferences requires a path")?,
                )?);
            }
            "--home" => {
                if home_flag.is_some() {
                    return Err("Duplicate --home flag".to_string());
                }
                i += 1;
                home_flag = Some(require_non_empty_path(
                    "--home",
                    args.get(i).ok_or("--home requires a path")?,
                )?);
            }
            "--user-unit-dir" => {
                if user_unit_dir.is_some() {
                    return Err("Duplicate --user-unit-dir flag".to_string());
                }
                i += 1;
                user_unit_dir = Some(require_non_empty_path(
                    "--user-unit-dir",
                    args.get(i).ok_or("--user-unit-dir requires a path")?,
                )?);
            }
            other if other.starts_with('-') => {
                return Err(format!("Unknown desktop-transition flag: {other}"));
            }
            other => positional.push(other.to_string()),
        }
        i += 1;
    }

    if positional.len() != 2 {
        return Err(
            "Usage: cargo xtask maintenance desktop-transition <quiesce|activate|restore> <state-dir> [--source <dir>] [--preferences <file>] [--home <dir>] [--user-unit-dir <dir>]"
                .to_string(),
        );
    }
    let action = positional[0].as_str();
    let state_dir = require_non_empty_path("<state-dir>", &positional[1])?;
    let home = home_flag
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .ok_or_else(|| {
            "HOME environment variable is not set; pass --home <dir> explicitly".to_string()
        })?;
    let mut transition = DesktopTransition::new(&state_dir, &home, runner);
    if let Some(dir) = user_unit_dir {
        transition = transition.with_user_unit_dir(dir);
    }
    match action {
        "quiesce" => {
            if preferences.is_some() {
                return Err("--preferences is not valid for quiesce".to_string());
            }
            let src = source.ok_or("--source is required for quiesce")?;
            let state = transition.quiesce(&src)?;
            let json = serde_json::to_string_pretty(&state)
                .map_err(|e| format!("Failed serializing desktop transition state: {e}"))?;
            println!("{json}");
        }
        "activate" => {
            if source.is_some() {
                return Err("--source is not valid for activate".to_string());
            }
            let prefs = preferences.ok_or("--preferences is required for activate")?;
            let state = transition.activate(&prefs)?;
            let json = serde_json::to_string_pretty(&state)
                .map_err(|e| format!("Failed serializing desktop transition state: {e}"))?;
            println!("{json}");
        }
        "restore" => {
            if source.is_some() {
                return Err("--source is not valid for restore".to_string());
            }
            if preferences.is_some() {
                return Err("--preferences is not valid for restore".to_string());
            }
            let state = transition.restore()?;
            let json = serde_json::to_string_pretty(&state)
                .map_err(|e| format!("Failed serializing desktop transition state: {e}"))?;
            println!("{json}");
        }
        other => return Err(format!("Unknown desktop-transition action: {other}")),
    }
    Ok(())
}

fn parse_capture_gallery_args(
    args: &[String],
    repo_root: &Path,
) -> Result<CaptureGalleryArgs, String> {
    let mut build_dir = None;
    let mut output_dir = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--build" => {
                if build_dir.is_some() {
                    return Err("Duplicate --build flag".to_string());
                }
                i += 1;
                build_dir = Some(require_non_empty_path(
                    "--build",
                    args.get(i).ok_or("--build requires a path")?,
                )?);
            }
            "--output" => {
                if output_dir.is_some() {
                    return Err("Duplicate --output flag".to_string());
                }
                i += 1;
                output_dir = Some(require_non_empty_path(
                    "--output",
                    args.get(i).ok_or("--output requires a path")?,
                )?);
            }
            other => return Err(format!("Unknown capture-gallery argument: {other}")),
        }
        i += 1;
    }

    Ok(CaptureGalleryArgs {
        build_dir: build_dir.ok_or("--build is required")?,
        output_dir: output_dir.unwrap_or_else(|| repo_root.join("screenshots/current")),
    })
}

struct LockPkg {
    name: String,
    version: String,
    source: Option<String>,
    checksum: Option<String>,
}

fn extract_lock_pkg_from_table(
    table: &dyn toml_edit::TableLike,
    idx: usize,
) -> Result<LockPkg, String> {
    let name = table
        .get("name")
        .and_then(toml_edit::Item::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            format!("Invalid Cargo.lock: package[{idx}] missing non-empty string `name`")
        })?
        .to_string();
    let version = table
        .get("version")
        .and_then(toml_edit::Item::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            format!(
                "Invalid Cargo.lock: package[{idx}] (`{name}`) missing non-empty string `version`"
            )
        })?
        .to_string();
    let source = match table.get("source") {
        None => None,
        Some(item) => Some(
            item.as_str()
                .ok_or_else(|| {
                    format!(
                        "Invalid Cargo.lock: package[{idx}] (`{name}`) `source` must be a string"
                    )
                })?
                .to_string(),
        ),
    };
    let checksum = match table.get("checksum") {
        None => None,
        Some(item) => Some(
            item.as_str()
                .ok_or_else(|| {
                    format!(
                        "Invalid Cargo.lock: package[{idx}] (`{name}`) `checksum` must be a string"
                    )
                })?
                .to_string(),
        ),
    };
    Ok(LockPkg {
        name,
        version,
        source,
        checksum,
    })
}

fn parse_cargo_lock_packages(lock_content: &str) -> Result<Vec<LockPkg>, String> {
    let doc = toml_edit::Document::parse(lock_content)
        .map_err(|e| format!("Invalid Cargo.lock TOML: {e}"))?;
    let mut pkgs = Vec::new();
    match doc.get("package") {
        None => {}
        Some(toml_edit::Item::ArrayOfTables(packages)) => {
            for (idx, table) in packages.iter().enumerate() {
                pkgs.push(extract_lock_pkg_from_table(table, idx)?);
            }
        }
        Some(toml_edit::Item::Value(toml_edit::Value::Array(packages))) => {
            for (idx, val) in packages.iter().enumerate() {
                let table = val
                    .as_inline_table()
                    .ok_or_else(|| format!("Invalid Cargo.lock: package[{idx}] must be a table"))?;
                pkgs.push(extract_lock_pkg_from_table(table, idx)?);
            }
        }
        Some(_) => {
            return Err("Invalid Cargo.lock: `package` must be an array of tables".to_string());
        }
    }
    Ok(pkgs)
}

fn push_purl_percent_encoded(out: &mut String, raw: &str) {
    use std::fmt::Write as _;
    for &b in raw.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
}

fn is_cmake_find_package_stop_keyword(tok: &str) -> bool {
    matches!(
        tok,
        "REQUIRED"
            | "QUIET"
            | "EXACT"
            | "CONFIG"
            | "MODULE"
            | "NO_MODULE"
            | "NO_POLICY_SCOPE"
            | "GLOBAL"
            | "BYPASS_PROVIDER"
            | "HINTS"
            | "PATHS"
            | "PATH_SUFFIXES"
            | "NAMES"
            | "CONFIGS"
            | "NO_DEFAULT_PATH"
            | "NO_PACKAGE_ROOT_PATH"
            | "NO_CMAKE_PATH"
            | "NO_CMAKE_ENVIRONMENT_PATH"
            | "NO_SYSTEM_ENVIRONMENT_PATH"
            | "NO_CMAKE_PACKAGE_REGISTRY"
            | "NO_CMAKE_SYSTEM_PATH"
            | "NO_CMAKE_INSTALL_PREFIX"
            | "NO_CMAKE_SYSTEM_PACKAGE_REGISTRY"
            | "CMAKE_FIND_ROOT_PATH_BOTH"
            | "ONLY_CMAKE_FIND_ROOT_PATH"
            | "NO_CMAKE_FIND_ROOT_PATH"
            | "REGISTRY_VIEW"
    )
}

fn skip_cmake_ws_and_comments(bytes: &[u8], mut i: usize) -> usize {
    let len = bytes.len();
    while i < len {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
        } else if bytes[i] == b'#' {
            i = xtask::skip_cmake_comment(bytes, i);
        } else {
            break;
        }
    }
    i
}

fn parse_cmake_qt6_components(cmake_raw: &str) -> Vec<String> {
    let bytes = cmake_raw.as_bytes();
    let len = bytes.len();
    let mut comps = Vec::new();
    let mut i = 0usize;

    while i < len {
        i = skip_cmake_ws_and_comments(bytes, i);
        if i >= len {
            break;
        }
        // Skip bracket arguments and quoted strings outside command names.
        if bytes[i] == b'[' {
            if let Some((_, _, end, _)) = xtask::try_scan_cmake_bracket_arg(bytes, i) {
                i = end;
                continue;
            }
        }
        if bytes[i] == b'"' {
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    let ch = cmake_raw[i + 1..].chars().next().unwrap_or('\0');
                    i += 1 + ch.len_utf8();
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                let ch = cmake_raw[i..].chars().next().unwrap_or('\0');
                i += ch.len_utf8();
            }
            continue;
        }
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = &cmake_raw[start..i];
            let after_ws = skip_cmake_ws_and_comments(bytes, i);
            if after_ws < len && bytes[after_ws] == b'(' {
                let mut pos = after_ws + 1;
                let mut depth = 1usize;
                let mut tokens: Vec<String> = Vec::new();
                while pos < len && depth > 0 {
                    pos = skip_cmake_ws_and_comments(bytes, pos);
                    if pos >= len {
                        break;
                    }
                    if bytes[pos] == b'[' {
                        if let Some((inner_start, inner_end, end, closed)) =
                            xtask::try_scan_cmake_bracket_arg(bytes, pos)
                        {
                            pos = end;
                            if !closed {
                                break;
                            }
                            if depth == 1 {
                                let mut content = &cmake_raw[inner_start..inner_end];
                                if let Some(stripped) = content.strip_prefix("\r\n") {
                                    content = stripped;
                                } else if let Some(stripped) = content.strip_prefix('\n') {
                                    content = stripped;
                                }
                                if !content.is_empty() {
                                    tokens.push(content.to_string());
                                }
                            }
                            continue;
                        }
                    }
                    match bytes[pos] {
                        b'(' => {
                            depth += 1;
                            pos += 1;
                        }
                        b')' => {
                            depth -= 1;
                            pos += 1;
                        }
                        b'"' => {
                            pos += 1;
                            let mut val = String::new();
                            let mut closed_quote = false;
                            while pos < len {
                                if bytes[pos] == b'\\' && pos + 1 < len {
                                    let ch = cmake_raw[pos + 1..].chars().next().unwrap_or('\0');
                                    val.push(ch);
                                    pos += 1 + ch.len_utf8();
                                    continue;
                                }
                                if bytes[pos] == b'"' {
                                    pos += 1;
                                    closed_quote = true;
                                    break;
                                }
                                let ch = cmake_raw[pos..].chars().next().unwrap_or('\0');
                                val.push(ch);
                                pos += ch.len_utf8();
                            }
                            if !closed_quote {
                                break;
                            }
                            if depth == 1 && !val.is_empty() {
                                tokens.push(val);
                            }
                        }
                        _ => {
                            let mut val = String::new();
                            while pos < len
                                && !bytes[pos].is_ascii_whitespace()
                                && !matches!(bytes[pos], b'(' | b')' | b'#' | b'"')
                            {
                                if bytes[pos] == b'\\' && pos + 1 < len {
                                    let ch = cmake_raw[pos + 1..].chars().next().unwrap_or('\0');
                                    val.push(ch);
                                    pos += 1 + ch.len_utf8();
                                    continue;
                                }
                                let ch = cmake_raw[pos..].chars().next().unwrap_or('\0');
                                val.push(ch);
                                pos += ch.len_utf8();
                            }
                            if depth == 1 && !val.is_empty() {
                                tokens.push(val);
                            }
                        }
                    }
                }
                i = pos;
                if depth == 0
                    && ident.eq_ignore_ascii_case("find_package")
                    && tokens.first().map(String::as_str) == Some("Qt6")
                {
                    let mut saw_components_kw = false;
                    for tok in tokens.iter().skip(1) {
                        if tok == "COMPONENTS" || tok == "OPTIONAL_COMPONENTS" {
                            saw_components_kw = true;
                            continue;
                        }
                        if is_cmake_find_package_stop_keyword(tok) {
                            saw_components_kw = false;
                            continue;
                        }
                        if saw_components_kw && !tok.is_empty() && !comps.iter().any(|c| c == tok) {
                            comps.push(tok.clone());
                        }
                    }
                }
            } else {
                i = after_ws;
            }
            continue;
        }
        i += 1;
    }

    comps
}

fn parse_kbuild_module_name(kbuild_raw: &str) -> Option<String> {
    for raw_line in kbuild_raw.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        let Some(rest) = line.strip_prefix("obj-m") else {
            continue;
        };
        let trimmed_rest = rest.trim_start();
        let rhs = if let Some(v) = trimmed_rest.strip_prefix(":=") {
            v.trim()
        } else if let Some(v) = trimmed_rest.strip_prefix("+=") {
            v.trim()
        } else if let Some(v) = trimmed_rest.strip_prefix("?=") {
            v.trim()
        } else if let Some(v) = trimmed_rest.strip_prefix('=') {
            v.trim()
        } else {
            continue;
        };
        if let Some(first) = rhs.split_whitespace().next() {
            return Some(first.trim_end_matches(".o").to_string());
        }
    }
    None
}

fn generate_sbom_json_with_contours(
    root_lock_raw: &str,
    tools_lock_raw: Option<&str>,
    cmake_sources: &[&str],
    kbuild_raw: Option<&str>,
    app_version: &str,
) -> Result<String, String> {
    use std::collections::{BTreeMap, BTreeSet};

    struct SbomCargoEntry {
        pkg: LockPkg,
        scope: &'static str,
    }

    type SbomPkgKey = (String, String, Option<String>, Option<String>, &'static str);
    let mut seen_exact: BTreeSet<SbomPkgKey> = BTreeSet::new();
    let mut cargo_entries: Vec<SbomCargoEntry> = Vec::new();
    let mut nv_counts: BTreeMap<(String, String), usize> = BTreeMap::new();

    for pkg in parse_cargo_lock_packages(root_lock_raw)
        .map_err(|e| format!("Failed parsing Cargo.lock: {e}"))?
    {
        if seen_exact.insert((
            pkg.name.clone(),
            pkg.version.clone(),
            pkg.source.clone(),
            pkg.checksum.clone(),
            "rust-root-workspace",
        )) {
            *nv_counts
                .entry((pkg.name.clone(), pkg.version.clone()))
                .or_insert(0) += 1;
            cargo_entries.push(SbomCargoEntry {
                pkg,
                scope: "rust-root-workspace",
            });
        }
    }

    let mut contours: Vec<&'static str> = vec!["rust-root-workspace"];
    if let Some(tools_raw) = tools_lock_raw {
        contours.push("tools-workspace");
        for pkg in parse_cargo_lock_packages(tools_raw)
            .map_err(|e| format!("Failed parsing tools/Cargo.lock: {e}"))?
        {
            if seen_exact.insert((
                pkg.name.clone(),
                pkg.version.clone(),
                pkg.source.clone(),
                pkg.checksum.clone(),
                "tools-workspace",
            )) {
                *nv_counts
                    .entry((pkg.name.clone(), pkg.version.clone()))
                    .or_insert(0) += 1;
                cargo_entries.push(SbomCargoEntry {
                    pkg,
                    scope: "tools-workspace",
                });
            }
        }
    }

    let mut qt6_components: Vec<String> = Vec::new();
    for cmake_raw in cmake_sources {
        for comp in parse_cmake_qt6_components(cmake_raw) {
            // `Qt6::Test` is only enabled under `if( BUILD_TESTS )` and is not a runtime GUI dependency.
            if comp == "Test" {
                continue;
            }
            if !qt6_components.iter().any(|existing| existing == &comp) {
                qt6_components.push(comp);
            }
        }
    }
    let has_cmake_gui = !cmake_sources.is_empty();
    if has_cmake_gui {
        contours.push("qt6-cpp-gui");
    }

    let kernel_mod = kbuild_raw.and_then(parse_kbuild_module_name);
    let has_kernel_mod = kbuild_raw.is_some();
    if has_kernel_mod {
        contours.push("kernel-module");
    }

    let mut used_purls: BTreeSet<String> = BTreeSet::new();
    let mut components: Vec<serde_json::Value> =
        Vec::with_capacity(cargo_entries.len() + qt6_components.len() + 2);

    for entry in &cargo_entries {
        let pkg = &entry.pkg;
        let mut purl = String::from("pkg:cargo/");
        push_purl_percent_encoded(&mut purl, &pkg.name);
        purl.push('@');
        push_purl_percent_encoded(&mut purl, &pkg.version);
        if nv_counts
            .get(&(pkg.name.clone(), pkg.version.clone()))
            .copied()
            .unwrap_or(0)
            > 1
        {
            purl.push_str("?source=");
            push_purl_percent_encoded(&mut purl, pkg.source.as_deref().unwrap_or("path"));
            if entry.scope != "rust-root-workspace" {
                purl.push_str("&scope=");
                push_purl_percent_encoded(&mut purl, entry.scope);
            }
            if used_purls.contains(&purl) {
                let mut instance = 2usize;
                loop {
                    let candidate = format!("{purl}&instance={instance}");
                    if !used_purls.contains(&candidate) {
                        purl = candidate;
                        break;
                    }
                    instance += 1;
                }
            }
        } else if entry.scope != "rust-root-workspace" {
            purl.push_str("?scope=");
            push_purl_percent_encoded(&mut purl, entry.scope);
        }
        used_purls.insert(purl.clone());

        let mut obj = serde_json::Map::new();
        obj.insert("type".to_string(), serde_json::json!("library"));
        obj.insert("name".to_string(), serde_json::json!(pkg.name));
        obj.insert("version".to_string(), serde_json::json!(pkg.version));
        obj.insert("purl".to_string(), serde_json::json!(purl));
        if let Some(ref source) = pkg.source {
            obj.insert("description".to_string(), serde_json::json!(source));
        }
        if let Some(ref checksum) = pkg.checksum {
            obj.insert(
                "hashes".to_string(),
                serde_json::json!([{"alg": "SHA-256", "content": checksum}]),
            );
        }
        obj.insert(
            "properties".to_string(),
            serde_json::json!([{"name": "ucc:scope", "value": entry.scope}]),
        );
        components.push(serde_json::Value::Object(obj));
    }

    if has_cmake_gui {
        let mut gui_purl = String::from("pkg:generic/ucc-gui@");
        push_purl_percent_encoded(&mut gui_purl, app_version);
        components.push(serde_json::json!({
            "type": "application",
            "name": "ucc-gui",
            "version": app_version,
            "purl": gui_purl,
            "description": "Qt6 C++ desktop GUI (CMakeLists.txt)",
            "properties": [
                {"name": "ucc:scope", "value": "qt6-cpp-gui"},
                {"name": "ucc:build-system", "value": "CMakeLists.txt"}
            ]
        }));
        for qt_comp in &qt6_components {
            let mut qt_purl = String::from("pkg:generic/Qt6-");
            push_purl_percent_encoded(&mut qt_purl, qt_comp);
            qt_purl.push_str("@6");
            components.push(serde_json::json!({
                "type": "library",
                "name": format!("Qt6::{qt_comp}"),
                "version": "6",
                "purl": qt_purl,
                "description": "Qt6 C++ component declared in CMakeLists.txt",
                "properties": [
                    {"name": "ucc:scope", "value": "qt6-cpp-gui"}
                ]
            }));
        }
    }

    if has_kernel_mod {
        let obj_name = kernel_mod.as_deref().unwrap_or("uwcc_rs");
        let mut k_purl = String::from("pkg:generic/uwcc-rs@");
        push_purl_percent_encoded(&mut k_purl, app_version);
        components.push(serde_json::json!({
            "type": "library",
            "name": "uwcc-rs",
            "version": app_version,
            "purl": k_purl,
            "description": format!("Rust-for-Linux out-of-tree kernel module ({obj_name}.ko via kernel/uwcc-rs/Kbuild)"),
            "properties": [
                {"name": "ucc:scope", "value": "kernel-module"},
                {"name": "ucc:kbuild", "value": "kernel/uwcc-rs/Kbuild"}
            ]
        }));
    }

    let doc = serde_json::json!({
        "bomFormat": "CycloneDX",
        "specVersion": "1.5",
        "metadata": {
            "component": {
                "type": "application",
                "name": "ucc-rusted",
                "version": app_version,
                "properties": [
                    {"name": "ucc:coverage-contours", "value": contours.join(",")}
                ]
            }
        },
        "components": components
    });
    let mut rendered = serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{}".to_string());
    rendered.push('\n');
    Ok(rendered)
}

fn read_required_sbom_input(root: &Path, rel: &str) -> Result<String, Box<dyn std::error::Error>> {
    let path = root.join(rel);
    xtask::read_regular_to_string_nofollow(&path).map_err(|e| {
        format!(
            "Failed to read required SBOM input `{rel}` ({}): {e}",
            path.display()
        )
        .into()
    })
}

pub fn generate_sbom_json(
    root: &Path,
    app_version: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let lock_raw = read_required_sbom_input(root, "Cargo.lock")?;
    let tools_lock_raw = read_required_sbom_input(root, "tools/Cargo.lock")?;
    let root_cmake_raw = read_required_sbom_input(root, "CMakeLists.txt")?;
    let gui_cmake_raw = read_required_sbom_input(root, "ucc-gui/CMakeLists.txt")?;
    let cmake_sources: Vec<&str> = vec![root_cmake_raw.as_str(), gui_cmake_raw.as_str()];
    let kbuild_raw = read_required_sbom_input(root, "kernel/uwcc-rs/Kbuild")?;
    Ok(generate_sbom_json_with_contours(
        &lock_raw,
        Some(tools_lock_raw.as_str()),
        &cmake_sources,
        Some(kbuild_raw.as_str()),
        app_version,
    )?)
}

/// UCC-21: Generate a target-scoped CycloneDX SBOM bound to the actually staged
/// runtime payload (`all_entries` with SHA-256 digests and `includes_gui`).
/// Excludes offline dev/sim crates (`tools/Cargo.lock`) and out-of-tree DKMS
/// kernel sources (`uwcc-rs`), and includes Qt6 GUI components strictly when
/// `bin/ucc-gui` is present in the staged payload.
pub fn generate_staged_sbom_json(
    root: &Path,
    app_version: &str,
    staged_entries: &[BinaryDigest],
    includes_gui: bool,
) -> Result<String, Box<dyn std::error::Error>> {
    let lock_raw = read_required_sbom_input(root, "Cargo.lock")?;
    let (root_cmake_raw, gui_cmake_raw);
    let cmake_sources: Vec<&str> = if includes_gui {
        root_cmake_raw = read_required_sbom_input(root, "CMakeLists.txt")?;
        gui_cmake_raw = read_required_sbom_input(root, "ucc-gui/CMakeLists.txt")?;
        vec![root_cmake_raw.as_str(), gui_cmake_raw.as_str()]
    } else {
        Vec::new()
    };
    let base_rendered =
        generate_sbom_json_with_contours(&lock_raw, None, &cmake_sources, None, app_version)?;
    let mut doc: serde_json::Value = serde_json::from_str(&base_rendered)?;
    let artifacts_scope = if includes_gui {
        "rust-runtime+qt6-gui"
    } else {
        "rust-runtime-only"
    };
    if let Some(props) = doc
        .pointer_mut("/metadata/component/properties")
        .and_then(|v| v.as_array_mut())
    {
        props.push(serde_json::json!({
            "name": "ucc:artifacts-scope",
            "value": artifacts_scope
        }));
    }
    if let Some(comps) = doc.get_mut("components").and_then(|v| v.as_array_mut()) {
        let mut used_purls: std::collections::BTreeSet<String> = comps
            .iter()
            .filter_map(|c| c.get("purl").and_then(|v| v.as_str()).map(str::to_string))
            .collect();
        for (idx, (rel, byte_len, digest)) in staged_entries.iter().enumerate() {
            let name = rel.rsplit('/').next().unwrap_or(rel.as_str());
            let mut purl = String::from("pkg:generic/ucc-staged/");
            push_purl_percent_encoded(&mut purl, name);
            purl.push('@');
            push_purl_percent_encoded(&mut purl, app_version);
            if !used_purls.insert(purl.clone()) {
                purl.push_str("?path=");
                push_purl_percent_encoded(&mut purl, rel);
                if !used_purls.insert(purl.clone()) {
                    purl.push_str(&format!("&idx={idx}"));
                    used_purls.insert(purl.clone());
                }
            }
            comps.push(serde_json::json!({
                "type": "application",
                "name": name,
                "version": app_version,
                "purl": purl,
                "hashes": [
                    {"alg": "SHA-256", "content": digest}
                ],
                "properties": [
                    {"name": "ucc:scope", "value": "staged-runtime"},
                    {"name": "ucc:staged-path", "value": rel},
                    {"name": "ucc:bytes", "value": byte_len.to_string()}
                ]
            }));
        }
    }
    let mut rendered = serde_json::to_string_pretty(&doc)?;
    rendered.push('\n');
    Ok(rendered)
}

fn current_git_short_sha(root: &Path) -> String {
    let env_commit = std::env::var("UCC_BUILD_COMMIT").ok();
    current_git_short_sha_with_env(root, env_commit.as_deref())
}

fn current_git_short_sha_with_env(root: &Path, env_commit: Option<&str>) -> String {
    if let Some(trimmed) = env_commit.map(str::trim).filter(|s| !s.is_empty()) {
        return trimmed.to_string();
    }
    if let Some(git_sha) = std::process::Command::new("git")
        .current_dir(root)
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
    {
        return git_sha;
    }
    if let Ok(file_sha) = xtask::read_regular_to_string_nofollow(&root.join(".release-commit")) {
        let trimmed = file_sha.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    "unknown".to_string()
}

fn rollback_optional_file_if_changed<W>(
    path: &Path,
    prev: Option<&[u8]>,
    file_mode: Option<u32>,
    write_fn: &mut W,
    rollback_errors: &mut Vec<String>,
) where
    W: FnMut(&Path, &[u8], Option<u32>) -> io::Result<()>,
{
    let needs_rollback =
        match xtask::read_optional_regular_bytes_nofollow(path, xtask::MAX_REGULAR_TEXT_BYTES) {
            Ok(current) => current.as_deref() != prev,
            Err(read_err) => {
                rollback_errors.push(format!(
                    "rollback inspection of {} failed: {read_err}",
                    path.display()
                ));
                false
            }
        };
    if !needs_rollback {
        return;
    }
    match prev {
        Some(bytes) => {
            if let Err(rb_err) = write_fn(path, bytes, file_mode) {
                rollback_errors.push(format!(
                    "rollback restore of {} failed: {rb_err}",
                    path.display()
                ));
            }
        }
        None => match fs::remove_file(path) {
            Ok(()) => {}
            Err(rb_err) if rb_err.kind() == io::ErrorKind::NotFound => {}
            Err(rb_err) => {
                rollback_errors.push(format!(
                    "rollback removal of {} failed: {rb_err}",
                    path.display()
                ));
            }
        },
    }
}

fn write_release_metadata_pair_with<W>(
    manifest_path: &Path,
    manifest_bytes: &[u8],
    sbom_path: &Path,
    sbom_bytes: &[u8],
    file_mode: Option<u32>,
    mut write_fn: W,
) -> Result<(), Box<dyn std::error::Error>>
where
    W: FnMut(&Path, &[u8], Option<u32>) -> io::Result<()>,
{
    let prev_manifest =
        xtask::read_optional_regular_bytes_nofollow(manifest_path, xtask::MAX_REGULAR_TEXT_BYTES)?;
    let prev_sbom =
        xtask::read_optional_regular_bytes_nofollow(sbom_path, xtask::MAX_REGULAR_TEXT_BYTES)?;
    if let Err(err) = write_fn(manifest_path, manifest_bytes, file_mode) {
        let mut rollback_errors = Vec::new();
        rollback_optional_file_if_changed(
            manifest_path,
            prev_manifest.as_deref(),
            file_mode,
            &mut write_fn,
            &mut rollback_errors,
        );
        if rollback_errors.is_empty() {
            return Err(err.into());
        }
        return Err(format!(
            "Failed writing {}: {err}; rollback errors: {}",
            manifest_path.display(),
            rollback_errors.join("; ")
        )
        .into());
    }
    if let Err(err) = write_fn(sbom_path, sbom_bytes, file_mode) {
        let mut rollback_errors = Vec::new();
        for (path, prev) in [
            (sbom_path, prev_sbom.as_deref()),
            (manifest_path, prev_manifest.as_deref()),
        ] {
            rollback_optional_file_if_changed(
                path,
                prev,
                file_mode,
                &mut write_fn,
                &mut rollback_errors,
            );
        }
        if rollback_errors.is_empty() {
            return Err(err.into());
        }
        return Err(format!(
            "Failed writing {}: {err}; rollback errors: {}",
            sbom_path.display(),
            rollback_errors.join("; ")
        )
        .into());
    }
    Ok(())
}

fn stage_release_metadata(
    root: &Path,
    dest: &Path,
    precomputed_hashes: Option<&[BinaryDigest]>,
) -> Result<(), Box<dyn std::error::Error>> {
    let cargo_raw = xtask::read_regular_to_string_nofollow(&root.join("Cargo.toml"))?;
    let version = parse_manifest_version(ManifestKind::CargoToml, &cargo_raw)?;
    let commit = current_git_short_sha(root);
    let doc_dir = dest.join("share/doc/ucc");
    fs::create_dir_all(&doc_dir)?;

    let mut all_entries: Vec<BinaryDigest> = match precomputed_hashes {
        Some(entries) => entries.to_vec(),
        None => {
            let hashed: Vec<io::Result<BinaryDigest>> = std::thread::scope(|s| {
                let handles: Vec<_> = RUNTIME_BINARIES
                    .iter()
                    .map(|&(name, subdir)| {
                        s.spawn(move || -> io::Result<BinaryDigest> {
                            let filename = bin_filename(name);
                            let rel = format!("{subdir}/{filename}");
                            let (file, _) = xtask::open_regular_file_nofollow(&dest.join(&rel))?;
                            let (byte_len, digest) = sha256_reader(file)?;
                            Ok((rel, byte_len, digest))
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| {
                        h.join()
                            .unwrap_or_else(|_| Err(io::Error::other("sha256 worker panicked")))
                    })
                    .collect()
            });
            hashed.into_iter().collect::<io::Result<Vec<_>>>()?
        }
    };

    // F-24: Optionally include `bin/ucc-gui` when present in the staged dist tree.
    let gui_rel = format!("bin/{}", bin_filename("ucc-gui"));
    let mut includes_gui = all_entries.iter().any(|(p, _, _)| p == &gui_rel);
    if !includes_gui {
        let gui_path = dest.join(&gui_rel);
        match xtask::open_regular_file_nofollow(&gui_path) {
            Ok((file, _)) => {
                let (byte_len, digest) = sha256_reader(file)?;
                all_entries.push((gui_rel, byte_len, digest));
                includes_gui = true;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    let artifacts_scope = if includes_gui {
        "rust-runtime+qt6-gui"
    } else {
        "rust-runtime-only"
    };

    let binaries_json: Vec<serde_json::Value> = all_entries
        .iter()
        .map(|(rel, byte_len, digest)| {
            serde_json::json!({
                "path": rel,
                "bytes": byte_len,
                "sha256": digest,
            })
        })
        .collect();
    let mut manifest = serde_json::to_string_pretty(&serde_json::json!({
        "package": "ucc-rusted",
        "version": version,
        "commit": commit,
        "artifacts_scope": artifacts_scope,
        "binaries": binaries_json,
    }))?;
    manifest.push('\n');
    let sbom = generate_staged_sbom_json(root, &version, &all_entries, includes_gui)?;
    xtask::maintenance::verify_cyclonedx_sbom_json(&sbom)?;

    let manifest_path = doc_dir.join("RELEASE_MANIFEST.json");
    let sbom_path = doc_dir.join("SBOM.json");
    #[cfg(unix)]
    let file_mode = Some(0o644);
    #[cfg(not(unix))]
    let file_mode = None;
    write_release_metadata_pair_with(
        &manifest_path,
        manifest.as_bytes(),
        &sbom_path,
        sbom.as_bytes(),
        file_mode,
        xtask::atomic_write_bytes,
    )?;
    Ok(())
}

fn is_executable_file(path: &Path) -> bool {
    path.metadata().is_ok_and(|m| {
        if !m.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            m.permissions().mode() & 0o111 != 0
        }
        #[cfg(not(unix))]
        {
            true
        }
    })
}

fn check_runtime_binaries_present(bins: &Path) -> io::Result<()> {
    for (name, _) in RUNTIME_BINARIES {
        let src = bins.join(bin_filename(name));
        if !is_executable_file(&src) {
            return Err(io::Error::other(format!(
                "required executable missing or not executable: {}",
                src.display()
            )));
        }
    }
    Ok(())
}

fn ensure_opened_executable(src: &Path, src_meta: &fs::Metadata) -> io::Result<()> {
    #[cfg(unix)]
    {
        if src_meta.permissions().mode() & 0o111 == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("runtime binary is no longer executable: {}", src.display()),
            ));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (src, src_meta);
    }
    Ok(())
}

fn copy_file_atomic_with_open(
    src: &Path,
    dst: &Path,
    nofollow: bool,
    require_executable: bool,
) -> io::Result<()> {
    let (mut src_file, src_meta) = if nofollow {
        xtask::open_regular_file_nofollow(src)?
    } else {
        xtask::open_regular_file_nonblock(src)?
    };
    if require_executable {
        ensure_opened_executable(src, &src_meta)?;
    }
    #[cfg(unix)]
    let mode = {
        let _ = &src_meta;
        Some(if require_executable { 0o755 } else { 0o644 })
    };
    #[cfg(not(unix))]
    let mode = {
        let _ = &src_meta;
        None
    };
    xtask::atomic_write_with(dst, mode, |dst_file| {
        let mut dst_writer = io::BufWriter::with_capacity(64 * 1024, dst_file);
        io::copy(&mut src_file, &mut dst_writer)?;
        dst_writer.flush()
    })
}

fn copy_repo_file_atomic(src: &Path, dst: &Path) -> io::Result<()> {
    copy_file_atomic_with_open(src, dst, true, false)
}

#[cfg_attr(unix, allow(dead_code))]
fn copy_file_atomic(src: &Path, dst: &Path) -> io::Result<()> {
    copy_file_atomic_with_open(src, dst, false, false)
}

fn copy_executable_atomic(src: &Path, dst: &Path) -> io::Result<()> {
    copy_file_atomic_with_open(src, dst, false, true)
}

fn copy_and_hash_file(src: &Path, dst: &Path) -> io::Result<(u64, String)> {
    let (src_file, src_meta) = xtask::open_regular_file_nonblock(src)?;
    ensure_opened_executable(src, &src_meta)?;
    #[cfg(unix)]
    let mode = {
        let _ = &src_meta;
        Some(0o755)
    };
    #[cfg(not(unix))]
    let mode = {
        let _ = &src_meta;
        None
    };
    xtask::atomic_write_with(dst, mode, |dst_file| {
        let mut dst_writer = io::BufWriter::with_capacity(64 * 1024, dst_file);
        let (byte_len, digest) = sha256_reader(xtask::TeeReader::new(src_file, &mut dst_writer))?;
        dst_writer.flush()?;
        Ok((byte_len, digest))
    })
}

fn install_runtime(dest: &Path, bins: &Path) -> io::Result<()> {
    check_runtime_binaries_present(bins)?;
    for (_, subdir) in RUNTIME_BINARIES {
        fs::create_dir_all(dest.join(subdir))?;
    }
    let results: Vec<io::Result<()>> = std::thread::scope(|s| {
        let handles: Vec<_> = RUNTIME_BINARIES
            .iter()
            .map(|&(name, subdir)| {
                s.spawn(move || -> io::Result<()> {
                    let filename = bin_filename(name);
                    let src = bins.join(&filename);
                    let dst = dest.join(subdir).join(&filename);
                    copy_executable_atomic(&src, &dst)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(io::Error::other("copy worker panicked")))
            })
            .collect()
    });
    results.into_iter().collect::<io::Result<()>>()?;
    stage_cli_manpage_and_completions(dest)?;
    let version = read_manifest_version(&repo_root().join("Cargo.toml"), ManifestKind::CargoToml)?;
    write_installed_version_marker(dest, &version)
}

fn read_manifest_version(path: &Path, kind: ManifestKind) -> io::Result<String> {
    let raw = xtask::read_regular_to_string_nofollow(path)?;
    parse_manifest_version(kind, &raw).map_err(io::Error::other)
}

fn write_installed_version_marker(dest: &Path, version: &str) -> io::Result<()> {
    let ucc_dir = dest.join("share/ucc");
    fs::create_dir_all(&ucc_dir)?;
    #[cfg(unix)]
    let mode = Some(0o644);
    #[cfg(not(unix))]
    let mode = None;
    xtask::atomic_write_with(&ucc_dir.join("installed_version"), mode, |f| {
        writeln!(f, "{version}")
    })
}

fn install_runtime_and_hash(dest: &Path, bins: &Path) -> io::Result<Vec<BinaryDigest>> {
    check_runtime_binaries_present(bins)?;
    for (_, subdir) in RUNTIME_BINARIES {
        fs::create_dir_all(dest.join(subdir))?;
    }
    let results: Vec<io::Result<BinaryDigest>> = std::thread::scope(|s| {
        let handles: Vec<_> = RUNTIME_BINARIES
            .iter()
            .map(|&(name, subdir)| {
                s.spawn(move || -> io::Result<BinaryDigest> {
                    let filename = bin_filename(name);
                    let src = bins.join(&filename);
                    let rel = format!("{subdir}/{filename}");
                    let dst = dest.join(&rel);
                    let (byte_len, digest) = copy_and_hash_file(&src, &dst)?;
                    Ok((rel, byte_len, digest))
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(io::Error::other("copy+hash worker panicked")))
            })
            .collect()
    });
    let digests: Vec<BinaryDigest> = results.into_iter().collect::<io::Result<_>>()?;
    let version = read_manifest_version(&repo_root().join("Cargo.toml"), ManifestKind::CargoToml)?;
    write_installed_version_marker(dest, &version)?;
    Ok(digests)
}

fn generate_all_completions(out_dir: &Path) -> Result<(), Box<dyn std::error::Error>> {
    fs::create_dir_all(out_dir)?;

    let shells = [
        (Shell::Bash, "ucc-cli.bash"),
        (Shell::Zsh, "_ucc-cli"),
        (Shell::Fish, "ucc-cli.fish"),
    ];

    for (shell, filename) in shells {
        let path = out_dir.join(filename);
        let mut buf = Vec::new();
        ucc_cli::cli::generate_completions(shell, &mut buf);
        #[cfg(unix)]
        let file_mode = Some(0o644);
        #[cfg(not(unix))]
        let file_mode = None;
        xtask::atomic_write_with(&path, file_mode, |f| f.write_all(&buf))?;
        println!("Generated completion: {}", path.display());
    }

    Ok(())
}

fn generate_all_manpages(out_dir: &Path) -> Result<(), Box<dyn std::error::Error>> {
    fs::create_dir_all(out_dir)?;

    let path = out_dir.join("ucc-cli.1");
    #[cfg(unix)]
    let file_mode = Some(0o644);
    #[cfg(not(unix))]
    let file_mode = None;
    xtask::atomic_write_with(&path, file_mode, |f| {
        let mut writer = io::BufWriter::new(f);
        ucc_cli::cli::generate_manpage(&mut writer)?;
        writer.flush()
    })?;
    println!("Generated man page: {}", path.display());

    let daemon_man = out_dir.join("uccd.8");
    copy_repo_file_atomic(&repo_root().join("uccd/uccd.8"), &daemon_man)?;
    println!("Staged man page: {}", daemon_man.display());

    Ok(())
}

fn build_fixtures() -> Result<PathBuf, Box<dyn std::error::Error>> {
    let root = repo_root();
    let base_dir = std::env::var_os("UCC_FIXTURES_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .map(Ok::<PathBuf, String>)
        .unwrap_or_else(|| Ok(cargo_target_dir()?.join("fixtures")))?;

    let stand_dir = base_dir.join("stand");
    let extra_dir = base_dir.join("extra");
    fs::create_dir_all(&stand_dir)?;
    fs::create_dir_all(extra_dir.join("index"))?;
    fs::create_dir_all(extra_dir.join("bdf"))?;

    let stand_src = root.join("stand-fixtures");
    let extra_src = root.join("extra-fixtures");
    let jobs: [Vec<OsString>; 5] = [
        vec![
            OsString::from("-shared"),
            OsString::from("-fPIC"),
            stand_src.join("nvml.c").into_os_string(),
            OsString::from("-o"),
            stand_dir.join("libnvidia-ml.so.1").into_os_string(),
        ],
        vec![
            OsString::from("-shared"),
            OsString::from("-fPIC"),
            stand_src.join("open-swap.c").into_os_string(),
            OsString::from("-ldl"),
            OsString::from("-o"),
            stand_dir.join("open-swap.so").into_os_string(),
        ],
        vec![
            OsString::from("-shared"),
            OsString::from("-fPIC"),
            extra_src.join("nvml.c").into_os_string(),
            OsString::from("-o"),
            extra_dir.join("index/libnvidia-ml.so.1").into_os_string(),
        ],
        vec![
            OsString::from("-DAUDIT_WITH_BDF"),
            OsString::from("-shared"),
            OsString::from("-fPIC"),
            extra_src.join("nvml.c").into_os_string(),
            OsString::from("-o"),
            extra_dir.join("bdf/libnvidia-ml.so.1").into_os_string(),
        ],
        vec![
            OsString::from("-shared"),
            OsString::from("-fPIC"),
            extra_src.join("open-ancestor.c").into_os_string(),
            OsString::from("-ldl"),
            OsString::from("-o"),
            extra_dir.join("open-ancestor.so").into_os_string(),
        ],
    ];
    run_cmds_parallel("cc", jobs)?;

    Ok(base_dir)
}

fn run_cmds_parallel<const N: usize>(
    prog: &str,
    jobs: [Vec<OsString>; N],
) -> Result<(), Box<dyn std::error::Error>> {
    let mut children = Vec::with_capacity(N);
    let mut first_err: Option<Box<dyn std::error::Error>> = None;
    for args in jobs {
        match std::process::Command::new(prog).args(&args).spawn() {
            Ok(child) => children.push(child),
            Err(err) => {
                first_err = Some(err.into());
                break;
            }
        }
    }
    for mut child in children {
        match child.wait() {
            Ok(status) if !status.success() && first_err.is_none() => {
                first_err = Some(format!("Command '{prog}' failed with status {status}").into());
            }
            Ok(_) => {}
            Err(err) if first_err.is_none() => first_err = Some(err.into()),
            Err(_) => {}
        }
    }
    if let Some(err) = first_err {
        return Err(err);
    }
    Ok(())
}

/// Validates strict SemVer `MAJOR.MINOR.PATCH` with optional `-prerelease` identifier.
pub fn validate_semver(version: &str) -> Result<(), String> {
    if version.is_empty() || version.starts_with('v') {
        return Err(format!(
            "Invalid SemVer '{version}': must not be empty or start with 'v'"
        ));
    }
    let (core, pre) = match version.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (version, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    if parts.len() != 3 {
        return Err(format!(
            "Invalid SemVer '{version}': expected MAJOR.MINOR.PATCH"
        ));
    }
    for part in parts {
        if part.is_empty()
            || !part.bytes().all(|b| b.is_ascii_digit())
            || (part.len() > 1 && part.starts_with('0'))
        {
            return Err(format!(
                "Invalid SemVer '{version}': invalid numeric component '{part}'"
            ));
        }
    }
    if let Some(pre_tag) = pre {
        let valid_pre = !pre_tag.is_empty()
            && pre_tag.split('.').all(|seg| {
                if seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_alphanumeric()) {
                    return false;
                }
                let is_numeric = seg.bytes().all(|b| b.is_ascii_digit());
                !(is_numeric && seg.len() > 1 && seg.starts_with('0'))
            });
        if !valid_pre {
            return Err(format!(
                "Invalid SemVer '{version}': invalid prerelease suffix '{pre_tag}'"
            ));
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum ManifestKind {
    CargoToml,
    CMakeLists,
    LibUccDbusCMakeLists,
    Pkgbuild,
    RpmSpec,
    PackageNix,
    DebianChangelog,
    DkmsConf,
    KernelPkgbuild,
}

const VERSIONED_MANIFESTS: [(&str, ManifestKind); 10] = [
    ("Cargo.toml", ManifestKind::CargoToml),
    ("tools/Cargo.toml", ManifestKind::CargoToml),
    ("CMakeLists.txt", ManifestKind::CMakeLists),
    (
        "libucc-dbus/CMakeLists.txt",
        ManifestKind::LibUccDbusCMakeLists,
    ),
    ("PKGBUILD", ManifestKind::Pkgbuild),
    ("ucc.spec", ManifestKind::RpmSpec),
    ("package.nix", ManifestKind::PackageNix),
    ("debian/changelog", ManifestKind::DebianChangelog),
    ("kernel/uwcc-rs/dkms.conf", ManifestKind::DkmsConf),
    (
        "kernel/uwcc-rs/packaging/arch/PKGBUILD",
        ManifestKind::KernelPkgbuild,
    ),
];

fn parse_quoted_string_no_trim(trimmed: &str) -> Result<String, String> {
    if let Some(rest) = trimmed.strip_prefix('"') {
        let inner = rest
            .strip_suffix('"')
            .ok_or_else(|| format!("Unterminated double-quoted string: {trimmed}"))?;
        if xtask::release::ends_with_unescaped_backslash(inner) {
            return Err(format!(
                "Unterminated double-quoted string (escaped quote): {trimmed}"
            ));
        }
        if inner.contains('"') {
            return Err(format!("Unexpected inner double quote: {trimmed}"));
        }
        return Ok(inner.to_string());
    }
    if let Some(rest) = trimmed.strip_prefix('\'') {
        let inner = rest
            .strip_suffix('\'')
            .ok_or_else(|| format!("Unterminated single-quoted string: {trimmed}"))?;
        if inner.contains('\'') {
            return Err(format!("Unexpected inner single quote: {trimmed}"));
        }
        return Ok(inner.to_string());
    }
    Err(format!("Expected quoted string, got: {trimmed}"))
}

fn parse_shell_quoted_string_strict(raw: &str) -> Result<String, String> {
    if raw.starts_with(|c: char| c.is_ascii_whitespace()) {
        return Err(format!(
            "Unexpected leading whitespace in shell assignment: {raw}"
        ));
    }
    let trimmed = raw.trim_end_matches(|c: char| c.is_ascii_whitespace());
    parse_quoted_string_no_trim(trimmed)
}

fn parse_shell_value_strict(raw: &str) -> Result<String, String> {
    if raw.starts_with(|c: char| c.is_ascii_whitespace()) {
        return Err(format!(
            "Unexpected leading whitespace in shell assignment: {raw}"
        ));
    }
    let trimmed = raw.trim_end_matches(|c: char| c.is_ascii_whitespace());
    if trimmed.is_empty() {
        return Err("Empty shell assignment value".to_string());
    }
    if trimmed.starts_with('"') || trimmed.starts_with('\'') {
        parse_quoted_string_no_trim(trimmed)
    } else {
        if trimmed.chars().any(|c| {
            c.is_whitespace()
                || matches!(
                    c,
                    ';' | '&' | '|' | '<' | '>' | '(' | ')' | '`' | '$' | '\\' | '"' | '\''
                )
        }) {
            return Err(format!(
                "Invalid unquoted shell assignment value: {trimmed}"
            ));
        }
        Ok(trimmed.to_string())
    }
}

fn reject_unsupported_shell_version_mutation(
    tok: &str,
    var_names: &[&str],
    label: &str,
) -> Result<(), String> {
    for &name in var_names {
        if let Some(rest) = tok.strip_prefix(name) {
            if rest.starts_with("+=") || rest.starts_with('[') {
                return Err(format!(
                    "Unsupported shell version mutation `{tok}` for `{name}` in {label}"
                ));
            }
        }
    }
    Ok(())
}

fn is_rpm_spec_section_boundary(line: &str) -> bool {
    let trimmed = line.trim_start();
    [
        "%package",
        "%description",
        "%prep",
        "%build",
        "%install",
        "%check",
        "%files",
        "%pre",
        "%post",
        "%preun",
        "%postun",
        "%clean",
        "%changelog",
    ]
    .iter()
    .any(|section| {
        trimmed
            .strip_prefix(section)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
    })
}

fn parse_manifest_version(kind: ManifestKind, content: &str) -> Result<String, String> {
    match kind {
        ManifestKind::CargoToml => xtask::read_workspace_package_version(content),
        ManifestKind::CMakeLists => {
            let info = xtask::scan_cmake_version(content)?;
            Ok(match info.prerelease {
                Some(pre) => format!("{}-{pre}", info.base),
                None => info.base,
            })
        }
        ManifestKind::LibUccDbusCMakeLists => {
            let mut base = None;
            let mut pre = None;
            for call in xtask::scan_cmake_set_calls(content) {
                if call.var_name == "_ucc_dbus_ver" {
                    if call.arg_count != 2 || !call.value_is_quoted {
                        return Err(
                            "Expected quoted string for _ucc_dbus_ver in libucc-dbus/CMakeLists.txt"
                                .to_string(),
                        );
                    }
                    let parsed = call.value.unwrap_or_default();
                    if parsed != "${CMAKE_PROJECT_VERSION}" {
                        base = Some(parsed);
                    }
                } else if call.var_name == "_ucc_dbus_prerelease" {
                    if call.arg_count != 2 || !call.value_is_quoted {
                        return Err(
                            "Expected quoted string for _ucc_dbus_prerelease in libucc-dbus/CMakeLists.txt"
                                .to_string(),
                        );
                    }
                    let parsed = call.value.unwrap_or_default();
                    if parsed.is_empty() {
                        pre = None;
                    } else {
                        pre = Some(parsed);
                    }
                }
            }
            let base = base.ok_or_else(|| {
                "Missing fallback set( _ucc_dbus_ver \"...\" ) in libucc-dbus/CMakeLists.txt"
                    .to_string()
            })?;
            Ok(match pre {
                Some(p) => format!("{base}-{p}"),
                None => base,
            })
        }
        ManifestKind::Pkgbuild => {
            xtask::release::validate_bash_syntax(content, "PKGBUILD")?;
            let mut pkgver = None;
            let mut distver = None;
            xtask::release::for_each_top_level_bash_assignment(content, |_, line, start, end| {
                let tok = &line[start..end];
                reject_unsupported_shell_version_mutation(
                    tok,
                    &["pkgver", "_distver", "pkgrel"],
                    "PKGBUILD",
                )?;
                if let Some(rest) = tok.strip_prefix("pkgver=") {
                    pkgver = Some(parse_shell_value_strict(rest)?);
                } else if let Some(rest) = tok.strip_prefix("_distver=") {
                    distver = Some(parse_shell_value_strict(rest)?);
                }
                Ok(())
            })?;
            let pkgver = pkgver.ok_or_else(|| "Missing pkgver= in PKGBUILD".to_string())?;
            if let Some(dv) = distver {
                let expected_pkgver = format_arch_pkgver(&dv);
                if pkgver != expected_pkgver {
                    return Err(format!(
                        "PKGBUILD pkgver={pkgver} does not match _distver={dv} (expected {expected_pkgver})"
                    ));
                }
                return Ok(dv);
            }
            Ok(pkgver)
        }
        ManifestKind::RpmSpec => {
            let mut ver = None;
            let mut dist_ver = None;
            for line in content.lines() {
                if is_rpm_spec_section_boundary(line) {
                    break;
                }
                if let Some(rest) = line.strip_prefix("Version:") {
                    ver = Some(rest.trim().to_string());
                } else if let Some(rest) = line.strip_prefix("%global dist_version ") {
                    dist_ver = Some(rest.trim().to_string());
                }
            }
            let ver = ver.ok_or_else(|| "Missing Version: in ucc.spec".to_string())?;
            if ver.contains('-') {
                return Err(format!(
                    "Invalid RPM Version '{ver}' in ucc.spec: must not contain '-'"
                ));
            }
            if let Some(dv) = dist_ver {
                let expected_rpm_ver = format_tilde_version(&dv);
                if ver != expected_rpm_ver {
                    return Err(format!(
                        "ucc.spec %global dist_version ({dv}) does not match Version ({ver}, expected {expected_rpm_ver})"
                    ));
                }
                return Ok(dv);
            }
            Ok(ver.replace('~', "-"))
        }
        ManifestKind::PackageNix => {
            let (start, end) = find_nix_version_value_span(content)?
                .ok_or_else(|| "Missing version parameter in package.nix".to_string())?;
            Ok(content[start..end].to_string())
        }
        ManifestKind::DebianChangelog => {
            let first = content.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
            if let Some(open) = first.find('(') {
                if let Some(close) = first[open + 1..].find(')') {
                    let raw = first[open + 1..open + 1 + close].trim();
                    let stripped = match raw.split_once(':') {
                        Some((epoch, ver))
                            if !epoch.is_empty() && epoch.chars().all(|c| c.is_ascii_digit()) =>
                        {
                            ver
                        }
                        _ => raw,
                    };
                    if stripped.contains('-') {
                        return Err(format!(
                            "Invalid Debian native version '{stripped}' in debian/changelog: must not contain '-'"
                        ));
                    }
                    if stripped.matches('~').count() > 1 {
                        return Err(format!(
                            "Invalid Debian native version '{stripped}' in debian/changelog: must contain at most one '~'"
                        ));
                    }
                    return Ok(stripped.replace('~', "-"));
                }
            }
            Err("Missing top version entry in debian/changelog".to_string())
        }
        ManifestKind::DkmsConf => {
            xtask::release::validate_bash_syntax(content, "dkms.conf")?;
            let mut version = None;
            xtask::release::for_each_top_level_bash_assignment(content, |_, line, start, end| {
                let tok = &line[start..end];
                reject_unsupported_shell_version_mutation(tok, &["PACKAGE_VERSION"], "dkms.conf")?;
                if let Some(rest) = tok.strip_prefix("PACKAGE_VERSION=") {
                    version = Some(parse_shell_quoted_string_strict(rest)?);
                }
                Ok(())
            })?;
            version
                .ok_or_else(|| "Missing PACKAGE_VERSION= in kernel/uwcc-rs/dkms.conf".to_string())
        }
        ManifestKind::KernelPkgbuild => {
            xtask::release::validate_bash_syntax(content, "kernel PKGBUILD")?;
            let mut pkgver = None;
            let mut dkms_ver = None;
            xtask::release::for_each_top_level_bash_assignment(content, |_, line, start, end| {
                let tok = &line[start..end];
                reject_unsupported_shell_version_mutation(
                    tok,
                    &["pkgver", "_dkms_ver", "pkgrel"],
                    "kernel PKGBUILD",
                )?;
                if let Some(rest) = tok.strip_prefix("pkgver=") {
                    pkgver = Some(parse_shell_value_strict(rest)?);
                } else if let Some(rest) = tok.strip_prefix("_dkms_ver=") {
                    dkms_ver = Some(parse_shell_value_strict(rest)?);
                }
                Ok(())
            })?;
            let pkgver = pkgver.ok_or_else(|| {
                "Missing pkgver= in kernel/uwcc-rs/packaging/arch/PKGBUILD".to_string()
            })?;
            if let Some(dv) = dkms_ver {
                let expected_pkgver = format_arch_pkgver(&dv);
                if pkgver != expected_pkgver {
                    return Err(format!(
                        "kernel PKGBUILD pkgver={pkgver} does not match _dkms_ver={dv} (expected {expected_pkgver})"
                    ));
                }
                return Ok(dv);
            }
            Ok(pkgver)
        }
    }
}

fn is_nix_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'\'')
}

/// Multi-line Nix lexer that skips `/* ... */` block comments, `# ...` line comments,
/// `"..."` strings (with `\"` / `\\`), and `''...''` indented strings (with `'''` / `''$` / `''\`)
/// before matching `version ? "..."` and returning the inner value byte span `(start, end)`.
fn skip_nix_interpolation(bytes: &[u8], start_after_open: usize, depth: usize) -> usize {
    let len = bytes.len();
    if depth >= 16 {
        return len;
    }
    let mut i = start_after_open;
    let mut brace_depth = 1usize;
    while i < len && brace_depth > 0 {
        if bytes[i] == b'#' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = if i + 1 < len { i + 2 } else { len };
            continue;
        }
        if bytes[i] == b'"' {
            i = skip_nix_double_quoted(bytes, i, depth + 1);
            continue;
        }
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            i += 1;
            while i < len && is_nix_ident_char(bytes[i]) {
                i += 1;
            }
            continue;
        }
        if i + 1 < len && bytes[i] == b'\'' && bytes[i + 1] == b'\'' {
            i = skip_nix_indented_string(bytes, i, depth + 1);
            continue;
        }
        if bytes[i] == b'{' {
            brace_depth += 1;
        } else if bytes[i] == b'}' {
            brace_depth -= 1;
        }
        i += 1;
    }
    i
}

fn skip_nix_double_quoted(bytes: &[u8], start_quote: usize, depth: usize) -> usize {
    let len = bytes.len();
    let mut i = start_quote + 1;
    while i < len {
        if bytes[i] == b'\\' {
            i = (i + 2).min(len);
            continue;
        }
        if i + 1 < len && bytes[i] == b'$' && bytes[i + 1] == b'{' {
            i = skip_nix_interpolation(bytes, i + 2, depth + 1);
            continue;
        }
        if bytes[i] == b'"' {
            return i + 1;
        }
        i += 1;
    }
    len
}

fn skip_nix_indented_string(bytes: &[u8], start_quotes: usize, depth: usize) -> usize {
    let len = bytes.len();
    let mut i = start_quotes + 2;
    while i < len {
        if i + 1 < len && bytes[i] == b'\'' && bytes[i + 1] == b'\'' {
            if i + 2 < len && matches!(bytes[i + 2], b'\'' | b'$') {
                i += 3;
                continue;
            }
            if i + 2 < len && bytes[i + 2] == b'\\' {
                i = (i + 4).min(len);
                continue;
            }
            return i + 2;
        }
        if i + 1 < len && bytes[i] == b'$' && bytes[i + 1] == b'{' {
            i = skip_nix_interpolation(bytes, i + 2, depth + 1);
            continue;
        }
        i += 1;
    }
    len
}

fn skip_nix_ws_and_comments(bytes: &[u8], mut j: usize) -> usize {
    let len = bytes.len();
    loop {
        if j < len && bytes[j].is_ascii_whitespace() {
            j += 1;
            continue;
        }
        if j < len && bytes[j] == b'#' {
            while j < len && bytes[j] != b'\n' {
                j += 1;
            }
            continue;
        }
        if j + 1 < len && bytes[j] == b'/' && bytes[j + 1] == b'*' {
            j += 2;
            while j + 1 < len && !(bytes[j] == b'*' && bytes[j + 1] == b'/') {
                j += 1;
            }
            j = if j + 1 < len { j + 2 } else { len };
            continue;
        }
        return j;
    }
}

fn find_nix_version_value_span(content: &str) -> Result<Option<(usize, usize)>, String> {
    let bytes = content.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        // Line comment `# ...`
        if bytes[i] == b'#' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment `/* ... */`
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = if i + 1 < len { i + 2 } else { len };
            continue;
        }
        // Double-quoted string `"..."` (with `${...}` interpolation)
        if bytes[i] == b'"' {
            i = skip_nix_double_quoted(bytes, i, 0);
            continue;
        }
        // Indented string `''...''` (with `${...}` interpolation)
        if i + 1 < len && bytes[i] == b'\'' && bytes[i + 1] == b'\'' {
            i = skip_nix_indented_string(bytes, i, 0);
            continue;
        }
        // Identifier token
        if is_nix_ident_char(bytes[i]) {
            let ident_start = i;
            while i < len && is_nix_ident_char(bytes[i]) {
                i += 1;
            }
            if &content[ident_start..i] == "version" {
                let mut j = skip_nix_ws_and_comments(bytes, i);
                if j < len && bytes[j] == b'?' {
                    j = skip_nix_ws_and_comments(bytes, j + 1);
                    if j < len && bytes[j] == b'"' {
                        let val_start = j + 1;
                        let mut k = val_start;
                        while k < len {
                            if bytes[k] == b'\\' {
                                if k + 1 < len && matches!(bytes[k + 1], b'\n' | b'\r') {
                                    return Err(
                                        "Unterminated version string in package.nix".to_string()
                                    );
                                }
                                k = (k + 2).min(len);
                                continue;
                            }
                            if bytes[k] == b'\n' {
                                return Err(
                                    "Unterminated version string in package.nix".to_string()
                                );
                            }
                            if bytes[k] == b'"' {
                                return Ok(Some((val_start, k)));
                            }
                            k += 1;
                        }
                        return Err("Unterminated version string in package.nix".to_string());
                    }
                }
            }
            continue;
        }
        i += 1;
    }

    Ok(None)
}

fn split_semver_prerelease(version: &str) -> (&str, Option<&str>) {
    match version.split_once('-') {
        Some((base, pre)) => (base, Some(pre)),
        None => (version, None),
    }
}

fn format_arch_pkgver(semver: &str) -> String {
    let (base, pre) = split_semver_prerelease(semver);
    match pre {
        Some(p) => format!("{base}{}", p.replace(['-', '.'], "")),
        None => base.to_string(),
    }
}

fn format_tilde_version(semver: &str) -> String {
    let (base, pre) = split_semver_prerelease(semver);
    match pre {
        Some(p) => format!("{base}~{p}"),
        None => base.to_string(),
    }
}

fn rewrite_manifest_version(
    kind: ManifestKind,
    content: &str,
    new_version: &str,
) -> Result<String, String> {
    if matches!(kind, ManifestKind::CMakeLists) {
        let info = xtask::scan_cmake_version(content)
            .map_err(|_| "Could not update VERSION in CMakeLists.txt".to_string())?;
        let (base, pre) = split_semver_prerelease(new_version);
        let pre_str = pre.unwrap_or("");
        let mut edits: Vec<(usize, usize, String)> =
            vec![(info.base_span.0, info.base_span.1, base.to_string())];
        if let Some((stmt_start, stmt_end)) = info.prerelease_stmt_span {
            edits.push((
                stmt_start,
                stmt_end,
                format!("set( UCC_PRERELEASE \"{pre_str}\" )"),
            ));
        } else if !pre_str.is_empty() {
            let line_end = xtask::cmake_stmt_insert_pos_after(content, info.project_close_paren);
            edits.push((
                line_end,
                line_end,
                format!("\nset( UCC_PRERELEASE \"{pre_str}\" )"),
            ));
        }
        edits.sort_by_key(|a| std::cmp::Reverse(a.0));
        let mut out = content.to_string();
        for (start, end, replacement) in edits {
            out.replace_range(start..end, &replacement);
        }
        let reparsed = parse_manifest_version(kind, &out)?;
        if reparsed != new_version {
            return Err(format!(
                "Post-rewrite verification failed for CMakeLists.txt: expected {new_version}, parsed {reparsed}"
            ));
        }
        return Ok(out);
    }
    if matches!(kind, ManifestKind::LibUccDbusCMakeLists) {
        let (base, pre) = split_semver_prerelease(new_version);
        let pre_str = pre.unwrap_or("");
        let mut edits: Vec<(usize, usize, String)> = Vec::new();
        let mut base_insert_after: Option<usize> = None;
        let mut replaced_pre = false;
        for call in xtask::scan_cmake_set_calls(content) {
            if call.var_name == "_ucc_dbus_ver" {
                if call.arg_count != 2 || !call.value_is_quoted {
                    return Err(
                        "Expected quoted string for _ucc_dbus_ver in libucc-dbus/CMakeLists.txt"
                            .to_string(),
                    );
                }
                if call.value.as_deref() != Some("${CMAKE_PROJECT_VERSION}") {
                    edits.push((
                        call.stmt_span.0,
                        call.stmt_span.1,
                        format!("{}( _ucc_dbus_ver \"{base}\" )", call.keyword),
                    ));
                    base_insert_after = Some(call.insert_after_pos);
                }
            } else if call.var_name == "_ucc_dbus_prerelease" {
                if call.arg_count != 2 || !call.value_is_quoted {
                    return Err(
                        "Expected quoted string for _ucc_dbus_prerelease in libucc-dbus/CMakeLists.txt"
                            .to_string(),
                    );
                }
                edits.push((
                    call.stmt_span.0,
                    call.stmt_span.1,
                    format!("{}( _ucc_dbus_prerelease \"{pre_str}\" )", call.keyword),
                ));
                replaced_pre = true;
            }
        }
        let Some(insert_pos) = base_insert_after else {
            return Err(
                "Could not update fallback _ucc_dbus_ver in libucc-dbus/CMakeLists.txt".to_string(),
            );
        };
        if !replaced_pre && !pre_str.is_empty() {
            edits.push((
                insert_pos,
                insert_pos,
                format!("\n  set( _ucc_dbus_prerelease \"{pre_str}\" )"),
            ));
        }
        edits.sort_by_key(|a| std::cmp::Reverse(a.0));
        let mut out = content.to_string();
        for (start, end, replacement) in edits {
            out.replace_range(start..end, &replacement);
        }
        let reparsed = parse_manifest_version(kind, &out)?;
        if reparsed != new_version {
            return Err(format!(
                "Post-rewrite verification failed for libucc-dbus/CMakeLists.txt: expected {new_version}, parsed {reparsed}"
            ));
        }
        return Ok(out);
    }
    if matches!(kind, ManifestKind::CargoToml) {
        return xtask::rewrite_workspace_package_version(content, new_version);
    }
    if matches!(kind, ManifestKind::PackageNix) {
        let (start, end) = find_nix_version_value_span(content)?
            .ok_or_else(|| "Could not update version in package.nix".to_string())?;
        let mut out = content.to_string();
        out.replace_range(start..end, new_version);
        return Ok(out);
    }

    let trailing_nl = content.ends_with('\n');
    let mut lines: Vec<String> = content.lines().map(ToString::to_string).collect();
    match kind {
        ManifestKind::CargoToml => unreachable!(),
        ManifestKind::CMakeLists => unreachable!(),
        ManifestKind::LibUccDbusCMakeLists => unreachable!(),
        ManifestKind::Pkgbuild => {
            xtask::release::validate_bash_syntax(content, "PKGBUILD")?;
            let version_changed = parse_manifest_version(ManifestKind::Pkgbuild, content)
                .map(|cur| cur != new_version)
                .unwrap_or(true);
            let arch_ver = format_arch_pkgver(new_version);
            let mut found_ver_idx = None;
            let mut found_distver = false;
            let mut per_line_edits: Vec<(usize, usize, usize, String)> = Vec::new();
            xtask::release::for_each_top_level_bash_assignment(
                content,
                |idx, line, abs_start, abs_end| {
                    let tok = &line[abs_start..abs_end];
                    reject_unsupported_shell_version_mutation(
                        tok,
                        &["pkgver", "_distver", "pkgrel"],
                        "PKGBUILD",
                    )?;
                    if let Some(rest) = tok.strip_prefix("pkgver=") {
                        let _ = parse_shell_value_strict(rest)?;
                        per_line_edits.push((
                            idx,
                            abs_start,
                            abs_end,
                            format!("pkgver={arch_ver}"),
                        ));
                        found_ver_idx = Some(idx);
                    } else if let Some(rest) = tok.strip_prefix("_distver=") {
                        let _ = parse_shell_value_strict(rest)?;
                        per_line_edits.push((
                            idx,
                            abs_start,
                            abs_end,
                            format!("_distver={new_version}"),
                        ));
                        found_distver = true;
                    } else if let Some(rest) = tok.strip_prefix("pkgrel=") {
                        let _ = parse_shell_value_strict(rest)?;
                        if version_changed {
                            per_line_edits.push((idx, abs_start, abs_end, "pkgrel=1".to_string()));
                        }
                    }
                    Ok(())
                },
            )?;
            for (idx, start, end, repl) in per_line_edits.into_iter().rev() {
                lines[idx].replace_range(start..end, &repl);
            }
            let Some(ver_idx) = found_ver_idx else {
                return Err("Could not update pkgver= in PKGBUILD".to_string());
            };
            if !found_distver && new_version.contains('-') {
                let insert_idx = find_safe_bash_insert_idx(&lines, ver_idx)?;
                lines.insert(insert_idx, format!("_distver={new_version}"));
            }
        }
        ManifestKind::RpmSpec => {
            let version_changed = parse_manifest_version(ManifestKind::RpmSpec, content)
                .map(|cur| cur != new_version)
                .unwrap_or(true);
            let rpm_ver = format_tilde_version(new_version);
            let mut ver_idx: Option<usize> = None;
            let mut found_dist_ver = false;
            for (idx, line) in lines.iter_mut().enumerate() {
                if is_rpm_spec_section_boundary(line) {
                    break;
                }
                if line.starts_with("Version:") {
                    *line = format!("Version:        {rpm_ver}");
                    ver_idx = Some(idx);
                } else if line.starts_with("%global dist_version ") {
                    *line = format!("%global dist_version {new_version}");
                    found_dist_ver = true;
                } else if line.starts_with("Release:") && version_changed {
                    *line = "Release:        1%{?dist}".to_string();
                }
            }
            let Some(ver_idx) = ver_idx else {
                return Err("Could not update Version: in ucc.spec".to_string());
            };
            if !found_dist_ver && new_version.contains('-') {
                lines.insert(ver_idx, format!("%global dist_version {new_version}"));
            }
        }
        ManifestKind::PackageNix => unreachable!(),
        ManifestKind::DebianChangelog => {
            let current = parse_manifest_version(ManifestKind::DebianChangelog, content)?;
            if format_tilde_version(&current) == format_tilde_version(new_version) {
                return Ok(content.to_string());
            }
            let first_non_empty_idx = lines.iter().position(|l| !l.trim().is_empty()).unwrap_or(0);
            let raw_top = lines
                .get(first_non_empty_idx)
                .and_then(|l| l.split_once('(').map(|x| x.1))
                .and_then(|r| r.split_once(')').map(|x| x.0))
                .unwrap_or("")
                .trim();
            let tilde_ver = format_tilde_version(new_version);
            let deb_version = match raw_top.split_once(':') {
                Some((epoch, _))
                    if !epoch.is_empty() && epoch.chars().all(|c| c.is_ascii_digit()) =>
                {
                    format!("{epoch}:{tilde_ver}")
                }
                _ => tilde_ver,
            };
            let rfc_date = current_rfc2822_date();
            let entry = vec![
                format!("ucc ({deb_version}) unstable; urgency=medium"),
                String::new(),
                format!("  * Release v{new_version}."),
                String::new(),
                format!(" -- frixit <05mba0622@gmail.com>  {rfc_date}"),
                String::new(),
            ];
            let mut combined = Vec::with_capacity(lines.len() + entry.len());
            combined.extend_from_slice(&lines[..first_non_empty_idx]);
            combined.extend(entry);
            combined.extend_from_slice(&lines[first_non_empty_idx..]);
            lines = combined;
        }
        ManifestKind::DkmsConf => {
            xtask::release::validate_bash_syntax(content, "dkms.conf")?;
            let mut found = false;
            let mut per_line_edits: Vec<(usize, usize, usize, String)> = Vec::new();
            xtask::release::for_each_top_level_bash_assignment(
                content,
                |idx, line, abs_start, abs_end| {
                    let tok = &line[abs_start..abs_end];
                    reject_unsupported_shell_version_mutation(
                        tok,
                        &["PACKAGE_VERSION"],
                        "dkms.conf",
                    )?;
                    if let Some(rest) = tok.strip_prefix("PACKAGE_VERSION=") {
                        let _ = parse_shell_quoted_string_strict(rest)?;
                        per_line_edits.push((
                            idx,
                            abs_start,
                            abs_end,
                            format!("PACKAGE_VERSION=\"{new_version}\""),
                        ));
                        found = true;
                    }
                    Ok(())
                },
            )?;
            for (idx, start, end, repl) in per_line_edits.into_iter().rev() {
                lines[idx].replace_range(start..end, &repl);
            }
            if !found {
                return Err("Could not update PACKAGE_VERSION in dkms.conf".to_string());
            }
        }
        ManifestKind::KernelPkgbuild => {
            xtask::release::validate_bash_syntax(content, "kernel PKGBUILD")?;
            let version_changed = parse_manifest_version(ManifestKind::KernelPkgbuild, content)
                .map(|cur| cur != new_version)
                .unwrap_or(true);
            let arch_ver = format_arch_pkgver(new_version);
            let mut found_ver_idx = None;
            let mut found_dkms_ver = false;
            let mut per_line_edits: Vec<(usize, usize, usize, String)> = Vec::new();
            xtask::release::for_each_top_level_bash_assignment(
                content,
                |idx, line, abs_start, abs_end| {
                    let tok = &line[abs_start..abs_end];
                    reject_unsupported_shell_version_mutation(
                        tok,
                        &["pkgver", "_dkms_ver", "pkgrel"],
                        "kernel PKGBUILD",
                    )?;
                    if let Some(rest) = tok.strip_prefix("pkgver=") {
                        let _ = parse_shell_value_strict(rest)?;
                        per_line_edits.push((
                            idx,
                            abs_start,
                            abs_end,
                            format!("pkgver={arch_ver}"),
                        ));
                        found_ver_idx = Some(idx);
                    } else if let Some(rest) = tok.strip_prefix("_dkms_ver=") {
                        let _ = parse_shell_value_strict(rest)?;
                        per_line_edits.push((
                            idx,
                            abs_start,
                            abs_end,
                            format!("_dkms_ver={new_version}"),
                        ));
                        found_dkms_ver = true;
                    } else if let Some(rest) = tok.strip_prefix("pkgrel=") {
                        let _ = parse_shell_value_strict(rest)?;
                        if version_changed {
                            per_line_edits.push((idx, abs_start, abs_end, "pkgrel=1".to_string()));
                        }
                    }
                    Ok(())
                },
            )?;
            for (idx, start, end, repl) in per_line_edits.into_iter().rev() {
                lines[idx].replace_range(start..end, &repl);
            }
            let Some(ver_idx) = found_ver_idx else {
                return Err("Could not update pkgver= in kernel PKGBUILD".to_string());
            };
            if !found_dkms_ver && new_version.contains('-') {
                let insert_idx = find_safe_bash_insert_idx(&lines, ver_idx)?;
                lines.insert(insert_idx, format!("_dkms_ver={new_version}"));
            }
        }
    }
    let mut out = lines.join("\n");
    if trailing_nl {
        out.push('\n');
    }
    if matches!(
        kind,
        ManifestKind::Pkgbuild | ManifestKind::DkmsConf | ManifestKind::KernelPkgbuild
    ) {
        let label = match kind {
            ManifestKind::Pkgbuild => "PKGBUILD",
            ManifestKind::DkmsConf => "dkms.conf",
            ManifestKind::KernelPkgbuild => "kernel PKGBUILD",
            _ => unreachable!(),
        };
        xtask::release::validate_bash_syntax(&out, "rewritten shell manifest")?;
        let reparsed = parse_manifest_version(kind, &out)?;
        if reparsed != new_version {
            return Err(format!(
                "Post-rewrite verification failed for {label}: expected {new_version}, parsed {reparsed}"
            ));
        }
    }
    Ok(out)
}
fn find_safe_bash_insert_idx(lines: &[String], ver_idx: usize) -> Result<usize, String> {
    let mut tracker = xtask::release::BashLineTracker::new();
    for (idx, line) in lines.iter().enumerate() {
        let prev_continued = tracker.prev_line_continued();
        let offset = tracker.top_level_tail_offset_and_advance(line);
        if idx > ver_idx && offset == Some(0) && !prev_continued {
            return Ok(idx);
        }
    }
    if tracker.prev_line_continued() {
        return Err(
            "Cannot safely insert version assignment after trailing line continuation".to_string(),
        );
    }
    Ok(lines.len())
}

fn format_unix_secs_rfc2822_utc(secs: u64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let days_since_epoch = (secs / 86_400) as i64;
    let sod = secs % 86_400;
    let hour = sod / 3_600;
    let min = (sod % 3_600) / 60;
    let sec = sod % 60;
    let dow = DAYS[(days_since_epoch.rem_euclid(7)) as usize];
    // Howard Hinnant's civil_from_days algorithm
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 {
        y += 1;
    }
    let mon = MONTHS[(m - 1) as usize];
    format!("{dow}, {d:02} {mon} {y:04} {hour:02}:{min:02}:{sec:02} +0000")
}

fn current_rfc2822_date() -> String {
    if let Ok(output) = std::process::Command::new("date").arg("-R").output() {
        if output.status.success() {
            let s = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !s.is_empty() {
                return s;
            }
        }
    }
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format_unix_secs_rfc2822_utc(secs)
}

pub fn read_versions_in_root(
    root: &Path,
) -> Result<Vec<(&'static str, String)>, Box<dyn std::error::Error>> {
    let mut result = Vec::with_capacity(VERSIONED_MANIFESTS.len());
    for (rel, kind) in VERSIONED_MANIFESTS {
        let content = xtask::read_regular_to_string_nofollow(&root.join(rel))?;
        let ver = parse_manifest_version(kind, &content)?;
        validate_semver(&ver)?;
        result.push((rel, ver));
    }
    Ok(result)
}

pub fn check_versions_in_root(
    root: &Path,
) -> Result<Vec<(&'static str, String)>, Box<dyn std::error::Error>> {
    let versions = read_versions_in_root(root)?;
    let expected = &versions[0].1;
    let mismatches: Vec<String> = versions
        .iter()
        .filter(|(_, v)| v != expected)
        .map(|(file, v)| format!("{file}={v}"))
        .collect();
    if !mismatches.is_empty() {
        return Err(format!(
            "Version mismatch across manifests (expected {expected}): {}",
            mismatches.join(", ")
        )
        .into());
    }
    Ok(versions)
}

struct PlannedManifestWrite {
    path: PathBuf,
    original: String,
    rewritten: String,
    version_changed: bool,
}

fn plan_version_bumps(
    root: &Path,
    new_version: &str,
) -> Result<Vec<PlannedManifestWrite>, Box<dyn std::error::Error>> {
    validate_semver(new_version)?;
    let mut planned = Vec::with_capacity(VERSIONED_MANIFESTS.len());
    for (rel, kind) in VERSIONED_MANIFESTS {
        let path = root.join(rel);
        let original = xtask::read_regular_to_string_nofollow(&path)?;
        let current_version = parse_manifest_version(kind, &original).ok();
        let rewritten = rewrite_manifest_version(kind, &original, new_version)?;
        let version_changed = match current_version {
            Some(cur) => cur != new_version,
            None => rewritten != original,
        };
        planned.push(PlannedManifestWrite {
            path,
            original,
            rewritten,
            version_changed,
        });
    }
    Ok(planned)
}

fn commit_planned_writes_with<W>(
    planned: &[PlannedManifestWrite],
    write_fn: W,
) -> Result<(), Box<dyn std::error::Error>>
where
    W: FnMut(&Path, &[u8]) -> io::Result<()>,
{
    commit_planned_writes_with_rollback(planned, write_fn, |p, bytes| {
        xtask::atomic_write_bytes(p, bytes, None)
    })
}

fn commit_planned_writes_with_rollback<W, R>(
    planned: &[PlannedManifestWrite],
    mut write_fn: W,
    mut rollback_fn: R,
) -> Result<(), Box<dyn std::error::Error>>
where
    W: FnMut(&Path, &[u8]) -> io::Result<()>,
    R: FnMut(&Path, &[u8]) -> io::Result<()>,
{
    let mut written: Vec<(&Path, &str)> = Vec::new();
    for entry in planned {
        if entry.rewritten != entry.original {
            if let Err(err) = write_fn(&entry.path, entry.rewritten.as_bytes()) {
                let mut rollback_errors: Vec<String> = Vec::new();
                // If `write_fn` failed after renaming (e.g. post-rename `sync_parent_dir`),
                // `entry.path` already contains `entry.rewritten` and must be rolled back too.
                let entry_needs_rollback = xtask::read_regular_to_string_nofollow(&entry.path)
                    .ok()
                    .as_deref()
                    != Some(entry.original.as_str());
                if entry_needs_rollback {
                    if let Err(rb_err) = rollback_fn(&entry.path, entry.original.as_bytes()) {
                        let msg = format!("{}: {rb_err}", entry.path.display());
                        eprintln!("warning: rollback of {msg}");
                        rollback_errors.push(msg);
                    }
                }
                for (prev_path, prev_content) in written.into_iter().rev() {
                    if let Err(rb_err) = rollback_fn(prev_path, prev_content.as_bytes()) {
                        let msg = format!("{}: {rb_err}", prev_path.display());
                        eprintln!("warning: rollback of {msg}");
                        rollback_errors.push(msg);
                    }
                }
                if !rollback_errors.is_empty() {
                    return Err(format!(
                        "{err}; rollback failed for: {}",
                        rollback_errors.join("; ")
                    )
                    .into());
                }
                return Err(err.into());
            }
            written.push((entry.path.as_path(), entry.original.as_str()));
        }
    }
    Ok(())
}

pub fn bump_versions_in_root(
    root: &Path,
    new_version: &str,
    dry_run: bool,
) -> Result<Vec<PathBuf>, Box<dyn std::error::Error>> {
    let planned = plan_version_bumps(root, new_version)?;
    if !dry_run {
        commit_planned_writes_with(&planned, |p, bytes| {
            xtask::atomic_write_bytes(p, bytes, None)
        })?;
    }
    Ok(planned
        .into_iter()
        .filter(|e| e.version_changed)
        .map(|e| e.path)
        .collect())
}

fn maybe_run_git_cliff(root: &Path, version: &str) {
    let tag = format!("v{version}");
    match std::process::Command::new("git-cliff")
        .current_dir(root)
        .args(["--tag", &tag, "-o", "CHANGELOG.md"])
        .status()
    {
        Ok(status) if status.success() => {
            println!("Updated CHANGELOG.md with git-cliff ({tag})");
        }
        Ok(status) => {
            eprintln!(
                "git-cliff exited with status {status}; update CHANGELOG.md manually if needed"
            );
        }
        Err(_) => {
            println!("git-cliff not installed on PATH; skipping automatic CHANGELOG.md update");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xtask::sha256_hex;

    #[test]
    fn validate_semver_accepts_and_rejects_correctly() {
        assert!(validate_semver("0.3.0").is_ok());
        assert!(validate_semver("1.0.0").is_ok());
        assert!(validate_semver("0.4.0-rc.1").is_ok());
        assert!(validate_semver("1.2.0-rc.1").is_ok());
        assert!(validate_semver("1.2.0-rc.0").is_ok());
        assert!(validate_semver("1.0.0-rc-1").is_err());
        assert!(validate_semver("1.2.0-rc-1").is_err());
        assert!(validate_semver("1.2.0-0a").is_ok());
        assert!(validate_semver("1.2.0-rc.01").is_err());
        assert!(validate_semver("1.2.0-01").is_err());
        assert!(validate_semver("1.2.0-rc..1").is_err());
        assert!(validate_semver("v0.3.0").is_err());
        assert!(validate_semver("0.3").is_err());
        assert!(validate_semver("01.2.3").is_err());
        assert!(validate_semver("0.3.0-").is_err());
        assert!(validate_semver("").is_err());
    }

    #[test]
    fn live_repo_manifests_have_matching_versions() {
        let versions = check_versions_in_root(&repo_root())
            .expect("all 10 repo manifests must match on valid SemVer");
        assert_eq!(versions.len(), 10);
    }

    #[test]
    fn bump_versions_dry_run_and_write_are_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("tools")).unwrap();
        fs::create_dir_all(root.join("debian")).unwrap();
        fs::create_dir_all(root.join("kernel/uwcc-rs/packaging/arch")).unwrap();
        fs::write(
            root.join("tools/Cargo.toml"),
            "[workspace.package]\nversion = \"0.3.0\"\n",
        )
        .unwrap();

        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = []\n\n[workspace.package]\nversion = \"0.3.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            root.join("CMakeLists.txt"),
            concat!(
                "project( ucc\n  VERSION 0.3.0\n  LANGUAGES CXX\n)\n",
                "set( UCC_PRERELEASE \"\" )\n",
                "if( UCC_PRERELEASE )\n",
                "  set( _ucc_ver_base \"${PROJECT_VERSION}-${UCC_PRERELEASE}\" )\n",
                "endif()\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("PKGBUILD"),
            "pkgname=ucc-rusted\npkgver=0.3.0\npkgrel=4\n",
        )
        .unwrap();
        fs::write(
            root.join("ucc.spec"),
            "Name:           ucc\nVersion:        0.3.0\nRelease:        3%{?dist}\n",
        )
        .unwrap();
        fs::write(
            root.join("package.nix"),
            "{ stdenv, version ? \"0.3.0\", }:\nstdenv.mkDerivation { pname = \"ucc\"; }\n",
        )
        .unwrap();
        fs::write(
            root.join("debian/changelog"),
            "ucc (0.3.0) unstable; urgency=medium\n\n  * Initial.\n\n -- Frixit <Frixlt@users.noreply.github.com>  Thu, 22 Oct 2026 22:00:00 +0300\n",
        )
        .unwrap();
        fs::write(
            root.join("kernel/uwcc-rs/dkms.conf"),
            "PACKAGE_NAME=\"uwcc-rs\"\nPACKAGE_VERSION=\"0.3.0\"\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("libucc-dbus")).unwrap();
        fs::write(
            root.join("libucc-dbus/CMakeLists.txt"),
            "set( _ucc_dbus_ver \"${CMAKE_PROJECT_VERSION}\" )\nif( NOT _ucc_dbus_ver )\n  set( _ucc_dbus_ver \"0.3.0\" )\nendif()\n",
        )
        .unwrap();
        fs::write(
            root.join("kernel/uwcc-rs/packaging/arch/PKGBUILD"),
            "pkgname=uwcc-dkms\npkgver=0.3.0\n_dkms_ver=0.3.0\npkgrel=2\n",
        )
        .unwrap();

        // Dry run leaves 0.3.0 intact and reports all 10 manifests that would change
        let dry_changed = bump_versions_in_root(root, "0.4.0", true).unwrap();
        assert_eq!(dry_changed.len(), 10);
        assert_eq!(check_versions_in_root(root).unwrap()[0].1, "0.3.0");

        // Actual bump updates all 10 manifests and resets pkgrel/Release
        let first_changed = bump_versions_in_root(root, "0.4.0", false).unwrap();
        assert_eq!(first_changed.len(), 10);
        let bumped = check_versions_in_root(root).unwrap();
        assert_eq!(bumped.len(), 10);
        assert!(bumped.iter().all(|(_, v)| v == "0.4.0"));
        assert!(fs::read_to_string(root.join("PKGBUILD"))
            .unwrap()
            .contains("pkgrel=1"));
        assert!(fs::read_to_string(root.join("ucc.spec"))
            .unwrap()
            .contains("Release:        1%{?dist}"));

        // Idempotent re-run reports 0 changed files and does not duplicate debian/changelog entry
        let changelog_once = fs::read_to_string(root.join("debian/changelog")).unwrap();
        let idempotent_changed = bump_versions_in_root(root, "0.4.0", false).unwrap();
        assert!(idempotent_changed.is_empty());
        let changelog_twice = fs::read_to_string(root.join("debian/changelog")).unwrap();
        assert_eq!(changelog_once, changelog_twice);

        // Prerelease bump formats per-ecosystem versions cleanly and still passes check_versions
        let rc_changed = bump_versions_in_root(root, "1.0.0-rc1", false).unwrap();
        assert_eq!(rc_changed.len(), 10);
        let rc_versions = check_versions_in_root(root).unwrap();
        assert_eq!(rc_versions.len(), 10);
        assert!(rc_versions.iter().all(|(_, v)| v == "1.0.0-rc1"));
        assert!(fs::read_to_string(root.join("PKGBUILD"))
            .unwrap()
            .contains("pkgver=1.0.0rc1"));
        assert!(fs::read_to_string(root.join("ucc.spec"))
            .unwrap()
            .contains("Version:        1.0.0~rc1"));
        assert!(fs::read_to_string(root.join("debian/changelog"))
            .unwrap()
            .starts_with("ucc (1.0.0~rc1)"));
        assert!(fs::read_to_string(root.join("kernel/uwcc-rs/dkms.conf"))
            .unwrap()
            .contains("PACKAGE_VERSION=\"1.0.0-rc1\""));
        let cmake_after = fs::read_to_string(root.join("CMakeLists.txt")).unwrap();
        assert!(cmake_after.contains("set( UCC_PRERELEASE \"rc1\" )"));
        assert!(
            cmake_after.contains("set( _ucc_ver_base \"${PROJECT_VERSION}-${UCC_PRERELEASE}\" )"),
            "rewrite_manifest_version must not clobber _ucc_ver_base line: {cmake_after}"
        );
    }

    #[test]
    fn dist_emits_release_manifest_and_cyclonedx_sbom() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let sbom = generate_sbom_json(&repo_root(), "0.3.0").unwrap();
        assert!(sbom.contains("\"bomFormat\": \"CycloneDX\""));
        assert!(sbom.contains("\"name\": \"ucc-rusted\""));
        assert!(sbom.contains("\"purl\": \"pkg:cargo/zbus@"));

        let tmp = tempfile::tempdir().unwrap();
        let bins = tmp.path().join("bins");
        let dest = tmp.path().join("dist");
        fs::create_dir_all(&bins).unwrap();
        for (name, _) in RUNTIME_BINARIES {
            let f = bins.join(bin_filename(name));
            fs::write(&f, format!("bin:{name}")).unwrap();
            #[cfg(unix)]
            fs::set_permissions(&f, fs::Permissions::from_mode(0o755)).unwrap();
        }
        install_runtime(&dest, &bins).unwrap();
        stage_dist_assets(&dest, None).unwrap();

        let manifest =
            fs::read_to_string(dest.join("share/doc/ucc/RELEASE_MANIFEST.json")).unwrap();
        assert!(manifest.contains("\"package\": \"ucc-rusted\""));
        assert!(manifest.contains("lib/ucc/ucc-sleep"));
        assert!(dest.join("share/doc/ucc/SBOM.json").is_file());

        let dest_single_pass = tmp.path().join("dist-single-pass");
        let precomputed = install_runtime_and_hash(&dest_single_pass, &bins).unwrap();
        stage_dist_assets(&dest_single_pass, Some(&precomputed)).unwrap();
        let manifest_single_pass =
            fs::read_to_string(dest_single_pass.join("share/doc/ucc/RELEASE_MANIFEST.json"))
                .unwrap();
        assert_eq!(manifest, manifest_single_pass);
        let expected_ver = format!("{}\n", env!("CARGO_PKG_VERSION"));
        assert_eq!(
            fs::read_to_string(dest.join("share/ucc/installed_version")).unwrap(),
            expected_ver
        );
        assert_eq!(
            fs::read_to_string(dest_single_pass.join("share/ucc/installed_version")).unwrap(),
            expected_ver
        );
    }

    #[test]
    fn rfc2822_utc_formatter_matches_known_timestamps() {
        assert_eq!(
            format_unix_secs_rfc2822_utc(0),
            "Thu, 01 Jan 1970 00:00:00 +0000"
        );
        assert_eq!(
            format_unix_secs_rfc2822_utc(1_795_910_400),
            "Sun, 29 Nov 2026 00:00:00 +0000"
        );
    }

    #[test]
    fn commit_sha_falls_back_to_release_commit_file_when_git_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let outside_git = tmp.path();
        fs::write(outside_git.join(".release-commit"), "abc1234\n").unwrap();
        assert_eq!(current_git_short_sha_with_env(outside_git, None), "abc1234");
    }

    #[test]
    fn parse_cargo_lock_packages_ignores_patch_unused_section() {
        let lock = concat!(
            "version = 4\n\n",
            "[[package]]\n",
            "name = \"real-crate\"\n",
            "version = \"1.2.3\"\n",
            "source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
            "checksum = \"deadbeef\"\n\n",
            "[[patch.unused]]\n",
            "name = \"unused-patch\"\n",
            "version = \"9.9.9\"\n",
            "source = \"registry+https://example.invalid/index\"\n",
            "checksum = \"badc0ffe\"\n\n",
            "[[package]]\n",
            "name = \"second-crate\"\n",
            "version = \"0.5.0\"\n",
        );
        let pkgs = parse_cargo_lock_packages(lock).unwrap();
        assert_eq!(pkgs.len(), 2);
        assert_eq!(pkgs[0].name, "real-crate");
        assert_eq!(pkgs[0].version, "1.2.3");
        assert_eq!(pkgs[0].checksum.as_deref(), Some("deadbeef"));
        assert_eq!(pkgs[1].name, "second-crate");
        assert_eq!(pkgs[1].version, "0.5.0");
    }

    #[test]
    fn cmake_manifest_handles_single_line_closing_paren_and_comments() {
        let single_line = concat!(
            "# project(fake VERSION 9.9.9 LANGUAGES CXX)\n",
            "project(ucc VERSION 1.2.0 LANGUAGES CXX) # inline comment\n",
            "# set( UCC_PRERELEASE \"ignored\" )\n",
            "set( UCC_PRERELEASE \"\" )\n",
        );
        assert_eq!(
            parse_manifest_version(ManifestKind::CMakeLists, single_line).unwrap(),
            "1.2.0"
        );
        let rewritten_single =
            rewrite_manifest_version(ManifestKind::CMakeLists, single_line, "2.1.0-rc.1").unwrap();
        assert!(rewritten_single.contains("# project(fake VERSION 9.9.9 LANGUAGES CXX)"));
        assert!(
            rewritten_single.contains("project(ucc VERSION 2.1.0 LANGUAGES CXX) # inline comment")
        );
        assert!(rewritten_single.contains("# set( UCC_PRERELEASE \"ignored\" )"));
        assert_eq!(
            parse_manifest_version(ManifestKind::CMakeLists, &rewritten_single).unwrap(),
            "2.1.0-rc.1"
        );

        let closing_paren = concat!(
            "project(ucc # comment with )\n",
            "  VERSION 1.2.0) # trailing\n",
        );
        assert_eq!(
            parse_manifest_version(ManifestKind::CMakeLists, closing_paren).unwrap(),
            "1.2.0"
        );
        let rewritten_close =
            rewrite_manifest_version(ManifestKind::CMakeLists, closing_paren, "1.3.0").unwrap();
        assert!(rewritten_close.contains("  VERSION 1.3.0) # trailing"));
        assert_eq!(
            parse_manifest_version(ManifestKind::CMakeLists, &rewritten_close).unwrap(),
            "1.3.0"
        );
    }

    #[test]
    fn cmake_manifest_inserts_prerelease_immediately_after_project_block() {
        let cmake = concat!(
            "cmake_minimum_required(VERSION 3.24)\n",
            "project(ucc\n",
            "  VERSION 1.2.0\n",
            "  LANGUAGES CXX\n",
            ")\n",
            "add_subdirectory(app)\n",
        );
        let rewritten =
            rewrite_manifest_version(ManifestKind::CMakeLists, cmake, "1.3.0-rc.1").unwrap();
        let lines: Vec<&str> = rewritten.lines().collect();
        let close_idx = lines.iter().position(|l| *l == ")").unwrap();
        assert_eq!(lines[close_idx + 1], "set( UCC_PRERELEASE \"rc.1\" )");
        assert_eq!(lines[close_idx + 2], "add_subdirectory(app)");
        assert_eq!(
            parse_manifest_version(ManifestKind::CMakeLists, &rewritten).unwrap(),
            "1.3.0-rc.1"
        );
    }

    #[test]
    fn cargo_manifest_strips_inline_toml_comments_on_parse_and_rewrite() {
        let cargo = concat!(
            "[workspace.package] # workspace metadata\n",
            "version = \"1.2.0\" # release version\n",
            "edition = \"2021\"\n",
        );
        assert_eq!(
            parse_manifest_version(ManifestKind::CargoToml, cargo).unwrap(),
            "1.2.0"
        );
        let rewritten =
            rewrite_manifest_version(ManifestKind::CargoToml, cargo, "1.3.0-rc.1").unwrap();
        assert!(rewritten.contains("version = \"1.3.0-rc.1\" # release version"));
        assert_eq!(
            parse_manifest_version(ManifestKind::CargoToml, &rewritten).unwrap(),
            "1.3.0-rc.1"
        );
    }

    #[test]
    fn cmake_manifest_handles_quoted_parens_escapes_multiline_version_and_unquoted_prerelease() {
        let cmake = concat!(
            "project(ucc\n",
            "  DESCRIPTION \"Uniwill Control Center (UCC) \\\"Edition\\\"\"\n",
            "  VERSION\n",
            "    1.2.0\n",
            "  LANGUAGES CXX\n",
            ")\n",
            "set(UCC_PRERELEASE rc-1)\n",
        );
        assert_eq!(
            parse_manifest_version(ManifestKind::CMakeLists, cmake).unwrap(),
            "1.2.0-rc-1"
        );
        let rewritten =
            rewrite_manifest_version(ManifestKind::CMakeLists, cmake, "1.3.0-rc.2").unwrap();
        assert!(rewritten.contains("DESCRIPTION \"Uniwill Control Center (UCC) \\\"Edition\\\"\""));
        assert!(rewritten.contains("  VERSION\n    1.3.0\n"));
        assert!(rewritten.contains("set( UCC_PRERELEASE \"rc.2\" )"));
        assert_eq!(
            parse_manifest_version(ManifestKind::CMakeLists, &rewritten).unwrap(),
            "1.3.0-rc.2"
        );
    }

    #[test]
    fn bump_and_check_versions_handle_prerelease_and_reject_inner_hyphens() {
        assert!(validate_semver("1.2.0-rc-1").is_err());
        assert_eq!(format_tilde_version("1.2.0-rc.1"), "1.2.0~rc.1");

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("tools")).unwrap();
        fs::create_dir_all(root.join("debian")).unwrap();
        fs::create_dir_all(root.join("kernel/uwcc-rs/packaging/arch")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = []\n\n[workspace.package]\nversion = \"1.1.0\"\n",
        )
        .unwrap();
        fs::write(
            root.join("tools/Cargo.toml"),
            "[workspace.package]\nversion = \"1.1.0\"\n",
        )
        .unwrap();
        fs::write(
            root.join("CMakeLists.txt"),
            "project(ucc\n  DESCRIPTION \"Uniwill Control Center (UCC)\"\n  VERSION 1.1.0\n)\nset( UCC_PRERELEASE \"\" )\n",
        )
        .unwrap();
        fs::write(
            root.join("PKGBUILD"),
            "pkgname=ucc-rusted\npkgver=1.1.0\npkgrel=1\n",
        )
        .unwrap();
        fs::write(
            root.join("ucc.spec"),
            "%global dist_version 1.1.0\nName:           ucc\nVersion:        1.1.0\nRelease:        1%{?dist}\n",
        )
        .unwrap();
        fs::write(
            root.join("package.nix"),
            "{ stdenv, version ? \"1.1.0\", }:\nstdenv.mkDerivation { pname = \"ucc\"; }\n",
        )
        .unwrap();
        fs::write(
            root.join("debian/changelog"),
            "ucc (1:1.1.0) unstable; urgency=medium\n\n  * Initial.\n\n -- Frixit <Frixlt@users.noreply.github.com>  Thu, 22 Oct 2026 22:00:00 +0300\n",
        )
        .unwrap();
        fs::write(
            root.join("kernel/uwcc-rs/dkms.conf"),
            "PACKAGE_NAME=\"uwcc-rs\"\nPACKAGE_VERSION=\"1.1.0\"\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("libucc-dbus")).unwrap();
        fs::write(
            root.join("libucc-dbus/CMakeLists.txt"),
            "set( _ucc_dbus_ver \"${CMAKE_PROJECT_VERSION}\" )\nif( NOT _ucc_dbus_ver )\n  set( _ucc_dbus_ver \"1.1.0\" )\nendif()\n",
        )
        .unwrap();
        fs::write(
            root.join("kernel/uwcc-rs/packaging/arch/PKGBUILD"),
            "pkgname=uwcc-dkms\npkgver=1.1.0\n_dkms_ver=1.1.0\npkgrel=1\n",
        )
        .unwrap();

        assert!(bump_versions_in_root(root, "1.2.0-rc-1", false).is_err());

        let changed = bump_versions_in_root(root, "1.2.0-rc.1", false).unwrap();
        assert_eq!(changed.len(), 10);
        assert!(fs::read_to_string(root.join("ucc.spec"))
            .unwrap()
            .contains("Version:        1.2.0~rc.1"));
        assert!(fs::read_to_string(root.join("ucc.spec"))
            .unwrap()
            .contains("%global dist_version 1.2.0-rc.1"));
        assert!(fs::read_to_string(root.join("debian/changelog"))
            .unwrap()
            .starts_with("ucc (1:1.2.0~rc.1)"));

        let checked = check_versions_in_root(root).unwrap();
        assert_eq!(checked.len(), 10);
        assert!(checked.iter().all(|(_, v)| v == "1.2.0-rc.1"));

        // Idempotent re-bump does not prepend a duplicate changelog entry.
        let second = bump_versions_in_root(root, "1.2.0-rc.1", false).unwrap();
        assert!(second.is_empty());

        // ucc.spec %global dist_version drift must be rejected.
        fs::write(
            root.join("ucc.spec"),
            "%global dist_version 1.2.0-rc.2\nName:           ucc\nVersion:        1.2.0~rc.2\nRelease:        1%{?dist}\n",
        )
        .unwrap();
        let mismatch_err = check_versions_in_root(root)
            .expect_err("ucc.spec dist_version drift must be rejected")
            .to_string();
        assert!(
            mismatch_err.contains("ucc.spec=1.2.0-rc.2"),
            "expected ucc.spec mismatch error, got: {mismatch_err}"
        );
    }

    #[test]
    fn debian_changelog_handles_leading_blank_lines_on_parse_and_rewrite() {
        let changelog = concat!(
            "\n\n",
            "ucc (1:1.1.0) unstable; urgency=medium\n",
            "\n",
            "  * Initial.\n",
            "\n",
            " -- frixit <05mba0622@gmail.com>  Thu, 22 Oct 2026 22:00:00 +0300\n",
        );
        assert_eq!(
            parse_manifest_version(ManifestKind::DebianChangelog, changelog).unwrap(),
            "1.1.0"
        );
        let rewritten =
            rewrite_manifest_version(ManifestKind::DebianChangelog, changelog, "1.2.0").unwrap();
        assert!(
            rewritten.starts_with("\n\nucc (1:1.2.0) unstable; urgency=medium\n"),
            "leading blank lines and epoch must be preserved: {rewritten:?}"
        );
        assert_eq!(
            parse_manifest_version(ManifestKind::DebianChangelog, &rewritten).unwrap(),
            "1.2.0"
        );
        assert_eq!(
            rewrite_manifest_version(ManifestKind::DebianChangelog, &rewritten, "1.2.0").unwrap(),
            rewritten
        );
    }

    #[test]
    fn manifest_parsers_strip_comments_and_require_closing_quotes() {
        let nix_commented = "# version ? \"9.9.9\",\n{ version ? \"1.2.0\", }: {} # comment\n";
        assert_eq!(
            parse_manifest_version(ManifestKind::PackageNix, nix_commented).unwrap(),
            "1.2.0"
        );
        let nix_unclosed = "{ version ? \"1.2.0, }: {}\n";
        assert!(parse_manifest_version(ManifestKind::PackageNix, nix_unclosed).is_err());

        let nix_prime_and_boundary = concat!(
            "{ version' ? \"0.0.0\", # version ? \"9.9.9\"\n",
            "  my_version ? \"8.8.8\",\n",
            "  note ? ''# still string'' # version ? \"7.7.7\"\n",
            "  version ? \"1.2.3\", }: {}\n",
        );
        assert_eq!(
            parse_manifest_version(ManifestKind::PackageNix, nix_prime_and_boundary).unwrap(),
            "1.2.3"
        );
        let rewritten_nix =
            rewrite_manifest_version(ManifestKind::PackageNix, nix_prime_and_boundary, "1.3.0")
                .unwrap();
        assert!(rewritten_nix.contains("my_version ? \"8.8.8\""));
        assert!(rewritten_nix.contains("version ? \"1.3.0\""));
        assert!(rewritten_nix.contains("# version ? \"9.9.9\""));

        let dkms_commented = "PACKAGE_VERSION=\"1.2.0\" # release\n";
        assert_eq!(
            parse_manifest_version(ManifestKind::DkmsConf, dkms_commented).unwrap(),
            "1.2.0"
        );
        let dkms_unclosed = "PACKAGE_VERSION=\"1.2.0\n";
        assert!(parse_manifest_version(ManifestKind::DkmsConf, dkms_unclosed).is_err());

        let pkg_commented = "pkgver=1.2.0 # release\npkgrel=1\n";
        assert_eq!(
            parse_manifest_version(ManifestKind::Pkgbuild, pkg_commented).unwrap(),
            "1.2.0"
        );
        let pkg_unclosed = "pkgver=\"1.2.0\npkgrel=1\n";
        assert!(parse_manifest_version(ManifestKind::Pkgbuild, pkg_unclosed).is_err());

        let cargo_unclosed = "[workspace.package]\nversion = \"1.2.0\n";
        assert!(parse_manifest_version(ManifestKind::CargoToml, cargo_unclosed).is_err());
    }

    #[test]
    fn rewrite_manifest_version_preserves_pkgrel_and_release_when_version_unchanged() {
        let pkgbuild = "pkgname=ucc-rusted\npkgver=1.2.0\npkgrel=2\n";
        assert_eq!(
            rewrite_manifest_version(ManifestKind::Pkgbuild, pkgbuild, "1.2.0").unwrap(),
            pkgbuild
        );
        assert_eq!(
            rewrite_manifest_version(ManifestKind::Pkgbuild, pkgbuild, "1.2.1").unwrap(),
            "pkgname=ucc-rusted\npkgver=1.2.1\npkgrel=1\n"
        );

        let kernel_pkgbuild = "pkgname=uwcc-dkms\npkgver=1.2.0\n_dkms_ver=1.2.0\npkgrel=2\n";
        assert_eq!(
            rewrite_manifest_version(ManifestKind::KernelPkgbuild, kernel_pkgbuild, "1.2.0")
                .unwrap(),
            kernel_pkgbuild
        );
        assert_eq!(
            rewrite_manifest_version(ManifestKind::KernelPkgbuild, kernel_pkgbuild, "1.2.1")
                .unwrap(),
            "pkgname=uwcc-dkms\npkgver=1.2.1\n_dkms_ver=1.2.1\npkgrel=1\n"
        );

        let rpm_spec = "%global dist_version 1.2.0\nName:           ucc\nVersion:        1.2.0\nRelease:        2%{?dist}\n";
        assert_eq!(
            rewrite_manifest_version(ManifestKind::RpmSpec, rpm_spec, "1.2.0").unwrap(),
            rpm_spec
        );
        assert_eq!(
            rewrite_manifest_version(ManifestKind::RpmSpec, rpm_spec, "1.2.1").unwrap(),
            "%global dist_version 1.2.1\nName:           ucc\nVersion:        1.2.1\nRelease:        1%{?dist}\n"
        );
    }

    #[test]
    fn pkgbuild_ignores_indented_assignments_and_rpm_spec_stops_at_sections() {
        let pkgbuild = concat!(
            "pkgname=ucc-rusted\n",
            "pkgver=1.2.0\n",
            "pkgrel=3\n",
            "build() {\n",
            "  pkgver=9.9.9\n",
            "  pkgrel=9\n",
            "}\n",
        );
        assert_eq!(
            parse_manifest_version(ManifestKind::Pkgbuild, pkgbuild).unwrap(),
            "1.2.0"
        );
        let rewritten_pkg =
            rewrite_manifest_version(ManifestKind::Pkgbuild, pkgbuild, "1.2.1").unwrap();
        assert!(rewritten_pkg.contains("pkgver=1.2.1\npkgrel=1\n"));
        assert!(rewritten_pkg.contains("  pkgver=9.9.9\n  pkgrel=9\n"));

        let kernel_pkgbuild = concat!(
            "pkgname=uwcc-dkms\n",
            "pkgver=1.2.0\n",
            "_dkms_ver=1.2.0\n",
            "pkgrel=2\n",
            "package() {\n",
            "\tpkgver=8.8.8\n",
            "\tpkgrel=8\n",
            "}\n",
        );
        assert_eq!(
            parse_manifest_version(ManifestKind::KernelPkgbuild, kernel_pkgbuild).unwrap(),
            "1.2.0"
        );
        let rewritten_kpkg =
            rewrite_manifest_version(ManifestKind::KernelPkgbuild, kernel_pkgbuild, "1.2.1")
                .unwrap();
        assert!(rewritten_kpkg.contains("pkgver=1.2.1\n_dkms_ver=1.2.1\npkgrel=1\n"));
        assert!(rewritten_kpkg.contains("\tpkgver=8.8.8\n\tpkgrel=8\n"));

        let rpm_spec = concat!(
            "%global dist_version 1.2.0\n",
            "Name:           ucc\n",
            "Version:        1.2.0\n",
            "Release:        2%{?dist}\n",
            "%package doc\n",
            "Version:        9.9.9\n",
            "Release:        9%{?dist}\n",
            "%description\n",
            "Version: 8.8.8\n",
            "%prep\n",
            "%changelog\n",
            "* Sun Dec 06 2026 Dev - 1.2.0-2\n",
        );
        assert_eq!(
            parse_manifest_version(ManifestKind::RpmSpec, rpm_spec).unwrap(),
            "1.2.0"
        );
        let rewritten_spec =
            rewrite_manifest_version(ManifestKind::RpmSpec, rpm_spec, "1.2.1").unwrap();
        assert!(rewritten_spec.contains("Version:        1.2.1\nRelease:        1%{?dist}\n"));
        assert!(rewritten_spec
            .contains("%package doc\nVersion:        9.9.9\nRelease:        9%{?dist}\n"));
    }

    #[test]
    fn generate_sbom_json_disambiguates_duplicate_name_version_by_source() {
        let lock = concat!(
            "[[package]]\n",
            "name = \"dup\"\n",
            "version = \"1.0.0\"\n",
            "source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
            "checksum = \"aaaa\"\n\n",
            "[[package]]\n",
            "name = \"dup\"\n",
            "version = \"1.0.0\"\n",
            "source = \"git+https://example.com/dup.git#deadbeef\"\n\n",
            "[[package]]\n",
            "name = \"dup\"\n",
            "version = \"1.0.0\"\n",
            "source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
            "checksum = \"aaaa\"\n",
        );
        let sbom = generate_sbom_json_with_contours(lock, None, &[], None, "1.2.0").unwrap();
        let count = maintenance::verify_cyclonedx_sbom_json(&sbom).unwrap();
        assert_eq!(
            count, 2,
            "exact duplicate must be deduplicated and distinct sources disambiguated"
        );
        assert!(sbom.contains("pkg:cargo/dup@1.0.0?source="));
    }

    #[test]
    fn rpm_spec_inserts_dist_version_for_prerelease_and_respects_all_section_boundaries() {
        let spec_no_dist_ver = concat!(
            "Name:           ucc\n",
            "Version:        1.2.0\n",
            "Release:        2%{?dist}\n",
            "%build\n",
            "Version:        9.9.9\n",
        );
        let rewritten_pre =
            rewrite_manifest_version(ManifestKind::RpmSpec, spec_no_dist_ver, "1.3.0-rc.1")
                .unwrap();
        assert!(rewritten_pre.contains(
            "Name:           ucc\n%global dist_version 1.3.0-rc.1\nVersion:        1.3.0~rc.1\nRelease:        1%{?dist}\n"
        ));
        assert!(rewritten_pre.contains("%build\nVersion:        9.9.9\n"));
        assert_eq!(
            parse_manifest_version(ManifestKind::RpmSpec, &rewritten_pre).unwrap(),
            "1.3.0-rc.1"
        );

        let rewritten_stable =
            rewrite_manifest_version(ManifestKind::RpmSpec, spec_no_dist_ver, "1.3.0").unwrap();
        assert!(!rewritten_stable.contains("%global dist_version"));
        assert_eq!(
            parse_manifest_version(ManifestKind::RpmSpec, &rewritten_stable).unwrap(),
            "1.3.0"
        );

        for section in [
            "%package",
            "%description",
            "%prep",
            "%build",
            "%install",
            "%check",
            "%files",
            "%pre",
            "%post",
            "%preun",
            "%postun",
            "%clean",
            "%changelog",
        ] {
            assert!(
                is_rpm_spec_section_boundary(section),
                "expected section boundary for {section}"
            );
            assert!(
                is_rpm_spec_section_boundary(&format!("  {section} subpkg")),
                "expected indented section boundary for {section}"
            );
        }
        assert!(!is_rpm_spec_section_boundary("%global dist_version 1.3.0"));
        assert!(!is_rpm_spec_section_boundary("%build_id"));
    }

    #[test]
    fn debian_changelog_rejects_multiple_tildes() {
        let invalid = "ucc (1.2.0~rc~1) unstable; urgency=medium\n\n  * Bad.\n";
        let err = parse_manifest_version(ManifestKind::DebianChangelog, invalid).unwrap_err();
        assert!(
            err.contains("at most one '~'"),
            "expected multiple-tilde error, got: {err}"
        );

        let valid = "ucc (1.2.0~rc.1) unstable; urgency=medium\n\n  * Good.\n";
        assert_eq!(
            parse_manifest_version(ManifestKind::DebianChangelog, valid).unwrap(),
            "1.2.0-rc.1"
        );
    }

    #[test]
    fn package_nix_skips_block_comments_and_indented_strings() {
        let nix = concat!(
            "/* version ? \"0.0.0\", */\n",
            "/*\n",
            "  version ? \"9.9.9\",\n",
            "*/\n",
            "{ desc ? ''\n",
            "    '''\n",
            "    ''\\$var\n",
            "    version ? \"8.8.8\",\n",
            "  '',\n",
            "  quoted ? \"version ? \\\"7.7.7\\\"\",\n",
            "  version ? \"1.2.0\",\n",
            "}: {}\n",
        );
        assert_eq!(
            parse_manifest_version(ManifestKind::PackageNix, nix).unwrap(),
            "1.2.0"
        );
        let rewritten = rewrite_manifest_version(ManifestKind::PackageNix, nix, "1.3.0").unwrap();
        assert!(rewritten.contains("/* version ? \"0.0.0\", */"));
        assert!(rewritten.contains("version ? \"9.9.9\","));
        assert!(rewritten.contains("version ? \"8.8.8\","));
        assert!(rewritten.contains("version ? \"1.3.0\","));
    }

    #[test]
    fn generate_sbom_json_percent_encodes_purl_name_and_build_metadata() {
        let lock = concat!(
            "[[package]]\n",
            "name = \"meta-crate\"\n",
            "version = \"1.2.3+build.42\"\n",
            "source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
        );
        let sbom = generate_sbom_json_with_contours(lock, None, &[], None, "1.2.0").unwrap();
        assert_eq!(maintenance::verify_cyclonedx_sbom_json(&sbom).unwrap(), 1);
        assert!(
            sbom.contains("\"purl\": \"pkg:cargo/meta-crate@1.2.3%2Bbuild.42\""),
            "expected percent-encoded '+' in purl, got:\n{sbom}"
        );
    }

    #[test]
    fn libucc_dbus_cmake_ignores_prefix_colliding_variables() {
        let cmake = concat!(
            "set( _ucc_dbus_ver_major \"9\" )\n",
            "set( _ucc_dbus_ver \"1.2.0\" )\n",
            "set( _ucc_dbus_prerelease_extra \"ignored\" )\n",
            "set( _ucc_dbus_prerelease \"rc.1\" )\n",
        );
        assert_eq!(
            parse_manifest_version(ManifestKind::LibUccDbusCMakeLists, cmake).unwrap(),
            "1.2.0-rc.1"
        );
        let rewritten =
            rewrite_manifest_version(ManifestKind::LibUccDbusCMakeLists, cmake, "1.3.0").unwrap();
        assert!(rewritten.contains("set( _ucc_dbus_ver_major \"9\" )"));
        assert!(rewritten.contains("set( _ucc_dbus_ver \"1.3.0\" )"));
        assert!(rewritten.contains("set( _ucc_dbus_prerelease_extra \"ignored\" )"));
        assert!(rewritten.contains("set( _ucc_dbus_prerelease \"\" )"));
    }

    #[test]
    fn cli_parsers_reject_duplicate_single_valued_flags() {
        let err = parse_prepare_deployment_args(&[
            "--build".to_string(),
            "/a".to_string(),
            "--build".to_string(),
            "/b".to_string(),
        ])
        .unwrap_err();
        assert_eq!(err, "Duplicate --build flag");

        let err = parse_capture_gallery_args(
            &[
                "--output".to_string(),
                "/a".to_string(),
                "--output".to_string(),
                "/b".to_string(),
            ],
            Path::new("/repo"),
        )
        .unwrap_err();
        assert_eq!(err, "Duplicate --output flag");

        let err = maintenance::parse_import_offline_args(&[
            "data".to_string(),
            "out".to_string(),
            "--capabilities".to_string(),
            "a.json".to_string(),
            "--capabilities".to_string(),
            "b.json".to_string(),
        ])
        .unwrap_err();
        assert_eq!(err, "Duplicate --capabilities flag");
    }

    #[test]
    fn parse_positional_args_rejects_flags_and_trailing_args_and_honors_double_dash() {
        let os = |items: &[&str]| items.iter().map(OsString::from).collect::<Vec<_>>();

        // dist: 0..=2 positional args
        assert_eq!(
            parse_positional_args("dist", os(&[]), 0, 2).unwrap().len(),
            0
        );
        assert_eq!(
            parse_positional_args("dist", os(&["out", "bins"]), 0, 2).unwrap(),
            os(&["out", "bins"])
        );
        assert!(parse_positional_args("dist", os(&["--unknown"]), 0, 2)
            .unwrap_err()
            .contains("does not accept option"));
        assert!(
            parse_positional_args("dist", os(&["out", "bins", "extra"]), 0, 2)
                .unwrap_err()
                .contains("unexpected trailing argument")
        );
        // Leading dash allowed after `--`
        assert_eq!(
            parse_positional_args("dist", os(&["--", "-weird-dir", "-bins"]), 0, 2).unwrap(),
            os(&["-weird-dir", "-bins"])
        );

        // install-runtime: exactly 2 positional args
        assert!(
            parse_positional_args("install-runtime", os(&["only-one"]), 2, 2)
                .unwrap_err()
                .contains("requires at least 2")
        );
        assert!(
            parse_positional_args("install-runtime", os(&["-dest", "bins"]), 2, 2)
                .unwrap_err()
                .contains("does not accept option")
        );
        assert_eq!(
            parse_positional_args("install-runtime", os(&["--", "-dest", "bins"]), 2, 2).unwrap(),
            os(&["-dest", "bins"])
        );
        assert!(
            parse_positional_args("install-runtime", os(&["dest", "bins", "extra"]), 2, 2)
                .unwrap_err()
                .contains("unexpected trailing argument")
        );

        // completions & manpages: 0..=1 positional args
        for sub in ["completions", "manpages"] {
            assert_eq!(parse_positional_args(sub, os(&[]), 0, 1).unwrap().len(), 0);
            assert_eq!(
                parse_positional_args(sub, os(&["--", "-out"]), 0, 1).unwrap(),
                os(&["-out"])
            );
            assert!(parse_positional_args(sub, os(&["-v"]), 0, 1)
                .unwrap_err()
                .contains("does not accept option"));
            assert!(parse_positional_args(sub, os(&["a", "b"]), 0, 1)
                .unwrap_err()
                .contains("unexpected trailing argument"));
        }

        // Zero-argument subcommands
        for sub in [
            "check-versions",
            "parser-check",
            "arch-check",
            "baseline-check",
            "phase2-check",
            "phase3-check",
            "build-fixtures",
            "dist-cli",
        ] {
            assert_eq!(parse_positional_args(sub, os(&[]), 0, 0).unwrap().len(), 0);
            assert!(parse_positional_args(sub, os(&["--foo"]), 0, 0)
                .unwrap_err()
                .contains("does not accept option"));
            assert!(parse_positional_args(sub, os(&["extra"]), 0, 0)
                .unwrap_err()
                .contains("unexpected trailing argument"));
            assert!(parse_positional_args(sub, os(&["--", "extra"]), 0, 0)
                .unwrap_err()
                .contains("unexpected trailing argument"));
        }
    }

    #[test]
    fn help_flags_are_recognized_for_zero_exit() {
        assert!(is_help_command("help"));
        assert!(is_help_command("--help"));
        assert!(is_help_command("-h"));
        assert!(!is_help_command("dist"));
        assert!(!is_help_command("--version"));
    }

    #[test]
    fn cli_parsers_honor_double_dash_and_reject_mismatched_desktop_transition_flags() {
        let s = |items: &[&str]| items.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();

        let prep = parse_prepare_deployment_args(&s(&[
            "--build",
            "/b",
            "--data",
            "/d",
            "--normal-tests",
            "/n.xml",
            "--preview-tests",
            "/p.xml",
            "--",
            "-out-dir",
        ]))
        .unwrap();
        assert_eq!(prep.output_dir, PathBuf::from("-out-dir"));

        let import = maintenance::parse_import_offline_args(&s(&[
            "--capabilities",
            "caps.json",
            "--",
            "-data-dir",
            "-out-dir",
        ]))
        .unwrap();
        assert_eq!(import.data_dir, PathBuf::from("-data-dir"));
        assert_eq!(import.output_dir, PathBuf::from("-out-dir"));

        let runner = SystemCommandRunner;
        let err = run_desktop_transition_cli(
            &s(&[
                "--home",
                "/tmp",
                "--source",
                "/src",
                "--preferences",
                "/prefs.json",
                "--",
                "quiesce",
                "-state-dir",
            ]),
            &runner,
        )
        .unwrap_err();
        assert_eq!(err, "--preferences is not valid for quiesce");

        let err = run_desktop_transition_cli(
            &s(&[
                "--home",
                "/tmp",
                "--source",
                "/src",
                "--preferences",
                "/prefs.json",
                "activate",
                "state-dir",
            ]),
            &runner,
        )
        .unwrap_err();
        assert_eq!(err, "--source is not valid for activate");

        let err = run_desktop_transition_cli(
            &s(&["--home", "/tmp", "--source", "/src", "restore", "state-dir"]),
            &runner,
        )
        .unwrap_err();
        assert_eq!(err, "--source is not valid for restore");

        let err = run_desktop_transition_cli(
            &s(&[
                "--home",
                "/tmp",
                "--preferences",
                "/prefs.json",
                "restore",
                "state-dir",
            ]),
            &runner,
        )
        .unwrap_err();
        assert_eq!(err, "--preferences is not valid for restore");
    }

    #[test]
    fn parse_semantic_check_args_handles_flag_and_rejects_invalid_inputs() {
        let s = |items: &[&str]| items.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();

        assert_eq!(
            parse_semantic_check_args(&s(&[])).unwrap(),
            SemanticCheckArgs {
                inventory_only: false
            }
        );
        assert_eq!(
            parse_semantic_check_args(&s(&["--inventory-only"])).unwrap(),
            SemanticCheckArgs {
                inventory_only: true
            }
        );
        assert!(
            parse_semantic_check_args(&s(&["--inventory-only", "--inventory-only"]))
                .unwrap_err()
                .contains("Duplicate --inventory-only")
        );
        assert!(parse_semantic_check_args(&s(&["--unknown"]))
            .unwrap_err()
            .contains("Unknown semantic-check flag"));
        assert!(parse_semantic_check_args(&s(&["extra"]))
            .unwrap_err()
            .contains("unexpected argument"));
        assert!(USAGE.contains("semantic-check [--inventory-only]"));
    }

    #[test]
    fn release_transaction_rolls_back_all_ten_manifests_when_second_pkgbuild_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("tools")).unwrap();
        fs::create_dir_all(root.join("debian")).unwrap();
        fs::create_dir_all(root.join("libucc-dbus")).unwrap();
        fs::create_dir_all(root.join("kernel/uwcc-rs/packaging/arch")).unwrap();

        let initial_files: [(&str, &str); 10] = [
            (
                "Cargo.toml",
                "[workspace]\nmembers = []\n\n[workspace.package]\nversion = \"1.1.0\"\n",
            ),
            (
                "tools/Cargo.toml",
                "[workspace.package]\nversion = \"1.1.0\"\n",
            ),
            (
                "CMakeLists.txt",
                "project(ucc\n  DESCRIPTION \"Uniwill Control Center (UCC)\"\n  VERSION 1.1.0\n)\nset( UCC_PRERELEASE \"\" )\n",
            ),
            (
                "libucc-dbus/CMakeLists.txt",
                "set( _ucc_dbus_ver \"${CMAKE_PROJECT_VERSION}\" )\nif( NOT _ucc_dbus_ver )\n  set( _ucc_dbus_ver \"1.1.0\" )\nendif()\n",
            ),
            (
                "PKGBUILD",
                "pkgname=ucc-rusted\npkgver=1.1.0\npkgrel=1\nsha256sums=('SKIP')\n",
            ),
            (
                "ucc.spec",
                "%global dist_version 1.1.0\nName:           ucc\nVersion:        1.1.0\nRelease:        1%{?dist}\n",
            ),
            (
                "package.nix",
                "{ stdenv, version ? \"1.1.0\", }:\nstdenv.mkDerivation { pname = \"ucc\"; }\n",
            ),
            (
                "debian/changelog",
                "ucc (1:1.1.0) unstable; urgency=medium\n\n  * Initial.\n\n -- Frixit <Frixlt@users.noreply.github.com>  Thu, 22 Oct 2026 22:00:00 +0300\n",
            ),
            (
                "kernel/uwcc-rs/dkms.conf",
                "PACKAGE_NAME=\"uwcc-rs\"\nPACKAGE_VERSION=\"1.1.0\"\n",
            ),
            (
                "kernel/uwcc-rs/packaging/arch/PKGBUILD",
                "pkgname=uwcc-dkms\npkgver=1.1.0\n_dkms_ver=1.1.0\npkgrel=1\nsha256sums=('SKIP')\n",
            ),
        ];
        assert_eq!(initial_files.len(), VERSIONED_MANIFESTS.len());
        for (rel, content) in &initial_files {
            fs::write(root.join(rel), content).unwrap();
        }

        let pkgbuild_paths = [
            root.join("PKGBUILD"),
            root.join("kernel/uwcc-rs/packaging/arch/PKGBUILD"),
        ];
        let digest = "a".repeat(64);
        let mut calls = 0usize;
        let err = execute_release_transaction_with(
            root,
            "1.2.0",
            false,
            Some(&digest),
            &pkgbuild_paths,
            |_path, content, sha| {
                calls += 1;
                if calls == 1 {
                    release::rewrite_pkgbuild_sha256(content, sha)
                } else {
                    Err("simulated second PKGBUILD update failure".to_string())
                }
            },
        )
        .err()
        .expect("second PKGBUILD failure must abort release transaction")
        .to_string();

        assert_eq!(calls, 2);
        assert!(
            err.contains("simulated second PKGBUILD update failure"),
            "unexpected error: {err}"
        );

        for (rel, expected_content) in &initial_files {
            let actual = fs::read_to_string(root.join(rel)).unwrap();
            assert_eq!(
                actual, *expected_content,
                "manifest {rel} was not rolled back to its exact pre-release content"
            );
        }
        let checked = check_versions_in_root(root).unwrap();
        assert_eq!(checked.len(), 10);
        assert!(checked.iter().all(|(_, ver)| ver == "1.1.0"));
    }

    #[test]
    fn f48_sbom_covers_root_tools_qt6_gui_and_kernel_contours() {
        let sbom_str = generate_sbom_json(&repo_root(), "1.1.3").unwrap();
        let sbom: serde_json::Value =
            serde_json::from_str(&sbom_str).expect("SBOM must be valid JSON");
        assert_eq!(sbom["bomFormat"], "CycloneDX");
        assert_eq!(sbom["specVersion"], "1.5");

        let meta_props = sbom["metadata"]["component"]["properties"]
            .as_array()
            .expect("metadata.component.properties");
        let contours = meta_props
            .iter()
            .find(|p| p["name"] == "ucc:coverage-contours")
            .and_then(|p| p["value"].as_str())
            .expect("ucc:coverage-contours property");
        assert!(
            contours.contains("rust-root-workspace"),
            "contours={contours}"
        );
        assert!(contours.contains("tools-workspace"), "contours={contours}");
        assert!(contours.contains("qt6-cpp-gui"), "contours={contours}");
        assert!(contours.contains("kernel-module"), "contours={contours}");

        let comps = sbom["components"].as_array().expect("components array");
        let has_scope = |scope: &str| {
            comps.iter().any(|c| {
                c["properties"].as_array().is_some_and(|ps| {
                    ps.iter()
                        .any(|p| p["name"] == "ucc:scope" && p["value"] == scope)
                })
            })
        };
        assert!(
            has_scope("rust-root-workspace"),
            "missing rust-root-workspace components"
        );
        assert!(
            has_scope("tools-workspace"),
            "missing tools-workspace components"
        );
        assert!(has_scope("qt6-cpp-gui"), "missing qt6-cpp-gui components");
        assert!(
            has_scope("kernel-module"),
            "missing kernel-module component"
        );
        assert!(comps.iter().any(|c| c["name"] == "ucc-gui"));
        assert!(comps.iter().any(|c| c["name"] == "Qt6::Widgets"));
        assert!(comps.iter().any(|c| c["name"] == "Qt6::Charts"));
        assert!(
            !comps.iter().any(|c| c["name"] == "Qt6::Test"),
            "test-only Qt6::Test must not appear as a runtime qt6-cpp-gui dependency"
        );
        assert_eq!(
            comps.iter().filter(|c| c["name"] == "Qt6::Core").count(),
            1,
            "Qt6 components shared by root and ucc-gui CMakeLists.txt must be deduplicated"
        );
        assert!(comps.iter().any(|c| c["name"] == "uwcc-rs"));
    }

    #[test]
    fn f24_release_manifest_includes_artifacts_scope_and_optional_ucc_gui() {
        let tmp = tempfile::tempdir().unwrap();
        let bins = tmp.path().join("bins");
        let dest = tmp.path().join("dist-with-gui");
        fs::create_dir_all(&bins).unwrap();
        for (name, _) in RUNTIME_BINARIES {
            let f = bins.join(bin_filename(name));
            fs::write(&f, format!("bin:{name}")).unwrap();
            #[cfg(unix)]
            fs::set_permissions(&f, fs::Permissions::from_mode(0o755)).unwrap();
        }
        install_runtime(&dest, &bins).unwrap();
        // Stage optional ucc-gui binary
        let gui_bin = dest.join("bin").join(bin_filename("ucc-gui"));
        fs::write(&gui_bin, b"fake-qt6-gui-binary").unwrap();
        stage_dist_assets(&dest, None).unwrap();

        let manifest_raw =
            fs::read_to_string(dest.join("share/doc/ucc/RELEASE_MANIFEST.json")).unwrap();
        let manifest: serde_json::Value =
            serde_json::from_str(&manifest_raw).expect("RELEASE_MANIFEST.json must be valid JSON");
        assert_eq!(manifest["artifacts_scope"], "rust-runtime+qt6-gui");
        let binaries = manifest["binaries"].as_array().expect("binaries array");
        assert!(
            binaries
                .iter()
                .any(|b| b["path"] == format!("bin/{}", bin_filename("ucc-gui"))),
            "expected optional ucc-gui in RELEASE_MANIFEST.json: {binaries:?}"
        );
    }

    #[test]
    fn f30_parse_wiring_check_args_handles_enforce_flag() {
        assert_eq!(
            parse_wiring_check_args(&[]).unwrap(),
            WiringCheckArgs { enforce: false }
        );
        assert_eq!(
            parse_wiring_check_args(&["--enforce".to_string()]).unwrap(),
            WiringCheckArgs { enforce: true }
        );
        assert!(
            parse_wiring_check_args(&["--enforce".to_string(), "--enforce".to_string()]).is_err()
        );
        assert!(parse_wiring_check_args(&["--unknown".to_string()]).is_err());
    }

    #[test]
    fn round7_parse_cmake_qt6_components_handles_multiline_case_comments_and_boundaries() {
        let cmake = r#"
            #[[
            find_package(Qt6 COMPONENTS FakeBracketComment)
            ]]
            #[=[
            find_package(Qt6 COMPONENTS FakeNestedBracket)
            ]=]
            my_find_package(Qt6 COMPONENTS FakePrefix)
            find_package(Threads REQUIRED) FIND_PACKAGE(
                Qt6
                COMPONENTS Core Widgets
                OPTIONAL_COMPONENTS Charts
                REQUIRED
            )
        "#;
        let comps = parse_cmake_qt6_components(cmake);
        assert_eq!(comps, vec!["Core", "Widgets", "Charts"]);
    }

    #[test]
    fn round8_parse_cmake_qt6_components_handles_utf8_escapes_and_bracket_args() {
        let cmake = r#"
            set(UTF8_ESC "\я \é")
            set(DOC [[ " ) find_package(Qt6 COMPONENTS FakeBracketArg) ]])
            set(DOC2 [=[ " ) find_package(Qt6 COMPONENTS FakeBracketArg2) ]=])
            message(STATUS foo\)bar\")
            find_package(Qt6 COMPONENTS Core Widgets REQUIRED)
        "#;
        let comps = parse_cmake_qt6_components(cmake);
        assert_eq!(comps, vec!["Core", "Widgets"]);
    }

    #[test]
    fn round9_parse_cmake_qt6_components_extracts_bracket_arg_components() {
        let cmake = "find_package(Qt6 COMPONENTS [[Core]] [=[Widgets]=] [[\nCharts]] REQUIRED)\n";
        let comps = parse_cmake_qt6_components(cmake);
        assert_eq!(comps, vec!["Core", "Widgets", "Charts"]);
    }

    #[test]
    fn round10_parse_cmake_qt6_components_ignores_unclosed_bracket_and_call() {
        let unclosed_bracket = "find_package(Qt6 COMPONENTS [[Core trailing text";
        assert!(parse_cmake_qt6_components(unclosed_bracket).is_empty());

        let unclosed_quote = "find_package(Qt6 COMPONENTS \"Core trailing text";
        assert!(parse_cmake_qt6_components(unclosed_quote).is_empty());

        let unclosed_call = "find_package(Qt6 COMPONENTS Core";
        assert!(parse_cmake_qt6_components(unclosed_call).is_empty());
    }
    #[test]
    fn ucc21_staged_sbom_is_target_scoped_and_embeds_binary_digests() {
        let root = repo_root();
        let rust_only_entries: Vec<BinaryDigest> = vec![
            ("bin/ucc".to_string(), 1024, "a".repeat(64)),
            ("bin/uccd".to_string(), 2048, "b".repeat(64)),
        ];
        let rust_only_str =
            generate_staged_sbom_json(&root, "1.2.0", &rust_only_entries, false).unwrap();
        let rust_only: serde_json::Value = serde_json::from_str(&rust_only_str).unwrap();
        let comps = rust_only["components"].as_array().unwrap();
        assert!(
            !comps.iter().any(|c| c["name"] == "uwcc-rs"),
            "rust-runtime-only staged SBOM must not include kernel module uwcc-rs"
        );
        assert!(
            !comps
                .iter()
                .any(|c| c["name"].as_str().is_some_and(|n| n.starts_with("Qt6::"))),
            "rust-runtime-only staged SBOM must not include Qt6 components"
        );
        assert!(
            !comps.iter().any(|c| {
                c["properties"].as_array().is_some_and(|ps| {
                    ps.iter()
                        .any(|p| p["name"] == "ucc:scope" && p["value"] == "tools-workspace")
                })
            }),
            "staged runtime SBOM must exclude tools/Cargo.lock dev/sim crates"
        );
        let uccd_comp = comps
            .iter()
            .find(|c| c["name"] == "uccd" && c["type"] == "application")
            .expect("staged uccd binary must be listed in SBOM");
        assert_eq!(uccd_comp["hashes"][0]["alg"], "SHA-256");
        assert_eq!(uccd_comp["hashes"][0]["content"], "b".repeat(64));

        let mut gui_entries = rust_only_entries;
        gui_entries.push(("bin/ucc-gui".to_string(), 4096, "c".repeat(64)));
        let gui_str = generate_staged_sbom_json(&root, "1.2.0", &gui_entries, true).unwrap();
        let gui_doc: serde_json::Value = serde_json::from_str(&gui_str).unwrap();
        let gui_comps = gui_doc["components"].as_array().unwrap();
        assert!(
            gui_comps
                .iter()
                .any(|c| c["name"].as_str().is_some_and(|n| n.starts_with("Qt6::"))),
            "rust-runtime+qt6-gui staged SBOM must include Qt6 components"
        );
        let gui_bin = gui_comps
            .iter()
            .find(|c| {
                c["name"] == "ucc-gui" && c["type"] == "application" && c["hashes"].is_array()
            })
            .expect("staged ucc-gui binary must be listed in SBOM");
        assert_eq!(gui_bin["hashes"][0]["content"], "c".repeat(64));
    }

    #[cfg(unix)]
    #[test]
    fn r1_001_release_and_versions_reject_symlink_and_fifo_and_rollback_only_mutated() {
        use std::os::unix::fs::{symlink, MetadataExt};
        use std::process::Command;
        use std::time::Duration;

        let copy_live_manifests = |dst: &Path| {
            let live = repo_root();
            for (rel, _) in VERSIONED_MANIFESTS {
                let target = dst.join(rel);
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).unwrap();
                }
                fs::copy(live.join(rel), &target).unwrap();
            }
        };

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        copy_live_manifests(root);
        let live_ver = read_versions_in_root(root).unwrap()[0].1.clone();

        // 1. Symlink PKGBUILD must fail read_versions_in_root, bump_versions_in_root, and execute_release_transaction_with
        let ext = root.join("external_pkgbuild");
        fs::write(
            &ext,
            format!(
                "pkgname=ucc\npkgver={live_ver}\n_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n"
            ),
        )
        .unwrap();
        let pkgbuild_path = root.join("PKGBUILD");
        fs::remove_file(&pkgbuild_path).unwrap();
        symlink(&ext, &pkgbuild_path).unwrap();

        assert!(read_versions_in_root(root).is_err());
        assert!(bump_versions_in_root(root, "9.9.9", true).is_err());
        assert!(bump_versions_in_root(root, "9.9.9", false).is_err());
        assert!(
            fs::symlink_metadata(&pkgbuild_path)
                .unwrap()
                .file_type()
                .is_symlink(),
            "rejected symlink PKGBUILD must remain untouched"
        );
        let digest = "a".repeat(64);
        assert!(execute_release_transaction_with(
            root,
            "9.9.9",
            false,
            Some(&digest),
            std::slice::from_ref(&pkgbuild_path),
            |_p, content, sha| release::rewrite_pkgbuild_sha256(content, sha),
        )
        .is_err());
        assert!(
            fs::symlink_metadata(&pkgbuild_path)
                .unwrap()
                .file_type()
                .is_symlink(),
            "failed release transaction must not materialize symlink PKGBUILD"
        );

        // 2. FIFO PKGBUILD must fail immediately without blocking
        fs::remove_file(&pkgbuild_path).unwrap();
        let status = Command::new("mkfifo").arg(&pkgbuild_path).status().unwrap();
        assert!(status.success());
        let root_clone = root.to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let res = read_versions_in_root(&root_clone).is_err()
                && bump_versions_in_root(&root_clone, "9.9.9", true).is_err();
            let _ = tx.send(res);
        });
        assert!(rx
            .recv_timeout(Duration::from_secs(2))
            .expect("FIFO must not block"));

        // 3. Rollback when version is unchanged must NOT rewrite untouched manifests (preserving inode)
        fs::remove_file(&pkgbuild_path).unwrap();
        copy_live_manifests(root);
        let cargo_inode_before = fs::metadata(root.join("Cargo.toml")).unwrap().ino();
        let res = execute_release_transaction_with(
            root,
            &live_ver,
            false,
            Some(&digest),
            std::slice::from_ref(&pkgbuild_path),
            |_p, _content, _sha| Err("injected sha failure".to_string()),
        );
        assert!(res.is_err());
        let cargo_inode_after = fs::metadata(root.join("Cargo.toml")).unwrap().ino();
        assert_eq!(
            cargo_inode_before, cargo_inode_after,
            "rollback must not rewrite untouched manifests"
        );
    }

    #[cfg(unix)]
    #[test]
    fn r1_002_stage_release_metadata_rejects_symlinks_dangling_and_fifo_in_dest() {
        use std::os::unix::fs::symlink;
        use std::process::Command;
        use std::time::Duration;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        let dest = tmp.path().join("dest");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace.package]\nversion = \"1.2.0\"\n",
        )
        .unwrap();
        fs::write(root.join("Cargo.lock"), "version = 4\n").unwrap();
        fs::create_dir_all(dest.join("bin")).unwrap();
        fs::create_dir_all(dest.join("libexec")).unwrap();
        for (name, subdir) in RUNTIME_BINARIES {
            let p = dest.join(subdir).join(bin_filename(name));
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&p, b"bin").unwrap();
        }

        // 1. Dangling symlink at dest/bin/ucc-gui must fail closed
        let gui_path = dest.join("bin").join(bin_filename("ucc-gui"));
        symlink(tmp.path().join("does-not-exist"), &gui_path).unwrap();
        assert!(stage_release_metadata(&root, &dest, None).is_err());

        // 2. Live symlink at dest/bin/ucc-gui must fail closed
        fs::remove_file(&gui_path).unwrap();
        let ext = tmp.path().join("outside_gui");
        fs::write(&ext, b"outside").unwrap();
        symlink(&ext, &gui_path).unwrap();
        assert!(stage_release_metadata(&root, &dest, None).is_err());

        // 3. FIFO at dest/bin/ucc-gui must fail closed without blocking
        fs::remove_file(&gui_path).unwrap();
        let status = Command::new("mkfifo").arg(&gui_path).status().unwrap();
        assert!(status.success());
        let root_c = root.clone();
        let dest_c = dest.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(stage_release_metadata(&root_c, &dest_c, None).is_err());
        });
        assert!(rx
            .recv_timeout(Duration::from_secs(2))
            .expect("FIFO ucc-gui must not block"));
        fs::remove_file(&gui_path).unwrap();

        // 4. Symlink on a runtime binary in dest with precomputed_hashes = None must fail closed
        let first_bin = dest
            .join(RUNTIME_BINARIES[0].1)
            .join(bin_filename(RUNTIME_BINARIES[0].0));
        fs::remove_file(&first_bin).unwrap();
        symlink(&ext, &first_bin).unwrap();
        assert!(stage_release_metadata(&root, &dest, None).is_err());
    }

    #[test]
    fn parse_kbuild_module_name_ignores_prefix_collision_and_empty_rhs() {
        let kbuild = "obj-m-extra := wrong.o\nobj-m :=\nobj-m += custom_mod.o\n";
        assert_eq!(
            parse_kbuild_module_name(kbuild).as_deref(),
            Some("custom_mod")
        );
    }

    #[test]
    fn round38_bash_manifests_do_not_treat_midword_hash_as_comment() {
        let pkgbuild = "pkgname=ucc\npkgver=1.2.0#bad\npkgrel=1\n";
        let parsed = parse_manifest_version(ManifestKind::Pkgbuild, pkgbuild).unwrap();
        assert_eq!(
            parsed, "1.2.0#bad",
            "Bash unquoted `1.2.0#bad` is a single token, not a comment"
        );
        assert!(
            validate_semver(&parsed).is_err(),
            "unquoted `1.2.0#bad` must fail SemVer validation instead of silently truncating to 1.2.0"
        );
        let rewritten =
            rewrite_manifest_version(ManifestKind::Pkgbuild, pkgbuild, "1.3.0").unwrap();
        assert!(
            rewritten.contains("pkgver=1.3.0\n") && !rewritten.contains("#bad"),
            "rewrite must replace the whole token without preserving `#bad` as a comment: {rewritten}"
        );
    }

    #[test]
    fn round53_nix_version_skips_interpolated_strings() {
        let nix = concat!(
            "{\n",
            "  stdenv,\n",
            "  desc ? \"prefix ${\"version ? \\\"9.9.9\\\"\"} suffix\",\n",
            "  notes ? ''\n",
            "    ${''version ? \"8.8.8\"''}\n",
            "  '',\n",
            "  version ? \"1.2.0\",\n",
            "}:\n",
            "stdenv.mkDerivation { pname = \"ucc\"; inherit version; }\n",
        );
        let parsed = parse_manifest_version(ManifestKind::PackageNix, nix).unwrap();
        assert_eq!(parsed, "1.2.0");
        let rewritten = rewrite_manifest_version(ManifestKind::PackageNix, nix, "1.2.1").unwrap();
        assert!(rewritten.contains("version ? \"1.2.1\","));
        assert!(rewritten.contains("9.9.9") && rewritten.contains("8.8.8"));

        // R1-54-P2-1: Nix identifiers containing `''` inside `${...}` must not start an indented string.
        let nix_ident_quotes = concat!(
            "{\n",
            "  foo'' ? \"a\",\n",
            "  desc ? \"prefix ${foo''}\",\n",
            "  notes ? ''\n",
            "    }\"\n",
            "    version ? \"9.9.9\"\n",
            "  '',\n",
            "  version ? \"1.2.0\",\n",
            "}:\n",
            "stdenv.mkDerivation { pname = \"ucc\"; inherit version; }\n",
        );
        assert_eq!(
            parse_manifest_version(ManifestKind::PackageNix, nix_ident_quotes).unwrap(),
            "1.2.0"
        );
        let rewritten2 =
            rewrite_manifest_version(ManifestKind::PackageNix, nix_ident_quotes, "2.1.0").unwrap();
        assert!(rewritten2.contains("version ? \"9.9.9\""));
        assert!(rewritten2.contains("version ? \"2.1.0\","));
    }
    #[test]
    fn versioned_manifests_matches_arch_check_ssot() {
        let main_paths: Vec<&str> = VERSIONED_MANIFESTS.iter().map(|(p, _)| *p).collect();
        assert_eq!(main_paths, xtask::arch_check::VERSIONED_MANIFEST_REL_PATHS);
    }

    #[test]
    fn cargo_toml_rewrite_roundtrip_handles_multiline_string_closing_with_bracket_or_brace() {
        let cargo = concat!(
            "[workspace.metadata]\n",
            "arr = [\"\"\"line 1\n",
            "line 2\"\"\"]\n",
            "tbl = { a = \"\"\"val 1\n",
            "val 2\"\"\"}\n",
            "[workspace.package]\n",
            "version = \"1.2.0\"\n",
        );
        assert_eq!(
            parse_manifest_version(ManifestKind::CargoToml, cargo).unwrap(),
            "1.2.0"
        );
        let rewritten = rewrite_manifest_version(ManifestKind::CargoToml, cargo, "1.3.0").unwrap();
        assert_eq!(
            parse_manifest_version(ManifestKind::CargoToml, &rewritten).unwrap(),
            "1.3.0"
        );
        assert!(rewritten.contains("version = \"1.3.0\""));
    }

    #[test]
    fn parse_cargo_lock_packages_handles_inline_comments_and_eq_spacing() {
        let lock = concat!(
            "version = 4\n\n",
            "[[package]] # entry comment\n",
            "name=\"spaced-crate\" # trailing comment\n",
            "version  =  \"2.3.4\" # ver comment\n",
            "source = \"registry+https://example.invalid/index\" # src\n",
            "checksum = \"0123456789abcdef\" # sha\n",
        );
        let pkgs = parse_cargo_lock_packages(lock).unwrap();
        assert_eq!(pkgs.len(), 1);
        assert_eq!(pkgs[0].name, "spaced-crate");
        assert_eq!(pkgs[0].version, "2.3.4");
        assert_eq!(
            pkgs[0].source.as_deref(),
            Some("registry+https://example.invalid/index")
        );
        assert_eq!(pkgs[0].checksum.as_deref(), Some("0123456789abcdef"));
    }

    #[test]
    fn r6_01_release_transaction_writes_each_pkgbuild_once_and_rolls_back_on_write_error() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for (rel, _) in VERSIONED_MANIFESTS {
            let dst = root.join(rel);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::copy(repo_root().join(rel), dst).unwrap();
        }

        let pkgbuild_paths = [
            root.join("PKGBUILD"),
            root.join("kernel/uwcc-rs/packaging/arch/PKGBUILD"),
        ];
        let digest = "b".repeat(64);
        let mut write_counts: std::collections::BTreeMap<PathBuf, usize> =
            std::collections::BTreeMap::new();

        let outcome = execute_release_transaction_with_writer(
            root,
            "9.8.7",
            false,
            Some(&digest),
            &pkgbuild_paths,
            |_path, content, sha| release::rewrite_pkgbuild_sha256(content, sha),
            |path, bytes| {
                *write_counts.entry(path.to_path_buf()).or_insert(0) += 1;
                xtask::atomic_write_bytes(path, bytes, None)
            },
        )
        .expect("single-pass release transaction must succeed");

        assert_eq!(outcome.changed.len(), VERSIONED_MANIFESTS.len());
        assert!(outcome.sha_updated);
        for pkg in &pkgbuild_paths {
            assert_eq!(
                write_counts.get(pkg).copied(),
                Some(1),
                "PKGBUILD {} must be written exactly once",
                pkg.display()
            );
            let final_content = fs::read_to_string(pkg).unwrap();
            assert!(final_content.contains("pkgver=9.8.7"));
            assert!(final_content.contains(&digest));
        }

        // Verify rollback when a disk write fails mid-commit.
        let before_snapshots: Vec<(PathBuf, String)> = VERSIONED_MANIFESTS
            .iter()
            .map(|(rel, _)| {
                let p = root.join(rel);
                (p.clone(), fs::read_to_string(&p).unwrap())
            })
            .collect();
        let digest2 = "c".repeat(64);
        let mut writes_attempted = 0usize;
        let err = execute_release_transaction_with_writer(
            root,
            "9.8.8",
            false,
            Some(&digest2),
            &pkgbuild_paths,
            |_path, content, sha| release::rewrite_pkgbuild_sha256(content, sha),
            |path, bytes| {
                writes_attempted += 1;
                if writes_attempted == 3 {
                    return Err(io::Error::other("simulated write failure"));
                }
                xtask::atomic_write_bytes(path, bytes, None)
            },
        )
        .err()
        .expect("simulated write error must fail transaction");
        assert!(err.to_string().contains("simulated write failure"));
        for (p, expected) in &before_snapshots {
            assert_eq!(
                fs::read_to_string(p).unwrap(),
                *expected,
                "manifest {} must be rolled back after mid-commit write error",
                p.display()
            );
        }
    }

    #[test]
    fn r6_02_dkms_conf_preserves_indented_lines_and_handles_duplicate_package_version() {
        let dkms = concat!(
            "PACKAGE_NAME=\"uwcc-rs\"\n",
            "PACKAGE_VERSION=\"1.0.0\" # initial\n",
            "if false; then\n",
            "  PACKAGE_VERSION=\"0.0.1\"\n",
            "fi\n",
            "function helper {\n",
            "PACKAGE_VERSION=\"0.0.2\"\n",
            "}\n",
            "PACKAGE_VERSION=\"1.2.0\" # effective\n",
        );
        // Shell/DKMS semantics: function body ignored; indented top-level assignments are updated
        // in place with leading whitespace preserved; last top-level assignment wins.
        assert_eq!(
            parse_manifest_version(ManifestKind::DkmsConf, dkms).unwrap(),
            "1.2.0"
        );

        let rewritten = rewrite_manifest_version(ManifestKind::DkmsConf, dkms, "1.3.0").unwrap();
        assert_eq!(
            parse_manifest_version(ManifestKind::DkmsConf, &rewritten).unwrap(),
            "1.3.0"
        );
        assert!(
            rewritten.contains("PACKAGE_VERSION=\"1.3.0\" # initial\n"),
            "first top-level PACKAGE_VERSION must be updated:\n{rewritten}"
        );
        assert!(
            rewritten.contains("PACKAGE_VERSION=\"1.3.0\" # effective\n"),
            "last top-level PACKAGE_VERSION must be updated:\n{rewritten}"
        );
        assert!(
            rewritten.contains("  PACKAGE_VERSION=\"1.3.0\"\n"),
            "indented assignment must be updated while preserving its leading whitespace:\n{rewritten}"
        );
        assert!(
            rewritten.contains("function helper {\nPACKAGE_VERSION=\"0.0.2\"\n}\n"),
            "function body must remain untouched:\n{rewritten}"
        );
    }

    #[test]
    fn r10_01_parse_cargo_lock_packages_fails_closed_on_malformed_toml() {
        let broken_toml = "[[package]]\nname = \"unterminated\nversion = \"1.0.0\"\n";
        assert!(
            parse_cargo_lock_packages(broken_toml).is_err(),
            "malformed TOML must fail closed"
        );
        assert!(
            generate_sbom_json_with_contours(broken_toml, None, &[], None, "1.2.0").is_err(),
            "SBOM generation must fail closed on malformed root Cargo.lock"
        );
        let valid_lock = "[[package]]\nname = \"ok\"\nversion = \"1.0.0\"\n";
        assert!(
            generate_sbom_json_with_contours(valid_lock, Some(broken_toml), &[], None, "1.2.0")
                .is_err(),
            "SBOM generation must fail closed on malformed tools/Cargo.lock"
        );
        let missing_version = "[[package]]\nname = \"no-ver\"\n";
        assert!(
            parse_cargo_lock_packages(missing_version).is_err(),
            "package entry without version must fail closed"
        );
        let wrong_type = "package = \"not-an-array\"\n";
        assert!(
            parse_cargo_lock_packages(wrong_type).is_err(),
            "non-array `package` key must fail closed"
        );
    }

    #[test]
    fn r6_01_commit_rolls_back_failed_entry_after_rename_and_surfaces_rollback_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let p1 = tmp.path().join("first.txt");
        let p2 = tmp.path().join("second.txt");
        fs::write(&p1, "orig1").unwrap();
        fs::write(&p2, "orig2").unwrap();

        let planned = vec![
            PlannedManifestWrite {
                path: p1.clone(),
                original: "orig1".to_string(),
                rewritten: "new1".to_string(),
                version_changed: true,
            },
            PlannedManifestWrite {
                path: p2.clone(),
                original: "orig2".to_string(),
                rewritten: "new2".to_string(),
                version_changed: true,
            },
        ];

        // Simulate post-rename `sync_parent_dir` failure on the second entry:
        // the file is already replaced on disk before `write_fn` returns `Err`.
        let err = commit_planned_writes_with(&planned, |p, bytes| {
            xtask::atomic_write_bytes(p, bytes, None)?;
            if p == p2 {
                return Err(io::Error::other(
                    "simulated post-rename sync_parent_dir failure",
                ));
            }
            Ok(())
        })
        .expect_err("post-rename sync failure must error");
        assert!(err
            .to_string()
            .contains("simulated post-rename sync_parent_dir failure"));
        assert_eq!(fs::read_to_string(&p1).unwrap(), "orig1");
        assert_eq!(
            fs::read_to_string(&p2).unwrap(),
            "orig2",
            "failed entry itself must be rolled back after post-rename failure"
        );

        // Verify rollback errors are surfaced in the returned Err instead of dropped.
        let err_with_rb = commit_planned_writes_with_rollback(
            &planned,
            |p, bytes| {
                xtask::atomic_write_bytes(p, bytes, None)?;
                if p == p2 {
                    return Err(io::Error::other("primary sync failure"));
                }
                Ok(())
            },
            |p, _bytes| Err(io::Error::other(format!("rb boom on {}", p.display()))),
        )
        .expect_err("rollback failure must be included in error");
        let msg = err_with_rb.to_string();
        assert!(msg.contains("primary sync failure"), "got: {msg}");
        assert!(msg.contains("rollback failed for:"), "got: {msg}");
        assert!(msg.contains("rb boom on"), "got: {msg}");
    }

    #[test]
    fn r6_02_bash_manifests_ignore_multiline_quotes_heredocs_and_multiline_func_openings() {
        let pkgbuild = concat!(
            "pkgname=ucc\n",
            "pkgdesc=\"multi line\n",
            "pkgver=9.9.1\n",
            "_distver=9.9.1-fake\n",
            "desc end\"\n",
            "other='single line\n",
            "pkgver=9.9.2\n",
            "end'\n",
            "cat <<'EOF' >/dev/null\n",
            "pkgver=9.9.3\n",
            "EOF\n",
            "cat <<-INDENT_EOF >/dev/null\n",
            "\tpkgver=9.9.4\n",
            "\tINDENT_EOF\n",
            "pkgver=1.2.0\n",
            "pkgrel=3\n",
            "build()\n",
            "{\n",
            "pkgver=9.9.5\n",
            "}\n",
        );
        assert_eq!(
            parse_manifest_version(ManifestKind::Pkgbuild, pkgbuild).unwrap(),
            "1.2.0"
        );
        let rewritten =
            rewrite_manifest_version(ManifestKind::Pkgbuild, pkgbuild, "1.3.0").unwrap();
        assert_eq!(
            parse_manifest_version(ManifestKind::Pkgbuild, &rewritten).unwrap(),
            "1.3.0"
        );
        assert!(rewritten.contains("pkgver=9.9.1\n"));
        assert!(rewritten.contains("pkgver=9.9.2\n"));
        assert!(rewritten.contains("pkgver=9.9.3\n"));
        assert!(rewritten.contains("\tpkgver=9.9.4\n"));
        assert!(rewritten.contains("build()\n{\npkgver=9.9.5\n}\n"));
        assert!(rewritten.contains("pkgver=1.3.0\n"));
        assert!(rewritten.contains("pkgrel=1\n"));

        let dkms = concat!(
            "PACKAGE_NAME=\"uwcc-rs\"\n",
            "NOTE=\"line1\n",
            "PACKAGE_VERSION=\"9.9.9\"\n",
            "line3\"\n",
            "cat <<EOF >/dev/null\n",
            "PACKAGE_VERSION=\"8.8.8\"\n",
            "EOF\n",
            "helper()\n",
            "{\n",
            "PACKAGE_VERSION=\"7.7.7\"\n",
            "}\n",
            "PACKAGE_VERSION=\"1.2.0\"\n",
        );
        assert_eq!(
            parse_manifest_version(ManifestKind::DkmsConf, dkms).unwrap(),
            "1.2.0"
        );
        let dkms_out = rewrite_manifest_version(ManifestKind::DkmsConf, dkms, "1.4.0").unwrap();
        assert!(dkms_out.contains("PACKAGE_VERSION=\"9.9.9\"\n"));
        assert!(dkms_out.contains("PACKAGE_VERSION=\"8.8.8\"\n"));
        assert!(dkms_out.contains("PACKAGE_VERSION=\"7.7.7\"\n"));
        assert!(dkms_out.contains("PACKAGE_VERSION=\"1.4.0\"\n"));
    }

    #[test]
    fn r6_03_libucc_dbus_cmake_tracks_bracket_comments_clears_pre_and_is_case_insensitive() {
        let cmake = concat!(
            "#[[\n",
            "  set( _ucc_dbus_ver \"9.9.9\" )\n",
            "  SET( _ucc_dbus_prerelease \"fake\" )\n",
            "]]\n",
            "#[=[\n",
            "  ]]\n",
            "  Set( _ucc_dbus_ver \"8.8.8\" )\n",
            "]=]\n",
            "SET( _ucc_dbus_ver \"1.2.0\" )\n",
            "Set( _ucc_dbus_prerelease \"rc.1\" )\n",
            "set( _ucc_dbus_prerelease \"\" )\n",
        );
        assert_eq!(
            parse_manifest_version(ManifestKind::LibUccDbusCMakeLists, cmake).unwrap(),
            "1.2.0",
            "bracket-commented sets must be ignored and empty prerelease must clear earlier pre"
        );
        let rewritten =
            rewrite_manifest_version(ManifestKind::LibUccDbusCMakeLists, cmake, "1.3.0-rc.2")
                .unwrap();
        assert_eq!(
            parse_manifest_version(ManifestKind::LibUccDbusCMakeLists, &rewritten).unwrap(),
            "1.3.0-rc.2"
        );
        assert!(rewritten.contains("  set( _ucc_dbus_ver \"9.9.9\" )\n"));
        assert!(rewritten.contains("  Set( _ucc_dbus_ver \"8.8.8\" )\n"));
        assert!(rewritten.contains("SET( _ucc_dbus_ver \"1.3.0\" )\n"));
    }

    #[test]
    fn r6_04_nix_version_span_skips_line_and_block_comments_between_tokens() {
        let nix = concat!(
            "{ lib, version /* block comment */ # line comment\n",
            "  ? /* another comment */ # trailing comment\n",
            "  \"1.2.0\" }: {}\n",
        );
        assert_eq!(
            parse_manifest_version(ManifestKind::PackageNix, nix).unwrap(),
            "1.2.0"
        );
        let rewritten = rewrite_manifest_version(ManifestKind::PackageNix, nix, "1.3.0").unwrap();
        assert_eq!(
            parse_manifest_version(ManifestKind::PackageNix, &rewritten).unwrap(),
            "1.3.0"
        );
    }

    #[test]
    fn r6_05_plan_version_bumps_does_not_mark_quote_normalization_as_version_changed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for (rel, _) in VERSIONED_MANIFESTS {
            let dst = root.join(rel);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::copy(repo_root().join(rel), dst).unwrap();
        }
        let current = check_versions_in_root(root).unwrap()[0].1.clone();
        // Quote `pkgver="..."` in PKGBUILD without changing the semantic version.
        let pkgbuild_path = root.join("PKGBUILD");
        let pkgbuild_orig = fs::read_to_string(&pkgbuild_path).unwrap();
        let quoted_pkgbuild = pkgbuild_orig.replacen(
            &format!("pkgver={}", format_arch_pkgver(&current)),
            &format!("pkgver=\"{}\"", format_arch_pkgver(&current)),
            1,
        );
        assert_ne!(quoted_pkgbuild, pkgbuild_orig);
        fs::write(&pkgbuild_path, &quoted_pkgbuild).unwrap();

        let planned = plan_version_bumps(root, &current).unwrap();
        let pkg_entry = planned.iter().find(|e| e.path == pkgbuild_path).unwrap();
        assert_ne!(
            pkg_entry.rewritten, pkg_entry.original,
            "quote normalization still produces a rewritten buffer"
        );
        assert!(
            !pkg_entry.version_changed,
            "quote normalization without a semantic version change must not set version_changed"
        );
        assert!(
            planned.iter().all(|e| !e.version_changed),
            "no manifest should report version_changed when semantic version is unchanged"
        );
    }

    #[test]
    fn r6_03_write_release_metadata_pair_rolls_back_both_files_and_surfaces_rollback_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let manifest_path = tmp.path().join("RELEASE_MANIFEST.json");
        let sbom_path = tmp.path().join("SBOM.json");

        // Case 1: both previously existed, sbom write mutates on disk then fails (post-rename sync failure).
        fs::write(&manifest_path, b"old-manifest").unwrap();
        fs::write(&sbom_path, b"old-sbom").unwrap();
        let mut attempts = 0usize;
        let err = write_release_metadata_pair_with(
            &manifest_path,
            b"new-manifest",
            &sbom_path,
            b"new-sbom",
            None,
            |path, bytes, mode| {
                attempts += 1;
                xtask::atomic_write_bytes(path, bytes, mode)?;
                if attempts == 2 && path == sbom_path {
                    return Err(io::Error::other(
                        "injected post-rename sync_parent_dir failure",
                    ));
                }
                Ok(())
            },
        )
        .unwrap_err();
        assert!(err
            .to_string()
            .contains("injected post-rename sync_parent_dir failure"));
        assert_eq!(fs::read(&manifest_path).unwrap(), b"old-manifest");
        assert_eq!(fs::read(&sbom_path).unwrap(), b"old-sbom");

        // Case 2: neither previously existed, sbom write creates file then fails -> both removed.
        fs::remove_file(&manifest_path).unwrap();
        fs::remove_file(&sbom_path).unwrap();
        let mut attempts2 = 0usize;
        let err2 = write_release_metadata_pair_with(
            &manifest_path,
            b"fresh-manifest",
            &sbom_path,
            b"fresh-sbom",
            None,
            |path, bytes, mode| {
                attempts2 += 1;
                xtask::atomic_write_bytes(path, bytes, mode)?;
                if attempts2 == 2 && path == sbom_path {
                    return Err(io::Error::other("injected sync failure on fresh write"));
                }
                Ok(())
            },
        )
        .unwrap_err();
        assert!(err2
            .to_string()
            .contains("injected sync failure on fresh write"));
        assert!(!manifest_path.exists());
        assert!(!sbom_path.exists());

        // Case 3: both files mutated before sbom failure and rollback itself fails -> collects both rollback errors.
        fs::write(&manifest_path, b"prev-m").unwrap();
        fs::write(&sbom_path, b"prev-s").unwrap();
        let mut attempts3 = 0usize;
        let err3 = write_release_metadata_pair_with(
            &manifest_path,
            b"new-m",
            &sbom_path,
            b"new-s",
            None,
            |path, bytes, mode| {
                attempts3 += 1;
                if attempts3 == 1 {
                    return xtask::atomic_write_bytes(path, bytes, mode);
                }
                if attempts3 == 2 {
                    xtask::atomic_write_bytes(path, bytes, mode)?;
                    return Err(io::Error::other("primary sbom write failed"));
                }
                Err(io::Error::other(format!(
                    "rollback write failed for {}",
                    path.display()
                )))
            },
        )
        .unwrap_err();
        let msg3 = err3.to_string();
        assert!(
            msg3.contains("primary sbom write failed"),
            "unexpected: {msg3}"
        );
        assert!(msg3.contains("rollback errors:"), "unexpected: {msg3}");
        assert!(msg3.contains("SBOM.json"), "unexpected: {msg3}");
        assert!(msg3.contains("RELEASE_MANIFEST.json"), "unexpected: {msg3}");

        // Case 4: post-rename failure on first write (manifest existed) -> manifest rolled back.
        fs::write(&manifest_path, b"prev-m-first").unwrap();
        fs::write(&sbom_path, b"prev-s-first").unwrap();
        let mut attempts4 = 0usize;
        let err4 = write_release_metadata_pair_with(
            &manifest_path,
            b"new-m-first",
            &sbom_path,
            b"new-s-first",
            None,
            |path, bytes, mode| {
                attempts4 += 1;
                xtask::atomic_write_bytes(path, bytes, mode)?;
                if attempts4 == 1 && path == manifest_path {
                    return Err(io::Error::other(
                        "injected post-rename manifest sync_parent_dir failure",
                    ));
                }
                Ok(())
            },
        )
        .unwrap_err();
        assert!(err4
            .to_string()
            .contains("injected post-rename manifest sync_parent_dir failure"));
        assert_eq!(fs::read(&manifest_path).unwrap(), b"prev-m-first");
        assert_eq!(fs::read(&sbom_path).unwrap(), b"prev-s-first");

        // Case 5: post-rename failure on first write (manifest did not exist) -> manifest removed.
        fs::remove_file(&manifest_path).unwrap();
        fs::remove_file(&sbom_path).unwrap();
        let mut attempts5 = 0usize;
        let err5 = write_release_metadata_pair_with(
            &manifest_path,
            b"fresh-m-first",
            &sbom_path,
            b"fresh-s-first",
            None,
            |path, bytes, mode| {
                attempts5 += 1;
                xtask::atomic_write_bytes(path, bytes, mode)?;
                if attempts5 == 1 && path == manifest_path {
                    return Err(io::Error::other("injected fresh manifest sync failure"));
                }
                Ok(())
            },
        )
        .unwrap_err();
        assert!(err5
            .to_string()
            .contains("injected fresh manifest sync failure"));
        assert!(!manifest_path.exists());
        assert!(!sbom_path.exists());

        // Case 6: post-rename failure on first write AND rollback restore fails -> surfaces both.
        fs::write(&manifest_path, b"prev-m-rb").unwrap();
        let mut attempts6 = 0usize;
        let err6 = write_release_metadata_pair_with(
            &manifest_path,
            b"new-m-rb",
            &sbom_path,
            b"new-s-rb",
            None,
            |path, bytes, mode| {
                attempts6 += 1;
                if attempts6 == 1 {
                    xtask::atomic_write_bytes(path, bytes, mode)?;
                    return Err(io::Error::other("primary manifest post-rename failure"));
                }
                Err(io::Error::other(format!(
                    "manifest rollback restore failed for {}",
                    path.display()
                )))
            },
        )
        .unwrap_err();
        let msg6 = err6.to_string();
        assert!(
            msg6.contains("primary manifest post-rename failure"),
            "unexpected: {msg6}"
        );
        assert!(msg6.contains("rollback errors:"), "unexpected: {msg6}");
        assert!(msg6.contains("RELEASE_MANIFEST.json"), "unexpected: {msg6}");

        // Case 7 (R6-02): pre-rename failure on sbom_path leaves untouched SBOM.json unrewritten
        // during rollback and only rolls back RELEASE_MANIFEST.json.
        fs::write(&manifest_path, b"prev-m-pre").unwrap();
        fs::write(&sbom_path, b"prev-s-pre").unwrap();
        let mut attempts7 = 0usize;
        let mut rollback_paths: Vec<PathBuf> = Vec::new();
        let err7 = write_release_metadata_pair_with(
            &manifest_path,
            b"new-m-pre",
            &sbom_path,
            b"new-s-pre",
            None,
            |path, bytes, mode| {
                attempts7 += 1;
                if attempts7 == 1 {
                    return xtask::atomic_write_bytes(path, bytes, mode);
                }
                if attempts7 == 2 {
                    return Err(io::Error::other("pre-rename sbom failure"));
                }
                rollback_paths.push(path.to_path_buf());
                xtask::atomic_write_bytes(path, bytes, mode)
            },
        )
        .unwrap_err();
        assert!(err7.to_string().contains("pre-rename sbom failure"));
        assert_eq!(
            rollback_paths,
            vec![manifest_path.clone()],
            "untouched SBOM.json must not be rewritten during rollback"
        );
        assert_eq!(fs::read(&manifest_path).unwrap(), b"prev-m-pre");
        assert_eq!(fs::read(&sbom_path).unwrap(), b"prev-s-pre");
    }

    #[test]
    fn r6_05_cmake_scanner_ignores_set_inside_multiline_bracket_argument() {
        let cmake = concat!(
            "set(DOC [[\n",
            "  set(_ucc_dbus_ver \"9.9.9\")\n",
            "  set(_ucc_dbus_prerelease \"fake\")\n",
            "]])\n",
            "set(DOC2 [=[\n",
            "  set(_ucc_dbus_ver \"8.8.8\")\n",
            "  ]] still inside bracket arg\n",
            "  set(_ucc_dbus_ver \"7.7.7\")\n",
            "]=])\n",
            "set(_ucc_dbus_ver \"1.2.3\")\n",
            "set(_ucc_dbus_prerelease \"\")\n",
        );
        assert_eq!(
            parse_manifest_version(ManifestKind::LibUccDbusCMakeLists, cmake).unwrap(),
            "1.2.3"
        );
        let rewritten =
            rewrite_manifest_version(ManifestKind::LibUccDbusCMakeLists, cmake, "2.0.0-rc.1")
                .unwrap();
        assert_eq!(
            parse_manifest_version(ManifestKind::LibUccDbusCMakeLists, &rewritten).unwrap(),
            "2.0.0-rc.1"
        );
        assert!(rewritten.contains("set(_ucc_dbus_ver \"9.9.9\")"));
        assert!(rewritten.contains("set(_ucc_dbus_ver \"8.8.8\")"));
        assert!(rewritten.contains("set(_ucc_dbus_ver \"7.7.7\")"));
        assert!(rewritten.contains("set( _ucc_dbus_ver \"2.0.0\" )"));
        assert!(rewritten.contains("set( _ucc_dbus_prerelease \"rc.1\" )"));
    }

    #[test]
    fn r10_03_cargo_toml_manifest_delegates_to_workspace_package_version_helpers() {
        let cargo = concat!(
            "[workspace]\n",
            "members = [\"crates/xtask\"]\n",
            "[workspace.package]\n",
            "version = \"1.2.3\" # release version\n",
        );
        assert_eq!(
            parse_manifest_version(ManifestKind::CargoToml, cargo).unwrap(),
            "1.2.3"
        );
        let rewritten =
            rewrite_manifest_version(ManifestKind::CargoToml, cargo, "1.4.0-rc.1").unwrap();
        assert_eq!(
            parse_manifest_version(ManifestKind::CargoToml, &rewritten).unwrap(),
            "1.4.0-rc.1"
        );
        assert!(rewritten.contains("# release version"));
    }

    #[test]
    fn r10_07_versioned_manifests_iter_eq_arch_check_ssot() {
        assert!(VERSIONED_MANIFESTS.iter().map(|(p, _)| *p).eq(
            xtask::arch_check::VERSIONED_MANIFEST_REL_PATHS
                .iter()
                .copied()
        ));
    }

    #[test]
    fn f2_r6_02_cmake_scanner_handles_multiline_dq_and_chained_inline_multiline_bracket_comments() {
        let cmake = concat!(
            "set(DOC \"line 1\n",
            "  set(_ucc_dbus_ver \\\"9.9.9\\\")\n",
            "  set(_ucc_dbus_prerelease \\\"fake\\\")\n",
            "  #[[ not a bracket comment inside dq\n",
            "\")\n",
            "set(FOO \"bar\") #[[ inline ]] #[[ multiline\n",
            "  set(_ucc_dbus_ver \"8.8.8\")\n",
            "  set(_ucc_dbus_prerelease \"fake2\")\n",
            "]]\n",
            "set(_ucc_dbus_ver \"1.2.3\") #[[ inline ]] #[[ trailing multiline\n",
            "  set(_ucc_dbus_ver \"7.7.7\")\n",
            "]]\n",
            "set(_ucc_dbus_prerelease \"\")\n",
        );
        assert_eq!(
            parse_manifest_version(ManifestKind::LibUccDbusCMakeLists, cmake).unwrap(),
            "1.2.3"
        );
        let rewritten =
            rewrite_manifest_version(ManifestKind::LibUccDbusCMakeLists, cmake, "2.1.0-rc.1")
                .unwrap();
        assert_eq!(
            parse_manifest_version(ManifestKind::LibUccDbusCMakeLists, &rewritten).unwrap(),
            "2.1.0-rc.1"
        );
        assert!(rewritten.contains("  set(_ucc_dbus_ver \\\"9.9.9\\\")\n"));
        assert!(rewritten.contains("  set(_ucc_dbus_ver \"8.8.8\")\n"));
        assert!(rewritten.contains("  set(_ucc_dbus_ver \"7.7.7\")\n"));
        assert!(rewritten
            .contains("set( _ucc_dbus_ver \"2.1.0\" ) #[[ inline ]] #[[ trailing multiline\n"));
        assert!(rewritten.contains("set( _ucc_dbus_prerelease \"rc.1\" )\n"));
    }

    #[test]
    fn r10_02_bash_manifests_support_leading_spaces_semicolons_and_multiline_quote_tails() {
        let pkgbuild = concat!(
            "pkgname=ucc; pkgver=1.2.0; pkgrel=4 # inline\n",
            "msg='line1\n",
            "line2'; _distver=1.2.0\n",
            "echo 'a\n",
            "b' pkgver=9.9.9\n",
        );
        assert_eq!(
            parse_manifest_version(ManifestKind::Pkgbuild, pkgbuild).unwrap(),
            "1.2.0"
        );
        let rewritten =
            rewrite_manifest_version(ManifestKind::Pkgbuild, pkgbuild, "1.3.0-rc.1").unwrap();
        assert_eq!(
            parse_manifest_version(ManifestKind::Pkgbuild, &rewritten).unwrap(),
            "1.3.0-rc.1"
        );
        assert!(rewritten.contains("pkgname=ucc; pkgver=1.3.0rc1; pkgrel=1 # inline\n"));
        assert!(rewritten.contains("line2'; _distver=1.3.0-rc.1\n"));
        assert!(rewritten.contains("b' pkgver=9.9.9\n"));

        let dkms = "  PACKAGE_NAME=\"uwcc-rs\"; PACKAGE_VERSION=\"1.2.0\" # keep\n";
        assert_eq!(
            parse_manifest_version(ManifestKind::DkmsConf, dkms).unwrap(),
            "1.2.0"
        );
        let dkms_out = rewrite_manifest_version(ManifestKind::DkmsConf, dkms, "1.4.0").unwrap();
        assert_eq!(
            dkms_out,
            "  PACKAGE_NAME=\"uwcc-rs\"; PACKAGE_VERSION=\"1.4.0\" # keep\n"
        );

        let kernel_pk = concat!(
            "  pkgver=1.2.0; pkgrel=2\n",
            "note='a\n",
            "b'; _dkms_ver=1.2.0\n",
        );
        assert_eq!(
            parse_manifest_version(ManifestKind::KernelPkgbuild, kernel_pk).unwrap(),
            "1.2.0"
        );
        let kernel_out =
            rewrite_manifest_version(ManifestKind::KernelPkgbuild, kernel_pk, "1.5.0-beta.1")
                .unwrap();
        assert_eq!(
            parse_manifest_version(ManifestKind::KernelPkgbuild, &kernel_out).unwrap(),
            "1.5.0-beta.1"
        );
        assert!(kernel_out.contains("  pkgver=1.5.0beta1; pkgrel=1\n"));
        assert!(kernel_out.contains("b'; _dkms_ver=1.5.0-beta.1\n"));
    }

    #[test]
    fn r6_01_r10_05_cmake_multiline_set_and_trailing_bracket_comment_prerelease_insert() {
        // Multiline set(...) + trailing multiline bracket comment when inserting _ucc_dbus_prerelease.
        let libucc = concat!(
            "set(\n",
            "  _ucc_dbus_ver\n",
            "  \"1.2.1\"\n",
            ") #[[ trailing\n",
            "  multiline comment\n",
            "]]\n",
        );
        assert_eq!(
            parse_manifest_version(ManifestKind::LibUccDbusCMakeLists, libucc).unwrap(),
            "1.2.1"
        );
        let libucc_out =
            rewrite_manifest_version(ManifestKind::LibUccDbusCMakeLists, libucc, "1.3.0-rc.1")
                .unwrap();
        assert_eq!(
            parse_manifest_version(ManifestKind::LibUccDbusCMakeLists, &libucc_out).unwrap(),
            "1.3.0-rc.1"
        );
        assert!(
            libucc_out.contains("]]\n  set( _ucc_dbus_prerelease \"rc.1\" )\n"),
            "prerelease must be inserted after trailing bracket comment, got:\n{libucc_out}"
        );

        // Root CMakeLists.txt: trailing multiline bracket comment after project(...) closing `)`.
        let root_cmake = concat!(
            "cmake_minimum_required(VERSION 3.24)\n",
            "project(ucc VERSION 1.2.1) #[[ trailing\n",
            "  project comment\n",
            "]]\n",
        );
        let root_out =
            rewrite_manifest_version(ManifestKind::CMakeLists, root_cmake, "1.3.0-rc.1").unwrap();
        assert_eq!(
            parse_manifest_version(ManifestKind::CMakeLists, &root_out).unwrap(),
            "1.3.0-rc.1"
        );
        assert!(
            root_out.contains("]]\nset( UCC_PRERELEASE \"rc.1\" )\n"),
            "UCC_PRERELEASE must be inserted after trailing bracket comment, got:\n{root_out}"
        );
    }

    #[test]
    fn r6_03_nix_version_rejects_backslash_escaped_newline() {
        let nix_lf = "{ lib, version ? \"1.2.0\\\n1.2.1\" }: {}\n";
        let err_lf = find_nix_version_value_span(nix_lf)
            .expect_err("backslash-LF inside package.nix version string must error");
        assert_eq!(err_lf, "Unterminated version string in package.nix");

        let nix_crlf = "{ lib, version ? \"1.2.0\\\r\n1.2.1\" }: {}\n";
        let err_crlf = find_nix_version_value_span(nix_crlf)
            .expect_err("backslash-CRLF inside package.nix version string must error");
        assert_eq!(err_crlf, "Unterminated version string in package.nix");
    }
    #[test]
    fn r7_r6_01_pkgbuild_distver_insert_skips_multiline_string_on_pkgver_line() {
        let pk = concat!(
            "pkgver=0.3.0; pkgdesc=\"multi\n",
            "line description\"\n",
            "pkgrel=1\n",
        );
        let out = rewrite_manifest_version(ManifestKind::Pkgbuild, pk, "1.0.0-rc.1")
            .expect("inserting _distver= after multiline string on pkgver line must succeed");
        assert_eq!(
            out,
            concat!(
                "pkgver=1.0.0rc1; pkgdesc=\"multi\n",
                "line description\"\n",
                "_distver=1.0.0-rc.1\n",
                "pkgrel=1\n",
            )
        );
        assert_eq!(
            parse_manifest_version(ManifestKind::Pkgbuild, &out).unwrap(),
            "1.0.0-rc.1"
        );
    }

    #[test]
    fn r8_r6_02_r10_01_pkgbuild_distver_insert_skips_multiline_array_on_pkgver_line() {
        let pk = concat!(
            "pkgver=0.3.0; source=(\n",
            "  \"https://example.com/a.tar.gz\"\n",
            ")\n",
            "pkgrel=1\n",
        );
        let out = rewrite_manifest_version(ManifestKind::Pkgbuild, pk, "1.0.0-rc.1")
            .expect("inserting _distver= after multiline array on pkgver line must succeed");
        assert_eq!(
            out,
            concat!(
                "pkgver=1.0.0rc1; source=(\n",
                "  \"https://example.com/a.tar.gz\"\n",
                ")\n",
                "_distver=1.0.0-rc.1\n",
                "pkgrel=1\n",
            )
        );
        assert_eq!(
            parse_manifest_version(ManifestKind::Pkgbuild, &out).unwrap(),
            "1.0.0-rc.1"
        );
    }

    #[test]
    fn r8_r6_01_bash_line_continuation_and_comment_backslash_handling() {
        // 1. Continuation line after `echo \` must not be parsed/rewritten as top-level `pkgver=`.
        let cont = "pkgver=1.2.0\necho \\\npkgver=9.9.9\n";
        assert_eq!(
            parse_manifest_version(ManifestKind::Pkgbuild, cont).unwrap(),
            "1.2.0"
        );
        let cont_out = rewrite_manifest_version(ManifestKind::Pkgbuild, cont, "1.3.0").unwrap();
        assert_eq!(cont_out, "pkgver=1.3.0\necho \\\npkgver=9.9.9\n");

        // 2. Trailing unescaped backslash at EOF must fail closed when inserting `_distver=`.
        let trailing_bs = "pkgver=0.3.0; echo \\\n";
        let err = rewrite_manifest_version(ManifestKind::Pkgbuild, trailing_bs, "1.0.0-rc.1")
            .expect_err("trailing backslash continuation at EOF must fail closed");
        assert!(
            err.contains("trailing line continuation"),
            "unexpected error: {err}"
        );

        // 3. Backslash inside `# note \` comment is NOT a line continuation.
        let comment_bs = "pkgver=1.0.0 # note \\\n";
        let comment_out =
            rewrite_manifest_version(ManifestKind::Pkgbuild, comment_bs, "1.1.0-rc.1")
                .expect("backslash inside comment must not block _distver= insertion");
        assert_eq!(
            comment_out,
            "pkgver=1.1.0rc1 # note \\\n_distver=1.1.0-rc.1\n"
        );
        assert_eq!(
            parse_manifest_version(ManifestKind::Pkgbuild, &comment_out).unwrap(),
            "1.1.0-rc.1"
        );
    }

    #[test]
    fn r9_r4_01_pkgbuild_distver_insert_skips_multiline_param_exp_and_arith() {
        // 1. Multiline `${VAR:-\ndefault}` on pkgver line must not be split by `_distver=`.
        let pk_param = concat!("pkgver=0.3.0; x=${VAR:-\n", "default}\n", "pkgrel=1\n",);
        let out_param = rewrite_manifest_version(ManifestKind::Pkgbuild, pk_param, "1.0.0-rc.1")
            .expect("inserting _distver= after multiline ${VAR:-...} must succeed");
        assert_eq!(
            out_param,
            concat!(
                "pkgver=1.0.0rc1; x=${VAR:-\n",
                "default}\n",
                "_distver=1.0.0-rc.1\n",
                "pkgrel=1\n",
            )
        );
        assert_eq!(
            parse_manifest_version(ManifestKind::Pkgbuild, &out_param).unwrap(),
            "1.0.0-rc.1"
        );

        // 2. Column-0 `}` closing `${VAR:-\n}` inside a function must not exit `in_func`.
        let pk_func = concat!(
            "pkgver=1.2.0\n",
            "build() {\n",
            "  x=${VAR:-\n",
            "}\n",
            "  pkgver=9.9.9\n",
            "}\n",
        );
        assert_eq!(
            parse_manifest_version(ManifestKind::Pkgbuild, pk_func).unwrap(),
            "1.2.0"
        );

        // 3. Multiline `$(( ... ))` must not produce false top-level matches or bad insert idx.
        let pk_arith = concat!("pkgver=0.3.0; n=$(( 1 +\n", "2 ))\n", "pkgrel=1\n",);
        let out_arith = rewrite_manifest_version(ManifestKind::Pkgbuild, pk_arith, "1.0.0-rc.1")
            .expect("inserting _distver= after multiline $((...)) must succeed");
        assert_eq!(
            out_arith,
            concat!(
                "pkgver=1.0.0rc1; n=$(( 1 +\n",
                "2 ))\n",
                "_distver=1.0.0-rc.1\n",
                "pkgrel=1\n",
            )
        );
    }

    #[test]
    fn r9_r6_01_r6_02_multiline_quote_continuation_and_second_segment() {
        // 1. R6-01: Closing a multiline quote with trailing `\` continues onto the next line.
        let pk_quote_cont = concat!(
            "pkgver=0.3.0; echo \"a\n",
            "b\" \\\n",
            "\"c\"\n",
            "pkgrel=1\n",
        );
        let out_qc = rewrite_manifest_version(ManifestKind::Pkgbuild, pk_quote_cont, "1.0.0-rc.1")
            .expect("_distver= must be inserted after multiline quote + backslash continuation");
        assert_eq!(
            out_qc,
            concat!(
                "pkgver=1.0.0rc1; echo \"a\n",
                "b\" \\\n",
                "\"c\"\n",
                "_distver=1.0.0-rc.1\n",
                "pkgrel=1\n",
            )
        );

        let pk_quote_cont_arg =
            concat!("pkgver=1.2.0\n", "echo \"a\n", "b\" \\\n", "pkgver=9.9.9\n",);
        assert_eq!(
            parse_manifest_version(ManifestKind::Pkgbuild, pk_quote_cont_arg).unwrap(),
            "1.2.0"
        );

        // 2. R6-02(a): Unclosed quote ending with `\` must NOT suppress `; pkgver=1.2.0` after close.
        let pk_unclosed_bs = concat!("msg='hello \\\n", "world'; pkgver=1.2.0\n",);
        assert_eq!(
            parse_manifest_version(ManifestKind::Pkgbuild, pk_unclosed_bs).unwrap(),
            "1.2.0"
        );
        let out_ub = rewrite_manifest_version(ManifestKind::Pkgbuild, pk_unclosed_bs, "1.3.0")
            .expect("pkgver= after multiline single quote ending in backslash must be rewritten");
        assert_eq!(out_ub, "msg='hello \\\nworld'; pkgver=1.3.0\n");

        // 3. R6-02(b): On a continuation line, only seg_idx == 0 is skipped; `; pkgver=2.0.0` is parsed.
        let pk_cont_second_seg = concat!("echo \\\n", "  hello; pkgver=2.0.0\n",);
        assert_eq!(
            parse_manifest_version(ManifestKind::Pkgbuild, pk_cont_second_seg).unwrap(),
            "2.0.0"
        );
        let out_cs = rewrite_manifest_version(ManifestKind::Pkgbuild, pk_cont_second_seg, "2.1.0")
            .expect("second statement on continuation line must be rewritten");
        assert_eq!(out_cs, "echo \\\n  hello; pkgver=2.1.0\n");
    }

    #[test]
    fn r10_r4_01_r6_02_assignment_continuations_and_operator_insert_safety() {
        // 1. R4-01 / R6-01: `true && \`, `pkgname=ucc; \`, `export \`, `declare -a \`
        //    must NOT skip `seg_idx == 0` on the following line.
        let pk_and = "true && \\\npkgver=9.9.9\n";
        assert_eq!(
            parse_manifest_version(ManifestKind::Pkgbuild, pk_and).unwrap(),
            "9.9.9"
        );
        let out_and = rewrite_manifest_version(ManifestKind::Pkgbuild, pk_and, "1.2.3")
            .expect("pkgver= after `true && \\` must be rewritten");
        assert_eq!(out_and, "true && \\\npkgver=1.2.3\n");

        let pk_semi = "pkgname=ucc; \\\npkgver=1.2.3\n";
        assert_eq!(
            parse_manifest_version(ManifestKind::Pkgbuild, pk_semi).unwrap(),
            "1.2.3"
        );
        let out_semi = rewrite_manifest_version(ManifestKind::Pkgbuild, pk_semi, "1.2.4")
            .expect("pkgver= after `pkgname=ucc; \\` must be rewritten");
        assert_eq!(out_semi, "pkgname=ucc; \\\npkgver=1.2.4\n");

        let pk_export = "export \\\npkgver=1.2.3\n";
        assert_eq!(
            parse_manifest_version(ManifestKind::Pkgbuild, pk_export).unwrap(),
            "1.2.3"
        );

        // 2. R6-02: Implicit operator continuations (`&&`, `||`, `|`, `|&`) must delay
        //    `_distver=` / `_dkms_ver=` insertion until the first safe top-level line.
        let pk_and_op = concat!(
            "pkgver=1.0.0; false &&\n",
            "echo \"should not run\"\n",
            "pkgrel=1\n",
        );
        let out_and_op = rewrite_manifest_version(ManifestKind::Pkgbuild, pk_and_op, "1.0.0-rc.1")
            .expect("_distver= must be inserted after `false &&\necho ...`");
        assert_eq!(
            out_and_op,
            concat!(
                "pkgver=1.0.0rc1; false &&\n",
                "echo \"should not run\"\n",
                "_distver=1.0.0-rc.1\n",
                "pkgrel=1\n",
            )
        );

        let pk_pipe_op = concat!("pkgver=1.0.0; echo hi |\n", "cat\n");
        let out_pipe_op =
            rewrite_manifest_version(ManifestKind::Pkgbuild, pk_pipe_op, "1.0.0-rc.1")
                .expect("_distver= must be inserted after `echo hi |\ncat`");
        assert_eq!(
            out_pipe_op,
            concat!(
                "pkgver=1.0.0rc1; echo hi |\n",
                "cat\n",
                "_distver=1.0.0-rc.1\n",
            )
        );

        let pk_and_comment = concat!(
            "pkgver=1.0.0; false &&\n",
            "# comment between operator and rhs\n",
            "echo \"should not run\"\n",
            "pkgrel=1\n",
        );
        let out_and_comment =
            rewrite_manifest_version(ManifestKind::Pkgbuild, pk_and_comment, "1.0.0-rc.1")
                .expect("_distver= must skip comment-only lines after `&&`");
        assert_eq!(
            out_and_comment,
            concat!(
                "pkgver=1.0.0rc1; false &&\n",
                "# comment between operator and rhs\n",
                "echo \"should not run\"\n",
                "_distver=1.0.0-rc.1\n",
                "pkgrel=1\n",
            )
        );

        // Trailing continuation operator at EOF must fail closed in `find_safe_bash_insert_idx`.
        let eof_lines = vec!["pkgver=1.0.0; false &&".to_string()];
        assert!(find_safe_bash_insert_idx(&eof_lines, 0).is_err());
        let eof_pipe = vec!["pkgver=1.0.0; echo hi |".to_string()];
        assert!(find_safe_bash_insert_idx(&eof_pipe, 0).is_err());
    }

    #[test]
    fn r17_r10_01_reject_unsupported_shell_version_mutations() {
        let cases: &[(ManifestKind, &str, &str)] = &[
            // PKGBUILD: pkgver, _distver, pkgrel with `+=` and `[0]=`
            (
                ManifestKind::Pkgbuild,
                "PKGBUILD pkgver+=",
                "pkgver=1.2.0\npkgver+=.1\npkgrel=1\n",
            ),
            (
                ManifestKind::Pkgbuild,
                "PKGBUILD pkgver[0]=",
                "pkgver=1.2.0\npkgver[0]=1.2.1\npkgrel=1\n",
            ),
            (
                ManifestKind::Pkgbuild,
                "PKGBUILD _distver+=",
                "pkgver=1.2.0\n_distver=1.2.0\n_distver+=.1\npkgrel=1\n",
            ),
            (
                ManifestKind::Pkgbuild,
                "PKGBUILD _distver[0]=",
                "pkgver=1.2.0\n_distver[0]=1.2.0\npkgrel=1\n",
            ),
            (
                ManifestKind::Pkgbuild,
                "PKGBUILD pkgrel+=",
                "pkgver=1.2.0\npkgrel=1\npkgrel+=1\n",
            ),
            (
                ManifestKind::Pkgbuild,
                "PKGBUILD pkgrel[0]=",
                "pkgver=1.2.0\npkgrel[0]=1\n",
            ),
            // dkms.conf: PACKAGE_VERSION with `+=` and `[0]=`
            (
                ManifestKind::DkmsConf,
                "dkms.conf PACKAGE_VERSION+=",
                "PACKAGE_VERSION=\"1.2.0\"\nPACKAGE_VERSION+=\".1\"\n",
            ),
            (
                ManifestKind::DkmsConf,
                "dkms.conf PACKAGE_VERSION[0]=",
                "PACKAGE_VERSION=\"1.2.0\"\nPACKAGE_VERSION[0]=\"1.2.1\"\n",
            ),
            // kernel/uwcc-rs/packaging/arch/PKGBUILD: pkgver, _dkms_ver, pkgrel with `+=` and `[0]=`
            (
                ManifestKind::KernelPkgbuild,
                "kernel PKGBUILD pkgver+=",
                "pkgver=1.2.0\npkgver+=.1\npkgrel=1\n",
            ),
            (
                ManifestKind::KernelPkgbuild,
                "kernel PKGBUILD pkgver[0]=",
                "pkgver=1.2.0\npkgver[0]=1.2.1\npkgrel=1\n",
            ),
            (
                ManifestKind::KernelPkgbuild,
                "kernel PKGBUILD _dkms_ver+=",
                "pkgver=1.2.0\n_dkms_ver=1.2.0\n_dkms_ver+=.1\npkgrel=1\n",
            ),
            (
                ManifestKind::KernelPkgbuild,
                "kernel PKGBUILD _dkms_ver[0]=",
                "pkgver=1.2.0\n_dkms_ver[0]=1.2.0\npkgrel=1\n",
            ),
            (
                ManifestKind::KernelPkgbuild,
                "kernel PKGBUILD pkgrel+=",
                "pkgver=1.2.0\npkgrel=1\npkgrel+=1\n",
            ),
            (
                ManifestKind::KernelPkgbuild,
                "kernel PKGBUILD pkgrel[0]=",
                "pkgver=1.2.0\npkgrel[0]=1\n",
            ),
        ];

        for &(kind, label, content) in cases {
            let parse_err = match parse_manifest_version(kind, content) {
                Err(err) => err,
                Ok(val) => panic!("parse_manifest_version must reject {label}, got Ok({val:?})"),
            };
            assert!(
                parse_err.contains("Unsupported shell version mutation"),
                "unexpected parse error for {label}: {parse_err}"
            );

            let rewrite_err = match rewrite_manifest_version(kind, content, "1.3.0") {
                Err(err) => err,
                Ok(val) => {
                    panic!("rewrite_manifest_version must reject {label}, got Ok({val:?})")
                }
            };
            assert!(
                rewrite_err.contains("Unsupported shell version mutation"),
                "unexpected rewrite error for {label}: {rewrite_err}"
            );
        }
    }
}
