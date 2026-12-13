// SPDX-License-Identifier: GPL-3.0-or-later
//! Bundled license texts, origin attributions, and Cargo workspace package inventory.

const LICENSE_TXT: &str = include_str!("../../../LICENSE");
const COPYING_TXT: &str = include_str!("../../../COPYING");
const THIRD_PARTY_TXT: &str = include_str!("../../../THIRD_PARTY.md");
const PROJECT_ORIGINS_TXT: &str = include_str!("../../../PROJECT_ORIGINS.md");
const CARGO_LOCK: &str = include_str!("../Cargo.lock");

const UWCC_NOTICE: &str = "\
uwcc-rs Linux Kernel Module: GPL-2.0-only\n\
kernel/uwcc-rs/src/uwcc_rs.rs, acpi_shim.c, validation.rs\n\n\
UAPI IOCTL header: GPL-2.0-only WITH Linux-syscall-note\n\
Separate kernel package; userspace suite license (GPL-3.0-or-later) does not relabel external kernel drivers.";

pub struct DocEntry {
    pub id: &'static str,
    pub title: &'static str,
    pub summary: &'static str,
    pub body: &'static str,
}

pub struct PkgEntry {
    pub name: &'static str,
    pub version: &'static str,
    pub license: &'static str,
}

pub fn license_docs() -> Vec<DocEntry> {
    vec![
        DocEntry {
            id: "license",
            title: "LICENSE",
            summary: "GPL-3.0-or-later · © 2026 Frixit",
            body: LICENSE_TXT,
        },
        DocEntry {
            id: "copying",
            title: "GNU GPL v3 · COPYING",
            summary: "Full GNU General Public License v3 text",
            body: COPYING_TXT,
        },
        DocEntry {
            id: "uwcc",
            title: "uwcc-rs · GPL-2.0-only & Linux-syscall-note",
            summary: "Kernel driver and UAPI licensing boundary",
            body: UWCC_NOTICE,
        },
        DocEntry {
            id: "third_party",
            title: "THIRD_PARTY.md",
            summary: "Slint · ICU4X · BlueZ · systemd · Polkit · NVML · TUXEDO",
            body: THIRD_PARTY_TXT,
        },
    ]
}

pub fn credit_docs() -> Vec<DocEntry> {
    vec![
        DocEntry {
            id: "origins",
            title: "PROJECT_ORIGINS.md",
            summary: "Provenance, source snapshots and attribution",
            body: PROJECT_ORIGINS_TXT,
        },
        DocEntry {
            id: "third_party",
            title: "THIRD_PARTY.md",
            summary: "Open-source acknowledgements and dependencies",
            body: THIRD_PARTY_TXT,
        },
    ]
}

fn known_license(name: &str) -> &'static str {
    if name.starts_with("ucc-") || name == "uccd" || name == "xtask" {
        return "GPL-3.0-or-later";
    }
    if name.starts_with("i-slint-") || name == "slint" || name == "slint-build" {
        return "GPL-3.0-only / Royalty-free";
    }
    if name.starts_with("icu_")
        || name == "litemap"
        || name == "tinystr"
        || name == "writeable"
        || name == "yoke"
        || name == "zerofrom"
        || name == "zerovec"
    {
        return "Unicode-3.0";
    }
    if name == "ksni" {
        return "Unlicense / Apache-2.0";
    }
    if name == "windows" || name == "windows-sys" || name.starts_with("windows-") {
        return "MIT OR Apache-2.0";
    }
    if name == "nvml-wrapper" || name == "nvml-wrapper-sys" {
        return "MIT OR Apache-2.0";
    }
    if name == "r-efi" {
        return "MIT OR Apache-2.0 OR LGPL-2.1-or-later";
    }
    "MIT / Apache-2.0"
}

pub fn all_packages() -> Vec<PkgEntry> {
    let mut out = Vec::new();
    let mut name: Option<&str> = None;
    let mut version: Option<&str> = None;
    for raw in CARGO_LOCK.lines() {
        let line = raw.trim();
        if line == "[[package]]" {
            if let (Some(n), Some(v)) = (name.take(), version.take()) {
                out.push(PkgEntry {
                    name: n,
                    version: v,
                    license: known_license(n),
                });
            }
            name = None;
            version = None;
        } else if let Some(rest) = line.strip_prefix("name = \"") {
            name = rest.strip_suffix('"');
        } else if let Some(rest) = line.strip_prefix("version = \"") {
            version = rest.strip_suffix('"');
        }
    }
    if let (Some(n), Some(v)) = (name, version) {
        out.push(PkgEntry {
            name: n,
            version: v,
            license: known_license(n),
        });
    }
    out
}

pub fn packages(query: &str) -> (usize, Vec<PkgEntry>) {
    let all = all_packages();
    let total = all.len();
    let q = query.trim().to_ascii_lowercase();
    let filtered = if q.is_empty() {
        all
    } else {
        all.into_iter()
            .filter(|p| {
                p.name.to_ascii_lowercase().contains(&q)
                    || p.version.to_ascii_lowercase().contains(&q)
                    || p.license.to_ascii_lowercase().contains(&q)
            })
            .collect()
    };
    (total, filtered)
}
