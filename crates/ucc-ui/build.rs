// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]

use std::{env, fs, path::Path, process::Command};

fn git_stdout(repo_root: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(repo_root)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

// RATIONALE: Build script probes .git/HEAD and ref paths solely for cargo:rerun-if-changed metadata.
#[allow(clippy::disallowed_methods)]
fn emit_git_metadata() {
    println!("cargo:rerun-if-env-changed=UCC_OFFICIAL_RELEASE");
    let official = env::var("UCC_OFFICIAL_RELEASE").is_ok_and(|v| v.trim() == "1");
    println!(
        "cargo:rustc-env=UCC_BUILD_OFFICIAL={}",
        if official { "1" } else { "0" }
    );

    let manifest_dir = env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".to_string());
    let repo_root = Path::new(&manifest_dir)
        .parent()
        .and_then(Path::parent)
        .unwrap_or_else(|| Path::new(&manifest_dir));
    let git_dir = repo_root.join(".git");
    if git_dir.is_dir() {
        let head = git_dir.join("HEAD");
        if head.exists() {
            println!("cargo:rerun-if-changed={}", head.display());
            if let Ok(content) = fs::read_to_string(&head) {
                if let Some(rel_ref) = content.trim().strip_prefix("ref: ") {
                    let ref_path = git_dir.join(rel_ref);
                    if ref_path.exists() {
                        println!("cargo:rerun-if-changed={}", ref_path.display());
                    }
                }
            }
        }
    }

    let (branch, tag, hash, dirty) = if official || !git_dir.exists() {
        (String::new(), String::new(), String::new(), false)
    } else {
        let branch =
            git_stdout(repo_root, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_default();
        let tag = git_stdout(repo_root, &["describe", "--exact-match", "--tags", "HEAD"])
            .filter(|t| t.starts_with('v'))
            .unwrap_or_default();
        let hash = git_stdout(repo_root, &["rev-parse", "--short=8", "HEAD"]).unwrap_or_default();
        let dirty = git_stdout(
            repo_root,
            &["status", "--porcelain", "--untracked-files=no"],
        )
        .is_some_and(|s| !s.is_empty());
        (branch, tag, hash, dirty)
    };

    println!("cargo:rustc-env=UCC_BUILD_BRANCH={branch}");
    println!("cargo:rustc-env=UCC_BUILD_TAG={tag}");
    println!("cargo:rustc-env=UCC_BUILD_HASH={hash}");
    println!(
        "cargo:rustc-env=UCC_BUILD_DIRTY={}",
        if dirty { "1" } else { "0" }
    );
}

fn main() -> Result<(), slint_build::CompileError> {
    emit_git_metadata();
    slint_build::compile("ui/shell.slint")
}
