// SPDX-License-Identifier: GPL-3.0-or-later
use std::fs;
use std::path::Path;

#[test]
fn test_build_01_workspace_rust_version_is_harmonized() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = manifest_dir.parent().unwrap().parent().unwrap();

    let (root_msrv, _): ((u32, u32, u32), _) =
        xtask::verify_workspace_msrv_and_members(root, "Root").unwrap_or_else(|e| panic!("{e}"));
    let (tools_msrv, _): ((u32, u32, u32), _) =
        xtask::verify_workspace_msrv_and_members(&root.join("tools"), "Tools")
            .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        root_msrv, tools_msrv,
        "Root and tools workspaces must declare the same rust-version (major, minor, patch)"
    );
}

#[test]
fn test_build_02_cargo_alias_for_xtask_exists() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = manifest_dir.parent().unwrap().parent().unwrap();
    let config =
        fs::read_to_string(root.join(".cargo/config.toml")).expect(".cargo/config.toml must exist");
    let doc =
        toml_edit::Document::parse(config.as_str()).expect(".cargo/config.toml must be valid TOML");
    let has_xtask_alias = doc
        .get("alias")
        .and_then(|t| t.as_table_like())
        .and_then(|t| t.get("xtask"))
        .and_then(|v| v.as_str())
        == Some("run --package xtask --");
    assert!(
        has_xtask_alias,
        ".cargo/config.toml [alias] section must configure xtask = \"run --package xtask --\""
    );
}
