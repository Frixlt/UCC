// SPDX-License-Identifier: GPL-3.0-or-later
//! Offline CLI verifier & signer for hybrid `ML-DSA-87 + Ed25519` (`schema_version = 3`)
//! evidence payloads used by `scripts/check_arch_docs.py` release-gate verification.

#![forbid(unsafe_code)]
#![deny(clippy::disallowed_types)]

use std::io::{self, Read};
use std::process::ExitCode;

use serde::Serialize;
use ucc_e6_registry::{
    decode_hex_fixed, verify_hybrid_detached, HybridSignature, MaintainerSigner,
    ED25519_PUBLIC_KEY_LEN,
};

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

fn take_arg(args: &[String], flag: &str) -> Result<String, String> {
    let pos = args
        .iter()
        .position(|a| a == flag)
        .ok_or_else(|| format!("missing required flag {flag}"))?;
    args.get(pos + 1)
        .cloned()
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn run(args: &[String]) -> Result<(), String> {
    let sub = args.get(1).map(String::as_str).unwrap_or("");
    match sub {
        "verify-hybrid" => {
            let ed_pk = take_arg(args, "--ed25519-pk")?;
            let ml_pk = take_arg(args, "--mldsa87-pk")?;
            let ed_sig = take_arg(args, "--ed25519-sig")?;
            let ml_sig = take_arg(args, "--mldsa87-sig")?;
            let payload = read_stdin_all()?;
            let sig = HybridSignature {
                ed25519_signature_hex: ed_sig,
                ml_dsa_87_signature_hex: ml_sig,
            };
            verify_hybrid_detached(&ed_pk, &ml_pk, &payload, &sig, "release-evidence")
                .map_err(|e| e.to_string())
        }
        "sign-hybrid" => {
            let ed_seed_hex = take_arg(args, "--ed25519-seed")?;
            let ml_seed_hex = take_arg(args, "--mldsa87-seed")?;
            let ed_seed = decode_hex_fixed::<ED25519_PUBLIC_KEY_LEN>(&ed_seed_hex, "ed25519-seed")
                .map_err(|e| e.to_string())?;
            let ml_seed =
                decode_hex_fixed::<32>(&ml_seed_hex, "mldsa87-seed").map_err(|e| e.to_string())?;
            let payload = read_stdin_all()?;
            let signer = MaintainerSigner::from_seed_bytes("cli-signer", ed_seed, ml_seed)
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
            println!("Usage: ucc-e6-verify <verify-hybrid|sign-hybrid> [flags]");
            Ok(())
        }
        _ => Err("usage: ucc-e6-verify <verify-hybrid|sign-hybrid> [flags]".to_string()),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("error: {msg}");
            ExitCode::FAILURE
        }
    }
}
