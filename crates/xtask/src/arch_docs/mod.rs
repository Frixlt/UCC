// SPDX-License-Identifier: GPL-3.0-or-later
//! Modular Rust implementation of K-1 architecture docs consistency & release gate (`xtask arch-docs`).

pub mod crypto;
pub mod evidence;
pub mod leak_guard;
pub mod parsers;
pub mod traceability;

use crate::arch_check::VERSIONED_MANIFEST_REL_PATHS;
use evidence::{
    check_release_evidence_gate, extract_signed_evidence_rel, load_trust_anchors,
    verify_signed_evidence_record, EvidenceCheckCtx, TRUST_ANCHORS_REL,
};
use leak_guard::check_firmware_leak_guard;
use parsers::{
    check_dod_arithmetic, check_transition_closure, contains_not_preceded_by_digit,
    parse_contract_ids, parse_dbus_interface, parse_roadmap_gates, parse_writestate_variants,
    AGENTS_REL, CONTRACTS_REL, M16_REL, MANDATORY_FILES, MIGRATION_REL, OLD_PLAN_NAME, PLAN_REL,
    ROADMAP_REL, TRACEABILITY_REL,
};
use serde::Serialize;
use std::path::{Path, PathBuf};
use traceability::{check_gate_references, check_traceability_graph, parse_requirements_toml};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ArchDocsMode {
    Design,
    RcGate,
    ReleaseGate,
}

#[derive(Debug, Clone)]
pub struct ArchDocsConfig {
    pub repo_root: PathBuf,
    pub mode: ArchDocsMode,
    pub target_release: Option<String>,
    pub expected_revision: Option<String>,
    pub trust_anchors_path: Option<PathBuf>,
    pub pqc_verifier_bin: Option<PathBuf>,
    pub evidence_dir: Option<PathBuf>,
    pub min_trust_floor_epoch: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ArchDocsReport {
    pub mode: ArchDocsMode,
    pub target_release: Option<String>,
    pub passed: bool,
    pub error_count: usize,
    pub errors: Vec<String>,
}

pub fn resolve_release_gate_routing(
    version: &str,
) -> Result<(ArchDocsMode, Option<&'static str>, bool), String> {
    let raw = version.trim().strip_prefix('v').unwrap_or(version.trim());
    let (core, rest) = raw
        .split_once('+')
        .map_or((raw, None), |(c, b)| (c, Some(b)));
    if let Some(build) = rest {
        if build.is_empty()
            || build
                .split('.')
                .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        {
            return Err(format!("invalid semantic release version: `{version}`"));
        }
    }
    let (nums, pre) = core
        .split_once('-')
        .map_or((core, None), |(n, p)| (n, Some(p)));
    let parts: Vec<&str> = nums.split('.').collect();
    if parts.len() != 3 || parts.iter().any(|p| !is_valid_semver_num(p)) {
        return Err(format!("invalid semantic release version: `{version}`"));
    }
    if let Some(pr) = pre {
        if pr.is_empty() || pr.split('.').any(|id| !is_valid_prerelease_id(id)) {
            return Err(format!("invalid semantic release version: `{version}`"));
        }
    }
    let major: u64 = parts[0]
        .parse()
        .map_err(|_| format!("invalid semantic release version: `{version}`"))?;
    let minor: u64 = parts[1]
        .parse()
        .map_err(|_| format!("invalid semantic release version: `{version}`"))?;
    let is_pre = pre.is_some();
    if is_pre {
        if major >= 2 {
            Ok((ArchDocsMode::RcGate, Some("2.0.0"), true))
        } else if major == 1 && minor >= 3 {
            Ok((ArchDocsMode::RcGate, Some("1.3.0"), true))
        } else if major == 1 && minor >= 2 {
            Ok((ArchDocsMode::RcGate, Some("1.2.0"), true))
        } else {
            Ok((ArchDocsMode::Design, None, true))
        }
    } else if major >= 2 {
        Ok((ArchDocsMode::ReleaseGate, Some("2.0.0"), false))
    } else if major == 1 && minor >= 3 {
        Ok((ArchDocsMode::ReleaseGate, Some("1.3.0"), false))
    } else if major == 1 && minor >= 2 {
        Ok((ArchDocsMode::ReleaseGate, Some("1.2.0"), false))
    } else {
        Ok((ArchDocsMode::Design, None, false))
    }
}

fn is_valid_semver_num(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && (s == "0" || !s.starts_with('0'))
}

fn is_valid_prerelease_id(s: &str) -> bool {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return false;
    }
    if s.bytes().all(|b| b.is_ascii_digit()) {
        s == "0" || !s.starts_with('0')
    } else {
        true
    }
}

