// SPDX-License-Identifier: GPL-3.0-or-later
//! Bundled license texts, origin attributions, and Cargo workspace package inventory.

use std::sync::OnceLock;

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocBlock {
    pub kind: i32,
    pub text: String,
    pub col2: String,
    pub col3: String,
}

#[derive(Clone, Copy)]
pub struct PkgEntry {
    pub name: &'static str,
    pub version: &'static str,
    pub license: &'static str,
}

pub fn license_docs(lang: ucc_i18n::Language) -> Vec<DocEntry> {
    use ucc_i18n::Message::*;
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
            summary: lang.text(DocCopyingSummary),
            body: COPYING_TXT,
        },
        DocEntry {
            id: "uwcc",
            title: "uwcc-rs · GPL-2.0-only & Linux-syscall-note",
            summary: lang.text(DocUwccSummary),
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

pub fn credit_docs(lang: ucc_i18n::Language) -> Vec<DocEntry> {
    use ucc_i18n::Message::*;
    vec![
        DocEntry {
            id: "origins",
            title: "PROJECT_ORIGINS.md",
            summary: lang.text(DocOriginsSummary),
            body: PROJECT_ORIGINS_TXT,
        },
        DocEntry {
            id: "third_party",
            title: "THIRD_PARTY.md",
            summary: lang.text(DocThirdPartySummary),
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
        return "Unlicense";
    }
    if name == "bytemuck" || name.starts_with("bytemuck_") {
        return "Zlib OR Apache-2.0 OR MIT";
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
    if name == "memchr" {
        return "Unlicense OR MIT";
    }
    if name == "zbus"
        || name.starts_with("zbus_")
        || name.starts_with("zbus-")
        || name == "zvariant"
        || name.starts_with("zvariant_")
        || name.starts_with("zvariant-")
        || name == "tokio"
        || name.starts_with("tokio-")
        || name == "tracing"
        || name.starts_with("tracing-")
    {
        return "MIT";
    }
    if name == "serde"
        || name.starts_with("serde_")
        || name.starts_with("serde-")
        || name == "libc"
        || name == "accesskit"
        || name.starts_with("accesskit_")
        || name.starts_with("accesskit-")
        || name == "futures"
        || name.starts_with("futures-")
        || name == "clap"
        || name.starts_with("clap_")
        || name.starts_with("clap-")
        || name == "regex"
        || name.starts_with("regex-")
        || name == "syn"
        || name == "quote"
        || name == "proc-macro2"
        || name == "unicode-ident"
        || name == "bitflags"
        || name == "cfg-if"
        || name == "once_cell"
        || name == "log"
        || name == "anyhow"
        || name == "thiserror"
        || name.starts_with("thiserror-")
        || name == "bytes"
        || name == "parking_lot"
        || name.starts_with("parking_lot_")
        || name == "smallvec"
        || name == "hashbrown"
        || name == "indexmap"
        || name == "equivalent"
        || name == "either"
        || name == "cc"
        || name == "autocfg"
        || name == "find-msvc-tools"
        || name == "errno"
        || name == "fastrand"
        || name == "ahash"
        || name.starts_with("crossbeam-")
        || name.starts_with("async-")
        || name.starts_with("atspi")
        || name.starts_with("event-listener")
    {
        return "MIT OR Apache-2.0";
    }
    "See crate LICENSE"
}

fn cached_packages() -> &'static [PkgEntry] {
    static PACKAGES: OnceLock<Vec<PkgEntry>> = OnceLock::new();
    PACKAGES.get_or_init(|| {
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
    })
}

fn contains_ascii_icase(haystack: &str, needle: &str) -> bool {
    let n = needle.as_bytes();
    if n.is_empty() {
        return true;
    }
    haystack
        .as_bytes()
        .windows(n.len())
        .any(|w| w.eq_ignore_ascii_case(n))
}

pub fn packages(query: &str) -> (usize, Vec<PkgEntry>) {
    let all = cached_packages();
    let total = all.len();
    let q = query.trim();
    let filtered = if q.is_empty() {
        all.to_vec()
    } else {
        all.iter()
            .copied()
            .filter(|p| {
                contains_ascii_icase(p.name, q)
                    || contains_ascii_icase(p.version, q)
                    || contains_ascii_icase(p.license, q)
            })
            .collect()
    };
    (total, filtered)
}

fn clean_inline_md(s: &str) -> String {
    let mut links_resolved = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(open) = rest.find('[') {
        links_resolved.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        if let Some(close) = after_open.find(']') {
            let after_close = &after_open[close + 1..];
            if let Some(after_paren) = after_close.strip_prefix('(') {
                if let Some(end_paren) = after_paren.find(')') {
                    let label = &after_open[..close];
                    let target = after_paren[..end_paren].trim();
                    links_resolved.push_str(label);
                    if target.starts_with("http://") || target.starts_with("https://") {
                        links_resolved.push_str(" (");
                        links_resolved.push_str(target);
                        links_resolved.push(')');
                    }
                    rest = &after_paren[end_paren + 1..];
                    continue;
                }
            }
        }
        links_resolved.push('[');
        rest = after_open;
    }
    links_resolved.push_str(rest);
    links_resolved
        .replace("**", "")
        .replace("__", "")
        .replace('`', "")
}

fn doc_block(kind: i32, text: impl Into<String>) -> DocBlock {
    DocBlock {
        kind,
        text: text.into(),
        col2: String::new(),
        col3: String::new(),
    }
}

fn is_table_divider(cells: &[&str]) -> bool {
    !cells.is_empty()
        && cells
            .iter()
            .all(|c| !c.is_empty() && c.chars().all(|ch| matches!(ch, '-' | ':' | ' ')))
}

pub fn parse_doc_blocks(body: &str, is_markdown: bool) -> Vec<DocBlock> {
    let mut out = Vec::new();
    if !is_markdown {
        let mut para = Vec::new();
        let flush_plain = |buf: &mut Vec<String>, dest: &mut Vec<DocBlock>| {
            if !buf.is_empty() {
                dest.push(doc_block(0, buf.join("\n")));
                buf.clear();
            }
        };
        for raw in body.lines() {
            if raw.trim().is_empty() {
                flush_plain(&mut para, &mut out);
            } else {
                para.push(raw.to_string());
            }
        }
        flush_plain(&mut para, &mut out);
        return out;
    }

    let mut para = Vec::new();
    let mut code = Vec::new();
    let mut in_code = false;
    let mut in_table = false;
    let flush_para = |buf: &mut Vec<String>, dest: &mut Vec<DocBlock>| {
        if !buf.is_empty() {
            dest.push(doc_block(0, buf.join(" ")));
            buf.clear();
        }
    };

    for raw in body.lines() {
        let t = raw.trim();
        if t.starts_with("```") {
            flush_para(&mut para, &mut out);
            in_table = false;
            if in_code {
                if !code.is_empty() {
                    out.push(doc_block(5, code.join("\n")));
                    code.clear();
                }
                in_code = false;
            } else {
                in_code = true;
            }
            continue;
        }
        if in_code {
            code.push(raw.to_string());
            continue;
        }
        if t.is_empty() {
            flush_para(&mut para, &mut out);
            in_table = false;
            continue;
        }
        if (t == "---" || t == "***" || t == "___")
            && t.chars().all(|c| c == t.chars().next().unwrap_or('-'))
        {
            flush_para(&mut para, &mut out);
            in_table = false;
            out.push(doc_block(6, ""));
            continue;
        }
        if let Some(h) = t.strip_prefix("### ") {
            flush_para(&mut para, &mut out);
            in_table = false;
            out.push(doc_block(3, clean_inline_md(h.trim())));
            continue;
        }
        if let Some(h) = t.strip_prefix("## ") {
            flush_para(&mut para, &mut out);
            in_table = false;
            out.push(doc_block(2, clean_inline_md(h.trim())));
            continue;
        }
        if let Some(h) = t.strip_prefix("# ") {
            flush_para(&mut para, &mut out);
            in_table = false;
            out.push(doc_block(1, clean_inline_md(h.trim())));
            continue;
        }
        if t.starts_with('|') && t.ends_with('|') && t.len() >= 2 {
            flush_para(&mut para, &mut out);
            let inner = &t[1..t.len() - 1];
            let raw_cells: Vec<&str> = inner.split('|').map(|c| c.trim()).collect();
            if is_table_divider(&raw_cells) {
                continue;
            }
            let c1 = raw_cells
                .first()
                .copied()
                .map(clean_inline_md)
                .unwrap_or_default();
            let c2 = raw_cells
                .get(1)
                .copied()
                .map(clean_inline_md)
                .unwrap_or_default();
            let c3 = if raw_cells.len() > 2 {
                raw_cells[2..]
                    .iter()
                    .map(|c| clean_inline_md(c))
                    .collect::<Vec<_>>()
                    .join(" · ")
            } else {
                String::new()
            };
            let kind = if !in_table { 7 } else { 8 };
            in_table = true;
            out.push(DocBlock {
                kind,
                text: c1,
                col2: c2,
                col3: c3,
            });
            continue;
        }
        in_table = false;
        if let Some(item) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
            flush_para(&mut para, &mut out);
            out.push(doc_block(4, clean_inline_md(item.trim())));
            continue;
        }
        if let Some(rest) = t.strip_prefix("> ") {
            para.push(clean_inline_md(rest.trim()));
        } else {
            para.push(clean_inline_md(t));
        }
    }
    flush_para(&mut para, &mut out);
    if !code.is_empty() {
        out.push(doc_block(5, code.join("\n")));
    }
    out
}

pub fn open_doc_blocks(id: &str) -> Vec<DocBlock> {
    if id.is_empty() {
        return Vec::new();
    }
    static CACHE: OnceLock<[(&'static str, Vec<DocBlock>); 5]> = OnceLock::new();
    let entries = CACHE.get_or_init(|| {
        [
            ("license", parse_doc_blocks(LICENSE_TXT, false)),
            ("copying", parse_doc_blocks(COPYING_TXT, false)),
            ("uwcc", parse_doc_blocks(UWCC_NOTICE, false)),
            ("third_party", parse_doc_blocks(THIRD_PARTY_TXT, true)),
            ("origins", parse_doc_blocks(PROJECT_ORIGINS_TXT, true)),
        ]
    });
    entries
        .iter()
        .find(|(k, _)| *k == id)
        .map(|(_, blocks)| blocks.clone())
        .unwrap_or_default()
}
