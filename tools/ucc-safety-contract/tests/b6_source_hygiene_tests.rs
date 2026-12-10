// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]

#[test]
fn production_sources_enforce_b6_source_hygiene() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    assert!(
        !manifest_dir.join("build.rs").exists(),
        "B6 violation: build.rs is forbidden in tools/ucc-safety-contract"
    );
    let src_dir = manifest_dir.join("src");
    let mut rs_files = Vec::new();
    for entry in std::fs::read_dir(&src_dir).expect("read src dir") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            rs_files.push(path);
        }
    }
    rs_files.sort();
    assert!(!rs_files.is_empty(), "src/ must contain Rust source files");
    for path in rs_files {
        let content = std::fs::read_to_string(&path).expect("read src file");
        let code_lines: String = content
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        for forbidden in ["macro_rules!", "std::fs", "include_str!"] {
            assert!(
                !code_lines.contains(forbidden),
                "B6 source hygiene violation: `{forbidden}` found in {}",
                path.display()
            );
        }
    }
}
