// SPDX-License-Identifier: GPL-3.0-or-later
//! `G-LAYER-FREEZE` architectural layer boundary and freeze-readiness gate (`xtask layer-freeze`).

use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum ArchLayer {
    Layer1KernelContracts = 1,
    Layer2DaemonHardware = 2,
    Layer3DbusLightingConfig = 3,
    Layer4CliDesktopSession = 4,
    Layer5RustUi = 5,
    Layer6ToolingEvidence = 6,
}

#[derive(Debug, Clone, Serialize)]
pub struct LayerStatus {
    pub layer: u8,
    pub name: &'static str,
    pub crates: Vec<&'static str>,
    pub upward_dep_violations: Vec<String>,
    pub forbid_unsafe_ok: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct LayerFreezeReport {
    pub rule: &'static str,
    pub passed: bool,
    pub layers: Vec<LayerStatus>,
    pub violations: Vec<String>,
}

const LAYER_DEFS: &[(ArchLayer, &str, &[&str])] = &[
    (
        ArchLayer::Layer1KernelContracts,
        "Layer 1 (Kernel / Contracts)",
        &["ucc-core", "ucc-contracts"],
    ),
    (
        ArchLayer::Layer2DaemonHardware,
        "Layer 2 (Daemon Core / Hardware)",
        &["ucc-daemon-core", "ucc-hardware"],
    ),
    (
        ArchLayer::Layer3DbusLightingConfig,
        "Layer 3 (DBus / Lighting / Config / Daemon)",
        &["ucc-config", "ucc-dbus", "ucc-lighting", "uccd"],
    ),
    (
        ArchLayer::Layer4CliDesktopSession,
        "Layer 4 (CLI / Desktop / Session)",
        &["ucc-cli", "ucc-desktop", "ucc-session-agent"],
    ),
    (
        ArchLayer::Layer5RustUi,
        "Layer 5 (Rust/Slint UI / i18n)",
        &["ucc-i18n", "ucc-ui"],
    ),
    (
        ArchLayer::Layer6ToolingEvidence,
        "Layer 6 (xtask / Tooling / Evidence)",
        &["xtask"],
    ),
];

const FORBID_UNSAFE_FILES: &[(&str, &str)] = &[
    ("ucc-core", "crates/ucc-core/src/lib.rs"),
    ("ucc-contracts", "crates/ucc-contracts/src/lib.rs"),
    ("ucc-daemon-core", "crates/ucc-daemon-core/src/lib.rs"),
    ("ucc-ui", "crates/ucc-ui/src/main.rs"),
    ("xtask", "crates/xtask/src/lib.rs"),
];

pub fn run_layer_freeze_check(repo_root: &Path) -> LayerFreezeReport {
    let mut crate_to_layer: BTreeMap<&str, u8> = BTreeMap::new();
    for (layer, _, crates) in LAYER_DEFS {
        for c in *crates {
            crate_to_layer.insert(*c, *layer as u8);
        }
    }

    let mut violations = Vec::new();
    let mut layers = Vec::new();

    for (layer, name, crates) in LAYER_DEFS {
        let layer_num = *layer as u8;
        let mut upward = Vec::new();
        let mut forbid_ok = true;

        for krate in *crates {
            let manifest = repo_root.join("crates").join(krate).join("Cargo.toml");
            match crate::load_toml(&manifest) {
                Ok(doc) => {
                    for dep in collect_prod_deps(&doc) {
                        if let Some(&dep_layer) = crate_to_layer.get(dep.as_str()) {
                            if dep_layer > layer_num {
                                let msg = format!(
                                    "G-LAYER-FREEZE: `{krate}` (Layer {layer_num}) depends upward on `{dep}` (Layer {dep_layer})."
                                );
                                upward.push(msg.clone());
                                violations.push(msg);
                            }
                        }
                    }
                }
                Err(e) => {
                    violations.push(format!(
                        "G-LAYER-FREEZE: failed to parse manifest for `{krate}`: {e}"
                    ));
                }
            }
            for (target_crate, rel_file) in FORBID_UNSAFE_FILES {
                if target_crate == krate {
                    match crate::read_regular_to_string_nofollow(&repo_root.join(rel_file)) {
                        Ok(src) if src.contains("#![forbid(unsafe_code)]") => {}
                        Ok(_) => {
                            forbid_ok = false;
                            violations.push(format!(
                                "G-LAYER-FREEZE: `{rel_file}` missing `#![forbid(unsafe_code)]`."
                            ));
                        }
                        Err(e) => {
                            forbid_ok = false;
                            violations
                                .push(format!("G-LAYER-FREEZE: unable to read `{rel_file}`: {e}"));
                        }
                    }
                }
            }
        }

        layers.push(LayerStatus {
            layer: layer_num,
            name,
            crates: crates.to_vec(),
            upward_dep_violations: upward,
            forbid_unsafe_ok: forbid_ok,
        });
    }

    LayerFreezeReport {
        rule: "G-LAYER-FREEZE",
        passed: violations.is_empty(),
        layers,
        violations,
    }
}

fn collect_prod_deps(doc: &toml_edit::DocumentMut) -> Vec<String> {
    let mut deps = Vec::new();
    if let Some(tbl) = doc.get("dependencies").and_then(|v| v.as_table()) {
        deps.extend(tbl.iter().map(|(k, _)| k.to_string()));
    }
    if let Some(target) = doc.get("target").and_then(|v| v.as_table()) {
        for (_, cfg_item) in target.iter() {
            if let Some(cfg_tbl) = cfg_item.as_table() {
                if let Some(dep_tbl) = cfg_tbl.get("dependencies").and_then(|v| v.as_table()) {
                    deps.extend(dep_tbl.iter().map(|(k, _)| k.to_string()));
                }
            }
        }
    }
    deps
}
