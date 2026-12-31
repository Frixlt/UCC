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
const EVIDENCE_SCHEMA_VERSION: u64 = 3;

#[derive(Debug, Clone)]
pub struct SignerAnchor {
    pub key_id: String,
    pub ed25519_pk_hex: String,
    pub ml_dsa_87_pk_hex: String,
    pub status: String,
    pub expires_at_epoch: Option<u64>,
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
    pub target_release: Option<&'a str>,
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
        let expires_at_epoch = s.get("expires_at_epoch").and_then(Value::as_u64);
        out.insert(
            key_id.clone(),
            SignerAnchor {
                key_id,
                ed25519_pk_hex: ed.to_string(),
                ml_dsa_87_pk_hex: ml.to_string(),
                status,
                expires_at_epoch,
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
    let schema_version = rec.get("schema_version").and_then(Value::as_u64);
    if schema_version != Some(EVIDENCE_SCHEMA_VERSION) {
        errors.push(format!(
            "{label}: unsupported schema_version `{schema_version:?}` (expected {EVIDENCE_SCHEMA_VERSION}; legacy v1/v2 downgrade rejected)."
        ));
    }
    if rec.get("requirement_id").and_then(Value::as_str) != Some(req.id.as_str()) {
        errors.push(format!("{label}: requirement_id mismatch."));
    }
    if let Some(target_release) = ctx.target_release {
        let rec_rel = rec.get("target_release").and_then(Value::as_str);
        let req_rank = release_rank(&req.release);
        let target_rank = release_rank(target_release);
        let rec_rank = rec_rel.and_then(release_rank);
        let range_ok = matches!(
            (req_rank, rec_rank, target_rank),
            (Some(rq), Some(rc), Some(tg)) if rq <= rc && rc <= tg
        );
        if !range_ok {
            errors.push(format!(
                "{label}: target_release `{}` does not satisfy `{target_release}` (req release `{}`).",
                rec_rel.unwrap_or(""),
                req.release
            ));
        }
    }
    let status = rec.get("status").and_then(Value::as_str).unwrap_or("");
    if status != "passed" {
        errors.push(format!("{label}: status is `{status}` (must be `passed`)."));
    }
    verify_artifact_sha256(&rec, &label, ctx, &mut errors);
    let key_id = rec
        .get("signer_key_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let workflow = rec.get("workflow").and_then(Value::as_str).unwrap_or("");
    if workflow.trim().is_empty() {
        errors.push(format!("{label}: missing producing `workflow`."));
    }
    let Some(anchor) = ctx.anchors.signers.get(key_id) else {
        errors.push(format!("{label}: unknown signer_key_id `{key_id}`."));
        return errors;
    };
    if anchor.status != "active" {
        errors.push(format!(
            "{label}: signer `{key_id}` is not active (status=`{}`).",
            anchor.status
        ));
    } else if let Some(exp_epoch) = anchor.expires_at_epoch {
        if ctx.anchors.registry_epoch > exp_epoch {
            errors.push(format!(
                "{label}: signer `{key_id}` is expired (registry_epoch {} > expires_at_epoch {exp_epoch}).",
                ctx.anchors.registry_epoch
            ));
        }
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

fn verify_artifact_sha256(
    rec: &Value,
    label: &str,
    ctx: &EvidenceCheckCtx<'_>,
    errors: &mut Vec<String>,
) {
    let art_rel = rec.get("artifact_path").and_then(Value::as_str);
    let art_sha = rec.get("artifact_sha256").and_then(Value::as_str);
    let (Some(art_rel), Some(art_sha)) = (art_rel, art_sha) else {
        errors.push(format!(
            "{label}: missing valid `artifact_path` / 64-hex `artifact_sha256`."
        ));
        return;
    };
    if !is_lower_hex(art_sha, 64) {
        errors.push(format!(
            "{label}: missing valid `artifact_path` / 64-hex `artifact_sha256`."
        ));
        return;
    }
    let rel = Path::new(art_rel);
    if rel.is_absolute()
        || rel
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        errors.push(format!(
            "{label}: artifact `{art_rel}` does not resolve inside repo root."
        ));
        return;
    }
    let art_path = resolve_evidence_path(ctx.repo_root, ctx.evidence_dir, art_rel);
    match crate::read_regular_bytes_nofollow(&art_path, None) {
        Ok(bytes) => match crate::sha256_hex(&bytes) {
            Ok(actual_sha) if actual_sha == art_sha => {}
            Ok(actual_sha) => errors.push(format!(
                "{label}: artifact SHA-256 mismatch for `{art_rel}` (declared `{art_sha}`, actual `{actual_sha}`)."
            )),
            Err(e) => errors.push(format!(
                "{label}: unable to hash artifact `{art_rel}`: {e}"
            )),
        },
        Err(e) => errors.push(format!(
            "{label}: unable to read artifact `{art_rel}`: {e}"
        )),
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn verify_signed_evidence_record_enforces_v3_status_release_expiry_and_artifact_sha() {
        let dir = tempfile::tempdir().unwrap();
        let art_rel = "artifacts/test.log";
        let art_path = dir.path().join(art_rel);
        fs::create_dir_all(art_path.parent().unwrap()).unwrap();
        let art_bytes = b"evidence-payload";
        fs::write(&art_path, art_bytes).unwrap();
        let actual_sha = crate::sha256_hex(art_bytes).unwrap();

        let ev_rel = "evidence/test.evidence.json";
        let ev_path = dir.path().join(ev_rel);
        fs::create_dir_all(ev_path.parent().unwrap()).unwrap();
        let bad_rec = serde_json::json!({
            "schema_version": 2,
            "requirement_id": "R-001",
            "target_release": "2.0.0",
            "workflow": "ci",
            "status": "failed",
            "artifact_path": art_rel,
            "artifact_sha256": "0".repeat(64),
            "signer_key_id": "k1"
        });
        fs::write(&ev_path, serde_json::to_string(&bad_rec).unwrap()).unwrap();

        let mut allowed_workflows = BTreeSet::new();
        allowed_workflows.insert("ci".to_string());
        let mut signers = BTreeMap::new();
        signers.insert(
            "k1".to_string(),
            SignerAnchor {
                key_id: "k1".to_string(),
                ed25519_pk_hex: "a".repeat(64),
                ml_dsa_87_pk_hex: "b".repeat(5184),
                status: "active".to_string(),
                expires_at_epoch: Some(5),
                allowed_workflows,
            },
        );
        let anchors = TrustAnchors {
            registry_epoch: 10,
            trust_floor_epoch: 1,
            signers,
        };
        let req = RequirementEntry {
            id: "R-001".to_string(),
            release: "1.2.0".to_string(),
            status: "verified".to_string(),
            evidence_status: "verified".to_string(),
            gates: Vec::new(),
            contracts: Vec::new(),
            evidence: vec![ev_rel.to_string()],
        };
        let ctx = EvidenceCheckCtx {
            repo_root: dir.path(),
            anchors: &anchors,
            target_release: Some("1.3.0"),
            expected_revision: None,
            pqc_verifier_bin: None,
            evidence_dir: None,
            verify_revision: false,
            verify_signature: false,
            prefix_label: "test",
        };
        let errs = verify_signed_evidence_record(&req, ev_rel, &ctx);
        assert!(errs.iter().any(|e| e.contains("schema_version")));
        assert!(errs.iter().any(|e| e.contains("target_release")));
        assert!(errs.iter().any(|e| e.contains("status is `failed`")));
        assert!(errs.iter().any(|e| e.contains("artifact SHA-256 mismatch")));
        assert!(errs.iter().any(|e| e.contains("expired")));

        let good_rec = serde_json::json!({
            "schema_version": 3,
            "requirement_id": "R-001",
            "target_release": "1.3.0",
            "workflow": "ci",
            "status": "passed",
            "artifact_path": art_rel,
            "artifact_sha256": actual_sha,
            "signer_key_id": "k1"
        });
        fs::write(&ev_path, serde_json::to_string(&good_rec).unwrap()).unwrap();
        let mut anchors_ok = anchors.clone();
        anchors_ok.signers.get_mut("k1").unwrap().expires_at_epoch = Some(20);
        let ctx_ok = EvidenceCheckCtx {
            anchors: &anchors_ok,
            ..ctx
        };
        assert!(verify_signed_evidence_record(&req, ev_rel, &ctx_ok).is_empty());
    }
}
