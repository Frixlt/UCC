// SPDX-License-Identifier: GPL-3.0-or-later
use std::fs;
use std::path::Path;

fn assert_workspace_msrv_and_members(workspace_root: &Path, label: &str) -> (u32, u32) {
    let root_cargo = fs::read_to_string(workspace_root.join("Cargo.toml"))
        .unwrap_or_else(|e| panic!("{label} Cargo.toml must exist: {e}"));
    let msrv_line = root_cargo
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("rust-version = \""))
        .unwrap_or_else(|| {
            panic!("{label} Cargo.toml [workspace.package] must declare rust-version")
        });
    let ver_str = msrv_line
        .strip_prefix("rust-version = \"")
        .and_then(|s| s.strip_suffix('"'))
        .expect("rust-version must be a quoted string");
    let mut parts = ver_str.split('.');
    let major: u32 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    let minor: u32 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    assert!(
        (major, minor) >= (1, 89),
        "{label} workspace rust-version ({ver_str}) must be at least 1.89 for dependencies"
    );

    let members_start = root_cargo
        .find("members = [")
        .unwrap_or_else(|| panic!("{label} Cargo.toml must define [workspace] members = [...]"));
    let after = &root_cargo[members_start + "members = [".len()..];
    let members_end = after
        .find(']')
        .expect("closing bracket for workspace members");
    let members: Vec<&str> = after[..members_end]
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim().trim_end_matches(',').trim();
            trimmed.strip_prefix('"')?.strip_suffix('"')
        })
        .collect();
    assert!(
        !members.is_empty(),
        "{label} workspace members = [...] must list workspace crates"
    );

    for unquoted in members {
        let manifest = workspace_root.join(unquoted).join("Cargo.toml");
        let content = fs::read_to_string(&manifest)
            .unwrap_or_else(|e| panic!("Failed to read {}: {e}", manifest.display()));
        assert!(
            content
                .lines()
                .map(str::trim)
                .any(|l| l == "rust-version.workspace = true"),
            "{} must inherit rust-version.workspace = true",
            manifest.display()
        );
    }

    (major, minor)
}

#[test]
fn test_build_01_workspace_rust_version_is_harmonized() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = manifest_dir.parent().unwrap().parent().unwrap();

    let root_msrv = assert_workspace_msrv_and_members(root, "Root");
    let tools_msrv = assert_workspace_msrv_and_members(&root.join("tools"), "Tools");
    assert_eq!(
        root_msrv, tools_msrv,
        "Root and tools workspaces must declare the same rust-version"
    );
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
