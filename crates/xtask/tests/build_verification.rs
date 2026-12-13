// SPDX-License-Identifier: GPL-3.0-or-later
use std::fs;
use std::path::Path;

#[test]
fn test_build_01_workspace_rust_version_is_harmonized() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let (root_msrv, root_members) =
        xtask::verify_workspace_msrv_and_members(root).unwrap_or_else(|e| panic!("{e}"));
    let (tools_msrv, tools_members) = xtask::verify_workspace_msrv_and_members(&root.join("tools"))
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(root_msrv, tools_msrv);
    assert!(root_members >= 10);
    assert!(tools_members >= 1);
}

#[test]
fn test_build_02_cargo_alias_for_xtask_exists() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let config = fs::read_to_string(root.join(".cargo/config.toml")).unwrap();
    let doc: toml_edit::DocumentMut = config.parse().unwrap();
    assert_eq!(
        doc["alias"]["xtask"].as_str(),
        Some("run --package xtask --")
    );
}
