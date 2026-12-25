// SPDX-License-Identifier: GPL-3.0-or-later
//! Fail-closed trust anchors and signed evidence checks for `xtask arch-docs`.

pub use crate::arch_docs::crypto::compute_hybrid_key_fingerprint;
use crate::arch_docs::crypto::{
    canonical_evidence_payload, is_lower_hex, resolve_pqc_verifier, verify_hybrid_pqc_signature,
};
use crate::arch_docs::traceability::{release_rank, RequirementEntry};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const TRUST_ANCHORS_REL: &str = "evidence/trust_anchors.json";
const EXPECTED_ALGO: &str = "hybrid-ed25519-ml-dsa-87";

#[derive(Debug, Clone)]
pub struct SignerAnchor {
    pub key_id: String,
    pub ed25519_pk_hex: String,
    pub ml_dsa_87_pk_hex: String,
    pub status: String,
    pub allowed_workflows: BTreeSet<String>,
}

#[derive(Debug, Clone)]
pub struct TrustAnchors {
    pub registry_epoch: u64,
    pub trust_floor_epoch: u64,
    pub signers: BTreeMap<String, SignerAnchor>,
}

pub struct EvidenceCheckCtx<'a> {
    pub repo_root: &'a Path,
    pub anchors: &'a TrustAnchors,
    pub expected_revision: Option<&'a str>,
    pub pqc_verifier_bin: Option<&'a Path>,
    pub evidence_dir: Option<&'a Path>,
    pub verify_revision: bool,
    pub verify_signature: bool,
    pub prefix_label: &'a str,
}

pub fn load_trust_anchors(
    path: &Path,
    min_floor_epoch: Option<u64>,
) -> Result<TrustAnchors, Vec<String>> {
    let raw = crate::read_regular_to_string_nofollow(path).map_err(|e| {
        vec![format!(
            "failed to read trust anchors `{}`: {e}",
            path.display()
        )]
    })?;
    let val: Value = serde_json::from_str(&raw).map_err(|e| {
        vec![format!(
            "invalid trust anchors JSON `{}`: {e}",
            path.display()
        )]
    })?;
    let mut errors = Vec::new();
    let schema = val.get("schema_version").and_then(Value::as_u64);
    if schema != Some(3) {
        errors.push(format!(
            "trust anchors unsupported schema_version `{schema:?}` (expected 3)."
        ));
    }
    let reg_epoch = val
        .get("registry_epoch")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let floor_epoch = val
        .get("trust_floor_epoch")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if reg_epoch == 0 || floor_epoch == 0 || reg_epoch < floor_epoch {
        errors.push(format!(
            "trust anchors invalid epoch ordering (registry_epoch={reg_epoch}, trust_floor_epoch={floor_epoch})."
        ));
    }
    if let Some(ext_floor) = min_floor_epoch {
        if reg_epoch < ext_floor {
            errors.push(format!(
                "external trust floor rollback rejected: registry_epoch {reg_epoch} < external floor {ext_floor}."
            ));
        }
    }
    let signers = parse_signers(&val, &mut errors);
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(TrustAnchors {
        registry_epoch: reg_epoch,
        trust_floor_epoch: floor_epoch,
        signers,
    })
}

