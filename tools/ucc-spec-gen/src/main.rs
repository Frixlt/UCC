// SPDX-License-Identifier: GPL-3.0-or-later
//! CLI entrypoint for `ucc-spec-gen` (`--check` / `--write`).

#![forbid(unsafe_code)]

use std::env;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use ucc_spec_gen::{check_zero_diff, write_generated_files};

#[derive(Clone, Copy)]
enum Mode {
    Check,
    Write,
}

fn default_repo_root() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn print_usage() {
    println!("Usage: ucc-spec-gen [--check | --write] [--repo-root <PATH> | --repo-root=<PATH>]");
    println!("  --check              Verify generated files match SSOT HardwareSpec (default)");
    println!("  --write              Regenerate validation_gen.rs and N133MRO62_GEN.md");
    println!("  --repo-root <PATH>   Repository root directory (supports --repo-root=<PATH>)");
    println!("  -h, --help           Show this help message");
}

fn strip_repo_root_eq(arg: &OsString) -> Option<OsString> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let bytes = arg.as_bytes();
        bytes
            .strip_prefix(b"--repo-root=")
            .map(|rest| OsString::from_vec(rest.to_vec()))
    }
    #[cfg(not(unix))]
    {
        arg.to_str()
            .and_then(|s| s.strip_prefix("--repo-root="))
            .map(OsString::from)
    }
}

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    fn starts_with_dash(path: &std::ffi::OsStr) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            path.as_bytes().starts_with(b"-")
        }
        #[cfg(not(unix))]
        {
            path.to_str().is_some_and(|s| s.starts_with('-'))
        }
    }

    let mut repo_root: Option<PathBuf> = None;
    let mut mode: Option<Mode> = None;
    let mut help = false;

    while let Some(arg) = args.next() {
        if let Some(val) = strip_repo_root_eq(&arg) {
            if repo_root.is_some() {
                eprintln!("ucc-spec-gen: duplicate `--repo-root` flag");
                return ExitCode::FAILURE;
            }
            if val.is_empty() {
                eprintln!("ucc-spec-gen: --repo-root= requires a non-empty path");
                return ExitCode::FAILURE;
            }
            repo_root = Some(PathBuf::from(val));
            continue;
        }

        match arg.to_str() {
            Some("-h" | "--help") => {
                if help {
                    eprintln!("ucc-spec-gen: duplicate `--help` flag");
                    return ExitCode::FAILURE;
                }
                help = true;
            }
            Some("--check") => {
                if mode.is_some() {
                    eprintln!("ucc-spec-gen: duplicate or conflicting mode flag `--check`");
                    return ExitCode::FAILURE;
                }
                mode = Some(Mode::Check);
            }
            Some("--write") => {
                if mode.is_some() {
                    eprintln!("ucc-spec-gen: duplicate or conflicting mode flag `--write`");
                    return ExitCode::FAILURE;
                }
                mode = Some(Mode::Write);
            }
            Some("--repo-root") => {
                if repo_root.is_some() {
                    eprintln!("ucc-spec-gen: duplicate `--repo-root` flag");
                    return ExitCode::FAILURE;
                }
                let Some(path) = args.next() else {
                    eprintln!("ucc-spec-gen: --repo-root requires a path argument");
                    return ExitCode::FAILURE;
                };
                if path.is_empty() || starts_with_dash(&path) {
                    eprintln!(
                        "ucc-spec-gen: invalid --repo-root path `{}` (use --repo-root=<PATH> for leading `-`)",
                        path.to_string_lossy()
                    );
                    return ExitCode::FAILURE;
                }
                repo_root = Some(PathBuf::from(path));
            }
            _ => {
                eprintln!(
                    "ucc-spec-gen: unknown argument `{}` (expected --check | --write | --repo-root <PATH> | --help)",
                    arg.to_string_lossy()
                );
                return ExitCode::FAILURE;
            }
        }
    }

    if help {
        if mode.is_some() || repo_root.is_some() {
            eprintln!("ucc-spec-gen: `--help` cannot be combined with other flags");
            return ExitCode::FAILURE;
        }
        print_usage();
        return ExitCode::SUCCESS;
    }

    let repo_root = repo_root.unwrap_or_else(default_repo_root);
    match mode.unwrap_or(Mode::Check) {
        Mode::Write => match write_generated_files(&repo_root) {
            Ok(()) => {
                println!("ucc-spec-gen: generated validation_gen.rs and N133MRO62_GEN.md");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("ucc-spec-gen: write failed: {err}");
                ExitCode::FAILURE
            }
        },
        Mode::Check => match check_zero_diff(&repo_root) {
            Ok(()) => {
                println!("ucc-spec-gen: zero-diff check OK");
                ExitCode::SUCCESS
            }
            Err(diffs) => {
                for diff in diffs {
                    eprintln!("ucc-spec-gen: DIFF in {}: {}", diff.path, diff.reason);
                }
                ExitCode::FAILURE
            }
        },
    }
}