// Checks presence of mandatory architecture documentation files.
#[allow(clippy::disallowed_methods)]
pub fn run_arch_docs_check(cfg: &ArchDocsConfig) -> ArchDocsReport {
    let mut errors = Vec::new();
    let root = &cfg.repo_root;

    for rel in MANDATORY_FILES {
        if !root.join(rel).is_file() {
            errors.push(format!(
                "Missing mandatory architecture/migration document: {rel}"
            ));
        }
    }
    if !errors.is_empty() {
        return build_report(cfg, errors);
    }

    let plan_text = read_doc(root, PLAN_REL, &mut errors);
    let contracts_text = read_doc(root, CONTRACTS_REL, &mut errors);
    let roadmap_text = read_doc(root, ROADMAP_REL, &mut errors);
    let migration_text = read_doc(root, MIGRATION_REL, &mut errors);
    let agents_text = read_doc(root, AGENTS_REL, &mut errors);
    let m16_text = read_doc(root, M16_REL, &mut errors);

    if let Some(plan) = &plan_text {
        errors.extend(check_dod_arithmetic(plan));
        match parse_writestate_variants(plan) {
            Ok(variants) => errors.extend(check_transition_closure(plan, &variants)),
            Err(e) => errors.push(e),
        }
    }

    let valid_contracts = contracts_text
        .as_deref()
        .map_or_else(Default::default, |t| {
            let (ids, dups) = parse_contract_ids(t);
            for d in dups {
                errors.push(format!("Duplicate contract ID `{d}` in {CONTRACTS_REL}."));
            }
            ids
        });

    let valid_gates = roadmap_text.as_deref().map_or_else(Default::default, |t| {
        let (gates, dups) = parse_roadmap_gates(t);
        for d in dups {
            errors.push(format!("Duplicate roadmap gate `{d}` in {ROADMAP_REL}."));
        }
        gates
    });

    if !valid_gates.is_empty() {
        if let Some(plan) = &plan_text {
            errors.extend(check_gate_references(plan, &valid_gates, PLAN_REL));
        }
        if let Some(mig) = &migration_text {
            errors.extend(check_gate_references(mig, &valid_gates, MIGRATION_REL));
        }
    }

    check_dbus_and_manifest_parity(
        root,
        plan_text.as_deref(),
        m16_text.as_deref(),
        migration_text.as_deref(),
        agents_text.as_deref(),
        &mut errors,
    );
    check_stale_plan_refs(root, &mut errors);
    errors.extend(check_firmware_leak_guard(root));

    let reqs = match crate::load_toml(&root.join(TRACEABILITY_REL))
        .and_then(|doc| parse_requirements_toml(&doc))
    {
        Ok(list) => {
            if !valid_contracts.is_empty() && !valid_gates.is_empty() {
                errors.extend(check_traceability_graph(
                    &list,
                    &valid_contracts,
                    &valid_gates,
                ));
            }
            Some(list)
        }
        Err(e) => {
            errors.push(e);
            None
        }
    };

    if let Some(reqs) = &reqs {
        run_evidence_stage(cfg, reqs, &mut errors);
    }

    build_report(cfg, errors)
}

fn run_evidence_stage(
    cfg: &ArchDocsConfig,
    reqs: &[traceability::RequirementEntry],
    errors: &mut Vec<String>,
) {
    let ta_path = cfg
        .trust_anchors_path
        .clone()
        .unwrap_or_else(|| cfg.repo_root.join(TRUST_ANCHORS_REL));
    let anchors = match load_trust_anchors(&ta_path, cfg.min_trust_floor_epoch) {
        Ok(a) => a,
        Err(errs) => {
            errors.extend(errs);
            return;
        }
    };
    let is_rc = cfg.mode == ArchDocsMode::RcGate;
    let is_release = cfg.mode == ArchDocsMode::ReleaseGate;
    let ctx = EvidenceCheckCtx {
        repo_root: &cfg.repo_root,
        anchors: &anchors,
        target_release: cfg.target_release.as_deref(),
        expected_revision: cfg.expected_revision.as_deref(),
        pqc_verifier_bin: cfg.pqc_verifier_bin.as_deref(),
        evidence_dir: cfg.evidence_dir.as_deref(),
        verify_revision: is_rc || is_release,
        verify_signature: is_rc || is_release,
        prefix_label: if is_rc {
            "RC-gate evidence check"
        } else if is_release {
            "Release-gate evidence check"
        } else {
            "Design evidence check"
        },
    };
    if is_release {
        match cfg.target_release.as_deref() {
            Some(target) => errors.extend(check_release_evidence_gate(reqs, target, &ctx)),
            None => errors.push(
                "`--target-release` is required when `--mode release-gate` is selected."
                    .to_string(),
            ),
        }
    } else {
        for req in reqs {
            for item in &req.evidence {
                if let Some(ev_rel) = extract_signed_evidence_rel(item) {
                    errors.extend(verify_signed_evidence_record(req, &ev_rel, &ctx));
                }
            }
        }
    }
}

