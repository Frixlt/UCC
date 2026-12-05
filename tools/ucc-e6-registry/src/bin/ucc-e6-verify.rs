// SPDX-License-Identifier: GPL-3.0-or-later
//! Offline CLI verifier & signer for hybrid `ML-DSA-87 + Ed25519` (`schema_version = 3`)
//! evidence payloads used by `scripts/check_arch_docs.py` release-gate verification.

#![forbid(unsafe_code)]
#![deny(clippy::disallowed_types)]

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{self, Read};
use std::process::ExitCode;

use serde::Serialize;
use ucc_e6_registry::{
    decode_hex_fixed, verify_hybrid_detached, HybridSignature, MaintainerSigner,
    ED25519_PUBLIC_KEY_LEN,
};
use zeroize::Zeroizing;

#[derive(Serialize)]
struct SignedOutput {
    ed25519_public_key_hex: String,
    ml_dsa_87_public_key_hex: String,
    key_fingerprint_sha256: String,
    ed25519_signature_hex: String,
    ml_dsa_87_signature_hex: String,
}

fn read_stdin_all() -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    io::stdin()
        .read_to_end(&mut buf)
        .map_err(|e| format!("failed to read stdin: {e}"))?;
    Ok(buf)
}

fn parse_flags(args: &[String], allowed: &[&str]) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    let mut i = 0usize;
    while i < args.len() {
        let flag = args[i].as_str();
        if !allowed.contains(&flag) {
            return Err(format!("unknown or unexpected argument: {flag}"));
        }
        let val = args
            .get(i + 1)
            .ok_or_else(|| format!("missing value for {flag}"))?;
        if out.insert(flag.to_string(), val.clone()).is_some() {
            return Err(format!("duplicate flag: {flag}"));
        }
        i += 2;
    }
    Ok(out)
}

fn require_flag<'a>(flags: &'a BTreeMap<String, String>, flag: &str) -> Result<&'a str, String> {
    flags
        .get(flag)
        .map(String::as_str)
        .ok_or_else(|| format!("missing required flag {flag}"))
}

fn read_seed_secret(
    flags: &BTreeMap<String, String>,
    file_flag: &str,
    env_var: &str,
) -> Result<Zeroizing<[u8; 32]>, String> {
    let hex = if let Some(path) = flags.get(file_flag) {
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("failed to read {file_flag} `{path}`: {e}"))?;
        Zeroizing::new(raw.trim().to_string())
    } else if let Ok(val) = env::var(env_var) {
        Zeroizing::new(val.trim().to_string())
    } else {
        return Err(format!(
            "missing seed: provide {file_flag} <path> or env {env_var}"
        ));
    };
    let bytes =
        decode_hex_fixed::<ED25519_PUBLIC_KEY_LEN>(&hex, env_var).map_err(|e| e.to_string())?;
    Ok(Zeroizing::new(bytes))
}

fn run(args: &[String]) -> Result<(), String> {
    let sub = args.get(1).map(String::as_str).unwrap_or("");
    match sub {
        "verify-hybrid" => {
            let flags = parse_flags(
                &args[2..],
                &[
                    "--ed25519-pk",
                    "--mldsa87-pk",
                    "--ed25519-sig",
                    "--mldsa87-sig",
                ],
            )?;
            let ed_pk = require_flag(&flags, "--ed25519-pk")?;
            let ml_pk = require_flag(&flags, "--mldsa87-pk")?;
            let ed_sig = require_flag(&flags, "--ed25519-sig")?;
            let ml_sig = require_flag(&flags, "--mldsa87-sig")?;
            let payload = read_stdin_all()?;
            let sig = HybridSignature {
                ed25519_signature_hex: ed_sig.to_string(),
                ml_dsa_87_signature_hex: ml_sig.to_string(),
            };
            verify_hybrid_detached(ed_pk, ml_pk, &payload, &sig, "release-evidence")
                .map_err(|e| e.to_string())
        }
        "sign-hybrid" => {
            let flags = parse_flags(&args[2..], &["--ed25519-seed-file", "--mldsa87-seed-file"])?;
            let ed_seed =
                read_seed_secret(&flags, "--ed25519-seed-file", "UCC_E6_ED25519_SEED_HEX")?;
            let ml_seed =
                read_seed_secret(&flags, "--mldsa87-seed-file", "UCC_E6_MLDSA87_SEED_HEX")?;
            let payload = read_stdin_all()?;
            let signer = MaintainerSigner::from_seed_bytes("cli-signer", *ed_seed, *ml_seed)
                .map_err(|e| e.to_string())?;
            let sig = signer
                .sign_payload_hybrid(&payload)
                .map_err(|e| e.to_string())?;
            let out = SignedOutput {
                ed25519_public_key_hex: signer.ed25519_public_key_hex(),
                ml_dsa_87_public_key_hex: signer.ml_dsa_87_public_key_hex(),
                key_fingerprint_sha256: signer.key_fingerprint_sha256(),
                ed25519_signature_hex: sig.ed25519_signature_hex,
                ml_dsa_87_signature_hex: sig.ml_dsa_87_signature_hex,
            };
            let json = serde_json::to_string(&out).map_err(|e| e.to_string())?;
            println!("{json}");
            Ok(())
        }
        "--help" | "-h" => {
            if args.len() > 2 {
                return Err(format!("unexpected argument: {}", args[2]));
            }
            println!("Usage: ucc-e6-verify <verify-hybrid|sign-hybrid> [flags]");
            Ok(())
        }
        _ => Err("usage: ucc-e6-verify <verify-hybrid|sign-hybrid> [flags]".to_string()),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("error: {msg}");
            ExitCode::FAILURE
        }
    }
}
