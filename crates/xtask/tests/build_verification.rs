// SPDX-License-Identifier: GPL-3.0-or-later
use std::fs;
use std::path::Path;

#[test]
fn test_build_01_workspace_rust_version_is_harmonized() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = manifest_dir.parent().unwrap().parent().unwrap();

    let root_cargo =
        fs::read_to_string(root.join("Cargo.toml")).expect("root Cargo.toml must exist");
    let msrv_line = root_cargo
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("rust-version = \""))
        .expect("Root Cargo.toml [workspace.package] must declare rust-version");
    let ver_str = msrv_line
        .strip_prefix("rust-version = \"")
        .and_then(|s| s.strip_suffix('"'))
        .expect("rust-version must be a quoted string");
    let mut parts = ver_str.split('.');
    let major: u32 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    let minor: u32 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    assert!(
        (major, minor) >= (1, 89),
        "Workspace rust-version ({ver_str}) must be at least 1.89 for dependencies"
    );

    let members_start = root_cargo
        .find("members = [")
        .expect("root Cargo.toml must define [workspace] members = [...]");
    let after = &root_cargo[members_start + "members = [".len()..];
    let members_end = after
        .find(']')
        .expect("closing bracket for workspace members");
    let crates: Vec<&str> = after[..members_end]
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim().trim_end_matches(',').trim();
            let unquoted = trimmed.strip_prefix('"')?.strip_suffix('"')?;
            Some(unquoted.strip_prefix("crates/").unwrap_or(unquoted))
        })
        .collect();
    assert!(
        !crates.is_empty(),
        "workspace members = [...] must list workspace crates"
    );

    for krate in crates {
        let manifest = root.join("crates").join(krate).join("Cargo.toml");
        let content = fs::read_to_string(&manifest)
            .unwrap_or_else(|e| panic!("Failed to read {}: {e}", manifest.display()));
        assert!(
            content.contains("rust-version.workspace = true"),
            "{} must inherit rust-version.workspace = true",
            manifest.display()
        );
    }
}

#[test]
fn test_build_02_cargo_alias_for_xtask_exists() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = manifest_dir.parent().unwrap().parent().unwrap();
    let config =
        fs::read_to_string(root.join(".cargo/config.toml")).expect(".cargo/config.toml must exist");
    assert!(
        config.contains("xtask = \"run --package xtask --\""),
        ".cargo/config.toml must configure cargo xtask alias"
    );
}