fn check_dbus_and_manifest_parity(
    root: &Path,
    plan: Option<&str>,
    m16: Option<&str>,
    migration: Option<&str>,
    agents: Option<&str>,
    errors: &mut Vec<String>,
) {
    let dbus_rel = "crates/ucc-dbus/src/interface.rs";
    if let Some(text) = read_doc(root, dbus_rel, errors) {
        match parse_dbus_interface(&text) {
            Ok(stats) => {
                let expected = format!(
                    "{} D-Bus методов + {} сигналов",
                    stats.methods, stats.signals
                );
                if plan.is_some_and(|p| !contains_not_preceded_by_digit(p, &expected)) {
                    errors.push(format!(
                        "Master Plan missing exact live D-Bus count `{expected}`."
                    ));
                }
                let exp_m16 = format!(
                    "{} D-Bus/IPC методов и {} сигналов",
                    stats.methods, stats.signals
                );
                if m16.is_some_and(|m| !contains_not_preceded_by_digit(m, &exp_m16)) {
                    errors.push(format!(
                        "{M16_REL} out of sync with live D-Bus count ({}/{}).",
                        stats.methods, stats.signals
                    ));
                }
                if migration.is_some_and(|m| !contains_not_preceded_by_digit(m, &expected)) {
                    errors.push(format!(
                        "{MIGRATION_REL} missing exact live D-Bus count `{expected}`."
                    ));
                }
            }
            Err(e) => errors.push(format!("Failed to parse {dbus_rel}: {e}")),
        }
    }
    let n = VERSIONED_MANIFEST_REL_PATHS.len();
    let exp_agents = format!("syncs all {n} manifests");
    if agents.is_some_and(|a| !a.contains(&exp_agents)) {
        errors.push(format!("AGENTS.md missing `{exp_agents}`."));
    }
    let m1 = format!("{n} версионируемых манифестов");
    let m2 = format!("{n} манифестов");
    let m3 = format!("`{n}` манифестов");
    if plan.is_some_and(|p| {
        !contains_not_preceded_by_digit(p, &m1) && !contains_not_preceded_by_digit(p, &m2)
    }) {
        errors.push(format!("Master Plan missing `{m2}` reference."));
    }
    if migration.is_some_and(|m| {
        !contains_not_preceded_by_digit(m, &m1)
            && !contains_not_preceded_by_digit(m, &m2)
            && !contains_not_preceded_by_digit(m, &m3)
    }) {
        errors.push(format!("{MIGRATION_REL} missing `{m2}` reference."));
    }
}

// Checks that legacy plan file has been removed.
#[allow(clippy::disallowed_methods)]
fn check_stale_plan_refs(root: &Path, errors: &mut Vec<String>) {
    if root.join("docs/architecture").join(OLD_PLAN_NAME).exists() {
        errors.push(format!(
            "Old versioned plan file still exists: docs/architecture/{OLD_PLAN_NAME}"
        ));
    }
    for rel in [
        "README.md",
        "README.ru.md",
        AGENTS_REL,
        "docs/ARCHITECTURE.md",
        "docs/AI_AGENT_GUIDE.md",
        MIGRATION_REL,
    ] {
        if let Ok(text) = crate::read_regular_to_string_nofollow(&root.join(rel)) {
            if text.contains(OLD_PLAN_NAME) {
                errors.push(format!("Stale reference to `{OLD_PLAN_NAME}` in {rel}"));
            }
        }
    }
}

fn read_doc(root: &Path, rel: &str, errors: &mut Vec<String>) -> Option<String> {
    match crate::read_regular_to_string_nofollow(&root.join(rel)) {
        Ok(s) => Some(s),
        Err(e) => {
            errors.push(format!("Failed to read UTF-8 text `{rel}`: {e}"));
            None
        }
    }
}

fn build_report(cfg: &ArchDocsConfig, errors: Vec<String>) -> ArchDocsReport {
    ArchDocsReport {
        mode: cfg.mode,
        target_release: cfg.target_release.clone(),
        passed: errors.is_empty(),
        error_count: errors.len(),
        errors,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_gate_routing_distinguishes_v1_3_from_v1_2() {
        assert_eq!(
            resolve_release_gate_routing("1.3.0-rc.1"),
            Ok((ArchDocsMode::RcGate, Some("1.3.0"), true))
        );
        assert_eq!(
            resolve_release_gate_routing("1.3.0"),
            Ok((ArchDocsMode::ReleaseGate, Some("1.3.0"), false))
        );
        assert_eq!(
            resolve_release_gate_routing("1.2.0-rc.3"),
            Ok((ArchDocsMode::RcGate, Some("1.2.0"), true))
        );
        assert_eq!(
            resolve_release_gate_routing("1.2.0"),
            Ok((ArchDocsMode::ReleaseGate, Some("1.2.0"), false))
        );
        assert_eq!(
            resolve_release_gate_routing("2.0.0"),
            Ok((ArchDocsMode::ReleaseGate, Some("2.0.0"), false))
        );
    }
}