fn parse_signers(val: &Value, errors: &mut Vec<String>) -> BTreeMap<String, SignerAnchor> {
    let mut out = BTreeMap::new();
    let Some(arr) = val.get("signers").and_then(Value::as_array) else {
        errors.push("trust anchors missing `signers` array.".to_string());
        return out;
    };
    for s in arr {
        let key_id = s
            .get("key_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let algo = s.get("algorithm").and_then(Value::as_str).unwrap_or("");
        let ed = s
            .get("ed25519_public_key_hex")
            .and_then(Value::as_str)
            .unwrap_or("");
        let ml = s
            .get("ml_dsa_87_public_key_hex")
            .and_then(Value::as_str)
            .unwrap_or("");
        let fp = s
            .get("key_fingerprint_sha256")
            .and_then(Value::as_str)
            .unwrap_or("");
        let status = s
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if key_id.is_empty()
            || algo != EXPECTED_ALGO
            || !is_lower_hex(ed, 64)
            || !is_lower_hex(ml, 5184)
        {
            errors.push(format!("trust anchors invalid signer entry `{key_id}`."));
            continue;
        }
        match compute_hybrid_key_fingerprint(ed, ml) {
            Ok(calc) if calc == fp => {}
            Ok(calc) => {
                errors.push(format!(
                    "trust anchors signer `{key_id}` fingerprint mismatch ({calc} != {fp})."
                ));
                continue;
            }
            Err(e) => {
                errors.push(format!(
                    "trust anchors signer `{key_id}` fingerprint error: {e}"
                ));
                continue;
            }
        }
        let allowed_workflows = s
            .get("allowed_workflows")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        out.insert(
            key_id.clone(),
            SignerAnchor {
                key_id,
                ed25519_pk_hex: ed.to_string(),
                ml_dsa_87_pk_hex: ml.to_string(),
                status,
                allowed_workflows,
            },
        );
    }
    out
}

pub fn extract_signed_evidence_rel(item: &str) -> Option<String> {
    let trimmed = item.trim();
    let rel = trimmed.strip_prefix("evidence:").map_or(trimmed, str::trim);
    if rel.ends_with(".evidence.json") && !rel.starts_with('/') && !rel.contains("..") {
        Some(rel.to_string())
    } else {
        None
    }
}

pub fn verify_signed_evidence_record(
    req: &RequirementEntry,
    ev_rel: &str,
    ctx: &EvidenceCheckCtx<'_>,
) -> Vec<String> {
    let mut errors = Vec::new();
    let label = format!("{} `{}` (`{ev_rel}`)", ctx.prefix_label, req.id);
    let ev_path = resolve_evidence_path(ctx.repo_root, ctx.evidence_dir, ev_rel);
    let raw = match crate::read_regular_to_string_nofollow(&ev_path) {
        Ok(text) => text,
        Err(e) => return vec![format!("{label}: unable to read evidence file: {e}")],
    };
    let rec: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => return vec![format!("{label}: invalid JSON: {e}")],
    };
    if rec.get("requirement_id").and_then(Value::as_str) != Some(req.id.as_str()) {
        errors.push(format!("{label}: requirement_id mismatch."));
    }
    let key_id = rec
        .get("signer_key_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let workflow = rec.get("workflow").and_then(Value::as_str).unwrap_or("");
    let Some(anchor) = ctx.anchors.signers.get(key_id) else {
        errors.push(format!("{label}: unknown signer_key_id `{key_id}`."));
        return errors;
    };
    if anchor.status != "active" {
        errors.push(format!(
            "{label}: signer `{key_id}` is not active (status=`{}`).",
            anchor.status
        ));
    }
    if !anchor.allowed_workflows.contains(workflow) {
        errors.push(format!(
            "{label}: workflow `{workflow}` not allowed for signer `{key_id}`."
        ));
    }
    if ctx.verify_revision {
        verify_revision_binding(&rec, &label, ctx, &mut errors);
    }
    if ctx.verify_signature {
        verify_signature_binding(&rec, anchor, &label, ctx, &mut errors);
    }
    errors
}

fn resolve_evidence_path(repo_root: &Path, evidence_dir: Option<&Path>, ev_rel: &str) -> PathBuf {
    let rel = Path::new(ev_rel);
    if let Some(dir) = evidence_dir {
        // Preserve relative structure under OOB evidence_dir and never fall back to repo_root
        // (rejecting absolute paths or parent-dir traversal components).
        if !rel.is_absolute()
            && !rel
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return dir.join(rel);
        }
        return dir.join("__invalid_evidence_rel_path__");
    }
    repo_root.join(rel)
}

