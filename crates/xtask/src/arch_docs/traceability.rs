// SPDX-License-Identifier: GPL-3.0-or-later
//! Traceability graph and gate-reference validation for `xtask arch-docs`.

use std::collections::{BTreeMap, BTreeSet};

pub const APPROVED_REQUIREMENT_IDS: &[&str] = &[
    "M16.ARBITER",
    "M16.CLI",
    "M16.CORE",
    "M16.IPC",
    "M16.LEASES",
    "M16.LINUX-DEADMAN",
    "M16.MIGRATE",
    "M16.PORTS",
    "M16.STATE",
    "M16.TRANS",
    "M16.WIN-PREVIEW-SAFETY",
    "STAND.ANALYZE",
    "STAND.CAL",
    "STAND.CANARY",
    "STAND.COVERAGE",
    "STAND.DIFF",
    "STAND.DRIVER",
    "STAND.ENVELOPE",
    "STAND.EVIDENCE",
    "STAND.FAULTS",
    "STAND.GRAPH",
    "STAND.GUI",
    "STAND.INGEST",
    "STAND.INPUT",
    "STAND.INTEGRATION",
    "STAND.ISOLATION",
    "STAND.LINUX",
    "STAND.MODE-A",
    "STAND.MODE-B",
    "STAND.MODE-C",
    "STAND.ORACLE",
    "STAND.PERIPH",
    "STAND.PLANT",
    "STAND.PM",
    "STAND.REPLAY",
    "STAND.SNAPSHOT",
    "STAND.SPEC",
    "STAND.TIER0",
    "STAND.TIER1",
    "STAND.TIER2",
    "STAND.TIME-TRAVEL",
    "STAND.TOOLS",
    "STAND.TRACE",
    "STAND.TRUSTED-E6",
    "STAND.TUI",
    "STAND.VERIFY",
    "STAND.WINDOWS",
    "V2.AUTOMATION",
    "V2.BINDING",
    "V2.D3COLD",
    "V2.GUI.EDITORS",
    "V2.GUI.PLUGIN",
    "V2.GUI.RUST",
    "V2.GUI.UX",
    "V2.HARDWARE",
    "V2.INPUT",
    "V2.MIGRATE",
    "V2.PERF",
    "V2.PERIPHERALS",
    "V2.PLUGIN.BROKER",
    "V2.PLUGIN.DECL",
    "V2.PLUGIN.EXTERNAL",
    "V2.PLUGIN.HOST",
    "V2.PLUGIN.NATIVE",
    "V2.PLUGIN.PACKAGES",
    "V2.PLUGIN.WASM",
    "V2.RELEASE",
    "V2.SDK",
    "V2.SDK.DOGFOOD",
    "V2.TABLET",
    "V2.THERMAL.PID",
    "V2.WIN.FAN",
    "V2.WIN.HW",
    "V2.WIN.PACKAGE",
    "V2.WINDOWS.L6",
];

pub const ALLOWED_REQUIREMENT_STATUSES: &[&str] = &["open", "in_progress", "blocked", "verified"];
pub const ALLOWED_EVIDENCE_STATUSES: &[&str] = &["required", "pending", "blocked", "verified"];

#[derive(Debug, Clone)]
pub struct RequirementEntry {
    pub id: String,
    pub release: String,
    pub status: String,
    pub evidence_status: String,
    pub gates: Vec<String>,
    pub contracts: Vec<String>,
    pub evidence: Vec<String>,
}

pub fn release_rank(rel: &str) -> Option<u8> {
    match rel {
        "1.2.0" => Some(1),
        "1.3.0" => Some(2),
        "2.0.0" => Some(3),
        _ => None,
    }
}

pub fn parse_requirements_toml(
    doc: &toml_edit::DocumentMut,
) -> Result<Vec<RequirementEntry>, String> {
    let Some(arr) = doc.get("requirement").and_then(|v| v.as_array_of_tables()) else {
        return Err("REQUIREMENTS_TRACEABILITY.toml missing `[[requirement]]` array.".to_string());
    };
    let mut out = Vec::with_capacity(arr.len());
    for tbl in arr.iter() {
        let mut gates = str_array_field(tbl, "gates");
        if let Some(single_gate) = str_field(tbl, "gate") {
            if !single_gate.is_empty() {
                gates.push(single_gate);
            }
        }
        let mut contracts = str_array_field(tbl, "invariants");
        contracts.extend(str_array_field(tbl, "contracts"));
        out.push(RequirementEntry {
            id: str_field(tbl, "id").unwrap_or_default(),
            release: str_field(tbl, "release").unwrap_or_default(),
            status: str_field(tbl, "status").unwrap_or_default(),
            evidence_status: str_field(tbl, "evidence_status").unwrap_or_default(),
            gates,
            contracts,
            evidence: str_array_field(tbl, "evidence"),
        });
    }
    Ok(out)
}

