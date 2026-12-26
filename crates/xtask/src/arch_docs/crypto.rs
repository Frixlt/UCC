// SPDX-License-Identifier: GPL-3.0-or-later
//! Canonical payload serialization, composite key fingerprint, and `ucc-e6-verify` invocation.

use serde_json::Value;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const EVIDENCE_SIGNING_DOMAIN: &str = "UCC-RELEASE-EVIDENCE-V3";

fn lp_bytes(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + data.len());
    out.extend_from_slice(&(data.len() as u64).to_be_bytes());
    out.extend_from_slice(data);
    out
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let (chunks, rem) = s.as_bytes().as_chunks::<2>();
    if !rem.is_empty() {
        return None;
    }
    for pair in chunks {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn compute_hybrid_key_fingerprint(
    ed25519_pk_hex: &str,
    ml_dsa_87_pk_hex: &str,
) -> Result<String, String> {
    let ed = decode_hex(ed25519_pk_hex).ok_or_else(|| "invalid ed25519_pk_hex".to_string())?;
    let ml = decode_hex(ml_dsa_87_pk_hex).ok_or_else(|| "invalid ml_dsa_87_pk_hex".to_string())?;
    let mut payload = Vec::new();
    payload.extend_from_slice(&lp_bytes(b"ed25519"));
    payload.extend_from_slice(&ed);
    payload.extend_from_slice(&lp_bytes(b"ml-dsa-87"));
    payload.extend_from_slice(&ml);
    crate::sha256_hex(&payload).map_err(|e| e.to_string())
}

pub fn canonical_evidence_payload(record: &Value) -> Result<Vec<u8>, String> {
    let schema = record
        .get("schema_version")
        .and_then(Value::as_u64)
        .ok_or_else(|| "missing integer schema_version".to_string())?;
    let mut out = Vec::new();
    out.extend_from_slice(&lp_bytes(EVIDENCE_SIGNING_DOMAIN.as_bytes()));
    out.extend_from_slice(&(schema as u32).to_be_bytes());
    for field in [
        "signature_algorithm",
        "requirement_id",
        "target_release",
        "workflow",
        "status",
        "release_revision",
        "artifact_path",
        "artifact_sha256",
        "signer_key_id",
    ] {
        let val = record
            .get(field)
            .and_then(Value::as_str)
            .ok_or_else(|| format!("missing string field `{field}`"))?;
        out.extend_from_slice(&lp_bytes(val.as_bytes()));
    }
    for opt in [
        "tested_source_tree_sha",
        "target_triple",
        "component_digest",
        "tested_subject_sha256",
    ] {
        if let Some(val) = record.get(opt).and_then(Value::as_str) {
            out.extend_from_slice(&lp_bytes(opt.as_bytes()));
            out.extend_from_slice(&lp_bytes(val.as_bytes()));
        }
    }
    if let Some(sd) = record.get("subject_digests") {
        append_subject_digests(&mut out, sd);
    }
    Ok(out)
}

fn append_subject_digests(out: &mut Vec<u8>, sd: &Value) {
    out.extend_from_slice(&lp_bytes(b"subject_digests"));
    if let Some(arr) = sd.as_array() {
        out.extend_from_slice(&lp_bytes(b"list"));
        out.extend_from_slice(&(arr.len() as u64).to_be_bytes());
        let mut items: Vec<String> = arr.iter().map(value_to_py_str).collect();
        items.sort();
        for item in items {
            out.extend_from_slice(&lp_bytes(item.as_bytes()));
        }
    } else if let Some(obj) = sd.as_object() {
        out.extend_from_slice(&lp_bytes(b"dict"));
        out.extend_from_slice(&(obj.len() as u64).to_be_bytes());
        let mut keys: Vec<&String> = obj.keys().collect();
        keys.sort();
        for k in keys {
            out.extend_from_slice(&lp_bytes(k.as_bytes()));
            if let Some(v) = obj.get(k) {
                out.extend_from_slice(&lp_bytes(value_to_py_str(v).as_bytes()));
            }
        }
    }
}

fn value_to_py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

// Locates the ucc-e6-verify binary before spawning it as a subprocess.
#[allow(clippy::disallowed_methods)]
pub fn resolve_pqc_verifier(repo_root: &Path, explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return p.is_file().then(|| p.to_path_buf());
    }
    if let Ok(env_val) = std::env::var("UCC_E6_VERIFY_BIN") {
        let trimmed = env_val.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            return p.is_file().then_some(p);
        }
    }
    let ext = std::env::consts::EXE_SUFFIX;
    for rel in [
        format!("tools/target/sim-mode-a/ucc-e6-verify{ext}"),
        format!("tools/target/release/ucc-e6-verify{ext}"),
        format!("tools/target/debug/ucc-e6-verify{ext}"),
        format!("target/release/ucc-e6-verify{ext}"),
        format!("target/debug/ucc-e6-verify{ext}"),
    ] {
        let cand = repo_root.join(rel);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

pub fn verify_hybrid_pqc_signature(
    verifier: &Path,
    payload: &[u8],
    ed_pk: &str,
    ml_pk: &str,
    ed_sig: &str,
    ml_sig: &str,
) -> Result<(), String> {
    let mut child = Command::new(verifier)
        .args([
            "--ed25519-pk-hex",
            ed_pk,
            "--ml-dsa-87-pk-hex",
            ml_pk,
            "--ed25519-sig-hex",
            ed_sig,
            "--ml-dsa-87-sig-hex",
            ml_sig,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn ucc-e6-verify: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(payload)
            .map_err(|e| format!("failed to write payload to ucc-e6-verify: {e}"))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("failed waiting on ucc-e6-verify: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "ucc-e6-verify rejected signature: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}