fn verify_revision_binding(
    rec: &Value,
    label: &str,
    ctx: &EvidenceCheckCtx<'_>,
    errors: &mut Vec<String>,
) {
    let ev_sha = rec
        .get("tested_source_tree_sha")
        .and_then(Value::as_str)
        .or_else(|| rec.get("source_tree_sha").and_then(Value::as_str))
        .unwrap_or("");
    if !is_lower_hex(ev_sha, 40) {
        errors.push(format!(
            "{label}: invalid 40-hex tested_source_tree_sha `{ev_sha}`."
        ));
        return;
    }
    if let Some(expected) = ctx.expected_revision {
        if ev_sha != expected {
            errors.push(format!(
                "{label}: tested_source_tree_sha `{ev_sha}` != expected `{expected}`."
            ));
        }
    } else if let Some(head) = git_head_sha(ctx.repo_root) {
        if ev_sha != head {
            errors.push(format!(
                "{label}: tested_source_tree_sha `{ev_sha}` != Git HEAD `{head}`."
            ));
        }
    } else {
        errors.push(format!(
            "{label}: cannot verify revision binding (neither expected_revision nor Git HEAD could be resolved)."
        ));
    }
}

fn verify_signature_binding(
    rec: &Value,
    anchor: &SignerAnchor,
    label: &str,
    ctx: &EvidenceCheckCtx<'_>,
    errors: &mut Vec<String>,
) {
    let Some(verifier) = resolve_pqc_verifier(ctx.repo_root, ctx.pqc_verifier_bin) else {
        errors.push(format!(
            "{label}: pqc verifier binary `ucc-e6-verify` not found (set UCC_E6_VERIFY_BIN or --pqc-verifier)."
        ));
        return;
    };
    let ed_sig = rec
        .get("ed25519_signature_hex")
        .and_then(Value::as_str)
        .unwrap_or("");
    let ml_sig = rec
        .get("ml_dsa_87_signature_hex")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !is_lower_hex(ed_sig, 128) || !is_lower_hex(ml_sig, 9254) {
        errors.push(format!(
            "{label}: invalid Ed25519/ML-DSA-87 signature hex length."
        ));
        return;
    }
    match canonical_evidence_payload(rec) {
        Ok(payload) => {
            if let Err(e) = verify_hybrid_pqc_signature(
                &verifier,
                &payload,
                &anchor.ed25519_pk_hex,
                &anchor.ml_dsa_87_pk_hex,
                ed_sig,
                ml_sig,
            ) {
                errors.push(format!("{label}: {e}"));
            }
        }
        Err(e) => errors.push(format!("{label}: canonical payload error: {e}")),
    }
}

fn git_head_sha(repo_root: &Path) -> Option<String> {
    #[allow(clippy::disallowed_methods)] // git worktree metadata probe before rev-parse
    if !repo_root.join(".git").exists() {
        return None;
    }
    let out = Command::new("git")
        .args(["-c", "safe.directory=*", "rev-parse", "HEAD"])
        .current_dir(repo_root)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    is_lower_hex(&sha, 40).then_some(sha)
}

pub fn check_release_evidence_gate(
    reqs: &[RequirementEntry],
    target_release: &str,
    ctx: &EvidenceCheckCtx<'_>,
) -> Vec<String> {
    let Some(target_rank) = release_rank(target_release) else {
        return vec![format!("Unsupported target release `{target_release}`.")];
    };
    let mut errors = Vec::new();
    for req in reqs {
        let Some(req_rank) = release_rank(&req.release) else {
            continue;
        };
        if req_rank > target_rank {
            continue;
        }
        if req.status != "verified" || req.evidence_status != "verified" {
            errors.push(format!(
                "BLOCKED [{target_release}]: requirement `{}` is not verified (status=`{}`, evidence_status=`{}`).",
                req.id, req.status, req.evidence_status
            ));
            continue;
        }
        let mut verified_any = false;
        for item in &req.evidence {
            if let Some(ev_rel) = extract_signed_evidence_rel(item) {
                verified_any = true;
                errors.extend(verify_signed_evidence_record(req, &ev_rel, ctx));
            }
        }
        if !verified_any {
            errors.push(format!(
                "BLOCKED [{target_release}]: requirement `{}` missing signed `.evidence.json` reference.",
                req.id
            ));
        }
    }
    errors
}