fn str_field(tbl: &toml_edit::Table, key: &str) -> Option<String> {
    tbl.get(key)?.as_str().map(ToOwned::to_owned)
}

fn str_array_field(tbl: &toml_edit::Table, key: &str) -> Vec<String> {
    tbl.get(key)
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

pub fn check_traceability_graph(
    reqs: &[RequirementEntry],
    valid_contracts: &BTreeSet<String>,
    valid_gates: &BTreeSet<String>,
) -> Vec<String> {
    let mut errors = Vec::new();
    let mut seen_ids: BTreeMap<&str, usize> = BTreeMap::new();
    for req in reqs {
        if req.id.is_empty() {
            errors.push("Requirement entry missing non-empty `id`.".to_string());
            continue;
        }
        *seen_ids.entry(req.id.as_str()).or_insert(0) += 1;
        validate_single_requirement(req, valid_contracts, valid_gates, &mut errors);
    }
    for (id, count) in &seen_ids {
        if *count > 1 {
            errors.push(format!(
                "Duplicate requirement id `{id}` in REQUIREMENTS_TRACEABILITY.toml (count={count})."
            ));
        }
    }
    let approved: BTreeSet<&str> = APPROVED_REQUIREMENT_IDS.iter().copied().collect();
    for id in &approved {
        if !seen_ids.contains_key(id) {
            errors.push(format!(
                "Missing approved mandatory requirement id `{id}` in REQUIREMENTS_TRACEABILITY.toml."
            ));
        }
    }
    errors
}

fn validate_single_requirement(
    req: &RequirementEntry,
    valid_contracts: &BTreeSet<String>,
    valid_gates: &BTreeSet<String>,
    errors: &mut Vec<String>,
) {
    if release_rank(&req.release).is_none() {
        errors.push(format!(
            "Requirement `{}` has invalid release `{}` (expected 1.2.0, 1.3.0, or 2.0.0).",
            req.id, req.release
        ));
    }
    if !ALLOWED_REQUIREMENT_STATUSES.contains(&req.status.as_str()) {
        errors.push(format!(
            "Requirement `{}` has invalid status `{}`.",
            req.id, req.status
        ));
    }
    if !ALLOWED_EVIDENCE_STATUSES.contains(&req.evidence_status.as_str()) {
        errors.push(format!(
            "Requirement `{}` has invalid evidence_status `{}`.",
            req.id, req.evidence_status
        ));
    }
    if req.gates.is_empty() {
        errors.push(format!(
            "Requirement `{}` must reference at least one gate.",
            req.id
        ));
    }
    for g in &req.gates {
        if !valid_gates.contains(g) {
            errors.push(format!(
                "Requirement `{}` references unknown gate `{g}`.",
                req.id
            ));
        }
    }
    for c in &req.contracts {
        if !valid_contracts.contains(c) {
            errors.push(format!(
                "Requirement `{}` references unknown contract `{c}`.",
                req.id
            ));
        }
    }
}

pub fn check_gate_references(
    doc_text: &str,
    valid_gates: &BTreeSet<String>,
    label: &str,
) -> Vec<String> {
    let mut errors = Vec::new();
    let mut unknown = BTreeSet::new();
    let bytes = doc_text.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'G'
            && bytes[i + 1] == b'-'
            && (i == 0 || !is_gate_char(bytes[i - 1]))
            && bytes[i + 2].is_ascii_uppercase()
        {
            let mut j = i + 2;
            while j < bytes.len() && is_gate_char(bytes[j]) {
                j += 1;
            }
            let tok = &doc_text[i..j];
            if !tok.ends_with('-') && !valid_gates.contains(tok) {
                unknown.insert(tok.to_string());
            }
            i = j;
        } else {
            i += 1;
        }
    }
    for gate in unknown {
        errors.push(format!(
            "Unknown gate reference `{gate}` in {label} (not declared in FINAL_ROADMAP.md)."
        ));
    }
    errors
}

fn is_gate_char(b: u8) -> bool {
    b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-'
}
