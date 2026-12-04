// SPDX-License-Identifier: GPL-3.0-or-later
//! CLI entrypoint for `ucc-spec-gen` (`--check` / `--write`).

#![forbid(unsafe_code)]

use std::env;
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

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    let mut repo_root: Option<PathBuf> = None;
    let mut mode: Option<Mode> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--check" => {
                if mode.is_some() {
                    eprintln!("ucc-spec-gen: duplicate or conflicting mode flag `--check`");
                    return ExitCode::FAILURE;
                }
                mode = Some(Mode::Check);
            }
            "--write" => {
                if mode.is_some() {
                    eprintln!("ucc-spec-gen: duplicate or conflicting mode flag `--write`");
                    return ExitCode::FAILURE;
                }
                mode = Some(Mode::Write);
            }
            "--repo-root" => {
                if repo_root.is_some() {
                    eprintln!("ucc-spec-gen: duplicate `--repo-root` flag");
                    return ExitCode::FAILURE;
                }
                let Some(path) = args.next() else {
                    eprintln!("ucc-spec-gen: --repo-root requires a path argument");
                    return ExitCode::FAILURE;
                };
                if path.is_empty() || path.starts_with('-') {
                    eprintln!("ucc-spec-gen: invalid --repo-root path `{path}`");
                    return ExitCode::FAILURE;
                }
                repo_root = Some(PathBuf::from(path));
            }
            other => {
                eprintln!(
                    "ucc-spec-gen: unknown argument `{other}` (expected --check | --write | --repo-root <PATH>)"
                );
                return ExitCode::FAILURE;
            }
        }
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
