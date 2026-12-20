// SPDX-License-Identifier: GPL-3.0-or-later
//! `ucc-e6-registry`: Hybrid Post-Quantum Signed E0–E6 Evidence & Provenance Registry
//! (`STAND.TRUSTED-E6`, `STAND.EVIDENCE`, `RFC_E6_HYBRID_PQC_SIGNATURES` — mandatory for v1.2.0 GA).
//!
//! Provides deterministic, pure-Rust, offline-first public-key verification of hardware and
//! simulation evidence records with:
//! - Mandatory **schema_version = 3** hybrid signatures (**ML-DSA-87** FIPS 204 via `ml-dsa` +
//!   **Ed25519** RFC 8032 via `ed25519-dalek`), requiring **both** signatures to verify (`AND`)
//! - Explicit algorithm binding (`"hybrid-ed25519-ml-dsa-87"`) and domain separation
//!   (`UCC-E6-RECORD-V3`, `UCC-E6-BUNDLE-V3`, `UCC-E6-UPGRADE-V2-TO-V3`) inside every length-prefixed
//!   canonical payload, with strictly fixed FIPS 204 empty context `ctx = b""`
//! - Strictly separated offline maintainer signing (`MaintainerSigner`, redacted `Debug`, zeroized
//!   on drop) and runtime public-key verification (`TrustedE6Registry` holding only public trust
//!   anchors, zero secrets)
//! - Key lifecycle management: registration (rejecting weak/duplicate Ed25519 or ML-DSA-87 keys),
//!   expiry (`expires_at_epoch`), capability scope (`allowed_capability_prefixes`; scoped keys
//!   cannot sign bundles), rotation (`RotatedOut` + `export_rotation_handoff_bundle`), and
//!   immediate `Revoked` invalidation + record purge
//! - Fail-closed anti-downgrade: legacy `schema_version = 1` (HMAC) and `schema_version = 2`
//!   (Ed25519-only) bundles are rejected; durable `(min_schema_version, last_registry_epoch)` floor
//!   persists across cold boots; explicit `UpgradeBundleV2ToV3` continuity envelope preserves
//!   historical v2 revocations without stripping them

#![forbid(unsafe_code)]
#![deny(clippy::disallowed_types)]

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use ed25519_dalek::{
    Signature as Ed25519Signature, Signer as Ed25519Signer, SigningKey as Ed25519SigningKey,
    VerifyingKey as Ed25519VerifyingKey,
};
use ml_dsa::{
    EncodedVerifyingKey as MlDsaEncodedVerifyingKey, Keypair as _, MlDsa87, Seed as MlDsaSeed,
    Signature as MlDsaSignature, SigningKey as MlDsaSigningKey, VerifyingKey as MlDsaVerifyingKey,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use ucc_sim_runtime::{digest_to_hex, sha256};
use zeroize::Zeroizing;

/// Schema version for serialized [`RegistryBundle`] payloads (mandatory for v1.2.0 GA).
///
/// Version 3 mandates hybrid `ML-DSA-87 + Ed25519` public-key verification; legacy version 1
/// (HMAC-SHA256) and version 2 (Ed25519-only) bundles are rejected fail-closed.
pub const E6_REGISTRY_SCHEMA_VERSION: u32 = 3;

/// Fixed byte length of an RFC 8032 Ed25519 public key.
pub const ED25519_PUBLIC_KEY_LEN: usize = 32;
/// Fixed byte length of an RFC 8032 Ed25519 signature.
pub const ED25519_SIGNATURE_LEN: usize = 64;
/// Fixed byte length of a NIST FIPS 204 ML-DSA-87 public key.
pub const ML_DSA_87_PUBLIC_KEY_LEN: usize = 2592;
/// Fixed byte length of a NIST FIPS 204 ML-DSA-87 signature.
pub const ML_DSA_87_SIGNATURE_LEN: usize = 4627;

/// Strictly fixed FIPS 204 empty context (`ctx = b""`) for cross-backend interoperability.
/// Domain separation is enforced inside the canonical payload via `UCC-E6-*-V3` prefixes.
pub const ML_DSA_87_CONTEXT: &[u8] = b"";

/// Maximum byte size accepted when reading a persisted [`DurableTrustFloor`] file (1 MiB).
pub const MAX_TRUST_FLOOR_BYTES: usize = 1024 * 1024;

/// Maximum byte size accepted when deserializing a [`RegistryBundle`] JSON payload (16 MiB).
pub const MAX_BUNDLE_JSON_BYTES: usize = 16 * 1024 * 1024;

/// Canonical length-prefixed domain separator for [`SignedEvidenceRecord`] payloads.
pub const RECORD_SIGNING_DOMAIN: &str = "UCC-E6-RECORD-V3";
/// Canonical length-prefixed domain separator for [`RegistryBundle`] payloads.
pub const BUNDLE_SIGNING_DOMAIN: &str = "UCC-E6-BUNDLE-V3";
/// Canonical length-prefixed domain separator for [`UpgradeBundleV2ToV3`] payloads.
pub const UPGRADE_SIGNING_DOMAIN: &str = "UCC-E6-UPGRADE-V2-TO-V3";

/// Supported cryptographic signature algorithms for v3 E6 records and bundles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SignatureAlgorithm {
    /// Hybrid NIST FIPS 204 ML-DSA-87 + RFC 8032 Ed25519 signature (strict logical AND).
    #[serde(rename = "hybrid-ed25519-ml-dsa-87")]
    HybridEd25519MlDsa87,
}

impl SignatureAlgorithm {
    /// Canonical lowercase algorithm identifier bound into signing payloads.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HybridEd25519MlDsa87 => "hybrid-ed25519-ml-dsa-87",
        }
    }
}

/// Composite hybrid signature carrying both Ed25519 (64 B) and ML-DSA-87 (4627 B) signatures.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HybridSignature {
    /// Lowercase 128-hex (64-byte) RFC 8032 Ed25519 signature.
    pub ed25519_signature_hex: String,
    /// Lowercase 9254-hex (4627-byte) NIST FIPS 204 ML-DSA-87 signature.
    pub ml_dsa_87_signature_hex: String,
}

/// Provenance evidence tier (`E0` lowest .. `E6` highest hardware-signed proof).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum EvidenceLevel {
    E0 = 0,
    E1 = 1,
    E2 = 2,
    E3 = 3,
    E4 = 4,
    E5 = 5,
    E6 = 6,
}

/// Hardware applicability tuple binding an evidence record to exact platform identity.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HardwareApplicability {
    pub board_id: String,
    pub ec_model: String,
    pub firmware_revision: String,
    pub os_platform: String,
}

impl HardwareApplicability {
    /// Validates that all applicability fields are non-empty, trimmed, and free of control characters or `|`.
    pub fn validate(&self) -> Result<(), RegistryError> {
        for (field, val) in [
            ("board_id", &self.board_id),
            ("ec_model", &self.ec_model),
            ("firmware_revision", &self.firmware_revision),
            ("os_platform", &self.os_platform),
        ] {
            validate_identifier_field(field, val)?;
        }
        Ok(())
    }
}

/// Lifecycle state of a public signing key in the trusted registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum KeyStatus {
    /// Key is currently active and accepted for signing new records (and bundles if unrestricted).
    Active,
    /// Key was rotated out at `rotated_at_epoch`; valid only for historical records `<= rotated_at_epoch`.
    RotatedOut { rotated_at_epoch: u64 },
    /// Key is revoked; ALL records signed by this key fail verification immediately.
    Revoked { revoked_at_epoch: u64 },
}

/// Computes the canonical composite key fingerprint per RFC §2.2:
/// `SHA-256(lp("ed25519") || pk_ed25519 || lp("ml-dsa-87") || pk_mldsa87)`.
fn compute_hybrid_key_fingerprint_slices(ed25519_pk: &[u8], ml_dsa_87_pk: &[u8]) -> String {
    let mut buf = Vec::with_capacity(
        lp_len("ed25519".len()) + ed25519_pk.len() + lp_len("ml-dsa-87".len()) + ml_dsa_87_pk.len(),
    );
    push_lp_str(&mut buf, "ed25519");
    buf.extend_from_slice(ed25519_pk);
    push_lp_str(&mut buf, "ml-dsa-87");
    buf.extend_from_slice(ml_dsa_87_pk);
    digest_to_hex(&sha256(&buf))
}

pub fn compute_hybrid_key_fingerprint(
    ed25519_pk: &[u8; ED25519_PUBLIC_KEY_LEN],
    ml_dsa_87_pk: &[u8; ML_DSA_87_PUBLIC_KEY_LEN],
) -> String {
    compute_hybrid_key_fingerprint_slices(ed25519_pk, ml_dsa_87_pk)
}

/// Public trust-anchor metadata for a registered v3 composite (`ML-DSA-87 + Ed25519`) signing key.
///
/// Contains **only public material** — never private seeds or shared secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SigningKeyRecord {
    pub key_id: String,
    /// Lowercase 64-hex (32-byte) Ed25519 public verifying key.
    pub ed25519_public_key_hex: String,
    /// Lowercase 5184-hex (2592-byte) FIPS 204 ML-DSA-87 public verifying key.
    pub ml_dsa_87_public_key_hex: String,
    /// Composite SHA-256 fingerprint over `lp("ed25519") || pk_ed || lp("ml-dsa-87") || pk_ml`.
    pub key_fingerprint_sha256: String,
    pub owner_role: String,
    pub status: KeyStatus,
    pub created_at_epoch: u64,
    /// Optional inclusive expiry epoch. Records/bundles past `expires_at_epoch` are rejected.
    pub expires_at_epoch: Option<u64>,
    /// Optional capability ID prefix allowlist. Empty means unrestricted (authorized to sign bundles);
    /// non-empty restricts the key strictly to matching capabilities and forbids bundle signing.
    pub allowed_capability_prefixes: Vec<String>,
    pub revocation_reason: Option<String>,
}

impl SigningKeyRecord {
    /// Parses and validates both Ed25519 (rejecting weak/small-order keys) and ML-DSA-87 public
    /// keys, and verifies the composite SHA-256 fingerprint.
    pub fn verifying_keys(
        &self,
    ) -> Result<(Ed25519VerifyingKey, Box<MlDsaVerifyingKey<MlDsa87>>), RegistryError> {
        let ed_bytes = decode_hex_fixed::<ED25519_PUBLIC_KEY_LEN>(
            &self.ed25519_public_key_hex,
            "ed25519_public_key_hex",
        )?;
        let ml_bytes = decode_hex_fixed::<ML_DSA_87_PUBLIC_KEY_LEN>(
            &self.ml_dsa_87_public_key_hex,
            "ml_dsa_87_public_key_hex",
        )?;
        let computed_fp = compute_hybrid_key_fingerprint(&ed_bytes, &ml_bytes);
        if computed_fp != self.key_fingerprint_sha256 {
            return Err(RegistryError::FingerprintMismatch {
                key_id: self.key_id.clone(),
            });
        }
        let ed_vk = parse_canonical_ed25519_vk(&ed_bytes, &self.key_id)?;
        let ml_enc =
            MlDsaEncodedVerifyingKey::<MlDsa87>::try_from(ml_bytes.as_slice()).map_err(|_| {
                RegistryError::InvalidPublicKey {
                    key_id: self.key_id.clone(),
                }
            })?;
        let ml_vk = Box::new(MlDsaVerifyingKey::<MlDsa87>::decode(&ml_enc));
        Ok((ed_vk, ml_vk))
    }

    /// Validates key hex encoding, composite fingerprint, and canonical Ed25519 key
    /// without eagerly expanding the ML-DSA-87 NTT matrix.
    fn validate_public_key_material(&self) -> Result<(), RegistryError> {
        let ed_bytes = decode_hex_fixed::<ED25519_PUBLIC_KEY_LEN>(
            &self.ed25519_public_key_hex,
            "ed25519_public_key_hex",
        )?;
        let ml_bytes = decode_hex_fixed::<ML_DSA_87_PUBLIC_KEY_LEN>(
            &self.ml_dsa_87_public_key_hex,
            "ml_dsa_87_public_key_hex",
        )?;
        let computed_fp = compute_hybrid_key_fingerprint(&ed_bytes, &ml_bytes);
        if computed_fp != self.key_fingerprint_sha256 {
            return Err(RegistryError::FingerprintMismatch {
                key_id: self.key_id.clone(),
            });
        }
        let _ed_vk = parse_canonical_ed25519_vk(&ed_bytes, &self.key_id)?;
        let _ml_enc =
            MlDsaEncodedVerifyingKey::<MlDsa87>::try_from(ml_bytes.as_slice()).map_err(|_| {
                RegistryError::InvalidPublicKey {
                    key_id: self.key_id.clone(),
                }
            })?;
        Ok(())
    }

    /// Checks whether `capability_id` is authorized by this key's `allowed_capability_prefixes`.
    pub fn allows_capability(&self, capability_id: &str) -> bool {
        if self.allowed_capability_prefixes.is_empty() {
            return true;
        }
        self.allowed_capability_prefixes.iter().any(|prefix| {
            capability_id == prefix
                || capability_id
                    .strip_prefix(prefix.as_str())
                    .is_some_and(|rest| rest.starts_with('.'))
        })
    }

    /// Returns `true` iff this key is unrestricted and permitted to sign [`RegistryBundle`] snapshots.
    pub fn can_sign_bundles(&self) -> bool {
        self.allowed_capability_prefixes.is_empty()
    }
}

fn parse_canonical_ed25519_vk(
    ed_bytes: &[u8; ED25519_PUBLIC_KEY_LEN],
    key_id: &str,
) -> Result<Ed25519VerifyingKey, RegistryError> {
    // Reject non-canonical Ed25519 point encodings where y >= 2^255 - 19 (RFC 8032 §5.1.3).
    if (ed_bytes[31] & 0x7f) == 0x7f && ed_bytes[1..31] == [0xff; 30] && ed_bytes[0] >= 0xed {
        return Err(RegistryError::InvalidPublicKey {
            key_id: key_id.to_string(),
        });
    }
    let ed_vk =
        Ed25519VerifyingKey::from_bytes(ed_bytes).map_err(|_| RegistryError::InvalidPublicKey {
            key_id: key_id.to_string(),
        })?;
    if ed_vk.is_weak() {
        return Err(RegistryError::InvalidPublicKey {
            key_id: key_id.to_string(),
        });
    }
    Ok(ed_vk)
}

/// Verifies a detached hybrid `ML-DSA-87 + Ed25519` signature over `payload`.
///
/// Enforces strict logical `AND`: both RFC 8032 `Ed25519::verify_strict` and FIPS 204
/// `ML-DSA-87::verify_with_context(payload, b"", sig)` must succeed.
pub fn verify_hybrid_detached(
    ed25519_public_key_hex: &str,
    ml_dsa_87_public_key_hex: &str,
    payload: &[u8],
    sig: &HybridSignature,
    target: &str,
) -> Result<(), RegistryError> {
    let ed_pk_bytes = decode_hex_fixed::<ED25519_PUBLIC_KEY_LEN>(
        ed25519_public_key_hex,
        "ed25519_public_key_hex",
    )?;
    let ed_vk = parse_canonical_ed25519_vk(&ed_pk_bytes, target)?;
    let ml_pk_bytes = decode_hex_fixed::<ML_DSA_87_PUBLIC_KEY_LEN>(
        ml_dsa_87_public_key_hex,
        "ml_dsa_87_public_key_hex",
    )?;
    let ml_enc =
        MlDsaEncodedVerifyingKey::<MlDsa87>::try_from(ml_pk_bytes.as_slice()).map_err(|_| {
            RegistryError::InvalidPublicKey {
                key_id: target.to_string(),
            }
        })?;
    let ml_vk = Box::new(MlDsaVerifyingKey::<MlDsa87>::decode(&ml_enc));

    verify_with_parsed_keys(&ed_vk, &ml_vk, payload, sig, target)
}

fn verify_with_parsed_keys(
    ed_vk: &Ed25519VerifyingKey,
    ml_vk: &MlDsaVerifyingKey<MlDsa87>,
    payload: &[u8],
    sig: &HybridSignature,
    target: &str,
) -> Result<(), RegistryError> {
    let ed_sig = decode_ed25519_signature(&sig.ed25519_signature_hex, target)?;
    let ml_sig = decode_ml_dsa_87_signature(&sig.ml_dsa_87_signature_hex, target)?;

    // Strict logical AND: verify BOTH classical Ed25519 and post-quantum ML-DSA-87.
    let ed_ok = ed_vk.verify_strict(payload, &ed_sig).is_ok();
    let ml_ok = ml_vk.verify_with_context(payload, ML_DSA_87_CONTEXT, &ml_sig);
    if !ed_ok || !ml_ok {
        return Err(RegistryError::InvalidSignature {
            target: target.to_string(),
        });
    }
    Ok(())
}

/// Offline maintainer hybrid (`ML-DSA-87 + Ed25519`) signing handle.
///
/// Kept strictly separate from [`TrustedE6Registry`] so runtime verifiers never possess
/// signing material. `Debug` output redacts all private seed/key bytes, and underlying key
/// types zeroize on drop.
#[derive(Clone)]
pub struct MaintainerSigner {
    key_id: String,
    ed25519_signing_key: Ed25519SigningKey,
    ml_dsa_87_signing_key: Box<MlDsaSigningKey<MlDsa87>>,
    ed25519_public_key_hex: String,
    ml_dsa_87_public_key_hex: String,
    key_fingerprint_sha256: String,
}

impl fmt::Debug for MaintainerSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MaintainerSigner")
            .field("key_id", &self.key_id)
            .field("key_fingerprint_sha256", &self.key_fingerprint_sha256())
            .field("ed25519_signing_key", &"<redacted>")
            .field("ml_dsa_87_signing_key", &"<redacted>")
            .finish()
    }
}

impl MaintainerSigner {
    /// Constructs an offline hybrid maintainer signer from references to independent 32-byte
    /// Ed25519 and 32-byte FIPS 204 ML-DSA-87 seeds without copying caller-owned seed buffers
    /// by value across the API boundary.
    pub fn from_seed_refs(
        key_id: impl Into<String>,
        ed25519_seed: &[u8; 32],
        ml_dsa_87_seed: &[u8; 32],
    ) -> Result<Self, RegistryError> {
        let key_id = key_id.into();
        validate_identifier_field("key_id", &key_id)?;
        let mut ed_nonzero = 0u8;
        let mut ml_nonzero = 0u8;
        let mut diff = 0u8;
        for (&e, &m) in ed25519_seed.iter().zip(ml_dsa_87_seed.iter()) {
            ed_nonzero |= e;
            ml_nonzero |= m;
            diff |= e ^ m;
        }
        if ed_nonzero == 0 {
            return Err(RegistryError::InvalidField {
                field: "ed25519_seed".to_string(),
                reason: "ed25519_seed must not be all-zero".to_string(),
            });
        }
        if ml_nonzero == 0 {
            return Err(RegistryError::InvalidField {
                field: "ml_dsa_87_seed".to_string(),
                reason: "ml_dsa_87_seed must not be all-zero".to_string(),
            });
        }
        if diff == 0 {
            return Err(RegistryError::InvalidField {
                field: "ml_dsa_87_seed".to_string(),
                reason: "ed25519_seed and ml_dsa_87_seed must be independent (non-identical)"
                    .to_string(),
            });
        }
        let ed25519_signing_key = Ed25519SigningKey::from_bytes(ed25519_seed);
        let ml_seed = Zeroizing::new(MlDsaSeed::from(*ml_dsa_87_seed));
        let ml_dsa_87_signing_key = Box::new(MlDsaSigningKey::<MlDsa87>::from_seed(&ml_seed));
        let ed_pk = ed25519_signing_key.verifying_key().to_bytes();
        let ml_pk = ml_dsa_87_signing_key.verifying_key().encode();
        let ed25519_public_key_hex = encode_hex(&ed_pk);
        let ml_dsa_87_public_key_hex = encode_hex(ml_pk.as_slice());
        let key_fingerprint_sha256 =
            compute_hybrid_key_fingerprint_slices(&ed_pk, ml_pk.as_slice());
        Ok(Self {
            key_id,
            ed25519_signing_key,
            ml_dsa_87_signing_key,
            ed25519_public_key_hex,
            ml_dsa_87_public_key_hex,
            key_fingerprint_sha256,
        })
    }

    /// Constructs an offline hybrid maintainer signer from independent 32-byte Ed25519 and
    /// 32-byte FIPS 204 ML-DSA-87 seeds.
    pub fn from_seed_bytes(
        key_id: impl Into<String>,
        ed25519_seed: [u8; 32],
        ml_dsa_87_seed: [u8; 32],
    ) -> Result<Self, RegistryError> {
        let ed25519_seed = Zeroizing::new(ed25519_seed);
        let ml_dsa_87_seed = Zeroizing::new(ml_dsa_87_seed);
        Self::from_seed_refs(key_id, &ed25519_seed, &ml_dsa_87_seed)
    }

    pub fn key_id(&self) -> &str {
        &self.key_id
    }

    pub fn ed25519_public_key_hex(&self) -> String {
        self.ed25519_public_key_hex.clone()
    }

    pub fn ml_dsa_87_public_key_hex(&self) -> String {
        self.ml_dsa_87_public_key_hex.clone()
    }

    pub fn key_fingerprint_sha256(&self) -> String {
        self.key_fingerprint_sha256.clone()
    }

    /// Produces a deterministic hybrid (`Ed25519 + ML-DSA-87`, `ctx = b""`) signature over `payload`.
    pub fn sign_payload_hybrid(&self, payload: &[u8]) -> Result<HybridSignature, RegistryError> {
        let ed_sig = self.ed25519_signing_key.sign(payload);
        let ml_sig = self
            .ml_dsa_87_signing_key
            .expanded_key()
            .sign_deterministic(payload, ML_DSA_87_CONTEXT)
            .map_err(|_| RegistryError::InvalidSignature {
                target: self.key_id.clone(),
            })?;
        let ml_enc = ml_sig.encode();
        Ok(HybridSignature {
            ed25519_signature_hex: encode_hex(&ed_sig.to_bytes()),
            ml_dsa_87_signature_hex: encode_hex(ml_enc.as_slice()),
        })
    }

    /// Signs an evidence record offline using hybrid `ML-DSA-87 + Ed25519` over its canonical payload.
    #[allow(clippy::too_many_arguments)]
    pub fn sign_record(
        &self,
        record_id: impl Into<String>,
        capability_id: impl Into<String>,
        evidence_level: EvidenceLevel,
        applicability: HardwareApplicability,
        artifact_sha256: impl Into<String>,
        git_commit_sha: impl Into<String>,
        registry_epoch: u64,
        summary: impl Into<String>,
    ) -> Result<SignedEvidenceRecord, RegistryError> {
        let mut record = SignedEvidenceRecord {
            record_id: record_id.into(),
            capability_id: capability_id.into(),
            evidence_level,
            applicability,
            artifact_sha256: artifact_sha256.into(),
            git_commit_sha: git_commit_sha.into(),
            signer_key_id: self.key_id.clone(),
            registry_epoch,
            signature_algorithm: SignatureAlgorithm::HybridEd25519MlDsa87,
            signature: HybridSignature {
                ed25519_signature_hex: String::new(),
                ml_dsa_87_signature_hex: String::new(),
            },
            summary: summary.into(),
        };
        validate_record_fields(&record)?;
        let payload = record.canonical_signing_payload();
        record.signature = self.sign_payload_hybrid(&payload)?;
        Ok(record)
    }

    /// Signs a [`RegistryBundle`] snapshot offline using hybrid `ML-DSA-87 + Ed25519`.
    pub fn sign_bundle(
        &self,
        registry_epoch: u64,
        keys: BTreeMap<String, SigningKeyRecord>,
        records: BTreeMap<String, SignedEvidenceRecord>,
    ) -> Result<RegistryBundle, RegistryError> {
        let mut bundle = RegistryBundle {
            schema_version: E6_REGISTRY_SCHEMA_VERSION,
            registry_epoch,
            keys,
            records,
            bundle_signer_key_id: self.key_id.clone(),
            signature_algorithm: SignatureAlgorithm::HybridEd25519MlDsa87,
            bundle_signature: HybridSignature {
                ed25519_signature_hex: String::new(),
                ml_dsa_87_signature_hex: String::new(),
            },
        };
        let payload = bundle.canonical_signing_payload();
        bundle.bundle_signature = self.sign_payload_hybrid(&payload)?;
        Ok(bundle)
    }
}

/// Signed provenance evidence record for a single capability (v3 hybrid PQC).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedEvidenceRecord {
    pub record_id: String,
    pub capability_id: String,
    pub evidence_level: EvidenceLevel,
    pub applicability: HardwareApplicability,
    pub artifact_sha256: String,
    pub git_commit_sha: String,
    pub signer_key_id: String,
    pub registry_epoch: u64,
    pub signature_algorithm: SignatureAlgorithm,
    pub signature: HybridSignature,
    pub summary: String,
}

#[inline]
fn lp_len(len: usize) -> usize {
    8 + len
}

fn push_lp_bytes(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
    buf.extend_from_slice(bytes);
}

fn push_lp_str(buf: &mut Vec<u8>, s: &str) {
    push_lp_bytes(buf, s.as_bytes());
}

impl SignedEvidenceRecord {
    fn canonical_signing_payload_len(&self) -> usize {
        lp_len(RECORD_SIGNING_DOMAIN.len())
            + lp_len(self.signature_algorithm.as_str().len())
            + lp_len(self.record_id.len())
            + lp_len(self.capability_id.len())
            + 1
            + lp_len(self.applicability.board_id.len())
            + lp_len(self.applicability.ec_model.len())
            + lp_len(self.applicability.firmware_revision.len())
            + lp_len(self.applicability.os_platform.len())
            + lp_len(self.artifact_sha256.len())
            + lp_len(self.git_commit_sha.len())
            + lp_len(self.signer_key_id.len())
            + 8
            + lp_len(self.summary.len())
    }

    fn write_canonical_signing_payload(&self, out: &mut Vec<u8>) {
        push_lp_str(out, RECORD_SIGNING_DOMAIN);
        push_lp_str(out, self.signature_algorithm.as_str());
        push_lp_str(out, &self.record_id);
        push_lp_str(out, &self.capability_id);
        out.push(self.evidence_level as u8);
        push_lp_str(out, &self.applicability.board_id);
        push_lp_str(out, &self.applicability.ec_model);
        push_lp_str(out, &self.applicability.firmware_revision);
        push_lp_str(out, &self.applicability.os_platform);
        push_lp_str(out, &self.artifact_sha256);
        push_lp_str(out, &self.git_commit_sha);
        push_lp_str(out, &self.signer_key_id);
        out.extend_from_slice(&self.registry_epoch.to_be_bytes());
        push_lp_str(out, &self.summary);
    }

    pub fn canonical_signing_payload(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.canonical_signing_payload_len());
        self.write_canonical_signing_payload(&mut out);
        out
    }
}

/// Serializable, hybrid-signed (`ML-DSA-87 + Ed25519`) registry bundle for offline transport and
/// anti-rollback verification (`schema_version = 3`).
fn deserialize_btree_map_no_duplicates<'de, D, V>(
    deserializer: D,
) -> Result<BTreeMap<String, V>, D::Error>
where
    D: serde::Deserializer<'de>,
    V: Deserialize<'de>,
{
    struct NoDupMapVisitor<V>(std::marker::PhantomData<V>);
    impl<'de, V: Deserialize<'de>> serde::de::Visitor<'de> for NoDupMapVisitor<V> {
        type Value = BTreeMap<String, V>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a JSON object with unique keys")
        }
        fn visit_map<M>(self, mut access: M) -> Result<Self::Value, M::Error>
        where
            M: serde::de::MapAccess<'de>,
        {
            let mut map = BTreeMap::new();
            while let Some((k, v)) = access.next_entry::<String, V>()? {
                match map.entry(k) {
                    std::collections::btree_map::Entry::Vacant(e) => {
                        e.insert(v);
                    }
                    std::collections::btree_map::Entry::Occupied(e) => {
                        return Err(serde::de::Error::custom(format!(
                            "duplicate JSON object key `{}`",
                            e.key()
                        )));
                    }
                }
            }
            Ok(map)
        }
    }
    deserializer.deserialize_map(NoDupMapVisitor(std::marker::PhantomData))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegistryBundle {
    pub schema_version: u32,
    pub registry_epoch: u64,
    #[serde(deserialize_with = "deserialize_btree_map_no_duplicates")]
    pub keys: BTreeMap<String, SigningKeyRecord>,
    #[serde(deserialize_with = "deserialize_btree_map_no_duplicates")]
    pub records: BTreeMap<String, SignedEvidenceRecord>,
    pub bundle_signer_key_id: String,
    pub signature_algorithm: SignatureAlgorithm,
    pub bundle_signature: HybridSignature,
}

#[derive(Deserialize)]
struct SchemaProbe {
    schema_version: Option<u32>,
}

impl RegistryBundle {
    /// Deserializes a JSON registry bundle directly (rejecting unknown fields and legacy v1/HMAC
    /// or v2/Ed25519-only bundles fail-closed).
    pub fn from_json_str(json: &str) -> Result<Self, RegistryError> {
        if json.len() > MAX_BUNDLE_JSON_BYTES {
            return Err(RegistryError::MalformedBundleJson {
                reason: format!(
                    "registry bundle JSON ({} bytes) exceeds maximum allowed size of {MAX_BUNDLE_JSON_BYTES} bytes",
                    json.len()
                ),
            });
        }
        match serde_json::from_str::<Self>(json) {
            Ok(bundle) => {
                if bundle.schema_version != E6_REGISTRY_SCHEMA_VERSION {
                    return Err(RegistryError::UnsupportedSchemaVersion {
                        found: bundle.schema_version,
                        expected: E6_REGISTRY_SCHEMA_VERSION,
                    });
                }
                Ok(bundle)
            }
            Err(err) => {
                if err.is_data()
                    && json.trim_start().starts_with('{')
                    && json.contains(r#""schema_version""#)
                {
                    if let Ok(probe) = serde_json::from_str::<SchemaProbe>(json) {
                        if let Some(v) = probe.schema_version {
                            if v != E6_REGISTRY_SCHEMA_VERSION {
                                return Err(RegistryError::UnsupportedSchemaVersion {
                                    found: v,
                                    expected: E6_REGISTRY_SCHEMA_VERSION,
                                });
                            }
                        }
                    }
                }
                Err(RegistryError::MalformedBundleJson {
                    reason: err.to_string(),
                })
            }
        }
    }

    fn canonical_signing_payload_len(&self) -> usize {
        let mut len = 8
            + BUNDLE_SIGNING_DOMAIN.len()
            + 8
            + self.signature_algorithm.as_str().len()
            + 4
            + 8
            + 8
            + self.bundle_signer_key_id.len()
            + 8
            + 8;
        for (map_key, key_rec) in &self.keys {
            len += 8 + map_key.len() + key_record_canonical_len(key_rec);
        }
        for (map_key, rec) in &self.records {
            len += 8
                + map_key.len()
                + 8
                + rec.canonical_signing_payload_len()
                + 8
                + rec.signature.ed25519_signature_hex.len()
                + 8
                + rec.signature.ml_dsa_87_signature_hex.len();
        }
        len
    }

    pub fn canonical_signing_payload(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.canonical_signing_payload_len());
        push_lp_str(&mut out, BUNDLE_SIGNING_DOMAIN);
        push_lp_str(&mut out, self.signature_algorithm.as_str());
        out.extend_from_slice(&self.schema_version.to_be_bytes());
        out.extend_from_slice(&self.registry_epoch.to_be_bytes());
        push_lp_str(&mut out, &self.bundle_signer_key_id);

        out.extend_from_slice(&(self.keys.len() as u64).to_be_bytes());
        for (map_key, key_rec) in &self.keys {
            push_lp_str(&mut out, map_key);
            write_key_record_canonical(&mut out, key_rec);
        }

        out.extend_from_slice(&(self.records.len() as u64).to_be_bytes());
        for (map_key, rec) in &self.records {
            push_lp_str(&mut out, map_key);
            out.extend_from_slice(&(rec.canonical_signing_payload_len() as u64).to_be_bytes());
            rec.write_canonical_signing_payload(&mut out);
            push_lp_str(&mut out, &rec.signature.ed25519_signature_hex);
            push_lp_str(&mut out, &rec.signature.ml_dsa_87_signature_hex);
        }
        out
    }
}

fn key_record_canonical_len(key_rec: &SigningKeyRecord) -> usize {
    let mut len = 8
        + key_rec.key_id.len()
        + 8
        + key_rec.ed25519_public_key_hex.len()
        + 8
        + key_rec.ml_dsa_87_public_key_hex.len()
        + 8
        + key_rec.key_fingerprint_sha256.len()
        + 8
        + key_rec.owner_role.len()
        + key_status_canonical_len(key_rec.status)
        + 8
        + match key_rec.expires_at_epoch {
            None => 1,
            Some(_) => 9,
        }
        + 8;
    for prefix in &key_rec.allowed_capability_prefixes {
        len += 8 + prefix.len();
    }
    len += match &key_rec.revocation_reason {
        None => 1,
        Some(reason) => 1 + 8 + reason.len(),
    };
    len
}

fn key_status_canonical_len(status: KeyStatus) -> usize {
    match status {
        KeyStatus::Active => 1,
        KeyStatus::RotatedOut { .. } | KeyStatus::Revoked { .. } => 9,
    }
}

fn write_key_record_canonical(out: &mut Vec<u8>, key_rec: &SigningKeyRecord) {
    push_lp_str(out, &key_rec.key_id);
    push_lp_str(out, &key_rec.ed25519_public_key_hex);
    push_lp_str(out, &key_rec.ml_dsa_87_public_key_hex);
    push_lp_str(out, &key_rec.key_fingerprint_sha256);
    push_lp_str(out, &key_rec.owner_role);
    write_key_status_canonical(out, key_rec.status);
    out.extend_from_slice(&key_rec.created_at_epoch.to_be_bytes());
    match key_rec.expires_at_epoch {
        None => out.push(0),
        Some(exp) => {
            out.push(1);
            out.extend_from_slice(&exp.to_be_bytes());
        }
    }
    out.extend_from_slice(&(key_rec.allowed_capability_prefixes.len() as u64).to_be_bytes());
    for prefix in &key_rec.allowed_capability_prefixes {
        push_lp_str(out, prefix);
    }
    match &key_rec.revocation_reason {
        None => out.push(0),
        Some(reason) => {
            out.push(1);
            push_lp_str(out, reason);
        }
    }
}

fn write_key_status_canonical(out: &mut Vec<u8>, status: KeyStatus) {
    match status {
        KeyStatus::Active => out.push(0),
        KeyStatus::RotatedOut { rotated_at_epoch } => {
            out.push(1);
            out.extend_from_slice(&rotated_at_epoch.to_be_bytes());
        }
        KeyStatus::Revoked { revoked_at_epoch } => {
            out.push(2);
            out.extend_from_slice(&revoked_at_epoch.to_be_bytes());
        }
    }
}

#[cfg(all(unix, test))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum FloorUnixIoFault {
    None,
    DirOpenErr,
    DirSyncEio,
}

#[cfg(all(unix, test))]
std::thread_local! {
    static FLOOR_UNIX_IO_FAULT: std::cell::Cell<FloorUnixIoFault> =
        const { std::cell::Cell::new(FloorUnixIoFault::None) };
}

#[cfg(all(unix, test))]
fn set_floor_unix_io_fault(fault: FloorUnixIoFault) {
    FLOOR_UNIX_IO_FAULT.with(|c| c.set(fault));
}

#[cfg(all(unix, test))]
fn take_floor_unix_io_fault(expected: FloorUnixIoFault) -> bool {
    FLOOR_UNIX_IO_FAULT.with(|c| {
        if c.get() == expected {
            c.set(FloorUnixIoFault::None);
            true
        } else {
            false
        }
    })
}

/// Durable anti-downgrade floor persisted atomically across cold boots (RFC §2.3, `C05`/`C10`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DurableTrustFloor {
    pub min_schema_version: u32,
    pub last_registry_epoch: u64,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub retired_legacy_v2_key_ids: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub retired_legacy_v2_ed25519_keys: BTreeSet<String>,
}

impl DurableTrustFloor {
    /// Creates a new v3 trust floor at `last_registry_epoch`.
    pub fn new(min_schema_version: u32, last_registry_epoch: u64) -> Result<Self, RegistryError> {
        if min_schema_version < E6_REGISTRY_SCHEMA_VERSION {
            return Err(RegistryError::UnsupportedSchemaVersion {
                found: min_schema_version,
                expected: E6_REGISTRY_SCHEMA_VERSION,
            });
        }
        Ok(Self {
            min_schema_version,
            last_registry_epoch,
            retired_legacy_v2_key_ids: BTreeSet::new(),
            retired_legacy_v2_ed25519_keys: BTreeSet::new(),
        })
    }

    fn validate_fields(&self) -> Result<(), RegistryError> {
        if self.min_schema_version < E6_REGISTRY_SCHEMA_VERSION {
            return Err(RegistryError::UnsupportedSchemaVersion {
                found: self.min_schema_version,
                expected: E6_REGISTRY_SCHEMA_VERSION,
            });
        }
        for key_id in &self.retired_legacy_v2_key_ids {
            validate_identifier_field("retired_legacy_v2_key_ids", key_id)?;
        }
        for pk_hex in &self.retired_legacy_v2_ed25519_keys {
            let pk_bytes = decode_hex_fixed::<ED25519_PUBLIC_KEY_LEN>(
                pk_hex,
                "retired_legacy_v2_ed25519_keys",
            )?;
            let _ = parse_canonical_ed25519_vk(&pk_bytes, "retired_legacy_v2_ed25519_keys")?;
        }
        Ok(())
    }

    fn read_bounded_optional(path: &Path) -> Result<Option<String>, RegistryError> {
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(RegistryError::IoError {
                    reason: format!(
                        "refusing to follow symlink trust floor file {}",
                        path.display()
                    ),
                });
            }
            Ok(meta) => {
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
                    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                        return Err(RegistryError::IoError {
                            reason: format!(
                                "refusing to follow reparse point trust floor file {}",
                                path.display()
                            ),
                        });
                    }
                }
                #[cfg(not(windows))]
                let _ = meta;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(RegistryError::IoError {
                    reason: e.to_string(),
                });
            }
        }
        let mut opts = OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(unix_nofollow_nonblock_flags());
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let file = match opts.open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(RegistryError::IoError {
                    reason: e.to_string(),
                });
            }
        };
        let meta = file.metadata().map_err(|e| RegistryError::IoError {
            reason: e.to_string(),
        })?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
            if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(RegistryError::IoError {
                    reason: format!(
                        "refusing to follow reparse point trust floor file {}",
                        path.display()
                    ),
                });
            }
        }
        if !meta.is_file() {
            return Err(RegistryError::IoError {
                reason: format!("trust floor path {} is not a regular file", path.display()),
            });
        }
        let mut buf = Vec::new();
        file.take(MAX_TRUST_FLOOR_BYTES as u64 + 1)
            .read_to_end(&mut buf)
            .map_err(|e| RegistryError::IoError {
                reason: e.to_string(),
            })?;
        if buf.len() > MAX_TRUST_FLOOR_BYTES {
            return Err(RegistryError::IoError {
                reason: format!(
                    "trust floor file {} exceeds maximum allowed size of {MAX_TRUST_FLOOR_BYTES} bytes",
                    path.display()
                ),
            });
        }
        let raw = String::from_utf8(buf).map_err(|e| RegistryError::IoError {
            reason: format!(
                "trust floor file {} is not valid UTF-8: {e}",
                path.display()
            ),
        })?;
        Ok(Some(raw))
    }

    fn ensure_monotonic_over_existing(&self, path: &Path) -> Result<(), RegistryError> {
        let Some(existing_raw) = Self::read_bounded_optional(path)? else {
            return Ok(());
        };
        let existing: Self = serde_json::from_str(&existing_raw).map_err(|e| {
            RegistryError::MalformedBundleJson {
                reason: e.to_string(),
            }
        })?;
        existing.validate_fields()?;
        if self.min_schema_version < existing.min_schema_version {
            return Err(RegistryError::UnsupportedSchemaVersion {
                found: self.min_schema_version,
                expected: existing.min_schema_version,
            });
        }
        if self.last_registry_epoch < existing.last_registry_epoch {
            return Err(RegistryError::RollbackDetected {
                bundle_epoch: self.last_registry_epoch,
                current_epoch: existing.last_registry_epoch,
            });
        }
        if !self
            .retired_legacy_v2_key_ids
            .is_superset(&existing.retired_legacy_v2_key_ids)
        {
            return Err(RegistryError::TrustFloorRollback {
                field: "retired_legacy_v2_key_ids".to_string(),
            });
        }
        if !self
            .retired_legacy_v2_ed25519_keys
            .is_superset(&existing.retired_legacy_v2_ed25519_keys)
        {
            return Err(RegistryError::TrustFloorRollback {
                field: "retired_legacy_v2_ed25519_keys".to_string(),
            });
        }
        Ok(())
    }

    /// Atomically persists the floor to `path` under both a per-path in-process mutex and an
    /// OS-level exclusive sidecar file lock (`create_new` + `write` + `sync_all` + `rename` +
    /// parent dir `sync_all`).
    pub fn save_atomic(&self, path: &Path) -> Result<(), RegistryError> {
        type PathLockMap = Mutex<BTreeMap<PathBuf, Weak<Mutex<()>>>>;
        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
        static SAVE_LOCKS: OnceLock<PathLockMap> = OnceLock::new();
        self.validate_fields()?;
        let json = serde_json::to_string_pretty(self).map_err(|e| RegistryError::IoError {
            reason: e.to_string(),
        })?;
        if json.len() > MAX_TRUST_FLOOR_BYTES {
            return Err(RegistryError::IoError {
                reason: format!(
                    "serialized trust floor ({} bytes) exceeds maximum allowed size of {MAX_TRUST_FLOOR_BYTES} bytes",
                    json.len()
                ),
            });
        }
        let file_name = path.file_name().ok_or_else(|| RegistryError::IoError {
            reason: format!(
                "trust floor path {} does not have a valid file name",
                path.display()
            ),
        })?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let canonical_parent = fs::canonicalize(parent).map_err(|e| RegistryError::IoError {
            reason: format!(
                "failed to canonicalize parent directory {}: {e}",
                parent.display()
            ),
        })?;
        let canonical_target = canonical_parent.join(file_name);
        let mut lock_name = OsString::from(".");
        lock_name.push(file_name);
        lock_name.push(".lock");
        let lock_path = canonical_parent.join(&lock_name);
        let lock_key = lock_path.clone();
        let path_lock = {
            let table = SAVE_LOCKS.get_or_init(|| Mutex::new(BTreeMap::new()));
            let mut map = table.lock().unwrap_or_else(|e| e.into_inner());
            map.retain(|_, w| w.strong_count() > 0);
            if let Some(existing) = map.get(&lock_key).and_then(Weak::upgrade) {
                existing
            } else {
                let fresh = Arc::new(Mutex::new(()));
                map.insert(lock_key, Arc::downgrade(&fresh));
                fresh
            }
        };
        let _save_guard = path_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(meta) = fs::symlink_metadata(&lock_path) {
            if meta.file_type().is_symlink() {
                return Err(RegistryError::IoError {
                    reason: format!(
                        "refusing to follow symlink lock file {}",
                        lock_path.display()
                    ),
                });
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
                if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    return Err(RegistryError::IoError {
                        reason: format!(
                            "refusing to follow reparse point lock file {}",
                            lock_path.display()
                        ),
                    });
                }
            }
        }
        let mut lock_opts = OpenOptions::new();
        lock_opts
            .read(true)
            .write(true)
            .create(true)
            .truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            lock_opts.custom_flags(unix_nofollow_nonblock_flags());
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            lock_opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let lock_file = lock_opts
            .open(&lock_path)
            .map_err(|e| RegistryError::IoError {
                reason: format!("failed to open lock file {}: {e}", lock_path.display()),
            })?;
        let lock_meta = lock_file.metadata().map_err(|e| RegistryError::IoError {
            reason: format!("failed to stat lock file {}: {e}", lock_path.display()),
        })?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
            if lock_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(RegistryError::IoError {
                    reason: format!(
                        "refusing to follow reparse point lock file {}",
                        lock_path.display()
                    ),
                });
            }
        }
        if !lock_meta.is_file() {
            return Err(RegistryError::IoError {
                reason: format!("lock path {} is not a regular file", lock_path.display()),
            });
        }
        lock_file.lock().map_err(|e| RegistryError::IoError {
            reason: format!("failed to lock {}: {e}", lock_path.display()),
        })?;
        self.ensure_monotonic_over_existing(&canonical_target)?;
        let mut created: Option<(PathBuf, fs::File)> = None;
        for _ in 0..64 {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let mut tmp_name = OsString::from(".");
            tmp_name.push(file_name);
            tmp_name.push(format!(".tmp.{}.{nanos}.{seq}", std::process::id()));
            let candidate = canonical_parent.join(tmp_name);
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate)
            {
                Ok(file) => {
                    created = Some((candidate, file));
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(RegistryError::IoError {
                        reason: e.to_string(),
                    });
                }
            }
        }
        let (tmp_path, mut f) = created.ok_or_else(|| RegistryError::IoError {
            reason: format!(
                "exhausted temporary file retry attempts while saving {}",
                canonical_target.display()
            ),
        })?;
        let write_res: Result<(), RegistryError> = (|| {
            f.write_all(json.as_bytes())
                .map_err(|e| RegistryError::IoError {
                    reason: e.to_string(),
                })?;
            f.sync_all().map_err(|e| RegistryError::IoError {
                reason: e.to_string(),
            })?;
            Ok(())
        })();
        drop(f);
        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        #[cfg(unix)]
        let dir = {
            #[cfg(test)]
            if take_floor_unix_io_fault(FloorUnixIoFault::DirOpenErr) {
                let _ = fs::remove_file(&tmp_path);
                return Err(RegistryError::IoError {
                    reason: format!(
                        "pre-rename parent directory open failed for {}: injected I/O error",
                        canonical_parent.display()
                    ),
                });
            }
            match fs::File::open(&canonical_parent) {
                Ok(dir) => dir,
                Err(e) => {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(RegistryError::IoError {
                        reason: format!(
                            "pre-rename parent directory open failed for {}: {e}",
                            canonical_parent.display()
                        ),
                    });
                }
            }
        };
        if let Err(e) = fs::rename(&tmp_path, &canonical_target) {
            let _ = fs::remove_file(&tmp_path);
            return Err(RegistryError::IoError {
                reason: e.to_string(),
            });
        }
        #[cfg(unix)]
        {
            #[cfg(test)]
            if take_floor_unix_io_fault(FloorUnixIoFault::DirSyncEio) {
                return Err(RegistryError::DurabilityUncertain {
                    reason: format!(
                        "post-rename parent directory fsync failed for {}: injected EIO",
                        canonical_parent.display()
                    ),
                });
            }
            if let Err(e) = dir.sync_all() {
                if e.kind() != std::io::ErrorKind::Unsupported
                    && e.kind() != std::io::ErrorKind::InvalidInput
                {
                    return Err(RegistryError::DurabilityUncertain {
                        reason: format!(
                            "post-rename parent directory fsync failed for {}: {e}",
                            canonical_parent.display()
                        ),
                    });
                }
            }
        }
        drop(lock_file);
        Ok(())
    }

    /// Loads a persisted trust floor from `path` (fail-closed on malformed JSON, oversize, or downgrade).
    pub fn load(path: &Path) -> Result<Self, RegistryError> {
        let raw = Self::read_bounded_optional(path)?.ok_or_else(|| RegistryError::IoError {
            reason: format!("trust floor file {} not found", path.display()),
        })?;
        let floor: Self =
            serde_json::from_str(&raw).map_err(|e| RegistryError::MalformedBundleJson {
                reason: e.to_string(),
            })?;
        floor.validate_fields()?;
        Ok(floor)
    }
}

/// Historical v2 (Ed25519-only) key record preserved inside a `v2 -> v3` upgrade envelope so
/// prior revocations cannot be stripped during migration (RFC §2.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacySigningKeyRecordV2 {
    pub key_id: String,
    pub ed25519_public_key_hex: String,
    pub status: KeyStatus,
    pub created_at_epoch: u64,
    pub revocation_reason: Option<String>,
}

/// Versioned key record used strictly in [`UpgradeBundleV2ToV3`] migration envelopes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "version", rename_all = "lowercase")]
pub enum VersionedKeyRecord {
    V2(LegacySigningKeyRecordV2),
    V3(SigningKeyRecord),
}

/// Explicit `UCC-E6-UPGRADE-V2-TO-V3` continuity envelope (RFC §2.3).
///
/// Dual-signed by:
/// 1. The trusted unrestricted v2 Ed25519 key (proving continuity from the legacy root), AND
/// 2. The new v3 composite `ML-DSA-87 + Ed25519` key (self-attestation over both public keys).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpgradeBundleV2ToV3 {
    pub target_schema_version: u32,
    pub registry_epoch: u64,
    pub signature_algorithm: SignatureAlgorithm,
    #[serde(deserialize_with = "deserialize_btree_map_no_duplicates")]
    pub keys: BTreeMap<String, VersionedKeyRecord>,
    pub v2_continuity_signer_key_id: String,
    pub v2_continuity_ed25519_signature_hex: String,
    pub v3_self_attestation_key_id: String,
    pub v3_self_attestation_signature: HybridSignature,
}

impl UpgradeBundleV2ToV3 {
    /// Deserializes a JSON `v2 -> v3` upgrade bundle directly, enforcing the maximum JSON size
    /// limit (`MAX_BUNDLE_JSON_BYTES`), rejecting unknown or duplicate fields, and verifying
    /// `target_schema_version == E6_REGISTRY_SCHEMA_VERSION`.
    pub fn from_json_str(json: &str) -> Result<Self, RegistryError> {
        if json.len() > MAX_BUNDLE_JSON_BYTES {
            return Err(RegistryError::MalformedBundleJson {
                reason: format!(
                    "upgrade bundle JSON ({} bytes) exceeds maximum allowed size of {MAX_BUNDLE_JSON_BYTES} bytes",
                    json.len()
                ),
            });
        }
        let bundle: Self =
            serde_json::from_str(json).map_err(|err| RegistryError::MalformedBundleJson {
                reason: err.to_string(),
            })?;
        if bundle.target_schema_version != E6_REGISTRY_SCHEMA_VERSION {
            return Err(RegistryError::UnsupportedSchemaVersion {
                found: bundle.target_schema_version,
                expected: E6_REGISTRY_SCHEMA_VERSION,
            });
        }
        Ok(bundle)
    }

    /// Canonical byte payload covered by both the v2 continuity Ed25519 signature and the v3
    /// hybrid self-attestation signature.
    pub fn canonical_signing_payload(&self) -> Vec<u8> {
        let mut out = Vec::new();
        push_lp_str(&mut out, UPGRADE_SIGNING_DOMAIN);
        push_lp_str(&mut out, self.signature_algorithm.as_str());
        out.extend_from_slice(&self.target_schema_version.to_be_bytes());
        out.extend_from_slice(&self.registry_epoch.to_be_bytes());
        push_lp_str(&mut out, &self.v2_continuity_signer_key_id);
        push_lp_str(&mut out, &self.v3_self_attestation_key_id);
        out.extend_from_slice(&(self.keys.len() as u64).to_be_bytes());
        for (map_key, rec) in &self.keys {
            push_lp_str(&mut out, map_key);
            match rec {
                VersionedKeyRecord::V2(v2) => {
                    out.push(2);
                    push_lp_str(&mut out, &v2.key_id);
                    push_lp_str(&mut out, &v2.ed25519_public_key_hex);
                    write_key_status_canonical(&mut out, v2.status);
                    out.extend_from_slice(&v2.created_at_epoch.to_be_bytes());
                    match &v2.revocation_reason {
                        None => out.push(0),
                        Some(r) => {
                            out.push(1);
                            push_lp_str(&mut out, r);
                        }
                    }
                }
                VersionedKeyRecord::V3(v3) => {
                    out.push(3);
                    write_key_record_canonical(&mut out, v3);
                }
            }
        }
        out
    }

    /// Verifies a `v2 -> v3` upgrade envelope while enforcing continuity against all previously
    /// known legacy v2 key records in `known_v2_keys` so no known or revoked v2 key can be
    /// stripped from `self.keys` or downgraded from `Revoked`.
    pub fn verify_and_upgrade_with_known_v2(
        &self,
        expected_v2_anchor_key_id: &str,
        expected_v2_anchor_ed25519_pk_hex: &str,
        expected_v2_epoch: u64,
        known_v2_keys: &BTreeMap<String, LegacySigningKeyRecordV2>,
    ) -> Result<TrustedE6Registry, RegistryError> {
        let trusted_v2_key_id = expected_v2_anchor_key_id;
        let trusted_v2_ed25519_pk_hex = expected_v2_anchor_ed25519_pk_hex;
        let current_v2_epoch = expected_v2_epoch;
        if self.target_schema_version != E6_REGISTRY_SCHEMA_VERSION {
            return Err(RegistryError::UnsupportedSchemaVersion {
                found: self.target_schema_version,
                expected: E6_REGISTRY_SCHEMA_VERSION,
            });
        }
        if self.registry_epoch <= current_v2_epoch {
            return Err(RegistryError::RollbackDetected {
                bundle_epoch: self.registry_epoch,
                current_epoch: current_v2_epoch,
            });
        }
        if self.v2_continuity_signer_key_id != trusted_v2_key_id {
            return Err(RegistryError::UnknownKeyId {
                key_id: self.v2_continuity_signer_key_id.clone(),
            });
        }
        if let Some(known_anchor) = known_v2_keys.get(trusted_v2_key_id) {
            match known_anchor.status {
                KeyStatus::Active => {}
                KeyStatus::Revoked { revoked_at_epoch } => {
                    return Err(RegistryError::KeyRevoked {
                        key_id: trusted_v2_key_id.to_string(),
                        revoked_at_epoch,
                    });
                }
                KeyStatus::RotatedOut { .. } => {
                    return Err(RegistryError::KeyNotActive {
                        key_id: trusted_v2_key_id.to_string(),
                    });
                }
            }
        }

        // 1. Verify v2 continuity Ed25519 signature over canonical upgrade payload.
        let v2_pk_bytes = decode_hex_fixed::<ED25519_PUBLIC_KEY_LEN>(
            trusted_v2_ed25519_pk_hex,
            "trusted_v2_ed25519_pk_hex",
        )?;
        let v2_vk = parse_canonical_ed25519_vk(&v2_pk_bytes, trusted_v2_key_id)?;
        let v2_sig = decode_ed25519_signature(
            &self.v2_continuity_ed25519_signature_hex,
            "v2_to_v3_upgrade_continuity",
        )?;
        let payload = self.canonical_signing_payload();
        v2_vk
            .verify_strict(&payload, &v2_sig)
            .map_err(|_| RegistryError::InvalidSignature {
                target: "v2_to_v3_upgrade_continuity".to_string(),
            })?;

        // 2. Verify all contained v2/v3 key records and collect new v3 anchors.
        let mut v3_keys = BTreeMap::new();
        let mut seen_ed_pks = BTreeSet::new();
        let mut seen_ml_pks = BTreeSet::new();
        let mut saw_v2_anchor = false;
        let mut retired_legacy_v2_key_ids = BTreeSet::new();
        let mut retired_legacy_v2_ed25519_keys = BTreeSet::new();
        for (map_key, rec) in &self.keys {
            match rec {
                VersionedKeyRecord::V2(v2) => {
                    if map_key != &v2.key_id {
                        return Err(RegistryError::MapKeyMismatch {
                            map_key: map_key.clone(),
                            inner_id: v2.key_id.clone(),
                        });
                    }
                    validate_identifier_field("key_id", &v2.key_id)?;
                    let v2_rec_pk = decode_hex_fixed::<ED25519_PUBLIC_KEY_LEN>(
                        &v2.ed25519_public_key_hex,
                        "ed25519_public_key_hex",
                    )?;
                    let _ = parse_canonical_ed25519_vk(&v2_rec_pk, &v2.key_id)?;
                    if !seen_ed_pks.insert(v2.ed25519_public_key_hex.as_str()) {
                        return Err(RegistryError::DuplicatePublicKey {
                            public_key_hex: v2.ed25519_public_key_hex.clone(),
                        });
                    }
                    if v2.created_at_epoch == 0 || v2.created_at_epoch > current_v2_epoch {
                        return Err(RegistryError::IllegalKeyTransition {
                            key_id: v2.key_id.clone(),
                            reason: format!(
                                "invalid legacy v2 created_at_epoch {}",
                                v2.created_at_epoch
                            ),
                        });
                    }
                    match v2.status {
                        KeyStatus::Active => {
                            return Err(RegistryError::IllegalKeyTransition {
                                key_id: v2.key_id.clone(),
                                reason: "legacy v2 key must be RotatedOut or Revoked after upgrade"
                                    .to_string(),
                            });
                        }
                        KeyStatus::RotatedOut { rotated_at_epoch } => {
                            if rotated_at_epoch < v2.created_at_epoch
                                || rotated_at_epoch >= self.registry_epoch
                            {
                                return Err(RegistryError::IllegalKeyTransition {
                                    key_id: v2.key_id.clone(),
                                    reason: format!(
                                        "invalid legacy v2 rotated_at_epoch {rotated_at_epoch}"
                                    ),
                                });
                            }
                            if v2.revocation_reason.is_some() {
                                return Err(RegistryError::IllegalKeyTransition {
                                    key_id: v2.key_id.clone(),
                                    reason: "rotated v2 key cannot carry revocation_reason"
                                        .to_string(),
                                });
                            }
                        }
                        KeyStatus::Revoked { revoked_at_epoch } => {
                            if revoked_at_epoch < v2.created_at_epoch
                                || revoked_at_epoch > self.registry_epoch
                            {
                                return Err(RegistryError::IllegalKeyTransition {
                                    key_id: v2.key_id.clone(),
                                    reason: format!(
                                        "invalid legacy v2 revoked_at_epoch {revoked_at_epoch}"
                                    ),
                                });
                            }
                            match &v2.revocation_reason {
                                Some(reason) => validate_text_field("revocation_reason", reason)?,
                                None => {
                                    return Err(RegistryError::IllegalKeyTransition {
                                        key_id: v2.key_id.clone(),
                                        reason: "revoked v2 key must include revocation_reason"
                                            .to_string(),
                                    });
                                }
                            }
                        }
                    }
                    retired_legacy_v2_key_ids.insert(v2.key_id.clone());
                    retired_legacy_v2_ed25519_keys.insert(v2.ed25519_public_key_hex.clone());
                    if v2.key_id == trusted_v2_key_id {
                        if v2.ed25519_public_key_hex != trusted_v2_ed25519_pk_hex {
                            return Err(RegistryError::IllegalKeyTransition {
                                key_id: v2.key_id.clone(),
                                reason: "v2 anchor public key does not match trusted v2 root"
                                    .to_string(),
                            });
                        }
                        match v2.status {
                            KeyStatus::Revoked { revoked_at_epoch } => {
                                return Err(RegistryError::KeyRevoked {
                                    key_id: v2.key_id.clone(),
                                    revoked_at_epoch,
                                });
                            }
                            KeyStatus::RotatedOut { rotated_at_epoch }
                                if rotated_at_epoch >= current_v2_epoch => {}
                            KeyStatus::RotatedOut { rotated_at_epoch } => {
                                return Err(RegistryError::IllegalKeyTransition {
                                    key_id: v2.key_id.clone(),
                                    reason: format!(
                                        "v2 continuity anchor rotated_at_epoch {rotated_at_epoch} precedes current_v2_epoch {current_v2_epoch}"
                                    ),
                                });
                            }
                            KeyStatus::Active => {
                                return Err(RegistryError::IllegalKeyTransition {
                                    key_id: v2.key_id.clone(),
                                    reason: "legacy v2 continuity anchor must not be Active"
                                        .to_string(),
                                });
                            }
                        }
                        saw_v2_anchor = true;
                    }
                }
                VersionedKeyRecord::V3(v3) => {
                    if map_key != &v3.key_id {
                        return Err(RegistryError::MapKeyMismatch {
                            map_key: map_key.clone(),
                            inner_id: v3.key_id.clone(),
                        });
                    }
                    if v3.created_at_epoch <= current_v2_epoch {
                        return Err(RegistryError::IllegalKeyTransition {
                            key_id: v3.key_id.clone(),
                            reason: format!(
                                "new v3 key created_at_epoch {} must exceed legacy epoch {current_v2_epoch}",
                                v3.created_at_epoch
                            ),
                        });
                    }
                    if !seen_ed_pks.insert(v3.ed25519_public_key_hex.as_str()) {
                        return Err(RegistryError::DuplicatePublicKey {
                            public_key_hex: v3.ed25519_public_key_hex.clone(),
                        });
                    }
                    if !seen_ml_pks.insert(v3.ml_dsa_87_public_key_hex.as_str()) {
                        return Err(RegistryError::DuplicatePublicKey {
                            public_key_hex: v3.ml_dsa_87_public_key_hex.clone(),
                        });
                    }
                    validate_key_record(v3, self.registry_epoch)?;
                    v3_keys.insert(v3.key_id.clone(), v3.clone());
                }
            }
        }
        if !saw_v2_anchor {
            return Err(RegistryError::IllegalKeyTransition {
                key_id: trusted_v2_key_id.to_string(),
                reason: "upgrade envelope must retain historical v2 anchor status".to_string(),
            });
        }

        // Verify that no previously known/revoked legacy v2 key was stripped or downgraded.
        for (known_map_key, known_rec) in known_v2_keys {
            if known_map_key != &known_rec.key_id {
                return Err(RegistryError::MapKeyMismatch {
                    map_key: known_map_key.clone(),
                    inner_id: known_rec.key_id.clone(),
                });
            }
            match self.keys.get(known_map_key) {
                None => {
                    return Err(RegistryError::IllegalKeyTransition {
                        key_id: known_rec.key_id.clone(),
                        reason: "known legacy v2 key omitted from upgrade envelope".to_string(),
                    });
                }
                Some(VersionedKeyRecord::V3(_)) => {
                    return Err(RegistryError::IllegalKeyTransition {
                        key_id: known_rec.key_id.clone(),
                        reason: "known legacy v2 key replaced by v3 record in upgrade envelope"
                            .to_string(),
                    });
                }
                Some(VersionedKeyRecord::V2(incoming)) => {
                    if incoming.key_id != known_rec.key_id
                        || incoming.ed25519_public_key_hex != known_rec.ed25519_public_key_hex
                        || incoming.created_at_epoch != known_rec.created_at_epoch
                    {
                        return Err(RegistryError::IllegalKeyTransition {
                            key_id: known_rec.key_id.clone(),
                            reason:
                                "known legacy v2 key immutable metadata mutated in upgrade envelope"
                                    .to_string(),
                        });
                    }
                    match (known_rec.status, incoming.status) {
                        (KeyStatus::Active, KeyStatus::RotatedOut { rotated_at_epoch })
                            if rotated_at_epoch >= current_v2_epoch => {}
                        (KeyStatus::Active, KeyStatus::Revoked { revoked_at_epoch })
                            if revoked_at_epoch > current_v2_epoch => {}
                        (
                            KeyStatus::RotatedOut {
                                rotated_at_epoch: old_r,
                            },
                            KeyStatus::RotatedOut {
                                rotated_at_epoch: new_r,
                            },
                        ) if old_r == new_r => {}
                        (
                            KeyStatus::RotatedOut {
                                rotated_at_epoch: old_r,
                            },
                            KeyStatus::Revoked { revoked_at_epoch },
                        ) if revoked_at_epoch >= old_r && revoked_at_epoch > current_v2_epoch => {}
                        (
                            KeyStatus::Revoked {
                                revoked_at_epoch: old_r,
                            },
                            KeyStatus::Revoked {
                                revoked_at_epoch: new_r,
                            },
                        ) if old_r == new_r
                            && known_rec.revocation_reason == incoming.revocation_reason => {}
                        _ => {
                            return Err(RegistryError::IllegalKeyTransition {
                                key_id: known_rec.key_id.clone(),
                                reason: format!(
                                    "forbidden legacy v2 status transition {:?} -> {:?}",
                                    known_rec.status, incoming.status
                                ),
                            });
                        }
                    }
                }
            }
        }

        // 3. Verify v3 hybrid self-attestation signature from the new active unrestricted v3 key.
        let v3_attestor = v3_keys
            .get(&self.v3_self_attestation_key_id)
            .ok_or_else(|| RegistryError::UnknownKeyId {
                key_id: self.v3_self_attestation_key_id.clone(),
            })?;
        if v3_attestor.status != KeyStatus::Active {
            return Err(RegistryError::KeyNotActive {
                key_id: v3_attestor.key_id.clone(),
            });
        }
        if !v3_attestor.can_sign_bundles() {
            return Err(RegistryError::KeyScopeViolation {
                key_id: v3_attestor.key_id.clone(),
                capability_id: "<upgrade-v2-to-v3>".to_string(),
            });
        }
        if let Some(exp) = v3_attestor.expires_at_epoch {
            if self.registry_epoch > exp {
                return Err(RegistryError::KeyExpired {
                    key_id: v3_attestor.key_id.clone(),
                    expires_at_epoch: exp,
                    target_epoch: self.registry_epoch,
                });
            }
        }
        let (ed_vk, ml_vk) = v3_attestor.verifying_keys()?;
        verify_with_parsed_keys(
            &ed_vk,
            &ml_vk,
            &payload,
            &self.v3_self_attestation_signature,
            "v2_to_v3_upgrade_self_attestation",
        )?;

        Ok(TrustedE6Registry {
            registry_epoch: self.registry_epoch,
            min_schema_version: E6_REGISTRY_SCHEMA_VERSION,
            keys: v3_keys,
            records: BTreeMap::new(),
            retired_legacy_v2_key_ids,
            retired_legacy_v2_ed25519_keys,
        })
    }
}

/// Errors produced by [`TrustedE6Registry`] and [`MaintainerSigner`].
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum RegistryError {
    #[error("invalid field `{field}`: {reason}")]
    InvalidField { field: String, reason: String },

    #[error("signing key `{key_id}` already exists")]
    DuplicateKeyId { key_id: String },

    #[error("public key `{public_key_hex}` is already registered under another key_id")]
    DuplicatePublicKey { public_key_hex: String },

    #[error("signing key `{key_id}` not found in trust store")]
    UnknownKeyId { key_id: String },

    #[error("signing key `{key_id}` has an invalid or weak public key")]
    InvalidPublicKey { key_id: String },

    #[error("signing key `{key_id}` public key does not match its composite SHA-256 fingerprint")]
    FingerprintMismatch { key_id: String },

    #[error("signing key `{key_id}` is revoked (epoch {revoked_at_epoch})")]
    KeyRevoked {
        key_id: String,
        revoked_at_epoch: u64,
    },

    #[error("signing key `{key_id}` is not active (required for this operation)")]
    KeyNotActive { key_id: String },

    #[error(
        "signing key `{key_id}` expired at epoch {expires_at_epoch} (target epoch {target_epoch})"
    )]
    KeyExpired {
        key_id: String,
        expires_at_epoch: u64,
        target_epoch: u64,
    },

    #[error("signing key `{key_id}` is not authorized for `{capability_id}`")]
    KeyScopeViolation {
        key_id: String,
        capability_id: String,
    },

    #[error(
        "record `{record_id}` epoch {record_epoch} is outside valid window for key `{key_id}`"
    )]
    RecordEpochOutOfBounds {
        record_id: String,
        key_id: String,
        record_epoch: u64,
    },

    #[error("hybrid signature verification failed for `{target}`")]
    InvalidSignature { target: String },

    #[error(
        "anti-rollback violation: candidate epoch {bundle_epoch} violates monotonicity against current epoch {current_epoch}"
    )]
    RollbackDetected {
        bundle_epoch: u64,
        current_epoch: u64,
    },

    #[error("anti-rollback violation: trust floor cannot remove entries from `{field}`")]
    TrustFloorRollback { field: String },

    #[error(
        "unsupported bundle schema_version {found} (expected {expected}; legacy v1/HMAC and v2/Ed25519-only bundles are rejected fail-closed)"
    )]
    UnsupportedSchemaVersion { found: u32, expected: u32 },

    #[error("malformed bundle JSON: {reason}")]
    MalformedBundleJson { reason: String },

    #[error("registry epoch overflow at u64::MAX")]
    EpochOverflow,

    #[error("illegal key lifecycle transition for `{key_id}`: {reason}")]
    IllegalKeyTransition { key_id: String, reason: String },

    #[error("bundle map key `{map_key}` does not match inner identifier `{inner_id}`")]
    MapKeyMismatch { map_key: String, inner_id: String },

    #[error("evidence record `{record_id}` already exists")]
    DuplicateRecordId { record_id: String },

    #[error("trust floor I/O error: {reason}")]
    IoError { reason: String },

    #[error("trust floor durability uncertain after atomic replace: {reason}")]
    DurabilityUncertain { reason: String },
}

/// Runtime public-key verifier and monotonic state store for E0–E6 provenance records.
///
/// Holds **only public trust anchors** (`SigningKeyRecord` with composite Ed25519 + ML-DSA-87
/// public keys). Private signing keys never enter this struct.
#[derive(Debug, Clone)]
pub struct TrustedE6Registry {
    registry_epoch: u64,
    min_schema_version: u32,
    keys: BTreeMap<String, SigningKeyRecord>,
    records: BTreeMap<String, SignedEvidenceRecord>,
    retired_legacy_v2_key_ids: BTreeSet<String>,
    retired_legacy_v2_ed25519_keys: BTreeSet<String>,
}

impl Default for TrustedE6Registry {
    fn default() -> Self {
        Self {
            registry_epoch: 0,
            min_schema_version: E6_REGISTRY_SCHEMA_VERSION,
            keys: BTreeMap::new(),
            records: BTreeMap::new(),
            retired_legacy_v2_key_ids: BTreeSet::new(),
            retired_legacy_v2_ed25519_keys: BTreeSet::new(),
        }
    }
}

impl TrustedE6Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Initializes a cold-boot verifier constrained by a persisted [`DurableTrustFloor`].
    pub fn with_durable_floor(floor: DurableTrustFloor) -> Result<Self, RegistryError> {
        Self::with_durable_floor_and_anchors(floor, BTreeMap::new())
    }

    /// Initializes a cold-boot verifier from a persisted [`DurableTrustFloor`] and public trust
    /// anchors without incrementing `registry_epoch` or altering `created_at_epoch`, allowing
    /// subsequent valid bundles (`epoch > floor.last_registry_epoch`) to be verified cleanly.
    pub fn with_durable_floor_and_anchors(
        floor: DurableTrustFloor,
        anchors: BTreeMap<String, SigningKeyRecord>,
    ) -> Result<Self, RegistryError> {
        floor.validate_fields()?;
        let mut seen_ed_pks = BTreeSet::new();
        let mut seen_ml_pks = BTreeSet::new();
        for (map_key, key_rec) in &anchors {
            if map_key != &key_rec.key_id {
                return Err(RegistryError::MapKeyMismatch {
                    map_key: map_key.clone(),
                    inner_id: key_rec.key_id.clone(),
                });
            }
            if floor.retired_legacy_v2_key_ids.contains(&key_rec.key_id) {
                return Err(RegistryError::DuplicateKeyId {
                    key_id: key_rec.key_id.clone(),
                });
            }
            if floor
                .retired_legacy_v2_ed25519_keys
                .contains(&key_rec.ed25519_public_key_hex)
                || !seen_ed_pks.insert(key_rec.ed25519_public_key_hex.as_str())
            {
                return Err(RegistryError::DuplicatePublicKey {
                    public_key_hex: key_rec.ed25519_public_key_hex.clone(),
                });
            }
            if !seen_ml_pks.insert(key_rec.ml_dsa_87_public_key_hex.as_str()) {
                return Err(RegistryError::DuplicatePublicKey {
                    public_key_hex: key_rec.ml_dsa_87_public_key_hex.clone(),
                });
            }
            validate_key_record(key_rec, floor.last_registry_epoch)?;
        }
        Ok(Self {
            registry_epoch: floor.last_registry_epoch,
            min_schema_version: floor.min_schema_version,
            keys: anchors,
            records: BTreeMap::new(),
            retired_legacy_v2_key_ids: floor.retired_legacy_v2_key_ids,
            retired_legacy_v2_ed25519_keys: floor.retired_legacy_v2_ed25519_keys,
        })
    }

    /// Snapshots the current durable anti-downgrade floor for atomic persistence.
    pub fn durable_floor(&self) -> DurableTrustFloor {
        DurableTrustFloor {
            min_schema_version: self.min_schema_version,
            last_registry_epoch: self.registry_epoch,
            retired_legacy_v2_key_ids: self.retired_legacy_v2_key_ids.clone(),
            retired_legacy_v2_ed25519_keys: self.retired_legacy_v2_ed25519_keys.clone(),
        }
    }

    pub fn registry_epoch(&self) -> u64 {
        self.registry_epoch
    }

    pub fn min_schema_version(&self) -> u32 {
        self.min_schema_version
    }

    pub fn keys(&self) -> &BTreeMap<String, SigningKeyRecord> {
        &self.keys
    }

    pub fn records(&self) -> &BTreeMap<String, SignedEvidenceRecord> {
        &self.records
    }

    fn next_epoch(&self) -> Result<u64, RegistryError> {
        self.registry_epoch
            .checked_add(1)
            .ok_or(RegistryError::EpochOverflow)
    }

    fn ensure_unique_public_keys(
        &self,
        ed25519_public_key_hex: &str,
        ml_dsa_87_public_key_hex: &str,
    ) -> Result<(), RegistryError> {
        if self
            .retired_legacy_v2_ed25519_keys
            .contains(ed25519_public_key_hex)
            || self
                .keys
                .values()
                .any(|existing| existing.ed25519_public_key_hex == ed25519_public_key_hex)
        {
            return Err(RegistryError::DuplicatePublicKey {
                public_key_hex: ed25519_public_key_hex.to_string(),
            });
        }
        if self
            .keys
            .values()
            .any(|existing| existing.ml_dsa_87_public_key_hex == ml_dsa_87_public_key_hex)
        {
            return Err(RegistryError::DuplicatePublicKey {
                public_key_hex: ml_dsa_87_public_key_hex.to_string(),
            });
        }
        Ok(())
    }

    /// Registers a new active composite (`ML-DSA-87 + Ed25519`) public trust anchor, incrementing
    /// `registry_epoch`.
    #[allow(clippy::too_many_arguments)]
    pub fn register_public_key(
        &mut self,
        key_id: impl Into<String>,
        owner_role: impl Into<String>,
        ed25519_public_key_hex: impl Into<String>,
        ml_dsa_87_public_key_hex: impl Into<String>,
        expires_at_epoch: Option<u64>,
        allowed_capability_prefixes: Vec<String>,
    ) -> Result<&SigningKeyRecord, RegistryError> {
        let key_id = key_id.into();
        let owner_role = owner_role.into();
        let ed25519_public_key_hex = ed25519_public_key_hex.into();
        let ml_dsa_87_public_key_hex = ml_dsa_87_public_key_hex.into();

        validate_identifier_field("key_id", &key_id)?;
        validate_identifier_field("owner_role", &owner_role)?;
        for prefix in &allowed_capability_prefixes {
            validate_capability_prefix("allowed_capability_prefixes", prefix)?;
        }
        if self.keys.contains_key(&key_id) || self.retired_legacy_v2_key_ids.contains(&key_id) {
            return Err(RegistryError::DuplicateKeyId { key_id });
        }
        self.ensure_unique_public_keys(&ed25519_public_key_hex, &ml_dsa_87_public_key_hex)?;

        let next_epoch = self.next_epoch()?;
        if let Some(exp) = expires_at_epoch {
            if exp < next_epoch {
                return Err(RegistryError::InvalidField {
                    field: "expires_at_epoch".to_string(),
                    reason: format!("expiry epoch {exp} < created_at_epoch {next_epoch}"),
                });
            }
        }

        let key_fingerprint_sha256 = validate_and_fingerprint_public_keys(
            &key_id,
            &ed25519_public_key_hex,
            &ml_dsa_87_public_key_hex,
        )?;

        self.registry_epoch = next_epoch;
        let rec = SigningKeyRecord {
            key_id: key_id.clone(),
            ed25519_public_key_hex,
            ml_dsa_87_public_key_hex,
            key_fingerprint_sha256,
            owner_role,
            status: KeyStatus::Active,
            created_at_epoch: next_epoch,
            expires_at_epoch,
            allowed_capability_prefixes,
            revocation_reason: None,
        };
        match self.keys.entry(key_id) {
            std::collections::btree_map::Entry::Vacant(vacant) => Ok(vacant.insert(rec)),
            std::collections::btree_map::Entry::Occupied(occupied) => {
                Err(RegistryError::DuplicateKeyId {
                    key_id: occupied.key().clone(),
                })
            }
        }
    }

    /// Atomically rotates an active key to `RotatedOut` and activates a replacement composite
    /// (`ML-DSA-87 + Ed25519`) public key.
    #[allow(clippy::too_many_arguments)]
    pub fn rotate_key(
        &mut self,
        old_key_id: &str,
        new_key_id: impl Into<String>,
        new_owner_role: impl Into<String>,
        new_ed25519_public_key_hex: impl Into<String>,
        new_ml_dsa_87_public_key_hex: impl Into<String>,
        new_expires_at_epoch: Option<u64>,
        new_allowed_capability_prefixes: Vec<String>,
    ) -> Result<&SigningKeyRecord, RegistryError> {
        let new_key_id = new_key_id.into();
        let new_owner_role = new_owner_role.into();
        let new_ed25519_public_key_hex = new_ed25519_public_key_hex.into();
        let new_ml_dsa_87_public_key_hex = new_ml_dsa_87_public_key_hex.into();

        validate_identifier_field("new_key_id", &new_key_id)?;
        validate_identifier_field("new_owner_role", &new_owner_role)?;
        for prefix in &new_allowed_capability_prefixes {
            validate_capability_prefix("new_allowed_capability_prefixes", prefix)?;
        }
        if self.keys.contains_key(&new_key_id)
            || self.retired_legacy_v2_key_ids.contains(&new_key_id)
        {
            return Err(RegistryError::DuplicateKeyId { key_id: new_key_id });
        }
        self.ensure_unique_public_keys(&new_ed25519_public_key_hex, &new_ml_dsa_87_public_key_hex)?;

        let old_key = self
            .keys
            .get(old_key_id)
            .ok_or_else(|| RegistryError::UnknownKeyId {
                key_id: old_key_id.to_string(),
            })?;
        match old_key.status {
            KeyStatus::Active => {}
            KeyStatus::Revoked { revoked_at_epoch } => {
                return Err(RegistryError::KeyRevoked {
                    key_id: old_key_id.to_string(),
                    revoked_at_epoch,
                });
            }
            KeyStatus::RotatedOut { .. } => {
                return Err(RegistryError::KeyNotActive {
                    key_id: old_key_id.to_string(),
                });
            }
        }
        if let Some(exp) = old_key.expires_at_epoch {
            if self.registry_epoch > exp {
                return Err(RegistryError::KeyExpired {
                    key_id: old_key.key_id.clone(),
                    expires_at_epoch: exp,
                    target_epoch: self.registry_epoch,
                });
            }
        }

        let next_epoch = self.next_epoch()?;
        if let Some(exp) = new_expires_at_epoch {
            if exp < next_epoch {
                return Err(RegistryError::InvalidField {
                    field: "new_expires_at_epoch".to_string(),
                    reason: format!("expiry epoch {exp} < created_at_epoch {next_epoch}"),
                });
            }
        }

        let key_fingerprint_sha256 = validate_and_fingerprint_public_keys(
            &new_key_id,
            &new_ed25519_public_key_hex,
            &new_ml_dsa_87_public_key_hex,
        )?;

        let rotated_at = self.registry_epoch;
        self.registry_epoch = next_epoch;
        if let Some(old_mut) = self.keys.get_mut(old_key_id) {
            old_mut.status = KeyStatus::RotatedOut {
                rotated_at_epoch: rotated_at,
            };
        }
        let rec = SigningKeyRecord {
            key_id: new_key_id.clone(),
            ed25519_public_key_hex: new_ed25519_public_key_hex,
            ml_dsa_87_public_key_hex: new_ml_dsa_87_public_key_hex,
            key_fingerprint_sha256,
            owner_role: new_owner_role,
            status: KeyStatus::Active,
            created_at_epoch: next_epoch,
            expires_at_epoch: new_expires_at_epoch,
            allowed_capability_prefixes: new_allowed_capability_prefixes,
            revocation_reason: None,
        };
        match self.keys.entry(new_key_id) {
            std::collections::btree_map::Entry::Vacant(vacant) => Ok(vacant.insert(rec)),
            std::collections::btree_map::Entry::Occupied(occupied) => {
                Err(RegistryError::DuplicateKeyId {
                    key_id: occupied.key().clone(),
                })
            }
        }
    }

    /// Permanently revokes a key and purges all records signed by it so subsequent revocation
    /// bundles remain verifiable and propagate cleanly to clients.
    pub fn revoke_key(
        &mut self,
        key_id: &str,
        reason: impl Into<String>,
    ) -> Result<(), RegistryError> {
        let reason = reason.into();
        validate_text_field("reason", &reason)?;
        let key = self
            .keys
            .get(key_id)
            .ok_or_else(|| RegistryError::UnknownKeyId {
                key_id: key_id.to_string(),
            })?;
        if matches!(key.status, KeyStatus::Revoked { .. }) {
            return Err(RegistryError::IllegalKeyTransition {
                key_id: key_id.to_string(),
                reason: "key is already revoked".to_string(),
            });
        }
        let next_epoch = self.next_epoch()?;
        self.registry_epoch = next_epoch;
        if let Some(key_mut) = self.keys.get_mut(key_id) {
            key_mut.status = KeyStatus::Revoked {
                revoked_at_epoch: next_epoch,
            };
            key_mut.revocation_reason = Some(reason);
        }
        self.records.retain(|_, rec| rec.signer_key_id != key_id);
        Ok(())
    }

    /// Verifies a [`SignedEvidenceRecord`] strictly against active, non-expired public trust
    /// anchors at `self.registry_epoch`, consistent with [`Self::insert_verified_record`].
    pub fn verify_record(&self, record: &SignedEvidenceRecord) -> Result<(), RegistryError> {
        verify_record_against_keys(
            record,
            &self.keys,
            self.registry_epoch,
            RecordVerificationPolicy {
                allow_rotated_out: false,
                check_expiry_at_current_epoch: true,
            },
        )
    }

    /// Verifies a historical [`SignedEvidenceRecord`] against public trust anchors as of its
    /// signing epoch (`record.registry_epoch`), allowing keys that were later rotated out or
    /// expired after `record.registry_epoch` while still rejecting revoked keys and
    /// out-of-bounds epochs.
    pub fn verify_record_at_signing_epoch(
        &self,
        record: &SignedEvidenceRecord,
    ) -> Result<(), RegistryError> {
        verify_record_against_keys(
            record,
            &self.keys,
            self.registry_epoch,
            RecordVerificationPolicy {
                allow_rotated_out: true,
                check_expiry_at_current_epoch: false,
            },
        )
    }

    /// Verifies and inserts a new [`SignedEvidenceRecord`], requiring an active, non-expired key
    /// at `self.registry_epoch` (preventing backdating) and incrementing `registry_epoch` so
    /// every state mutation is protected against same-epoch rollback.
    pub fn insert_verified_record(
        &mut self,
        record: SignedEvidenceRecord,
    ) -> Result<(), RegistryError> {
        if self.records.contains_key(&record.record_id) {
            return Err(RegistryError::DuplicateRecordId {
                record_id: record.record_id,
            });
        }
        verify_record_against_keys(
            &record,
            &self.keys,
            self.registry_epoch,
            RecordVerificationPolicy {
                allow_rotated_out: false,
                check_expiry_at_current_epoch: true,
            },
        )?;
        let next_epoch = self.next_epoch()?;
        self.registry_epoch = next_epoch;
        self.records.insert(record.record_id.clone(), record);
        Ok(())
    }

    /// Exports a hybrid-signed [`RegistryBundle`] using an active, unrestricted offline [`MaintainerSigner`].
    pub fn export_signed_bundle(
        &self,
        signer: &MaintainerSigner,
    ) -> Result<RegistryBundle, RegistryError> {
        let key = self
            .keys
            .get(signer.key_id())
            .ok_or_else(|| RegistryError::UnknownKeyId {
                key_id: signer.key_id().to_string(),
            })?;
        match key.status {
            KeyStatus::Active => {}
            KeyStatus::Revoked { revoked_at_epoch } => {
                return Err(RegistryError::KeyRevoked {
                    key_id: signer.key_id().to_string(),
                    revoked_at_epoch,
                });
            }
            KeyStatus::RotatedOut { .. } => {
                return Err(RegistryError::KeyNotActive {
                    key_id: signer.key_id().to_string(),
                });
            }
        }
        if !key.can_sign_bundles() {
            return Err(RegistryError::KeyScopeViolation {
                key_id: key.key_id.clone(),
                capability_id: "<bundle>".to_string(),
            });
        }
        if let Some(exp) = key.expires_at_epoch {
            if self.registry_epoch > exp {
                return Err(RegistryError::KeyExpired {
                    key_id: key.key_id.clone(),
                    expires_at_epoch: exp,
                    target_epoch: self.registry_epoch,
                });
            }
        }
        if key.key_fingerprint_sha256 != signer.key_fingerprint_sha256() {
            return Err(RegistryError::FingerprintMismatch {
                key_id: key.key_id.clone(),
            });
        }
        signer.sign_bundle(self.registry_epoch, self.keys.clone(), self.records.clone())
    }

    /// Exports a key-rotation handoff [`RegistryBundle`] signed by the just-rotated-out
    /// unrestricted key so clients that only trust the previous key can verify the rotation.
    pub fn export_rotation_handoff_bundle(
        &self,
        old_signer: &MaintainerSigner,
    ) -> Result<RegistryBundle, RegistryError> {
        let key =
            self.keys
                .get(old_signer.key_id())
                .ok_or_else(|| RegistryError::UnknownKeyId {
                    key_id: old_signer.key_id().to_string(),
                })?;
        if !key.can_sign_bundles() {
            return Err(RegistryError::KeyScopeViolation {
                key_id: key.key_id.clone(),
                capability_id: "<bundle>".to_string(),
            });
        }
        match key.status {
            KeyStatus::RotatedOut { rotated_at_epoch }
                if rotated_at_epoch.checked_add(1) == Some(self.registry_epoch) => {}
            _ => {
                return Err(RegistryError::IllegalKeyTransition {
                    key_id: key.key_id.clone(),
                    reason: "handoff bundle requires key rotated at previous epoch".to_string(),
                });
            }
        }
        if !has_active_unexpired_bundle_signer(&self.keys, self.registry_epoch) {
            return Err(RegistryError::IllegalKeyTransition {
                key_id: key.key_id.clone(),
                reason: "handoff bundle requires at least one active unexpired unrestricted key"
                    .to_string(),
            });
        }
        if let Some(exp) = key.expires_at_epoch {
            if self.registry_epoch > exp {
                return Err(RegistryError::KeyExpired {
                    key_id: key.key_id.clone(),
                    expires_at_epoch: exp,
                    target_epoch: self.registry_epoch,
                });
            }
        }
        if key.key_fingerprint_sha256 != old_signer.key_fingerprint_sha256() {
            return Err(RegistryError::FingerprintMismatch {
                key_id: key.key_id.clone(),
            });
        }
        old_signer.sign_bundle(self.registry_epoch, self.keys.clone(), self.records.clone())
    }

    /// Verifies an incoming [`RegistryBundle`] against `self`'s existing public trust anchors
    /// without mutating `self`. Enforces `schema_version >= self.min_schema_version` (`3`),
    /// strictly increasing `bundle.registry_epoch > self.registry_epoch`, and both Ed25519 +
    /// ML-DSA-87 signatures.
    pub fn verify_bundle(&self, bundle: &RegistryBundle) -> Result<(), RegistryError> {
        if bundle.schema_version < self.min_schema_version {
            return Err(RegistryError::UnsupportedSchemaVersion {
                found: bundle.schema_version,
                expected: self.min_schema_version,
            });
        }
        if bundle.schema_version != E6_REGISTRY_SCHEMA_VERSION {
            return Err(RegistryError::UnsupportedSchemaVersion {
                found: bundle.schema_version,
                expected: E6_REGISTRY_SCHEMA_VERSION,
            });
        }
        if bundle.registry_epoch <= self.registry_epoch {
            return Err(RegistryError::RollbackDetected {
                bundle_epoch: bundle.registry_epoch,
                current_epoch: self.registry_epoch,
            });
        }

        // The bundle signer MUST already be a trusted, active, unrestricted, non-expired anchor in `self`.
        let trusted_signer = self.keys.get(&bundle.bundle_signer_key_id).ok_or_else(|| {
            RegistryError::UnknownKeyId {
                key_id: bundle.bundle_signer_key_id.clone(),
            }
        })?;
        match trusted_signer.status {
            KeyStatus::Active => {}
            KeyStatus::Revoked { revoked_at_epoch } => {
                return Err(RegistryError::KeyRevoked {
                    key_id: bundle.bundle_signer_key_id.clone(),
                    revoked_at_epoch,
                });
            }
            KeyStatus::RotatedOut { .. } => {
                return Err(RegistryError::KeyNotActive {
                    key_id: bundle.bundle_signer_key_id.clone(),
                });
            }
        }
        if !trusted_signer.can_sign_bundles() {
            return Err(RegistryError::KeyScopeViolation {
                key_id: trusted_signer.key_id.clone(),
                capability_id: "<bundle>".to_string(),
            });
        }
        if let Some(exp) = trusted_signer.expires_at_epoch {
            if bundle.registry_epoch > exp {
                return Err(RegistryError::KeyExpired {
                    key_id: trusted_signer.key_id.clone(),
                    expires_at_epoch: exp,
                    target_epoch: bundle.registry_epoch,
                });
            }
        }

        let (ed_vk, ml_vk) = trusted_signer.verifying_keys()?;
        let payload = bundle.canonical_signing_payload();
        verify_with_parsed_keys(
            &ed_vk,
            &ml_vk,
            &payload,
            &bundle.bundle_signature,
            &format!("bundle@{}", bundle.registry_epoch),
        )?;

        // Validate all key records, public-key uniqueness (both Ed25519 and ML-DSA-87), and
        // monotonic lifecycle transitions.
        let mut seen_ed_pks = BTreeSet::new();
        let mut seen_ml_pks = BTreeSet::new();
        let mut parsed_keys: BTreeMap<&str, ParsedKeyPair> = BTreeMap::new();
        parsed_keys.insert(bundle.bundle_signer_key_id.as_str(), (ed_vk, ml_vk));
        for (map_key, key_rec) in &bundle.keys {
            if map_key != &key_rec.key_id {
                return Err(RegistryError::MapKeyMismatch {
                    map_key: map_key.clone(),
                    inner_id: key_rec.key_id.clone(),
                });
            }
            if self.retired_legacy_v2_key_ids.contains(&key_rec.key_id) {
                return Err(RegistryError::DuplicateKeyId {
                    key_id: key_rec.key_id.clone(),
                });
            }
            if self
                .retired_legacy_v2_ed25519_keys
                .contains(&key_rec.ed25519_public_key_hex)
                || !seen_ed_pks.insert(key_rec.ed25519_public_key_hex.as_str())
            {
                return Err(RegistryError::DuplicatePublicKey {
                    public_key_hex: key_rec.ed25519_public_key_hex.clone(),
                });
            }
            if !seen_ml_pks.insert(key_rec.ml_dsa_87_public_key_hex.as_str()) {
                return Err(RegistryError::DuplicatePublicKey {
                    public_key_hex: key_rec.ml_dsa_87_public_key_hex.clone(),
                });
            }
            validate_key_record_metadata(key_rec, bundle.registry_epoch)?;
            if let Some(existing) = self.keys.get(map_key) {
                validate_key_transition(existing, key_rec, self.registry_epoch)?;
            } else {
                key_rec.validate_public_key_material()?;
                if key_rec.created_at_epoch <= self.registry_epoch {
                    return Err(RegistryError::IllegalKeyTransition {
                        key_id: key_rec.key_id.clone(),
                        reason: format!(
                            "new key created_at_epoch {} must exceed current registry epoch {}",
                            key_rec.created_at_epoch, self.registry_epoch
                        ),
                    });
                }
            }
        }
        if let Some(signer_in_bundle) = bundle.keys.get(&bundle.bundle_signer_key_id) {
            match signer_in_bundle.status {
                KeyStatus::Active => {}
                KeyStatus::RotatedOut { rotated_at_epoch }
                    if rotated_at_epoch.checked_add(1) == Some(bundle.registry_epoch) =>
                {
                    if !has_active_unexpired_bundle_signer(&bundle.keys, bundle.registry_epoch) {
                        return Err(RegistryError::IllegalKeyTransition {
                            key_id: bundle.bundle_signer_key_id.clone(),
                            reason: "rotation handoff bundle requires at least one active unexpired unrestricted key".to_string(),
                        });
                    }
                }
                KeyStatus::RotatedOut { rotated_at_epoch } => {
                    return Err(RegistryError::IllegalKeyTransition {
                        key_id: bundle.bundle_signer_key_id.clone(),
                        reason: format!(
                            "bundle signer rotated out at epoch {rotated_at_epoch}, cannot sign bundle@{}",
                            bundle.registry_epoch
                        ),
                    });
                }
                KeyStatus::Revoked { revoked_at_epoch } => {
                    return Err(RegistryError::KeyRevoked {
                        key_id: bundle.bundle_signer_key_id.clone(),
                        revoked_at_epoch,
                    });
                }
            }
        }
        for existing_key_id in self.keys.keys() {
            if !bundle.keys.contains_key(existing_key_id) {
                return Err(RegistryError::IllegalKeyTransition {
                    key_id: existing_key_id.clone(),
                    reason: "existing trust anchor removed from bundle".to_string(),
                });
            }
        }

        // Verify every evidence record against the candidate public-key set.
        let mut payload_buf = Vec::new();
        for (map_key, rec) in &bundle.records {
            if map_key != &rec.record_id {
                return Err(RegistryError::MapKeyMismatch {
                    map_key: map_key.clone(),
                    inner_id: rec.record_id.clone(),
                });
            }
            verify_record_against_keys_cached(
                rec,
                &bundle.keys,
                Some(&mut parsed_keys),
                &mut payload_buf,
                bundle.registry_epoch,
                RecordVerificationPolicy {
                    allow_rotated_out: true,
                    check_expiry_at_current_epoch: false,
                },
            )?;
        }

        Ok(())
    }

    /// Atomically verifies and applies a [`RegistryBundle`] update.
    pub fn apply_verified_bundle(&mut self, bundle: RegistryBundle) -> Result<(), RegistryError> {
        self.verify_bundle(&bundle)?;
        self.registry_epoch = bundle.registry_epoch;
        self.min_schema_version = self.min_schema_version.max(bundle.schema_version);
        self.keys = bundle.keys;
        self.records = bundle.records;
        Ok(())
    }

    /// Finds the highest-level currently valid verified evidence record matching
    /// `(capability_id, applicability)` at or above `min_level`.
    ///
    /// Records whose signing keys have been revoked or expired at `self.registry_epoch` are skipped.
    pub fn capability_coverage(
        &self,
        capability_id: &str,
        applicability: &HardwareApplicability,
        min_level: EvidenceLevel,
    ) -> Result<Option<&SignedEvidenceRecord>, RegistryError> {
        validate_capability_prefix("capability_id", capability_id)?;
        applicability.validate()?;

        let mut candidates: Vec<&SignedEvidenceRecord> = self
            .records
            .values()
            .filter(|rec| {
                if rec.capability_id != capability_id
                    || &rec.applicability != applicability
                    || rec.evidence_level < min_level
                {
                    return false;
                }
                if let Some(key) = self.keys.get(&rec.signer_key_id) {
                    if let Some(exp) = key.expires_at_epoch {
                        if self.registry_epoch > exp {
                            return false;
                        }
                    }
                }
                true
            })
            .collect();
        // Stable sort preserves ascending record_id tie-breaking within the same evidence level.
        candidates.sort_by_key(|rec| std::cmp::Reverse(rec.evidence_level));
        let mut payload_buf = Vec::new();
        let mut parsed_keys: BTreeMap<&str, ParsedKeyPair> = BTreeMap::new();
        for rec in candidates {
            if verify_record_against_keys_cached(
                rec,
                &self.keys,
                Some(&mut parsed_keys),
                &mut payload_buf,
                self.registry_epoch,
                RecordVerificationPolicy {
                    allow_rotated_out: true,
                    check_expiry_at_current_epoch: true,
                },
            )
            .is_ok()
            {
                return Ok(Some(rec));
            }
        }
        Ok(None)
    }
}

fn validate_and_fingerprint_public_keys(
    key_id: &str,
    ed25519_public_key_hex: &str,
    ml_dsa_87_public_key_hex: &str,
) -> Result<String, RegistryError> {
    let ed_bytes = decode_hex_fixed::<ED25519_PUBLIC_KEY_LEN>(
        ed25519_public_key_hex,
        "ed25519_public_key_hex",
    )?;
    let _ed_vk = parse_canonical_ed25519_vk(&ed_bytes, key_id)?;
    let ml_bytes = decode_hex_fixed::<ML_DSA_87_PUBLIC_KEY_LEN>(
        ml_dsa_87_public_key_hex,
        "ml_dsa_87_public_key_hex",
    )?;
    let _ml_enc =
        MlDsaEncodedVerifyingKey::<MlDsa87>::try_from(ml_bytes.as_slice()).map_err(|_| {
            RegistryError::InvalidPublicKey {
                key_id: key_id.to_string(),
            }
        })?;
    Ok(compute_hybrid_key_fingerprint(&ed_bytes, &ml_bytes))
}

fn has_active_unexpired_bundle_signer(
    keys: &BTreeMap<String, SigningKeyRecord>,
    target_epoch: u64,
) -> bool {
    keys.values().any(|k| {
        k.status == KeyStatus::Active
            && k.can_sign_bundles()
            && k.expires_at_epoch.is_none_or(|exp| target_epoch <= exp)
    })
}

type ParsedKeyPair = (Ed25519VerifyingKey, Box<MlDsaVerifyingKey<MlDsa87>>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RecordVerificationPolicy {
    allow_rotated_out: bool,
    check_expiry_at_current_epoch: bool,
}

fn verify_record_against_keys(
    record: &SignedEvidenceRecord,
    keys: &BTreeMap<String, SigningKeyRecord>,
    current_registry_epoch: u64,
    policy: RecordVerificationPolicy,
) -> Result<(), RegistryError> {
    let mut payload_buf = Vec::new();
    verify_record_against_keys_cached(
        record,
        keys,
        None,
        &mut payload_buf,
        current_registry_epoch,
        policy,
    )
}

fn verify_record_against_keys_cached<'a>(
    record: &SignedEvidenceRecord,
    keys: &'a BTreeMap<String, SigningKeyRecord>,
    parsed_keys: Option<&mut BTreeMap<&'a str, ParsedKeyPair>>,
    payload_buf: &mut Vec<u8>,
    current_registry_epoch: u64,
    policy: RecordVerificationPolicy,
) -> Result<(), RegistryError> {
    validate_record_fields(record)?;
    if record.registry_epoch > current_registry_epoch {
        return Err(RegistryError::RecordEpochOutOfBounds {
            record_id: record.record_id.clone(),
            key_id: record.signer_key_id.clone(),
            record_epoch: record.registry_epoch,
        });
    }

    let key = keys
        .get(&record.signer_key_id)
        .ok_or_else(|| RegistryError::UnknownKeyId {
            key_id: record.signer_key_id.clone(),
        })?;

    match key.status {
        KeyStatus::Revoked { revoked_at_epoch } => {
            return Err(RegistryError::KeyRevoked {
                key_id: key.key_id.clone(),
                revoked_at_epoch,
            });
        }
        KeyStatus::RotatedOut { rotated_at_epoch } => {
            if !policy.allow_rotated_out {
                return Err(RegistryError::KeyNotActive {
                    key_id: key.key_id.clone(),
                });
            }
            if record.registry_epoch > rotated_at_epoch {
                return Err(RegistryError::RecordEpochOutOfBounds {
                    record_id: record.record_id.clone(),
                    key_id: key.key_id.clone(),
                    record_epoch: record.registry_epoch,
                });
            }
        }
        KeyStatus::Active => {}
    }

    if record.registry_epoch < key.created_at_epoch {
        return Err(RegistryError::RecordEpochOutOfBounds {
            record_id: record.record_id.clone(),
            key_id: key.key_id.clone(),
            record_epoch: record.registry_epoch,
        });
    }

    if let Some(exp) = key.expires_at_epoch {
        let check_epoch = if policy.check_expiry_at_current_epoch {
            current_registry_epoch
        } else {
            record.registry_epoch
        };
        if check_epoch > exp {
            return Err(RegistryError::KeyExpired {
                key_id: key.key_id.clone(),
                expires_at_epoch: exp,
                target_epoch: check_epoch,
            });
        }
    }

    if !key.allows_capability(&record.capability_id) {
        return Err(RegistryError::KeyScopeViolation {
            key_id: key.key_id.clone(),
            capability_id: record.capability_id.clone(),
        });
    }

    payload_buf.clear();
    record.write_canonical_signing_payload(payload_buf);
    if let Some(cache) = parsed_keys {
        if !cache.contains_key(key.key_id.as_str()) {
            let parsed = key.verifying_keys()?;
            cache.insert(key.key_id.as_str(), parsed);
        }
        let (ed_vk, ml_vk) = &cache[key.key_id.as_str()];
        verify_with_parsed_keys(
            ed_vk,
            ml_vk,
            payload_buf,
            &record.signature,
            &record.record_id,
        )
    } else {
        let (ed_vk, ml_vk) = key.verifying_keys()?;
        verify_with_parsed_keys(
            &ed_vk,
            &ml_vk,
            payload_buf,
            &record.signature,
            &record.record_id,
        )
    }
}

fn validate_key_record(key: &SigningKeyRecord, bundle_epoch: u64) -> Result<(), RegistryError> {
    validate_key_record_metadata(key, bundle_epoch)?;
    key.validate_public_key_material()
}

fn validate_key_record_metadata(
    key: &SigningKeyRecord,
    bundle_epoch: u64,
) -> Result<(), RegistryError> {
    validate_identifier_field("key_id", &key.key_id)?;
    validate_identifier_field("owner_role", &key.owner_role)?;
    for prefix in &key.allowed_capability_prefixes {
        validate_capability_prefix("allowed_capability_prefixes", prefix)?;
    }
    if key.created_at_epoch == 0 {
        return Err(RegistryError::IllegalKeyTransition {
            key_id: key.key_id.clone(),
            reason: "created_at_epoch must be >= 1".to_string(),
        });
    }
    if key.created_at_epoch > bundle_epoch {
        return Err(RegistryError::IllegalKeyTransition {
            key_id: key.key_id.clone(),
            reason: format!(
                "created_at_epoch {} exceeds bundle epoch {bundle_epoch}",
                key.created_at_epoch
            ),
        });
    }
    if let Some(exp) = key.expires_at_epoch {
        if exp < key.created_at_epoch {
            return Err(RegistryError::IllegalKeyTransition {
                key_id: key.key_id.clone(),
                reason: format!(
                    "expires_at_epoch {exp} < created_at_epoch {}",
                    key.created_at_epoch
                ),
            });
        }
    }
    match key.status {
        KeyStatus::Active => {
            if key.revocation_reason.is_some() {
                return Err(RegistryError::IllegalKeyTransition {
                    key_id: key.key_id.clone(),
                    reason: "active key cannot carry revocation_reason".to_string(),
                });
            }
        }
        KeyStatus::RotatedOut { rotated_at_epoch } => {
            if rotated_at_epoch < key.created_at_epoch || rotated_at_epoch >= bundle_epoch {
                return Err(RegistryError::IllegalKeyTransition {
                    key_id: key.key_id.clone(),
                    reason: format!("invalid rotated_at_epoch {rotated_at_epoch}"),
                });
            }
            if let Some(exp) = key.expires_at_epoch {
                if rotated_at_epoch > exp {
                    return Err(RegistryError::KeyExpired {
                        key_id: key.key_id.clone(),
                        expires_at_epoch: exp,
                        target_epoch: rotated_at_epoch,
                    });
                }
            }
            if key.revocation_reason.is_some() {
                return Err(RegistryError::IllegalKeyTransition {
                    key_id: key.key_id.clone(),
                    reason: "rotated key cannot carry revocation_reason".to_string(),
                });
            }
        }
        KeyStatus::Revoked { revoked_at_epoch } => {
            if revoked_at_epoch < key.created_at_epoch || revoked_at_epoch > bundle_epoch {
                return Err(RegistryError::IllegalKeyTransition {
                    key_id: key.key_id.clone(),
                    reason: format!("invalid revoked_at_epoch {revoked_at_epoch}"),
                });
            }
            match &key.revocation_reason {
                Some(reason) => validate_text_field("revocation_reason", reason)?,
                None => {
                    return Err(RegistryError::IllegalKeyTransition {
                        key_id: key.key_id.clone(),
                        reason: "revoked key must include revocation_reason".to_string(),
                    });
                }
            }
        }
    }
    Ok(())
}

fn validate_key_transition(
    existing: &SigningKeyRecord,
    incoming: &SigningKeyRecord,
    current_epoch: u64,
) -> Result<(), RegistryError> {
    if existing.ed25519_public_key_hex != incoming.ed25519_public_key_hex
        || existing.ml_dsa_87_public_key_hex != incoming.ml_dsa_87_public_key_hex
        || existing.key_fingerprint_sha256 != incoming.key_fingerprint_sha256
        || existing.owner_role != incoming.owner_role
        || existing.created_at_epoch != incoming.created_at_epoch
        || existing.expires_at_epoch != incoming.expires_at_epoch
        || existing.allowed_capability_prefixes != incoming.allowed_capability_prefixes
    {
        return Err(RegistryError::IllegalKeyTransition {
            key_id: existing.key_id.clone(),
            reason: "immutable public key metadata cannot be mutated".to_string(),
        });
    }
    match (existing.status, incoming.status) {
        (KeyStatus::Active, KeyStatus::Active) => Ok(()),
        (KeyStatus::Active, KeyStatus::RotatedOut { rotated_at_epoch })
            if rotated_at_epoch >= current_epoch =>
        {
            Ok(())
        }
        (KeyStatus::Active, KeyStatus::Revoked { revoked_at_epoch })
            if revoked_at_epoch > current_epoch =>
        {
            Ok(())
        }
        (
            KeyStatus::RotatedOut {
                rotated_at_epoch: old_r,
            },
            KeyStatus::RotatedOut {
                rotated_at_epoch: new_r,
            },
        ) if old_r == new_r => Ok(()),
        (KeyStatus::RotatedOut { .. }, KeyStatus::Revoked { revoked_at_epoch })
            if revoked_at_epoch > current_epoch =>
        {
            Ok(())
        }
        (
            KeyStatus::Revoked {
                revoked_at_epoch: old_r,
            },
            KeyStatus::Revoked {
                revoked_at_epoch: new_r,
            },
        ) if old_r == new_r && existing.revocation_reason == incoming.revocation_reason => Ok(()),
        _ => Err(RegistryError::IllegalKeyTransition {
            key_id: existing.key_id.clone(),
            reason: format!(
                "forbidden status transition {:?} -> {:?}",
                existing.status, incoming.status
            ),
        }),
    }
}

fn validate_record_fields(record: &SignedEvidenceRecord) -> Result<(), RegistryError> {
    if record.registry_epoch == 0 {
        return Err(RegistryError::InvalidField {
            field: "registry_epoch".to_owned(),
            reason: "registry_epoch must be >= 1".to_owned(),
        });
    }
    validate_identifier_field("record_id", &record.record_id)?;
    validate_capability_prefix("capability_id", &record.capability_id)?;
    validate_identifier_field("signer_key_id", &record.signer_key_id)?;
    validate_text_field("summary", &record.summary)?;
    record.applicability.validate()?;
    validate_lowercase_hex(&record.artifact_sha256, 64, "artifact_sha256")?;
    validate_lowercase_hex(&record.git_commit_sha, 40, "git_commit_sha")?;
    Ok(())
}

fn validate_identifier_field(field: &str, val: &str) -> Result<(), RegistryError> {
    if val.trim().is_empty()
        || val != val.trim()
        || val.chars().any(|c| c.is_control())
        || val.contains('|')
    {
        return Err(RegistryError::InvalidField {
            field: field.to_string(),
            reason: "must be non-empty, trimmed, and free of control characters or `|`".to_string(),
        });
    }
    Ok(())
}

fn validate_capability_prefix(field: &str, prefix: &str) -> Result<(), RegistryError> {
    validate_identifier_field(field, prefix)?;
    if prefix.starts_with('.') || prefix.ends_with('.') || prefix.contains("..") {
        return Err(RegistryError::InvalidField {
            field: field.to_string(),
            reason: "capability prefix must not start or end with `.` or contain `..`".to_string(),
        });
    }
    Ok(())
}

fn validate_text_field(field: &str, val: &str) -> Result<(), RegistryError> {
    if val.trim().is_empty() || val.chars().any(|c| c.is_control()) {
        return Err(RegistryError::InvalidField {
            field: field.to_string(),
            reason: "must be non-empty and free of control characters".to_string(),
        });
    }
    Ok(())
}

fn validate_lowercase_hex(
    val: &str,
    expected_len: usize,
    field: &str,
) -> Result<(), RegistryError> {
    if val.len() != expected_len || !val.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(RegistryError::InvalidField {
            field: field.to_string(),
            reason: format!("expected {expected_len} lowercase hex characters"),
        });
    }
    Ok(())
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

pub fn decode_hex_fixed<const N: usize>(hex: &str, field: &str) -> Result<[u8; N], RegistryError> {
    let expected_len = N * 2;
    let bytes = hex.as_bytes();
    if bytes.len() != expected_len {
        return Err(RegistryError::InvalidField {
            field: field.to_string(),
            reason: format!("expected {expected_len} lowercase hex characters"),
        });
    }
    let mut out = [0u8; N];
    for (slot, pair) in out.iter_mut().zip(bytes.as_chunks::<2>().0) {
        let (Some(hi), Some(lo)) = (hex_nibble(pair[0]), hex_nibble(pair[1])) else {
            return Err(RegistryError::InvalidField {
                field: field.to_string(),
                reason: format!("expected {expected_len} lowercase hex characters"),
            });
        };
        *slot = (hi << 4) | lo;
    }
    Ok(out)
}

/// Constant-time branchless lowercase hex nibble decoder returning `(nibble, valid_mask)`
/// where `valid_mask` is `0xff` if `b` is in `b'0'..=b'9' | b'a'..=b'f'` and `0x00` otherwise.
#[inline]
fn hex_nibble_ct(b: u8) -> (u8, u8) {
    let digit_off = b.wrapping_sub(b'0');
    let is_digit = (u16::from(digit_off).wrapping_sub(10) >> 15) as u8;
    let digit_mask = 0u8.wrapping_sub(is_digit);

    let lower_off = b.wrapping_sub(b'a');
    let is_lower = (u16::from(lower_off).wrapping_sub(6) >> 15) as u8;
    let lower_mask = 0u8.wrapping_sub(is_lower);

    let nibble = (digit_off & digit_mask) | (lower_off.wrapping_add(10) & lower_mask);
    let valid_mask = digit_mask | lower_mask;
    (nibble, valid_mask)
}

/// Decodes `N` bytes of lowercase hex directly into a [`Zeroizing`] fixed-size array so
/// secret material is never held in an unzeroized stack buffer on success or error.
pub fn decode_hex_fixed_zeroizing<const N: usize>(
    hex: &str,
    field: &str,
) -> Result<Zeroizing<[u8; N]>, RegistryError> {
    let expected_len = N * 2;
    let bytes = hex.as_bytes();
    if bytes.len() != expected_len {
        return Err(RegistryError::InvalidField {
            field: field.to_string(),
            reason: format!("expected {expected_len} lowercase hex characters"),
        });
    }
    let mut out = Zeroizing::new([0u8; N]);
    let mut valid_mask = 0xffu8;
    for (slot, pair) in out.iter_mut().zip(bytes.as_chunks::<2>().0) {
        let (hi, hi_valid) = hex_nibble_ct(pair[0]);
        let (lo, lo_valid) = hex_nibble_ct(pair[1]);
        valid_mask &= hi_valid & lo_valid;
        *slot = (hi << 4) | lo;
    }
    if valid_mask != 0xff {
        return Err(RegistryError::InvalidField {
            field: field.to_string(),
            reason: format!("expected {expected_len} lowercase hex characters"),
        });
    }
    Ok(out)
}

fn decode_ed25519_signature(hex: &str, target: &str) -> Result<Ed25519Signature, RegistryError> {
    let raw =
        decode_hex_fixed::<ED25519_SIGNATURE_LEN>(hex, "ed25519_signature_hex").map_err(|_| {
            RegistryError::InvalidSignature {
                target: target.to_string(),
            }
        })?;
    Ok(Ed25519Signature::from_bytes(&raw))
}

fn decode_ml_dsa_87_signature(
    hex: &str,
    target: &str,
) -> Result<Box<MlDsaSignature<MlDsa87>>, RegistryError> {
    let raw = decode_hex_fixed::<ML_DSA_87_SIGNATURE_LEN>(hex, "ml_dsa_87_signature_hex").map_err(
        |_| RegistryError::InvalidSignature {
            target: target.to_string(),
        },
    )?;
    let sig = MlDsaSignature::<MlDsa87>::try_from(raw.as_slice()).map_err(|_| {
        RegistryError::InvalidSignature {
            target: target.to_string(),
        }
    })?;
    Ok(Box::new(sig))
}

pub fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(unix)]
pub const fn unix_nofollow_nonblock_flags() -> i32 {
    libc::O_NOFOLLOW | libc::O_NONBLOCK
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDirGuard(std::path::PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("{prefix}_{}_{seq}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample_hw() -> HardwareApplicability {
        HardwareApplicability {
            board_id: "MECHREVO-YAOSHI-16".to_string(),
            ec_model: "IT5571".to_string(),
            firmware_revision: "1.07.09".to_string(),
            os_platform: "linux-x86_64".to_string(),
        }
    }

    fn sample_sha256() -> String {
        "a".repeat(64)
    }

    fn sample_commit() -> String {
        "1".repeat(40)
    }

    fn flip_first_hex_char(s: &str) -> String {
        let mut out = s.to_string();
        let replacement = if out.starts_with('0') { "1" } else { "0" };
        out.replace_range(0..1, replacement);
        out
    }

    #[test]
    fn fips204_ml_dsa_87_deterministic_vector_sizes_and_context_binding() {
        // FIPS 204 ML-DSA-87 exact parameter sizes (pk=2592B, sig=4627B) and deterministic
        // signing with ctx = b"" vs rejection under non-empty context.
        let seed = MlDsaSeed::from([0x42u8; 32]);
        let sk = Box::new(MlDsaSigningKey::<MlDsa87>::from_seed(&seed));
        let vk = Box::new(sk.verifying_key());
        let pk_enc = vk.encode();
        assert_eq!(pk_enc.as_slice().len(), ML_DSA_87_PUBLIC_KEY_LEN);

        let msg = b"UCC-E6-FIPS204-ML-DSA-87-VECTOR";
        let sig1 = sk
            .expanded_key()
            .sign_deterministic(msg, ML_DSA_87_CONTEXT)
            .unwrap();
        let sig2 = sk
            .expanded_key()
            .sign_deterministic(msg, ML_DSA_87_CONTEXT)
            .unwrap();
        let sig_enc = sig1.encode();
        assert_eq!(sig_enc.as_slice().len(), ML_DSA_87_SIGNATURE_LEN);
        assert_eq!(sig_enc.as_slice(), sig2.encode().as_slice());

        // Decoded public key & signature must verify with ctx = b"", and fail with non-empty ctx.
        let decoded_vk = Box::new(MlDsaVerifyingKey::<MlDsa87>::decode(&pk_enc));
        let decoded_sig = MlDsaSignature::<MlDsa87>::try_from(sig_enc.as_slice()).unwrap();
        assert!(decoded_vk.verify_with_context(msg, b"", &decoded_sig));
        assert!(!decoded_vk.verify_with_context(msg, b"non-empty-ctx", &decoded_sig));
        assert!(!decoded_vk.verify_with_context(b"tampered", b"", &decoded_sig));
    }

    #[test]
    fn hybrid_sign_verify_and_strict_verifier_separation() {
        let maintainer =
            MaintainerSigner::from_seed_bytes("maint-2026-q4", [0x11; 32], [0xA1; 32]).unwrap();
        assert_eq!(
            maintainer.ed25519_public_key_hex().len(),
            ED25519_PUBLIC_KEY_LEN * 2
        );
        assert_eq!(
            maintainer.ml_dsa_87_public_key_hex().len(),
            ML_DSA_87_PUBLIC_KEY_LEN * 2
        );
        let debug_str = format!("{maintainer:?}");
        assert!(debug_str.contains("<redacted>"));
        assert!(!debug_str.contains("11111111"));

        let mut verifier = TrustedE6Registry::new();
        let anchor = verifier
            .register_public_key(
                maintainer.key_id(),
                "release-maintainer",
                maintainer.ed25519_public_key_hex(),
                maintainer.ml_dsa_87_public_key_hex(),
                Some(10),
                vec![],
            )
            .unwrap();
        assert_eq!(
            anchor.key_fingerprint_sha256,
            maintainer.key_fingerprint_sha256()
        );

        let rec = maintainer
            .sign_record(
                "rec-001",
                "core.fan.set_duty",
                EvidenceLevel::E6,
                sample_hw(),
                sample_sha256(),
                sample_commit(),
                verifier.registry_epoch(),
                "HIL verified fan curve",
            )
            .unwrap();
        assert_eq!(
            rec.signature_algorithm,
            SignatureAlgorithm::HybridEd25519MlDsa87
        );
        assert_eq!(
            rec.signature.ed25519_signature_hex.len(),
            ED25519_SIGNATURE_LEN * 2
        );
        assert_eq!(
            rec.signature.ml_dsa_87_signature_hex.len(),
            ML_DSA_87_SIGNATURE_LEN * 2
        );

        verifier.insert_verified_record(rec.clone()).unwrap();
        let best = verifier
            .capability_coverage("core.fan.set_duty", &sample_hw(), EvidenceLevel::E6)
            .unwrap()
            .expect("E6 record must be returned");
        assert_eq!(best.record_id, "rec-001");
    }

    #[test]
    fn both_signatures_mandatory_rejects_partial_tamper_and_cross_key_mix() {
        let maint_a = MaintainerSigner::from_seed_bytes("maint-a", [0x21; 32], [0xB1; 32]).unwrap();
        let maint_b = MaintainerSigner::from_seed_bytes("maint-b", [0x22; 32], [0xB2; 32]).unwrap();

        let mut verifier = TrustedE6Registry::new();
        verifier
            .register_public_key(
                maint_a.key_id(),
                "maintainer",
                maint_a.ed25519_public_key_hex(),
                maint_a.ml_dsa_87_public_key_hex(),
                None,
                vec![],
            )
            .unwrap();
        verifier
            .register_public_key(
                maint_b.key_id(),
                "maintainer",
                maint_b.ed25519_public_key_hex(),
                maint_b.ml_dsa_87_public_key_hex(),
                None,
                vec![],
            )
            .unwrap();

        let rec_a = maint_a
            .sign_record(
                "rec-hyb",
                "core.thermal.limit",
                EvidenceLevel::E6,
                sample_hw(),
                sample_sha256(),
                sample_commit(),
                verifier.registry_epoch(),
                "original summary",
            )
            .unwrap();

        // 1. Valid Ed25519 + tampered ML-DSA-87 -> MUST fail.
        let mut bad_ml = rec_a.clone();
        bad_ml.signature.ml_dsa_87_signature_hex =
            flip_first_hex_char(&bad_ml.signature.ml_dsa_87_signature_hex);
        assert!(matches!(
            verifier.verify_record(&bad_ml),
            Err(RegistryError::InvalidSignature { .. })
        ));

        // 2. Tampered Ed25519 + valid ML-DSA-87 -> MUST fail.
        let mut bad_ed = rec_a.clone();
        bad_ed.signature.ed25519_signature_hex =
            flip_first_hex_char(&bad_ed.signature.ed25519_signature_hex);
        assert!(matches!(
            verifier.verify_record(&bad_ed),
            Err(RegistryError::InvalidSignature { .. })
        ));

        // 3. Cross-key mix (Ed25519 from A, ML-DSA-87 from B) -> MUST fail.
        let rec_b = maint_b
            .sign_record(
                "rec-hyb",
                "core.thermal.limit",
                EvidenceLevel::E6,
                sample_hw(),
                sample_sha256(),
                sample_commit(),
                verifier.registry_epoch(),
                "original summary",
            )
            .unwrap();
        let mut mixed = rec_a.clone();
        mixed.signature.ml_dsa_87_signature_hex = rec_b.signature.ml_dsa_87_signature_hex;
        assert!(matches!(
            verifier.verify_record(&mixed),
            Err(RegistryError::InvalidSignature { .. })
        ));

        // 4. Tampered payload summary -> MUST fail.
        let mut tampered = rec_a;
        tampered.summary = "tampered summary".to_string();
        assert!(matches!(
            verifier.verify_record(&tampered),
            Err(RegistryError::InvalidSignature { .. })
        ));
    }

    #[test]
    fn rejects_v1_v2_downgrade_algorithm_substitution_and_unknown_fields() {
        // Legacy v1/HMAC bundle rejected fail-closed.
        let v1_json = r#"{"schema_version":1,"registry_epoch":1,"keys":{},"records":{},"bundle_signer_key_id":"k1","bundle_signature_hex":"00"}"#;
        assert_eq!(
            RegistryBundle::from_json_str(v1_json),
            Err(RegistryError::UnsupportedSchemaVersion {
                found: 1,
                expected: 3
            })
        );

        // Legacy v2/Ed25519-only bundle rejected fail-closed (anti-downgrade).
        let v2_json = r#"{"schema_version":2,"registry_epoch":2,"keys":{},"records":{},"bundle_signer_key_id":"k1","signature_algorithm":"ed25519","bundle_signature_hex":"00"}"#;
        assert_eq!(
            RegistryBundle::from_json_str(v2_json),
            Err(RegistryError::UnsupportedSchemaVersion {
                found: 2,
                expected: 3
            })
        );

        // Algorithm substitution inside v3 JSON ("ed25519" instead of "hybrid-ed25519-ml-dsa-87") rejected.
        let subst_json = r#"{"schema_version":3,"registry_epoch":2,"keys":{},"records":{},"bundle_signer_key_id":"k1","signature_algorithm":"ed25519","bundle_signature":{"ed25519_signature_hex":"00","ml_dsa_87_signature_hex":"00"}}"#;
        assert!(matches!(
            RegistryBundle::from_json_str(subst_json),
            Err(RegistryError::MalformedBundleJson { .. })
        ));

        // Stripping ML-DSA-87 signature field rejected.
        let stripped_json = r#"{"schema_version":3,"registry_epoch":2,"keys":{},"records":{},"bundle_signer_key_id":"k1","signature_algorithm":"hybrid-ed25519-ml-dsa-87","bundle_signature":{"ed25519_signature_hex":"00"}}"#;
        assert!(matches!(
            RegistryBundle::from_json_str(stripped_json),
            Err(RegistryError::MalformedBundleJson { .. })
        ));

        // Unknown top-level field in v3 JSON rejected fail-closed (`#[serde(deny_unknown_fields)]`).
        let unknown_field_json = r#"{"schema_version":3,"registry_epoch":2,"keys":{},"records":{},"bundle_signer_key_id":"k1","signature_algorithm":"hybrid-ed25519-ml-dsa-87","bundle_signature":{"ed25519_signature_hex":"00","ml_dsa_87_signature_hex":"00"},"unexpected":true}"#;
        assert!(matches!(
            RegistryBundle::from_json_str(unknown_field_json),
            Err(RegistryError::MalformedBundleJson { .. })
        ));
    }

    #[test]
    fn durable_floor_and_v2_to_v3_upgrade_enforce_anti_downgrade() {
        let dir = TempDirGuard::new("ucc_e6_floor_test");
        let floor_path = dir.path().join("trust_floor.json");

        let floor = DurableTrustFloor::new(3, 5).unwrap();
        floor.save_atomic(&floor_path).unwrap();
        let loaded = DurableTrustFloor::load(&floor_path).unwrap();
        assert_eq!(loaded, floor);
        drop(dir);

        // Cannot initialize durable floor below v3.
        assert_eq!(
            DurableTrustFloor::new(2, 5),
            Err(RegistryError::UnsupportedSchemaVersion {
                found: 2,
                expected: 3
            })
        );

        // Cold-boot verifier with durable floor at epoch 5 rejects rollback bundle at epoch 5.
        let k1 = MaintainerSigner::from_seed_bytes("k1", [0x31; 32], [0xC1; 32]).unwrap();
        let mut verifier = TrustedE6Registry::with_durable_floor(loaded).unwrap();
        assert_eq!(verifier.registry_epoch(), 5);
        verifier
            .register_public_key(
                k1.key_id(),
                "root",
                k1.ed25519_public_key_hex(),
                k1.ml_dsa_87_public_key_hex(),
                None,
                vec![],
            )
            .unwrap();
        let stale_bundle = k1
            .sign_bundle(5, verifier.keys().clone(), verifier.records().clone())
            .unwrap();
        assert!(matches!(
            verifier.verify_bundle(&stale_bundle),
            Err(RegistryError::RollbackDetected {
                bundle_epoch: 5,
                current_epoch: 6
            })
        ));
        // Boundary equality (bundle_epoch == current_epoch == 6) MUST also fail with RollbackDetected.
        let equal_epoch_bundle = k1
            .sign_bundle(6, verifier.keys().clone(), verifier.records().clone())
            .unwrap();
        assert!(matches!(
            verifier.verify_bundle(&equal_epoch_bundle),
            Err(RegistryError::RollbackDetected {
                bundle_epoch: 6,
                current_epoch: 6
            })
        ));

        // Verify explicit UCC-E6-UPGRADE-V2-TO-V3 continuity envelope.
        let legacy_v2_sk = Ed25519SigningKey::from_bytes(&[0x77; 32]);
        let legacy_v2_pk_hex = encode_hex(&legacy_v2_sk.verifying_key().to_bytes());
        let new_v3 = MaintainerSigner::from_seed_bytes("v3-root", [0x88; 32], [0xD8; 32]).unwrap();

        let mut keys = BTreeMap::new();
        keys.insert(
            "v2-root".to_string(),
            VersionedKeyRecord::V2(LegacySigningKeyRecordV2 {
                key_id: "v2-root".to_string(),
                ed25519_public_key_hex: legacy_v2_pk_hex.clone(),
                status: KeyStatus::RotatedOut {
                    rotated_at_epoch: 2,
                },
                created_at_epoch: 1,
                revocation_reason: None,
            }),
        );
        keys.insert(
            "v3-root".to_string(),
            VersionedKeyRecord::V3(SigningKeyRecord {
                key_id: "v3-root".to_string(),
                ed25519_public_key_hex: new_v3.ed25519_public_key_hex(),
                ml_dsa_87_public_key_hex: new_v3.ml_dsa_87_public_key_hex(),
                key_fingerprint_sha256: new_v3.key_fingerprint_sha256(),
                owner_role: "root-maintainer".to_string(),
                status: KeyStatus::Active,
                created_at_epoch: 3,
                expires_at_epoch: None,
                allowed_capability_prefixes: vec![],
                revocation_reason: None,
            }),
        );
        let mut upgrade = UpgradeBundleV2ToV3 {
            target_schema_version: 3,
            registry_epoch: 3,
            signature_algorithm: SignatureAlgorithm::HybridEd25519MlDsa87,
            keys,
            v2_continuity_signer_key_id: "v2-root".to_string(),
            v2_continuity_ed25519_signature_hex: String::new(),
            v3_self_attestation_key_id: "v3-root".to_string(),
            v3_self_attestation_signature: HybridSignature {
                ed25519_signature_hex: String::new(),
                ml_dsa_87_signature_hex: String::new(),
            },
        };
        let payload = upgrade.canonical_signing_payload();
        upgrade.v2_continuity_ed25519_signature_hex =
            encode_hex(&legacy_v2_sk.sign(&payload).to_bytes());
        upgrade.v3_self_attestation_signature = new_v3.sign_payload_hybrid(&payload).unwrap();

        let mut known_v2_keys = BTreeMap::new();
        known_v2_keys.insert(
            "v2-root".to_string(),
            LegacySigningKeyRecordV2 {
                key_id: "v2-root".to_string(),
                ed25519_public_key_hex: legacy_v2_pk_hex.clone(),
                status: KeyStatus::Active,
                created_at_epoch: 1,
                revocation_reason: None,
            },
        );

        let upgraded = upgrade
            .verify_and_upgrade_with_known_v2("v2-root", &legacy_v2_pk_hex, 2, &known_v2_keys)
            .unwrap();
        assert_eq!(upgraded.registry_epoch(), 3);
        assert_eq!(upgraded.min_schema_version(), 3);
        assert!(upgraded.keys().contains_key("v3-root"));

        // Tampered v3 ML-DSA-87 self-attestation in upgrade envelope MUST fail.
        let mut bad_upgrade = upgrade.clone();
        bad_upgrade
            .v3_self_attestation_signature
            .ml_dsa_87_signature_hex = flip_first_hex_char(
            &bad_upgrade
                .v3_self_attestation_signature
                .ml_dsa_87_signature_hex,
        );
        assert!(matches!(
            bad_upgrade.verify_and_upgrade_with_known_v2(
                "v2-root",
                &legacy_v2_pk_hex,
                2,
                &known_v2_keys,
            ),
            Err(RegistryError::InvalidSignature { .. })
        ));

        // Revoked v2 continuity anchor MUST be rejected even with valid signatures.
        let mut revoked_v2_upgrade = upgrade.clone();
        if let Some(VersionedKeyRecord::V2(rec)) = revoked_v2_upgrade.keys.get_mut("v2-root") {
            rec.status = KeyStatus::Revoked {
                revoked_at_epoch: 2,
            };
            rec.revocation_reason = Some("compromised-v2".to_string());
        }
        let rev_payload = revoked_v2_upgrade.canonical_signing_payload();
        revoked_v2_upgrade.v2_continuity_ed25519_signature_hex =
            encode_hex(&legacy_v2_sk.sign(&rev_payload).to_bytes());
        revoked_v2_upgrade.v3_self_attestation_signature =
            new_v3.sign_payload_hybrid(&rev_payload).unwrap();
        assert!(matches!(
            revoked_v2_upgrade.verify_and_upgrade_with_known_v2(
                "v2-root",
                &legacy_v2_pk_hex,
                2,
                &known_v2_keys,
            ),
            Err(RegistryError::KeyRevoked { .. })
        ));

        // Pre-rotated v2 continuity anchor (rotated_at_epoch < current_v2_epoch) MUST be rejected.
        let mut early_rot_upgrade = upgrade.clone();
        if let Some(VersionedKeyRecord::V2(rec)) = early_rot_upgrade.keys.get_mut("v2-root") {
            rec.status = KeyStatus::RotatedOut {
                rotated_at_epoch: 1,
            };
        }
        let early_payload = early_rot_upgrade.canonical_signing_payload();
        early_rot_upgrade.v2_continuity_ed25519_signature_hex =
            encode_hex(&legacy_v2_sk.sign(&early_payload).to_bytes());
        early_rot_upgrade.v3_self_attestation_signature =
            new_v3.sign_payload_hybrid(&early_payload).unwrap();
        assert!(matches!(
            early_rot_upgrade.verify_and_upgrade_with_known_v2(
                "v2-root",
                &legacy_v2_pk_hex,
                2,
                &known_v2_keys,
            ),
            Err(RegistryError::IllegalKeyTransition { .. })
        ));

        // Reusing a v2 Ed25519 key in a new v3 key record MUST be rejected.
        let reused_v3 =
            MaintainerSigner::from_seed_bytes("v3-reused", [0x77; 32], [0xC9; 32]).unwrap();
        let mut reused_upgrade = upgrade;
        reused_upgrade.keys.insert(
            "v3-root".to_string(),
            VersionedKeyRecord::V3(SigningKeyRecord {
                key_id: "v3-root".to_string(),
                ed25519_public_key_hex: reused_v3.ed25519_public_key_hex(),
                ml_dsa_87_public_key_hex: reused_v3.ml_dsa_87_public_key_hex(),
                key_fingerprint_sha256: reused_v3.key_fingerprint_sha256(),
                owner_role: "root-maintainer".to_string(),
                status: KeyStatus::Active,
                created_at_epoch: 3,
                expires_at_epoch: None,
                allowed_capability_prefixes: vec![],
                revocation_reason: None,
            }),
        );
        let reused_payload = reused_upgrade.canonical_signing_payload();
        reused_upgrade.v2_continuity_ed25519_signature_hex =
            encode_hex(&legacy_v2_sk.sign(&reused_payload).to_bytes());
        reused_upgrade.v3_self_attestation_signature =
            reused_v3.sign_payload_hybrid(&reused_payload).unwrap();
        assert!(matches!(
            reused_upgrade.verify_and_upgrade_with_known_v2(
                "v2-root",
                &legacy_v2_pk_hex,
                2,
                &known_v2_keys,
            ),
            Err(RegistryError::DuplicatePublicKey { .. })
        ));
    }

    #[test]
    fn key_rotation_handoff_revocation_propagation_and_scoped_bundle_ban() {
        let k1 = MaintainerSigner::from_seed_bytes("k1", [0x51; 32], [0xE1; 32]).unwrap();
        let k2 = MaintainerSigner::from_seed_bytes("k2", [0x52; 32], [0xE2; 32]).unwrap();
        let scoped = MaintainerSigner::from_seed_bytes("scoped", [0x53; 32], [0xE3; 32]).unwrap();

        let mut producer = TrustedE6Registry::new();
        producer
            .register_public_key(
                k1.key_id(),
                "root",
                k1.ed25519_public_key_hex(),
                k1.ml_dsa_87_public_key_hex(),
                None,
                vec![],
            )
            .unwrap();
        let mut client = producer.clone();

        // Scoped key cannot sign bundles.
        producer
            .register_public_key(
                scoped.key_id(),
                "thermal-ci",
                scoped.ed25519_public_key_hex(),
                scoped.ml_dsa_87_public_key_hex(),
                Some(20),
                vec!["core.thermal".to_string()],
            )
            .unwrap();
        assert!(matches!(
            producer.export_signed_bundle(&scoped),
            Err(RegistryError::KeyScopeViolation { .. })
        ));

        // Insert record signed by k1, then rotate k1 -> k2 and export handoff bundle signed by k1.
        let rec1 = k1
            .sign_record(
                "r1",
                "core.fan.set_duty",
                EvidenceLevel::E6,
                sample_hw(),
                sample_sha256(),
                sample_commit(),
                producer.registry_epoch(),
                "verified by k1",
            )
            .unwrap();
        producer.insert_verified_record(rec1).unwrap();
        producer
            .rotate_key(
                "k1",
                "k2",
                "root",
                k2.ed25519_public_key_hex(),
                k2.ml_dsa_87_public_key_hex(),
                None,
                vec![],
            )
            .unwrap();
        let handoff = producer.export_rotation_handoff_bundle(&k1).unwrap();
        let roundtrip =
            RegistryBundle::from_json_str(&serde_json::to_string(&handoff).unwrap()).unwrap();
        client.apply_verified_bundle(roundtrip).unwrap();
        assert_eq!(client.registry_epoch(), producer.registry_epoch());

        // Revoke k1 (purges r1) and propagate via k2-signed bundle.
        producer.revoke_key("k1", "scheduled retirement").unwrap();
        assert!(producer.records().is_empty());
        let rev_bundle = producer.export_signed_bundle(&k2).unwrap();
        client.apply_verified_bundle(rev_bundle).unwrap();
        assert!(client.records().is_empty());
        assert!(matches!(
            client.keys().get("k1").unwrap().status,
            KeyStatus::Revoked { .. }
        ));
    }

    #[test]
    fn rejects_weak_and_duplicate_ed25519_or_mldsa87_public_keys() {
        let k1 = MaintainerSigner::from_seed_bytes("k1", [0x61; 32], [0xF1; 32]).unwrap();
        let k2 = MaintainerSigner::from_seed_bytes("k2", [0x62; 32], [0xF2; 32]).unwrap();
        let mut reg = TrustedE6Registry::new();

        // Weak all-zero Ed25519 public key rejected.
        assert!(matches!(
            reg.register_public_key(
                "weak",
                "root",
                "0".repeat(64),
                k1.ml_dsa_87_public_key_hex(),
                None,
                vec![]
            ),
            Err(RegistryError::InvalidPublicKey { .. })
        ));

        reg.register_public_key(
            "k1",
            "root",
            k1.ed25519_public_key_hex(),
            k1.ml_dsa_87_public_key_hex(),
            None,
            vec![],
        )
        .unwrap();

        // Duplicate Ed25519 PK with different ML-DSA-87 PK rejected.
        assert!(matches!(
            reg.register_public_key(
                "dup-ed",
                "root",
                k1.ed25519_public_key_hex(),
                k2.ml_dsa_87_public_key_hex(),
                None,
                vec![]
            ),
            Err(RegistryError::DuplicatePublicKey { .. })
        ));

        // Duplicate ML-DSA-87 PK with different Ed25519 PK rejected.
        assert!(matches!(
            reg.register_public_key(
                "dup-ml",
                "root",
                k2.ed25519_public_key_hex(),
                k1.ml_dsa_87_public_key_hex(),
                None,
                vec![]
            ),
            Err(RegistryError::DuplicatePublicKey { .. })
        ));

        // Non-canonical Ed25519 public key encoding (y = 2^255 - 19 = 0xedff..ff7f) rejected.
        let non_canon_ed = format!("ed{}7f", "ff".repeat(30));
        assert!(matches!(
            reg.register_public_key(
                "non-canon",
                "root",
                non_canon_ed,
                k2.ml_dsa_87_public_key_hex(),
                None,
                vec![]
            ),
            Err(RegistryError::InvalidPublicKey { .. })
        ));
    }

    #[test]
    fn rejects_duplicate_json_keys_illegal_transitions_and_preserves_atomicity() {
        let k1 = MaintainerSigner::from_seed_bytes("k1", [0x71; 32], [0xA7; 32]).unwrap();
        let k2 = MaintainerSigner::from_seed_bytes("k2", [0x72; 32], [0xA8; 32]).unwrap();
        let mut client = TrustedE6Registry::new();
        client
            .register_public_key(
                "k1",
                "root",
                k1.ed25519_public_key_hex(),
                k1.ml_dsa_87_public_key_hex(),
                None,
                vec![],
            )
            .unwrap();

        // Duplicate JSON keys inside bundle.keys (with valid SigningKeyRecord payload so first entry parses) rejected fail-closed.
        let valid_k1_json = serde_json::to_string(client.keys().get("k1").unwrap()).unwrap();
        let dup_json = format!(
            r#"{{"schema_version":3,"registry_epoch":2,"keys":{{"k1":{valid_k1_json},"k1":{valid_k1_json}}},"records":{{}},"bundle_signer_key_id":"k1","signature_algorithm":"hybrid-ed25519-ml-dsa-87","bundle_signature":{{"ed25519_signature_hex":"00","ml_dsa_87_signature_hex":"00"}}}}"#
        );
        assert!(matches!(
            RegistryBundle::from_json_str(&dup_json),
            Err(RegistryError::MalformedBundleJson { reason }) if reason.contains("duplicate JSON object key")
        ));

        // Cold-boot restore with_durable_floor_and_anchors accepts epoch+1 bundle and rejects rollback.
        let floor = client.durable_floor();
        let mut cold_boot =
            TrustedE6Registry::with_durable_floor_and_anchors(floor, client.keys().clone())
                .unwrap();
        // Before applying next_bundle: epoch == 1 (boundary equality bundle_epoch == current_epoch) rejected.
        let rollback_epoch_1 = k1
            .sign_bundle(1, client.keys().clone(), BTreeMap::new())
            .unwrap();
        assert_eq!(
            cold_boot.verify_bundle(&rollback_epoch_1),
            Err(RegistryError::RollbackDetected {
                bundle_epoch: 1,
                current_epoch: 1
            })
        );
        assert_eq!(
            cold_boot.apply_verified_bundle(rollback_epoch_1),
            Err(RegistryError::RollbackDetected {
                bundle_epoch: 1,
                current_epoch: 1
            })
        );

        let next_bundle = k1
            .sign_bundle(2, client.keys().clone(), BTreeMap::new())
            .unwrap();
        cold_boot
            .apply_verified_bundle(next_bundle.clone())
            .unwrap();
        assert_eq!(cold_boot.registry_epoch(), 2);

        // After applying next_bundle: epoch == 2 (boundary equality) and epoch == 1 (stale) rejected.
        assert_eq!(
            cold_boot.apply_verified_bundle(next_bundle),
            Err(RegistryError::RollbackDetected {
                bundle_epoch: 2,
                current_epoch: 2
            })
        );
        let stale_epoch_1 = k1
            .sign_bundle(1, client.keys().clone(), BTreeMap::new())
            .unwrap();
        assert_eq!(
            cold_boot.apply_verified_bundle(stale_epoch_1),
            Err(RegistryError::RollbackDetected {
                bundle_epoch: 1,
                current_epoch: 2
            })
        );
        let before_epoch = client.registry_epoch();

        // 1. Removing existing trust anchor rejected & client state unchanged.
        let empty_bundle = k1.sign_bundle(2, BTreeMap::new(), BTreeMap::new()).unwrap();
        assert!(matches!(
            client.apply_verified_bundle(empty_bundle),
            Err(RegistryError::IllegalKeyTransition { .. })
        ));
        assert_eq!(client.registry_epoch(), before_epoch);

        // 2. MapKeyMismatch rejected.
        let mut bad_map_keys = client.keys().clone();
        let mut wrong_id = bad_map_keys.get("k1").unwrap().clone();
        wrong_id.key_id = "other".to_string();
        bad_map_keys.insert("k1".to_string(), wrong_id);
        let mismatch_bundle = k1.sign_bundle(2, bad_map_keys, BTreeMap::new()).unwrap();
        assert!(matches!(
            client.apply_verified_bundle(mismatch_bundle),
            Err(RegistryError::MapKeyMismatch { .. })
        ));

        // 3. Immutable metadata mutation (owner_role) rejected.
        let mut mutated_keys = client.keys().clone();
        mutated_keys.get_mut("k1").unwrap().owner_role = "hijacked".to_string();
        let mutated_bundle = k1.sign_bundle(2, mutated_keys, BTreeMap::new()).unwrap();
        assert!(matches!(
            client.apply_verified_bundle(mutated_bundle),
            Err(RegistryError::IllegalKeyTransition { .. })
        ));

        // 4. Backdated new key (created_at_epoch <= self.registry_epoch) rejected.
        let mut backdated_keys = client.keys().clone();
        backdated_keys.insert(
            "k2".to_string(),
            SigningKeyRecord {
                key_id: "k2".to_string(),
                ed25519_public_key_hex: k2.ed25519_public_key_hex(),
                ml_dsa_87_public_key_hex: k2.ml_dsa_87_public_key_hex(),
                key_fingerprint_sha256: k2.key_fingerprint_sha256(),
                owner_role: "root".to_string(),
                status: KeyStatus::Active,
                created_at_epoch: 1,
                expires_at_epoch: None,
                allowed_capability_prefixes: vec![],
                revocation_reason: None,
            },
        );
        let backdated_bundle = k1.sign_bundle(2, backdated_keys, BTreeMap::new()).unwrap();
        assert!(matches!(
            client.apply_verified_bundle(backdated_bundle),
            Err(RegistryError::IllegalKeyTransition { .. })
        ));

        // 5. Bundle signed by a key marked Revoked inside the same bundle rejected.
        let mut self_revoked_keys = client.keys().clone();
        let k1_rec = self_revoked_keys.get_mut("k1").unwrap();
        k1_rec.status = KeyStatus::Revoked {
            revoked_at_epoch: 2,
        };
        k1_rec.revocation_reason = Some("compromised".to_string());
        let self_revoked_bundle = k1
            .sign_bundle(2, self_revoked_keys, BTreeMap::new())
            .unwrap();
        assert!(matches!(
            client.apply_verified_bundle(self_revoked_bundle),
            Err(RegistryError::KeyRevoked { .. })
        ));
        assert_eq!(client.registry_epoch(), before_epoch);
        assert_eq!(client.keys().len(), 1);
    }

    #[cfg(unix)]
    struct FloorFaultReset;

    #[cfg(unix)]
    impl Drop for FloorFaultReset {
        fn drop(&mut self) {
            set_floor_unix_io_fault(FloorUnixIoFault::None);
        }
    }

    #[cfg(unix)]
    #[test]
    fn issue_74_save_atomic_propagates_dir_open_failure_as_io_error() {
        let _reset = FloorFaultReset;
        let dir = TempDirGuard::new("ucc_e6_issue74_open");
        let floor_path = dir.path().join("trust_floor.json");

        DurableTrustFloor::new(3, 5)
            .unwrap()
            .save_atomic(&floor_path)
            .unwrap();
        let raised = DurableTrustFloor::new(3, 7).unwrap();
        set_floor_unix_io_fault(FloorUnixIoFault::DirOpenErr);
        let err = raised
            .save_atomic(&floor_path)
            .expect_err("pre-rename dir open error must fail save_atomic");
        assert!(
            matches!(err, RegistryError::IoError { .. }),
            "expected IoError before rename, got {err:?}"
        );
        // On-disk floor must remain untouched at epoch 5 because open failed before rename.
        let persisted = DurableTrustFloor::load(&floor_path).unwrap();
        assert_eq!(persisted.last_registry_epoch, 5);
    }

    #[cfg(unix)]
    #[test]
    fn issue_74_save_atomic_propagates_dir_sync_failure_as_durability_uncertain() {
        let _reset = FloorFaultReset;
        let dir = TempDirGuard::new("ucc_e6_issue74_sync");
        let floor_path = dir.path().join("trust_floor.json");

        DurableTrustFloor::new(3, 5)
            .unwrap()
            .save_atomic(&floor_path)
            .unwrap();
        let raised = DurableTrustFloor::new(3, 9).unwrap();
        set_floor_unix_io_fault(FloorUnixIoFault::DirSyncEio);
        let err = raised
            .save_atomic(&floor_path)
            .expect_err("post-rename dir fsync EIO must fail save_atomic");
        assert!(
            matches!(err, RegistryError::DurabilityUncertain { .. }),
            "expected DurabilityUncertain, got {err:?}"
        );
        assert_eq!(
            DurableTrustFloor::load(&floor_path)
                .unwrap()
                .last_registry_epoch,
            9
        );
        let reg = TrustedE6Registry::with_durable_floor(raised.clone()).unwrap();
        assert_eq!(reg.registry_epoch(), 9);
    }

    #[test]
    fn upgrade_v2_to_v3_blocks_reuse_of_revoked_legacy_v2_key_id_and_ed25519_key() {
        let v2_anchor_sk = Ed25519SigningKey::from_bytes(&[0x31u8; 32]);
        let v2_anchor_pk_hex = encode_hex(&v2_anchor_sk.verifying_key().to_bytes());
        let v2_revoked_sk = Ed25519SigningKey::from_bytes(&[0x32u8; 32]);
        let v2_revoked_pk_hex = encode_hex(&v2_revoked_sk.verifying_key().to_bytes());

        let v3_signer =
            MaintainerSigner::from_seed_bytes("maint-v3-1", [0x41u8; 32], [0x42u8; 32]).unwrap();
        let fresh_signer =
            MaintainerSigner::from_seed_bytes("maint-v3-2", [0x43u8; 32], [0x44u8; 32]).unwrap();

        let mut keys = BTreeMap::new();
        keys.insert(
            "maint-v2-root".to_string(),
            VersionedKeyRecord::V2(LegacySigningKeyRecordV2 {
                key_id: "maint-v2-root".to_string(),
                ed25519_public_key_hex: v2_anchor_pk_hex.clone(),
                status: KeyStatus::RotatedOut {
                    rotated_at_epoch: 4,
                },
                created_at_epoch: 1,
                revocation_reason: None,
            }),
        );
        keys.insert(
            "maint-v2-revoked".to_string(),
            VersionedKeyRecord::V2(LegacySigningKeyRecordV2 {
                key_id: "maint-v2-revoked".to_string(),
                ed25519_public_key_hex: v2_revoked_pk_hex.clone(),
                status: KeyStatus::Revoked {
                    revoked_at_epoch: 3,
                },
                created_at_epoch: 1,
                revocation_reason: Some("compromised legacy v2 key".to_string()),
            }),
        );
        keys.insert(
            v3_signer.key_id().to_string(),
            VersionedKeyRecord::V3(SigningKeyRecord {
                key_id: v3_signer.key_id().to_string(),
                ed25519_public_key_hex: v3_signer.ed25519_public_key_hex(),
                ml_dsa_87_public_key_hex: v3_signer.ml_dsa_87_public_key_hex(),
                key_fingerprint_sha256: v3_signer.key_fingerprint_sha256(),
                owner_role: "release-maintainer".to_string(),
                status: KeyStatus::Active,
                created_at_epoch: 5,
                expires_at_epoch: None,
                allowed_capability_prefixes: vec![],
                revocation_reason: None,
            }),
        );

        let mut upgrade = UpgradeBundleV2ToV3 {
            target_schema_version: E6_REGISTRY_SCHEMA_VERSION,
            registry_epoch: 5,
            signature_algorithm: SignatureAlgorithm::HybridEd25519MlDsa87,
            keys,
            v2_continuity_signer_key_id: "maint-v2-root".to_string(),
            v2_continuity_ed25519_signature_hex: String::new(),
            v3_self_attestation_key_id: v3_signer.key_id().to_string(),
            v3_self_attestation_signature: HybridSignature {
                ed25519_signature_hex: String::new(),
                ml_dsa_87_signature_hex: String::new(),
            },
        };
        let payload = upgrade.canonical_signing_payload();
        upgrade.v2_continuity_ed25519_signature_hex =
            encode_hex(&v2_anchor_sk.sign(&payload).to_bytes());
        upgrade.v3_self_attestation_signature = v3_signer.sign_payload_hybrid(&payload).unwrap();

        let mut known_v2_keys = BTreeMap::new();
        known_v2_keys.insert(
            "maint-v2-root".to_string(),
            LegacySigningKeyRecordV2 {
                key_id: "maint-v2-root".to_string(),
                ed25519_public_key_hex: v2_anchor_pk_hex.clone(),
                status: KeyStatus::Active,
                created_at_epoch: 1,
                revocation_reason: None,
            },
        );
        known_v2_keys.insert(
            "maint-v2-revoked".to_string(),
            LegacySigningKeyRecordV2 {
                key_id: "maint-v2-revoked".to_string(),
                ed25519_public_key_hex: v2_revoked_pk_hex.clone(),
                status: KeyStatus::Revoked {
                    revoked_at_epoch: 3,
                },
                created_at_epoch: 1,
                revocation_reason: Some("compromised legacy v2 key".to_string()),
            },
        );

        let mut reg = upgrade
            .verify_and_upgrade_with_known_v2("maint-v2-root", &v2_anchor_pk_hex, 4, &known_v2_keys)
            .expect("valid v2->v3 upgrade");

        // Reusing revoked legacy v2 key_id must fail in register_public_key and rotate_key.
        assert_eq!(
            reg.register_public_key(
                "maint-v2-revoked",
                "release-maintainer",
                fresh_signer.ed25519_public_key_hex(),
                fresh_signer.ml_dsa_87_public_key_hex(),
                None,
                vec![],
            ),
            Err(RegistryError::DuplicateKeyId {
                key_id: "maint-v2-revoked".to_string(),
            })
        );
        assert_eq!(
            reg.rotate_key(
                v3_signer.key_id(),
                "maint-v2-revoked",
                "release-maintainer",
                fresh_signer.ed25519_public_key_hex(),
                fresh_signer.ml_dsa_87_public_key_hex(),
                None,
                vec![],
            ),
            Err(RegistryError::DuplicateKeyId {
                key_id: "maint-v2-revoked".to_string(),
            })
        );

        // Reusing revoked legacy v2 Ed25519 public key under a new key_id must also fail.
        assert_eq!(
            reg.register_public_key(
                "maint-v3-reused-ed",
                "release-maintainer",
                v2_revoked_pk_hex.clone(),
                fresh_signer.ml_dsa_87_public_key_hex(),
                None,
                vec![],
            ),
            Err(RegistryError::DuplicatePublicKey {
                public_key_hex: v2_revoked_pk_hex.clone(),
            })
        );

        // Reusing RotatedOut legacy v2 root key_id or Ed25519 public key must also fail.
        assert_eq!(
            reg.register_public_key(
                "maint-v2-root",
                "release-maintainer",
                fresh_signer.ed25519_public_key_hex(),
                fresh_signer.ml_dsa_87_public_key_hex(),
                None,
                vec![],
            ),
            Err(RegistryError::DuplicateKeyId {
                key_id: "maint-v2-root".to_string(),
            })
        );
        assert_eq!(
            reg.register_public_key(
                "maint-v3-reused-root-ed",
                "release-maintainer",
                v2_anchor_pk_hex.clone(),
                fresh_signer.ml_dsa_87_public_key_hex(),
                None,
                vec![],
            ),
            Err(RegistryError::DuplicatePublicKey {
                public_key_hex: v2_anchor_pk_hex,
            })
        );

        // Persist DurableTrustFloor and verify cold-boot restoration + verify_bundle enforcement.
        let dir = TempDirGuard::new("ucc_e6_v2_retire");
        let floor_path = dir.path().join("trust_floor.json");
        reg.durable_floor().save_atomic(&floor_path).unwrap();
        let loaded_floor = DurableTrustFloor::load(&floor_path).unwrap();
        let cold_reg =
            TrustedE6Registry::with_durable_floor_and_anchors(loaded_floor, reg.keys().clone())
                .unwrap();

        // Signed bundle attempting to re-register revoked legacy v2 key_id must fail verify_bundle.
        let mut keys_reuse_id = cold_reg.keys().clone();
        keys_reuse_id.insert(
            "maint-v2-revoked".to_string(),
            SigningKeyRecord {
                key_id: "maint-v2-revoked".to_string(),
                ed25519_public_key_hex: fresh_signer.ed25519_public_key_hex(),
                ml_dsa_87_public_key_hex: fresh_signer.ml_dsa_87_public_key_hex(),
                key_fingerprint_sha256: fresh_signer.key_fingerprint_sha256(),
                owner_role: "release-maintainer".to_string(),
                status: KeyStatus::Active,
                created_at_epoch: 6,
                expires_at_epoch: None,
                allowed_capability_prefixes: vec![],
                revocation_reason: None,
            },
        );
        let bundle_reuse_id = v3_signer
            .sign_bundle(6, keys_reuse_id, BTreeMap::new())
            .unwrap();
        assert_eq!(
            cold_reg.verify_bundle(&bundle_reuse_id),
            Err(RegistryError::DuplicateKeyId {
                key_id: "maint-v2-revoked".to_string(),
            })
        );

        // Signed bundle attempting to reuse revoked legacy v2 Ed25519 key under new key_id must fail verify_bundle.
        let mut keys_reuse_ed = cold_reg.keys().clone();
        let reused_fp = validate_and_fingerprint_public_keys(
            "maint-v3-reused-ed",
            &v2_revoked_pk_hex,
            &fresh_signer.ml_dsa_87_public_key_hex(),
        )
        .unwrap();
        keys_reuse_ed.insert(
            "maint-v3-reused-ed".to_string(),
            SigningKeyRecord {
                key_id: "maint-v3-reused-ed".to_string(),
                ed25519_public_key_hex: v2_revoked_pk_hex.clone(),
                ml_dsa_87_public_key_hex: fresh_signer.ml_dsa_87_public_key_hex(),
                key_fingerprint_sha256: reused_fp,
                owner_role: "release-maintainer".to_string(),
                status: KeyStatus::Active,
                created_at_epoch: 6,
                expires_at_epoch: None,
                allowed_capability_prefixes: vec![],
                revocation_reason: None,
            },
        );
        let bundle_reuse_ed = v3_signer
            .sign_bundle(6, keys_reuse_ed, BTreeMap::new())
            .unwrap();
        assert_eq!(
            cold_reg.verify_bundle(&bundle_reuse_ed),
            Err(RegistryError::DuplicatePublicKey {
                public_key_hex: v2_revoked_pk_hex,
            })
        );

        // save_atomic must refuse invalid min_schema_version < 3 constructed directly.
        let invalid_floor = DurableTrustFloor {
            min_schema_version: 2,
            last_registry_epoch: 6,
            retired_legacy_v2_key_ids: BTreeSet::new(),
            retired_legacy_v2_ed25519_keys: BTreeSet::new(),
        };
        assert_eq!(
            invalid_floor.save_atomic(&floor_path),
            Err(RegistryError::UnsupportedSchemaVersion {
                found: 2,
                expected: E6_REGISTRY_SCHEMA_VERSION,
            })
        );
    }

    #[test]
    fn verify_bundle_reports_supported_schema_version_when_floor_exceeds_v3() {
        let floor = DurableTrustFloor::new(4, 1).expect("forward-compatible floor");
        let reg = TrustedE6Registry::with_durable_floor(floor).expect("registry from floor");
        let signer =
            MaintainerSigner::from_seed_bytes("schema-v4-test", [0x31u8; 32], [0x32u8; 32])
                .expect("signer");
        let mut bundle = signer
            .sign_bundle(2, BTreeMap::new(), BTreeMap::new())
            .expect("sign bundle");
        bundle.schema_version = 4;
        assert_eq!(
            reg.verify_bundle(&bundle),
            Err(RegistryError::UnsupportedSchemaVersion {
                found: 4,
                expected: E6_REGISTRY_SCHEMA_VERSION,
            })
        );
    }

    #[test]
    fn upgrade_v2_to_v3_with_known_v2_rejects_stripping_or_downgrading_revoked_key() {
        let v2_anchor_sk = Ed25519SigningKey::from_bytes(&[0x91u8; 32]);
        let v2_anchor_pk_hex = encode_hex(&v2_anchor_sk.verifying_key().to_bytes());
        let v2_revoked_sk = Ed25519SigningKey::from_bytes(&[0x92u8; 32]);
        let v2_revoked_pk_hex = encode_hex(&v2_revoked_sk.verifying_key().to_bytes());
        let v3_signer =
            MaintainerSigner::from_seed_refs("maint-v3-known", &[0x93u8; 32], &[0x94u8; 32])
                .unwrap();

        let known_revoked = LegacySigningKeyRecordV2 {
            key_id: "maint-v2-revoked".to_string(),
            ed25519_public_key_hex: v2_revoked_pk_hex.clone(),
            status: KeyStatus::Revoked {
                revoked_at_epoch: 3,
            },
            created_at_epoch: 1,
            revocation_reason: Some("compromised legacy v2 key".to_string()),
        };
        let mut known_v2_keys = BTreeMap::new();
        known_v2_keys.insert("maint-v2-revoked".to_string(), known_revoked.clone());

        let build_upgrade = |include_revoked: Option<LegacySigningKeyRecordV2>| {
            let mut keys = BTreeMap::new();
            keys.insert(
                "maint-v2-root".to_string(),
                VersionedKeyRecord::V2(LegacySigningKeyRecordV2 {
                    key_id: "maint-v2-root".to_string(),
                    ed25519_public_key_hex: v2_anchor_pk_hex.clone(),
                    status: KeyStatus::RotatedOut {
                        rotated_at_epoch: 4,
                    },
                    created_at_epoch: 1,
                    revocation_reason: None,
                }),
            );
            if let Some(rec) = include_revoked {
                keys.insert(rec.key_id.clone(), VersionedKeyRecord::V2(rec));
            }
            keys.insert(
                v3_signer.key_id().to_string(),
                VersionedKeyRecord::V3(SigningKeyRecord {
                    key_id: v3_signer.key_id().to_string(),
                    ed25519_public_key_hex: v3_signer.ed25519_public_key_hex(),
                    ml_dsa_87_public_key_hex: v3_signer.ml_dsa_87_public_key_hex(),
                    key_fingerprint_sha256: v3_signer.key_fingerprint_sha256(),
                    owner_role: "release-maintainer".to_string(),
                    status: KeyStatus::Active,
                    created_at_epoch: 5,
                    expires_at_epoch: None,
                    allowed_capability_prefixes: vec![],
                    revocation_reason: None,
                }),
            );
            let mut upgrade = UpgradeBundleV2ToV3 {
                target_schema_version: E6_REGISTRY_SCHEMA_VERSION,
                registry_epoch: 5,
                signature_algorithm: SignatureAlgorithm::HybridEd25519MlDsa87,
                keys,
                v2_continuity_signer_key_id: "maint-v2-root".to_string(),
                v2_continuity_ed25519_signature_hex: String::new(),
                v3_self_attestation_key_id: v3_signer.key_id().to_string(),
                v3_self_attestation_signature: HybridSignature {
                    ed25519_signature_hex: String::new(),
                    ml_dsa_87_signature_hex: String::new(),
                },
            };
            let payload = upgrade.canonical_signing_payload();
            upgrade.v2_continuity_ed25519_signature_hex =
                encode_hex(&v2_anchor_sk.sign(&payload).to_bytes());
            upgrade.v3_self_attestation_signature =
                v3_signer.sign_payload_hybrid(&payload).unwrap();
            upgrade
        };

        // 1. Stripping a previously known revoked v2 key MUST fail.
        let stripped = build_upgrade(None);
        assert!(matches!(
            stripped.verify_and_upgrade_with_known_v2(
                "maint-v2-root",
                &v2_anchor_pk_hex,
                4,
                &known_v2_keys,
            ),
            Err(RegistryError::IllegalKeyTransition { key_id, .. }) if key_id == "maint-v2-revoked"
        ));

        // 2. Downgrading a known Revoked v2 key to RotatedOut MUST fail.
        let downgraded = build_upgrade(Some(LegacySigningKeyRecordV2 {
            key_id: "maint-v2-revoked".to_string(),
            ed25519_public_key_hex: v2_revoked_pk_hex,
            status: KeyStatus::RotatedOut {
                rotated_at_epoch: 3,
            },
            created_at_epoch: 1,
            revocation_reason: None,
        }));
        assert!(matches!(
            downgraded.verify_and_upgrade_with_known_v2(
                "maint-v2-root",
                &v2_anchor_pk_hex,
                4,
                &known_v2_keys,
            ),
            Err(RegistryError::IllegalKeyTransition { key_id, .. }) if key_id == "maint-v2-revoked"
        ));

        // 3. Preserving the known revoked v2 key unchanged MUST succeed.
        let valid = build_upgrade(Some(known_revoked));
        let upgraded = valid
            .verify_and_upgrade_with_known_v2("maint-v2-root", &v2_anchor_pk_hex, 4, &known_v2_keys)
            .expect("upgrade preserving known revoked v2 key must succeed");
        assert_eq!(upgraded.registry_epoch(), 5);
        assert!(upgraded
            .durable_floor()
            .retired_legacy_v2_key_ids
            .contains("maint-v2-revoked"));
    }

    #[test]
    fn save_atomic_rejects_floor_rollback_on_epoch_schema_or_retired_sets() {
        let dir = TempDirGuard::new("ucc_e6_floor_rollback");
        let floor_path = dir.path().join("trust_floor.json");

        let v2_sk = Ed25519SigningKey::from_bytes(&[0x66u8; 32]);
        let v2_pk_hex = encode_hex(&v2_sk.verifying_key().to_bytes());
        let mut initial = DurableTrustFloor::new(4, 10).unwrap();
        initial
            .retired_legacy_v2_key_ids
            .insert("v2-old".to_string());
        initial
            .retired_legacy_v2_ed25519_keys
            .insert(v2_pk_hex.clone());
        initial.save_atomic(&floor_path).unwrap();

        // 1. Lower min_schema_version (3 < 4) rejected with UnsupportedSchemaVersion.
        let mut lower_schema = initial.clone();
        lower_schema.min_schema_version = 3;
        assert_eq!(
            lower_schema.save_atomic(&floor_path),
            Err(RegistryError::UnsupportedSchemaVersion {
                found: 3,
                expected: 4,
            })
        );

        // 2. Lower last_registry_epoch (9 < 10) rejected with RollbackDetected.
        let mut lower_epoch = initial.clone();
        lower_epoch.last_registry_epoch = 9;
        assert_eq!(
            lower_epoch.save_atomic(&floor_path),
            Err(RegistryError::RollbackDetected {
                bundle_epoch: 9,
                current_epoch: 10,
            })
        );

        // 3. Dropping retired_legacy_v2_key_ids entry rejected with TrustFloorRollback.
        let mut dropped_id = initial.clone();
        dropped_id.last_registry_epoch = 11;
        dropped_id.retired_legacy_v2_key_ids.clear();
        let err_id = dropped_id
            .save_atomic(&floor_path)
            .expect_err("shrinking retired_legacy_v2_key_ids must fail");
        assert_eq!(
            err_id,
            RegistryError::TrustFloorRollback {
                field: "retired_legacy_v2_key_ids".to_string(),
            }
        );
        assert!(err_id.to_string().contains("retired_legacy_v2_key_ids"));

        // 4. Dropping retired_legacy_v2_ed25519_keys entry rejected with TrustFloorRollback.
        let mut dropped_pk = initial.clone();
        dropped_pk.last_registry_epoch = 11;
        dropped_pk.retired_legacy_v2_ed25519_keys.clear();
        let err_pk = dropped_pk
            .save_atomic(&floor_path)
            .expect_err("shrinking retired_legacy_v2_ed25519_keys must fail");
        assert_eq!(
            err_pk,
            RegistryError::TrustFloorRollback {
                field: "retired_legacy_v2_ed25519_keys".to_string(),
            }
        );
        assert!(err_pk
            .to_string()
            .contains("retired_legacy_v2_ed25519_keys"));

        // On-disk floor remains completely unchanged after all rejected rollbacks.
        assert_eq!(DurableTrustFloor::load(&floor_path).unwrap(), initial);

        // 5. Monotonic advancement (higher epoch, superset retired sets) succeeds.
        let mut advanced = initial.clone();
        advanced.last_registry_epoch = 11;
        advanced
            .retired_legacy_v2_key_ids
            .insert("v2-older".to_string());
        advanced.save_atomic(&floor_path).unwrap();
        assert_eq!(DurableTrustFloor::load(&floor_path).unwrap(), advanced);
    }

    #[test]
    fn key_expiry_enforces_inclusive_boundary_and_rejects_past_expiry() {
        let exp_signer =
            MaintainerSigner::from_seed_refs("exp-key", &[0x81u8; 32], &[0x91u8; 32]).unwrap();
        let mut reg = TrustedE6Registry::new();
        reg.register_public_key(
            exp_signer.key_id(),
            "release-maintainer",
            exp_signer.ed25519_public_key_hex(),
            exp_signer.ml_dsa_87_public_key_hex(),
            Some(2),
            vec![],
        )
        .unwrap();
        assert_eq!(reg.registry_epoch(), 1);

        // Bundle at epoch == exp (2) is accepted; bundle at epoch == exp + 1 (3) -> KeyExpired.
        let bundle_at_exp = exp_signer
            .sign_bundle(2, reg.keys().clone(), BTreeMap::new())
            .unwrap();
        reg.verify_bundle(&bundle_at_exp).unwrap();

        let bundle_past_exp = exp_signer
            .sign_bundle(3, reg.keys().clone(), BTreeMap::new())
            .unwrap();
        assert_eq!(
            reg.verify_bundle(&bundle_past_exp),
            Err(RegistryError::KeyExpired {
                key_id: "exp-key".to_string(),
                expires_at_epoch: 2,
                target_epoch: 3,
            })
        );

        reg.apply_verified_bundle(bundle_at_exp).unwrap();
        assert_eq!(reg.registry_epoch(), 2);

        // Record at epoch == exp (2) succeeds and advances registry_epoch to 3 (exp + 1).
        let rec_at_exp = exp_signer
            .sign_record(
                "rec-exp-ok",
                "core.thermal.limit",
                EvidenceLevel::E6,
                sample_hw(),
                sample_sha256(),
                sample_commit(),
                2,
                "signed at expiry boundary",
            )
            .unwrap();
        reg.verify_record(&rec_at_exp).unwrap();
        reg.insert_verified_record(rec_at_exp).unwrap();
        assert_eq!(reg.registry_epoch(), 3);

        // Record at epoch == exp + 1 (3) fails with KeyExpired.
        let rec_past_exp = exp_signer
            .sign_record(
                "rec-exp-fail",
                "core.thermal.limit",
                EvidenceLevel::E6,
                sample_hw(),
                sample_sha256(),
                sample_commit(),
                3,
                "signed past expiry",
            )
            .unwrap();
        assert_eq!(
            reg.verify_record(&rec_past_exp),
            Err(RegistryError::KeyExpired {
                key_id: "exp-key".to_string(),
                expires_at_epoch: 2,
                target_epoch: 3,
            })
        );
        assert_eq!(
            reg.insert_verified_record(rec_past_exp),
            Err(RegistryError::KeyExpired {
                key_id: "exp-key".to_string(),
                expires_at_epoch: 2,
                target_epoch: 3,
            })
        );
    }

    #[test]
    fn allows_capability_and_key_scope_violation_enforce_dot_boundary() {
        let scoped =
            MaintainerSigner::from_seed_refs("scoped-thermal", &[0x82u8; 32], &[0x92u8; 32])
                .unwrap();
        let mut reg = TrustedE6Registry::new();
        let key_rec = reg
            .register_public_key(
                scoped.key_id(),
                "thermal-ci",
                scoped.ed25519_public_key_hex(),
                scoped.ml_dsa_87_public_key_hex(),
                None,
                vec!["core.thermal".to_string()],
            )
            .unwrap();

        assert!(key_rec.allows_capability("core.thermal"));
        assert!(key_rec.allows_capability("core.thermal.limit"));
        assert!(!key_rec.allows_capability("core.thermal2"));
        assert!(!key_rec.allows_capability("core.fan.set_duty"));

        let epoch = reg.registry_epoch();
        let rec_exact = scoped
            .sign_record(
                "rec-scope-exact",
                "core.thermal",
                EvidenceLevel::E5,
                sample_hw(),
                sample_sha256(),
                sample_commit(),
                epoch,
                "exact prefix match",
            )
            .unwrap();
        reg.verify_record(&rec_exact).unwrap();

        let rec_child = scoped
            .sign_record(
                "rec-scope-child",
                "core.thermal.limit",
                EvidenceLevel::E5,
                sample_hw(),
                sample_sha256(),
                sample_commit(),
                epoch,
                "dot-delimited child match",
            )
            .unwrap();
        reg.verify_record(&rec_child).unwrap();

        let rec_sibling = scoped
            .sign_record(
                "rec-scope-sibling",
                "core.thermal2",
                EvidenceLevel::E5,
                sample_hw(),
                sample_sha256(),
                sample_commit(),
                epoch,
                "must fail dot boundary",
            )
            .unwrap();
        assert_eq!(
            reg.verify_record(&rec_sibling),
            Err(RegistryError::KeyScopeViolation {
                key_id: "scoped-thermal".to_string(),
                capability_id: "core.thermal2".to_string(),
            })
        );
        assert_eq!(
            reg.insert_verified_record(rec_sibling),
            Err(RegistryError::KeyScopeViolation {
                key_id: "scoped-thermal".to_string(),
                capability_id: "core.thermal2".to_string(),
            })
        );
    }

    #[test]
    fn verify_hybrid_detached_accepts_valid_and_rejects_tampered_or_invalid_keys() {
        let signer =
            MaintainerSigner::from_seed_refs("detached-test", &[0x85u8; 32], &[0x95u8; 32])
                .unwrap();
        let ed_pk = signer.ed25519_public_key_hex();
        let ml_pk = signer.ml_dsa_87_public_key_hex();
        let payload = b"detached release evidence payload";
        let sig = signer.sign_payload_hybrid(payload).unwrap();

        verify_hybrid_detached(&ed_pk, &ml_pk, payload, &sig, "release-evidence").unwrap();

        // Tampered payload fails.
        assert_eq!(
            verify_hybrid_detached(
                &ed_pk,
                &ml_pk,
                b"tampered payload",
                &sig,
                "release-evidence"
            ),
            Err(RegistryError::InvalidSignature {
                target: "release-evidence".to_string(),
            })
        );

        // Tampered Ed25519 signature fails.
        let mut bad_ed = sig.clone();
        bad_ed.ed25519_signature_hex = flip_first_hex_char(&bad_ed.ed25519_signature_hex);
        assert_eq!(
            verify_hybrid_detached(&ed_pk, &ml_pk, payload, &bad_ed, "release-evidence"),
            Err(RegistryError::InvalidSignature {
                target: "release-evidence".to_string(),
            })
        );

        // Tampered ML-DSA-87 signature fails.
        let mut bad_ml = sig.clone();
        bad_ml.ml_dsa_87_signature_hex = flip_first_hex_char(&bad_ml.ml_dsa_87_signature_hex);
        assert_eq!(
            verify_hybrid_detached(&ed_pk, &ml_pk, payload, &bad_ml, "release-evidence"),
            Err(RegistryError::InvalidSignature {
                target: "release-evidence".to_string(),
            })
        );

        // Weak Ed25519 public key fails fail-closed.
        assert_eq!(
            verify_hybrid_detached(&"0".repeat(64), &ml_pk, payload, &sig, "release-evidence"),
            Err(RegistryError::InvalidPublicKey {
                key_id: "release-evidence".to_string(),
            })
        );
    }

    #[test]
    fn upgrade_v2_to_v3_with_known_v2_rejects_backdated_transitions() {
        let v2_anchor_sk = Ed25519SigningKey::from_bytes(&[0x95u8; 32]);
        let v2_anchor_pk_hex = encode_hex(&v2_anchor_sk.verifying_key().to_bytes());
        let v2_aux_sk = Ed25519SigningKey::from_bytes(&[0x96u8; 32]);
        let v2_aux_pk_hex = encode_hex(&v2_aux_sk.verifying_key().to_bytes());
        let v3_signer =
            MaintainerSigner::from_seed_refs("maint-v3-bd", &[0x97u8; 32], &[0x98u8; 32]).unwrap();

        let build_upgrade = |aux_status: KeyStatus, aux_reason: Option<String>| {
            let mut keys = BTreeMap::new();
            keys.insert(
                "maint-v2-root".to_string(),
                VersionedKeyRecord::V2(LegacySigningKeyRecordV2 {
                    key_id: "maint-v2-root".to_string(),
                    ed25519_public_key_hex: v2_anchor_pk_hex.clone(),
                    status: KeyStatus::RotatedOut {
                        rotated_at_epoch: 4,
                    },
                    created_at_epoch: 1,
                    revocation_reason: None,
                }),
            );
            keys.insert(
                "maint-v2-aux".to_string(),
                VersionedKeyRecord::V2(LegacySigningKeyRecordV2 {
                    key_id: "maint-v2-aux".to_string(),
                    ed25519_public_key_hex: v2_aux_pk_hex.clone(),
                    status: aux_status,
                    created_at_epoch: 1,
                    revocation_reason: aux_reason,
                }),
            );
            keys.insert(
                v3_signer.key_id().to_string(),
                VersionedKeyRecord::V3(SigningKeyRecord {
                    key_id: v3_signer.key_id().to_string(),
                    ed25519_public_key_hex: v3_signer.ed25519_public_key_hex(),
                    ml_dsa_87_public_key_hex: v3_signer.ml_dsa_87_public_key_hex(),
                    key_fingerprint_sha256: v3_signer.key_fingerprint_sha256(),
                    owner_role: "release-maintainer".to_string(),
                    status: KeyStatus::Active,
                    created_at_epoch: 5,
                    expires_at_epoch: None,
                    allowed_capability_prefixes: vec![],
                    revocation_reason: None,
                }),
            );
            let mut upgrade = UpgradeBundleV2ToV3 {
                target_schema_version: E6_REGISTRY_SCHEMA_VERSION,
                registry_epoch: 5,
                signature_algorithm: SignatureAlgorithm::HybridEd25519MlDsa87,
                keys,
                v2_continuity_signer_key_id: "maint-v2-root".to_string(),
                v2_continuity_ed25519_signature_hex: String::new(),
                v3_self_attestation_key_id: v3_signer.key_id().to_string(),
                v3_self_attestation_signature: HybridSignature {
                    ed25519_signature_hex: String::new(),
                    ml_dsa_87_signature_hex: String::new(),
                },
            };
            let payload = upgrade.canonical_signing_payload();
            upgrade.v2_continuity_ed25519_signature_hex =
                encode_hex(&v2_anchor_sk.sign(&payload).to_bytes());
            upgrade.v3_self_attestation_signature =
                v3_signer.sign_payload_hybrid(&payload).unwrap();
            upgrade
        };

        // Known Active v2 key at current_v2_epoch == 4.
        let mut known_active = BTreeMap::new();
        known_active.insert(
            "maint-v2-aux".to_string(),
            LegacySigningKeyRecordV2 {
                key_id: "maint-v2-aux".to_string(),
                ed25519_public_key_hex: v2_aux_pk_hex.clone(),
                status: KeyStatus::Active,
                created_at_epoch: 1,
                revocation_reason: None,
            },
        );

        // Active -> RotatedOut with rotated_at_epoch < current_v2_epoch (3 < 4) MUST fail.
        let backdated_rot = build_upgrade(
            KeyStatus::RotatedOut {
                rotated_at_epoch: 3,
            },
            None,
        );
        assert!(matches!(
            backdated_rot.verify_and_upgrade_with_known_v2(
                "maint-v2-root",
                &v2_anchor_pk_hex,
                4,
                &known_active,
            ),
            Err(RegistryError::IllegalKeyTransition { key_id, .. }) if key_id == "maint-v2-aux"
        ));

        // Active -> RotatedOut at rotated_at_epoch == current_v2_epoch (4) MUST succeed.
        let valid_rot = build_upgrade(
            KeyStatus::RotatedOut {
                rotated_at_epoch: 4,
            },
            None,
        );
        valid_rot
            .verify_and_upgrade_with_known_v2("maint-v2-root", &v2_anchor_pk_hex, 4, &known_active)
            .expect("Active -> RotatedOut at current_v2_epoch must succeed");

        // Active -> Revoked with revoked_at_epoch <= current_v2_epoch (4 <= 4) MUST fail.
        let backdated_rev = build_upgrade(
            KeyStatus::Revoked {
                revoked_at_epoch: 4,
            },
            Some("backdated revocation".to_string()),
        );
        assert!(matches!(
            backdated_rev.verify_and_upgrade_with_known_v2(
                "maint-v2-root",
                &v2_anchor_pk_hex,
                4,
                &known_active,
            ),
            Err(RegistryError::IllegalKeyTransition { key_id, .. }) if key_id == "maint-v2-aux"
        ));

        // Active -> Revoked at revoked_at_epoch > current_v2_epoch (5 > 4) MUST succeed.
        let valid_rev = build_upgrade(
            KeyStatus::Revoked {
                revoked_at_epoch: 5,
            },
            Some("post-cutoff revocation".to_string()),
        );
        valid_rev
            .verify_and_upgrade_with_known_v2("maint-v2-root", &v2_anchor_pk_hex, 4, &known_active)
            .expect("Active -> Revoked after current_v2_epoch must succeed");

        // Known RotatedOut(2) v2 key at current_v2_epoch == 4.
        let mut known_rotated = BTreeMap::new();
        known_rotated.insert(
            "maint-v2-aux".to_string(),
            LegacySigningKeyRecordV2 {
                key_id: "maint-v2-aux".to_string(),
                ed25519_public_key_hex: v2_aux_pk_hex,
                status: KeyStatus::RotatedOut {
                    rotated_at_epoch: 2,
                },
                created_at_epoch: 1,
                revocation_reason: None,
            },
        );

        // RotatedOut(2) -> Revoked(4) (<= current_v2_epoch) MUST fail even though 4 >= 2.
        assert!(matches!(
            backdated_rev.verify_and_upgrade_with_known_v2(
                "maint-v2-root",
                &v2_anchor_pk_hex,
                4,
                &known_rotated,
            ),
            Err(RegistryError::IllegalKeyTransition { key_id, .. }) if key_id == "maint-v2-aux"
        ));

        // RotatedOut(2) -> Revoked(5) (> current_v2_epoch) MUST succeed.
        valid_rev
            .verify_and_upgrade_with_known_v2("maint-v2-root", &v2_anchor_pk_hex, 4, &known_rotated)
            .expect("RotatedOut -> Revoked after current_v2_epoch must succeed");
    }

    #[test]
    fn capability_coverage_filters_expired_keys_min_level_applicability_and_picks_highest_level() {
        let k_exp =
            MaintainerSigner::from_seed_refs("cov-exp", &[0xa1u8; 32], &[0xb1u8; 32]).unwrap();
        let k_perm =
            MaintainerSigner::from_seed_refs("cov-perm", &[0xa2u8; 32], &[0xb2u8; 32]).unwrap();

        let mut reg = TrustedE6Registry::new();
        reg.register_public_key(
            k_exp.key_id(),
            "release-maintainer",
            k_exp.ed25519_public_key_hex(),
            k_exp.ml_dsa_87_public_key_hex(),
            Some(2),
            vec![],
        )
        .unwrap();

        // Insert E6 record signed by k_exp while k_exp is valid (epoch 1 -> advances to 2).
        let rec_exp = k_exp
            .sign_record(
                "rec-cov-exp",
                "core.fan.set_duty",
                EvidenceLevel::E6,
                sample_hw(),
                sample_sha256(),
                sample_commit(),
                reg.registry_epoch(),
                "signed before expiry",
            )
            .unwrap();
        reg.insert_verified_record(rec_exp).unwrap();
        assert_eq!(
            reg.capability_coverage("core.fan.set_duty", &sample_hw(), EvidenceLevel::E6)
                .unwrap()
                .map(|r| r.record_id.as_str()),
            Some("rec-cov-exp")
        );

        // Registering k_perm advances registry_epoch to 3 (> k_exp's expires_at_epoch 2).
        reg.register_public_key(
            k_perm.key_id(),
            "release-maintainer",
            k_perm.ed25519_public_key_hex(),
            k_perm.ml_dsa_87_public_key_hex(),
            None,
            vec![],
        )
        .unwrap();
        assert_eq!(
            reg.capability_coverage("core.fan.set_duty", &sample_hw(), EvidenceLevel::E0)
                .unwrap(),
            None,
            "expired key record must be skipped by capability_coverage"
        );

        let mut other_hw = sample_hw();
        other_hw.firmware_revision = "2.00.00".to_string();
        let mut unmatched_hw = sample_hw();
        unmatched_hw.board_id = "OTHER-BOARD".to_string();

        let rec_e3 = k_perm
            .sign_record(
                "rec-cov-e3",
                "core.fan.set_duty",
                EvidenceLevel::E3,
                sample_hw(),
                sample_sha256(),
                sample_commit(),
                reg.registry_epoch(),
                "e3 simulation",
            )
            .unwrap();
        reg.insert_verified_record(rec_e3).unwrap();

        let rec_e5 = k_perm
            .sign_record(
                "rec-cov-e5",
                "core.fan.set_duty",
                EvidenceLevel::E5,
                sample_hw(),
                sample_sha256(),
                sample_commit(),
                reg.registry_epoch(),
                "e5 soak verified",
            )
            .unwrap();
        reg.insert_verified_record(rec_e5).unwrap();

        let rec_other_hw = k_perm
            .sign_record(
                "rec-cov-other-hw",
                "core.fan.set_duty",
                EvidenceLevel::E6,
                other_hw.clone(),
                sample_sha256(),
                sample_commit(),
                reg.registry_epoch(),
                "e6 on other firmware",
            )
            .unwrap();
        reg.insert_verified_record(rec_other_hw).unwrap();

        let rec_other_cap = k_perm
            .sign_record(
                "rec-cov-other-cap",
                "core.thermal.limit",
                EvidenceLevel::E6,
                sample_hw(),
                sample_sha256(),
                sample_commit(),
                reg.registry_epoch(),
                "e6 on other capability",
            )
            .unwrap();
        reg.insert_verified_record(rec_other_cap).unwrap();

        // Picks highest non-expired EvidenceLevel (E5 over E3) for matching (capability, applicability).
        let best = reg
            .capability_coverage("core.fan.set_duty", &sample_hw(), EvidenceLevel::E2)
            .unwrap()
            .expect("expected E5 record");
        assert_eq!(best.record_id, "rec-cov-e5");
        assert_eq!(best.evidence_level, EvidenceLevel::E5);

        // min_level filter excludes lower levels (E5 < E6).
        assert_eq!(
            reg.capability_coverage("core.fan.set_duty", &sample_hw(), EvidenceLevel::E6)
                .unwrap(),
            None
        );

        // Applicability match selects the other_hw E6 record; mismatch returns None.
        let other_best = reg
            .capability_coverage("core.fan.set_duty", &other_hw, EvidenceLevel::E6)
            .unwrap()
            .expect("expected other_hw E6 record");
        assert_eq!(other_best.record_id, "rec-cov-other-hw");
        assert_eq!(
            reg.capability_coverage("core.fan.set_duty", &unmatched_hw, EvidenceLevel::E0)
                .unwrap(),
            None
        );
    }

    #[test]
    fn validate_key_record_rejects_zero_created_at_epoch_with_clear_message() {
        let signer =
            MaintainerSigner::from_seed_refs("zero-epoch", &[0xa3u8; 32], &[0xb3u8; 32]).unwrap();
        let bad_key = SigningKeyRecord {
            key_id: signer.key_id().to_string(),
            ed25519_public_key_hex: signer.ed25519_public_key_hex(),
            ml_dsa_87_public_key_hex: signer.ml_dsa_87_public_key_hex(),
            key_fingerprint_sha256: signer.key_fingerprint_sha256(),
            owner_role: "release-maintainer".to_string(),
            status: KeyStatus::Active,
            created_at_epoch: 0,
            expires_at_epoch: None,
            allowed_capability_prefixes: vec![],
            revocation_reason: None,
        };
        assert_eq!(
            validate_key_record(&bad_key, 5),
            Err(RegistryError::IllegalKeyTransition {
                key_id: "zero-epoch".to_string(),
                reason: "created_at_epoch must be >= 1".to_string(),
            })
        );
    }

    #[test]
    fn rotation_handoff_requires_active_unexpired_unrestricted_successor() {
        let k_old =
            MaintainerSigner::from_seed_refs("handoff-old", &[0xa4u8; 32], &[0xb4u8; 32]).unwrap();
        let k_exp =
            MaintainerSigner::from_seed_refs("handoff-exp", &[0xa5u8; 32], &[0xb5u8; 32]).unwrap();
        let k_scoped =
            MaintainerSigner::from_seed_refs("handoff-scoped", &[0xa6u8; 32], &[0xb6u8; 32])
                .unwrap();
        let k_good =
            MaintainerSigner::from_seed_refs("handoff-good", &[0xa7u8; 32], &[0xb7u8; 32]).unwrap();

        let mut producer = TrustedE6Registry::new();
        // Epoch 1: unrestricted active k_old.
        producer
            .register_public_key(
                k_old.key_id(),
                "release-maintainer",
                k_old.ed25519_public_key_hex(),
                k_old.ml_dsa_87_public_key_hex(),
                None,
                vec![],
            )
            .unwrap();
        // Epoch 2: unrestricted active k_exp that expires at epoch 2.
        producer
            .register_public_key(
                k_exp.key_id(),
                "release-maintainer",
                k_exp.ed25519_public_key_hex(),
                k_exp.ml_dsa_87_public_key_hex(),
                Some(2),
                vec![],
            )
            .unwrap();

        let mut verifier = TrustedE6Registry::with_durable_floor_and_anchors(
            producer.durable_floor(),
            producer.keys().clone(),
        )
        .unwrap();

        // Epoch 3: rotate k_old to scoped k_scoped; k_exp is now expired (3 > 2), so no active
        // unexpired unrestricted key remains.
        let mut bad_producer = producer.clone();
        bad_producer
            .rotate_key(
                k_old.key_id(),
                k_scoped.key_id(),
                "fan-maintainer",
                k_scoped.ed25519_public_key_hex(),
                k_scoped.ml_dsa_87_public_key_hex(),
                None,
                vec!["core.fan".to_string()],
            )
            .unwrap();

        assert!(matches!(
            bad_producer.export_rotation_handoff_bundle(&k_old),
            Err(RegistryError::IllegalKeyTransition { key_id, .. }) if key_id == k_old.key_id()
        ));

        // Even a manually signed handoff bundle must be rejected by verify_bundle.
        let crafted_handoff = k_old
            .sign_bundle(
                bad_producer.registry_epoch(),
                bad_producer.keys().clone(),
                bad_producer.records().clone(),
            )
            .unwrap();
        assert!(matches!(
            verifier.verify_bundle(&crafted_handoff),
            Err(RegistryError::IllegalKeyTransition { key_id, .. }) if key_id == k_old.key_id()
        ));

        // Positive control: rotating k_old to an active unexpired unrestricted k_good succeeds.
        producer
            .rotate_key(
                k_old.key_id(),
                k_good.key_id(),
                "release-maintainer",
                k_good.ed25519_public_key_hex(),
                k_good.ml_dsa_87_public_key_hex(),
                None,
                vec![],
            )
            .unwrap();
        let valid_handoff = producer
            .export_rotation_handoff_bundle(&k_old)
            .expect("handoff with active unexpired unrestricted successor must succeed");
        verifier
            .apply_verified_bundle(valid_handoff)
            .expect("verifier must accept valid rotation handoff bundle");
    }

    #[test]
    fn upgrade_v2_to_v3_json_rejects_unknown_fields_and_duplicate_keys() {
        let v2_anchor_sk = Ed25519SigningKey::from_bytes(&[0xa8u8; 32]);
        let v2_anchor_pk_hex = encode_hex(&v2_anchor_sk.verifying_key().to_bytes());
        let v3_signer =
            MaintainerSigner::from_seed_refs("maint-v3-json", &[0xa9u8; 32], &[0xb9u8; 32])
                .unwrap();

        let mut keys = BTreeMap::new();
        keys.insert(
            "maint-v2-root".to_string(),
            VersionedKeyRecord::V2(LegacySigningKeyRecordV2 {
                key_id: "maint-v2-root".to_string(),
                ed25519_public_key_hex: v2_anchor_pk_hex,
                status: KeyStatus::RotatedOut {
                    rotated_at_epoch: 4,
                },
                created_at_epoch: 1,
                revocation_reason: None,
            }),
        );
        keys.insert(
            v3_signer.key_id().to_string(),
            VersionedKeyRecord::V3(SigningKeyRecord {
                key_id: v3_signer.key_id().to_string(),
                ed25519_public_key_hex: v3_signer.ed25519_public_key_hex(),
                ml_dsa_87_public_key_hex: v3_signer.ml_dsa_87_public_key_hex(),
                key_fingerprint_sha256: v3_signer.key_fingerprint_sha256(),
                owner_role: "release-maintainer".to_string(),
                status: KeyStatus::Active,
                created_at_epoch: 5,
                expires_at_epoch: None,
                allowed_capability_prefixes: vec![],
                revocation_reason: None,
            }),
        );
        let mut upgrade = UpgradeBundleV2ToV3 {
            target_schema_version: E6_REGISTRY_SCHEMA_VERSION,
            registry_epoch: 5,
            signature_algorithm: SignatureAlgorithm::HybridEd25519MlDsa87,
            keys,
            v2_continuity_signer_key_id: "maint-v2-root".to_string(),
            v2_continuity_ed25519_signature_hex: String::new(),
            v3_self_attestation_key_id: v3_signer.key_id().to_string(),
            v3_self_attestation_signature: HybridSignature {
                ed25519_signature_hex: String::new(),
                ml_dsa_87_signature_hex: String::new(),
            },
        };
        let payload = upgrade.canonical_signing_payload();
        upgrade.v2_continuity_ed25519_signature_hex =
            encode_hex(&v2_anchor_sk.sign(&payload).to_bytes());
        upgrade.v3_self_attestation_signature = v3_signer.sign_payload_hybrid(&payload).unwrap();

        let valid_json = serde_json::to_string(&upgrade).unwrap();
        let parsed = UpgradeBundleV2ToV3::from_json_str(&valid_json).unwrap();
        assert_eq!(parsed, upgrade);

        // Unknown field is rejected by #[serde(deny_unknown_fields)].
        let mut with_unknown = serde_json::to_value(&upgrade).unwrap();
        with_unknown.as_object_mut().unwrap().insert(
            "unexpected_extra_field".to_string(),
            serde_json::Value::Bool(true),
        );
        let err_unknown = serde_json::from_value::<UpgradeBundleV2ToV3>(with_unknown)
            .expect_err("unknown field in UpgradeBundleV2ToV3 must fail");
        assert!(
            err_unknown.to_string().contains("unknown field"),
            "expected unknown field error, got: {err_unknown}"
        );

        // Duplicate JSON keys inside `keys` map are rejected by deserialize_btree_map_no_duplicates.
        let entry_json = serde_json::to_string(upgrade.keys.get("maint-v2-root").unwrap()).unwrap();
        let mut empty_keys_val = serde_json::to_value(&upgrade).unwrap();
        empty_keys_val
            .as_object_mut()
            .unwrap()
            .insert("keys".to_string(), serde_json::json!({}));
        let base_json = serde_json::to_string(&empty_keys_val).unwrap();
        let dup_keys =
            format!(r#""keys":{{"maint-v2-root":{entry_json},"maint-v2-root":{entry_json}}}"#);
        let dup_json = base_json.replacen(r#""keys":{}"#, &dup_keys, 1);
        assert_ne!(dup_json, base_json);
        let err_dup = UpgradeBundleV2ToV3::from_json_str(&dup_json)
            .expect_err("duplicate key in UpgradeBundleV2ToV3.keys must fail");
        assert!(
            err_dup.to_string().contains("duplicate JSON object key"),
            "expected duplicate key error, got: {err_dup}"
        );
    }

    #[test]
    fn durable_trust_floor_load_fails_closed_on_malformed_downgraded_or_invalid_keys() {
        let dir = TempDirGuard::new("ucc_e6_floor_load_fail_closed");
        let floor_path = dir.path().join("trust_floor.json");

        // 1. Broken JSON.
        fs::write(&floor_path, "{broken json").unwrap();
        assert!(matches!(
            DurableTrustFloor::load(&floor_path),
            Err(RegistryError::MalformedBundleJson { .. })
        ));

        // 2. Unknown field rejected by #[serde(deny_unknown_fields)].
        fs::write(
            &floor_path,
            r#"{"min_schema_version":3,"last_registry_epoch":1,"unexpected_field":true}"#,
        )
        .unwrap();
        assert!(matches!(
            DurableTrustFloor::load(&floor_path),
            Err(RegistryError::MalformedBundleJson { .. })
        ));

        // 3. Schema downgrade (min_schema_version < 3).
        fs::write(
            &floor_path,
            r#"{"min_schema_version":2,"last_registry_epoch":1}"#,
        )
        .unwrap();
        assert_eq!(
            DurableTrustFloor::load(&floor_path),
            Err(RegistryError::UnsupportedSchemaVersion {
                found: 2,
                expected: E6_REGISTRY_SCHEMA_VERSION,
            })
        );

        // 4. Weak Ed25519 key in retired_legacy_v2_ed25519_keys.
        let weak_pk = "00".repeat(ED25519_PUBLIC_KEY_LEN);
        fs::write(
            &floor_path,
            format!(
                r#"{{"min_schema_version":3,"last_registry_epoch":1,"retired_legacy_v2_ed25519_keys":["{weak_pk}"]}}"#
            ),
        )
        .unwrap();
        assert_eq!(
            DurableTrustFloor::load(&floor_path),
            Err(RegistryError::InvalidPublicKey {
                key_id: "retired_legacy_v2_ed25519_keys".to_string(),
            })
        );

        // 5. Non-hex / invalid-length key in retired_legacy_v2_ed25519_keys.
        fs::write(
            &floor_path,
            r#"{"min_schema_version":3,"last_registry_epoch":1,"retired_legacy_v2_ed25519_keys":["not-valid-hex"]}"#,
        )
        .unwrap();
        assert!(matches!(
            DurableTrustFloor::load(&floor_path),
            Err(RegistryError::InvalidField { field, .. }) if field == "retired_legacy_v2_ed25519_keys"
        ));
    }

    #[test]
    fn rotated_out_key_boundary_verify_record_vs_insert_verified_record() {
        let k_old =
            MaintainerSigner::from_seed_refs("rot-bnd-old", &[0xaau8; 32], &[0xbau8; 32]).unwrap();
        let k_new =
            MaintainerSigner::from_seed_refs("rot-bnd-new", &[0xabu8; 32], &[0xbbu8; 32]).unwrap();

        let mut reg = TrustedE6Registry::new();
        // Epoch 1: register k_old.
        reg.register_public_key(
            k_old.key_id(),
            "release-maintainer",
            k_old.ed25519_public_key_hex(),
            k_old.ml_dsa_87_public_key_hex(),
            None,
            vec![],
        )
        .unwrap();
        // Epoch 2: rotate k_old -> k_new (k_old becomes RotatedOut { rotated_at_epoch: 1 }).
        reg.rotate_key(
            k_old.key_id(),
            k_new.key_id(),
            "release-maintainer",
            k_new.ed25519_public_key_hex(),
            k_new.ml_dsa_87_public_key_hex(),
            None,
            vec![],
        )
        .unwrap();
        assert_eq!(reg.registry_epoch(), 2);

        // Record signed at exact rotated_at_epoch (1): strict verify_record and
        // insert_verified_record both reject with KeyNotActive, while historical
        // verify_record_at_signing_epoch succeeds.
        let rec_at_rot = k_old
            .sign_record(
                "rec-at-rot",
                "core.fan.set_duty",
                EvidenceLevel::E6,
                sample_hw(),
                sample_sha256(),
                sample_commit(),
                1,
                "signed at rotated_at_epoch boundary",
            )
            .unwrap();
        assert_eq!(
            reg.verify_record(&rec_at_rot),
            Err(RegistryError::KeyNotActive {
                key_id: k_old.key_id().to_string(),
            })
        );
        reg.verify_record_at_signing_epoch(&rec_at_rot).expect(
            "verify_record_at_signing_epoch must accept historical record at rotated_at_epoch",
        );
        assert_eq!(
            reg.insert_verified_record(rec_at_rot),
            Err(RegistryError::KeyNotActive {
                key_id: k_old.key_id().to_string(),
            })
        );

        // Record signed after rotated_at_epoch (2 > 1): strict verify_record and
        // insert_verified_record reject with KeyNotActive, while historical
        // verify_record_at_signing_epoch rejects with RecordEpochOutOfBounds.
        let rec_after_rot = k_old
            .sign_record(
                "rec-after-rot",
                "core.fan.set_duty",
                EvidenceLevel::E6,
                sample_hw(),
                sample_sha256(),
                sample_commit(),
                2,
                "signed after rotated_at_epoch",
            )
            .unwrap();
        assert_eq!(
            reg.verify_record(&rec_after_rot),
            Err(RegistryError::KeyNotActive {
                key_id: k_old.key_id().to_string(),
            })
        );
        assert_eq!(
            reg.verify_record_at_signing_epoch(&rec_after_rot),
            Err(RegistryError::RecordEpochOutOfBounds {
                record_id: "rec-after-rot".to_string(),
                key_id: k_old.key_id().to_string(),
                record_epoch: 2,
            })
        );
        assert_eq!(
            reg.insert_verified_record(rec_after_rot),
            Err(RegistryError::KeyNotActive {
                key_id: k_old.key_id().to_string(),
            })
        );
    }

    #[test]
    fn expired_key_at_current_registry_epoch_is_rejected_by_both_verify_record_and_capability_coverage(
    ) {
        let k_exp =
            MaintainerSigner::from_seed_refs("exp-parity-1", &[0xc1u8; 32], &[0xd1u8; 32]).unwrap();
        let k_other =
            MaintainerSigner::from_seed_refs("exp-parity-2", &[0xc2u8; 32], &[0xd2u8; 32]).unwrap();

        let mut reg = TrustedE6Registry::new();
        // Epoch 1: register k_exp expiring at epoch 2.
        reg.register_public_key(
            k_exp.key_id(),
            "release-maintainer",
            k_exp.ed25519_public_key_hex(),
            k_exp.ml_dsa_87_public_key_hex(),
            Some(2),
            vec![],
        )
        .unwrap();

        // Sign and insert record at epoch 1 (registry advances to epoch 2, still <= 2).
        let rec = k_exp
            .sign_record(
                "rec-exp-parity",
                "core.fan.set_duty",
                EvidenceLevel::E6,
                sample_hw(),
                sample_sha256(),
                sample_commit(),
                1,
                "signed while key is active",
            )
            .unwrap();
        reg.verify_record(&rec).unwrap();
        reg.insert_verified_record(rec.clone()).unwrap();
        assert_eq!(reg.registry_epoch(), 2);
        reg.verify_record(&rec).unwrap();
        assert_eq!(
            reg.capability_coverage("core.fan.set_duty", &sample_hw(), EvidenceLevel::E6)
                .unwrap()
                .map(|r| r.record_id.as_str()),
            Some("rec-exp-parity")
        );

        // Registering k_other advances registry_epoch to 3 (> k_exp's expires_at_epoch 2).
        reg.register_public_key(
            k_other.key_id(),
            "release-maintainer",
            k_other.ed25519_public_key_hex(),
            k_other.ml_dsa_87_public_key_hex(),
            None,
            vec![],
        )
        .unwrap();
        assert_eq!(reg.registry_epoch(), 3);

        // Both strict verify_record and capability_coverage must reject the expired key.
        assert_eq!(
            reg.verify_record(&rec),
            Err(RegistryError::KeyExpired {
                key_id: k_exp.key_id().to_string(),
                expires_at_epoch: 2,
                target_epoch: 3,
            })
        );
        assert_eq!(
            reg.capability_coverage("core.fan.set_duty", &sample_hw(), EvidenceLevel::E0)
                .unwrap(),
            None
        );
        // Historical verification at signing epoch (1 <= 2) remains available explicitly.
        reg.verify_record_at_signing_epoch(&rec).unwrap();
    }

    #[test]
    fn registry_epoch_u64_max_returns_epoch_overflow() {
        let k1 = MaintainerSigner::from_seed_refs("ovf-k1", &[0xacu8; 32], &[0xbcu8; 32]).unwrap();
        let k2 = MaintainerSigner::from_seed_refs("ovf-k2", &[0xadu8; 32], &[0xbdu8; 32]).unwrap();

        let floor = DurableTrustFloor::new(E6_REGISTRY_SCHEMA_VERSION, u64::MAX).unwrap();
        let mut anchors = BTreeMap::new();
        anchors.insert(
            k1.key_id().to_string(),
            SigningKeyRecord {
                key_id: k1.key_id().to_string(),
                ed25519_public_key_hex: k1.ed25519_public_key_hex(),
                ml_dsa_87_public_key_hex: k1.ml_dsa_87_public_key_hex(),
                key_fingerprint_sha256: k1.key_fingerprint_sha256(),
                owner_role: "release-maintainer".to_string(),
                status: KeyStatus::Active,
                created_at_epoch: 1,
                expires_at_epoch: None,
                allowed_capability_prefixes: vec![],
                revocation_reason: None,
            },
        );
        let mut reg = TrustedE6Registry::with_durable_floor_and_anchors(floor, anchors).unwrap();

        assert_eq!(
            reg.register_public_key(
                k2.key_id(),
                "release-maintainer",
                k2.ed25519_public_key_hex(),
                k2.ml_dsa_87_public_key_hex(),
                None,
                vec![],
            ),
            Err(RegistryError::EpochOverflow)
        );
        assert_eq!(
            reg.rotate_key(
                k1.key_id(),
                k2.key_id(),
                "release-maintainer",
                k2.ed25519_public_key_hex(),
                k2.ml_dsa_87_public_key_hex(),
                None,
                vec![],
            ),
            Err(RegistryError::EpochOverflow)
        );
        assert_eq!(
            reg.revoke_key(k1.key_id(), "overflow test"),
            Err(RegistryError::EpochOverflow)
        );
        let rec = k1
            .sign_record(
                "rec-ovf",
                "core.fan.set_duty",
                EvidenceLevel::E6,
                sample_hw(),
                sample_sha256(),
                sample_commit(),
                u64::MAX,
                "overflow record",
            )
            .unwrap();
        assert_eq!(
            reg.insert_verified_record(rec),
            Err(RegistryError::EpochOverflow)
        );
    }

    #[test]
    fn durable_trust_floor_bounded_read_enforces_max_trust_floor_bytes() {
        let dir = TempDirGuard::new("ucc_e6_floor_size_limit");
        let floor_path = dir.path().join("trust_floor.json");

        // Exact MAX_TRUST_FLOOR_BYTES file succeeds for both load and monotonic save_atomic.
        let base_json = r#"{"min_schema_version":3,"last_registry_epoch":1}"#;
        let pad_len = MAX_TRUST_FLOOR_BYTES - base_json.len();
        fs::write(&floor_path, format!("{base_json}{}", " ".repeat(pad_len))).unwrap();
        let loaded = DurableTrustFloor::load(&floor_path)
            .expect("trust floor at exact MAX_TRUST_FLOOR_BYTES must load");
        assert_eq!(loaded.last_registry_epoch, 1);

        let next_floor = DurableTrustFloor::new(E6_REGISTRY_SCHEMA_VERSION, 2).unwrap();
        next_floor
            .save_atomic(&floor_path)
            .expect("save_atomic over exact-limit existing floor must succeed");
        assert_eq!(DurableTrustFloor::load(&floor_path).unwrap(), next_floor);

        // MAX_TRUST_FLOOR_BYTES + 1 bytes fails closed in both load and save_atomic.
        fs::write(&floor_path, vec![b' '; MAX_TRUST_FLOOR_BYTES + 1]).unwrap();
        assert!(matches!(
            DurableTrustFloor::load(&floor_path),
            Err(RegistryError::IoError { reason }) if reason.contains("exceeds maximum allowed size")
        ));
        let newer_floor = DurableTrustFloor::new(E6_REGISTRY_SCHEMA_VERSION, 3).unwrap();
        assert!(matches!(
            newer_floor.save_atomic(&floor_path),
            Err(RegistryError::IoError { reason }) if reason.contains("exceeds maximum allowed size")
        ));
    }

    #[test]
    fn allowed_capability_prefixes_rejects_leading_trailing_and_double_dots() {
        let k_root =
            MaintainerSigner::from_seed_refs("pfx-root", &[0xb1u8; 32], &[0xc1u8; 32]).unwrap();
        let k_bad =
            MaintainerSigner::from_seed_refs("pfx-bad", &[0xb2u8; 32], &[0xc2u8; 32]).unwrap();
        let k_rot =
            MaintainerSigner::from_seed_refs("pfx-rot", &[0xb3u8; 32], &[0xc3u8; 32]).unwrap();

        let mut reg = TrustedE6Registry::new();
        reg.register_public_key(
            k_root.key_id(),
            "release-maintainer",
            k_root.ed25519_public_key_hex(),
            k_root.ml_dsa_87_public_key_hex(),
            None,
            vec![],
        )
        .unwrap();

        for invalid in [".core", "core.fan.", "core..fan", "."] {
            assert!(
                matches!(
                    reg.register_public_key(
                        k_bad.key_id(),
                        "scoped-maintainer",
                        k_bad.ed25519_public_key_hex(),
                        k_bad.ml_dsa_87_public_key_hex(),
                        None,
                        vec![invalid.to_string()],
                    ),
                    Err(RegistryError::InvalidField { ref field, .. })
                        if field == "allowed_capability_prefixes"
                ),
                "register_public_key must reject invalid prefix `{invalid}`"
            );

            assert!(
                matches!(
                    reg.rotate_key(
                        k_root.key_id(),
                        k_rot.key_id(),
                        "scoped-maintainer",
                        k_rot.ed25519_public_key_hex(),
                        k_rot.ml_dsa_87_public_key_hex(),
                        None,
                        vec![invalid.to_string()],
                    ),
                    Err(RegistryError::InvalidField { ref field, .. })
                        if field == "new_allowed_capability_prefixes"
                ),
                "rotate_key must reject invalid prefix `{invalid}`"
            );

            // Also rejected when arriving inside a signed RegistryBundle via validate_key_record.
            let mut bundle_keys = reg.keys().clone();
            bundle_keys.insert(
                k_bad.key_id().to_string(),
                SigningKeyRecord {
                    key_id: k_bad.key_id().to_string(),
                    ed25519_public_key_hex: k_bad.ed25519_public_key_hex(),
                    ml_dsa_87_public_key_hex: k_bad.ml_dsa_87_public_key_hex(),
                    key_fingerprint_sha256: k_bad.key_fingerprint_sha256(),
                    owner_role: "scoped-maintainer".to_string(),
                    status: KeyStatus::Active,
                    created_at_epoch: 2,
                    expires_at_epoch: None,
                    allowed_capability_prefixes: vec![invalid.to_string()],
                    revocation_reason: None,
                },
            );
            let bundle = k_root.sign_bundle(2, bundle_keys, BTreeMap::new()).unwrap();
            assert!(
                matches!(
                    reg.verify_bundle(&bundle),
                    Err(RegistryError::InvalidField { ref field, .. })
                        if field == "allowed_capability_prefixes"
                ),
                "verify_bundle must reject invalid prefix `{invalid}`"
            );
        }
    }

    #[test]
    fn verify_bundle_rejects_schema_version_below_min_schema_version_floor() {
        let k1 =
            MaintainerSigner::from_seed_refs("floor4-k1", &[0xb4u8; 32], &[0xc4u8; 32]).unwrap();
        let floor = DurableTrustFloor::new(4, 1).unwrap();
        let mut anchors = BTreeMap::new();
        anchors.insert(
            k1.key_id().to_string(),
            SigningKeyRecord {
                key_id: k1.key_id().to_string(),
                ed25519_public_key_hex: k1.ed25519_public_key_hex(),
                ml_dsa_87_public_key_hex: k1.ml_dsa_87_public_key_hex(),
                key_fingerprint_sha256: k1.key_fingerprint_sha256(),
                owner_role: "release-maintainer".to_string(),
                status: KeyStatus::Active,
                created_at_epoch: 1,
                expires_at_epoch: None,
                allowed_capability_prefixes: vec![],
                revocation_reason: None,
            },
        );
        let verifier = TrustedE6Registry::with_durable_floor_and_anchors(floor, anchors.clone())
            .expect("floor=4 registry must initialize");

        // Bundle carries schema_version = 3 while durable floor demands >= 4.
        let bundle = k1.sign_bundle(2, anchors, BTreeMap::new()).unwrap();
        assert_eq!(bundle.schema_version, 3);
        assert_eq!(
            verifier.verify_bundle(&bundle),
            Err(RegistryError::UnsupportedSchemaVersion {
                found: 3,
                expected: 4,
            })
        );
    }

    #[test]
    fn bundle_records_rejects_map_key_mismatch_and_duplicate_json_keys() {
        let k1 = MaintainerSigner::from_seed_refs("brec-k1", &[0xb5u8; 32], &[0xc5u8; 32]).unwrap();
        let mut verifier = TrustedE6Registry::new();
        verifier
            .register_public_key(
                k1.key_id(),
                "release-maintainer",
                k1.ed25519_public_key_hex(),
                k1.ml_dsa_87_public_key_hex(),
                None,
                vec![],
            )
            .unwrap();

        let rec = k1
            .sign_record(
                "rec-inner",
                "core.fan.set_duty",
                EvidenceLevel::E6,
                sample_hw(),
                sample_sha256(),
                sample_commit(),
                2,
                "record for map key checks",
            )
            .unwrap();

        // 1. MapKeyMismatch in bundle.records.
        let mut mismatched_records = BTreeMap::new();
        mismatched_records.insert("rec-wrong-key".to_string(), rec.clone());
        let mismatched_bundle = k1
            .sign_bundle(2, verifier.keys().clone(), mismatched_records)
            .unwrap();
        assert_eq!(
            verifier.verify_bundle(&mismatched_bundle),
            Err(RegistryError::MapKeyMismatch {
                map_key: "rec-wrong-key".to_string(),
                inner_id: "rec-inner".to_string(),
            })
        );

        // 2. Duplicate JSON keys inside bundle.records.
        let mut valid_records = BTreeMap::new();
        valid_records.insert(rec.record_id.clone(), rec.clone());
        let valid_bundle = k1
            .sign_bundle(2, verifier.keys().clone(), valid_records)
            .unwrap();
        let rec_json = serde_json::to_string(&rec).unwrap();
        let mut empty_records_val = serde_json::to_value(&valid_bundle).unwrap();
        empty_records_val
            .as_object_mut()
            .unwrap()
            .insert("records".to_string(), serde_json::json!({}));
        let base_json = serde_json::to_string(&empty_records_val).unwrap();
        let dup_records = format!(r#""records":{{"rec-inner":{rec_json},"rec-inner":{rec_json}}}"#);
        let dup_json = base_json.replacen(r#""records":{}"#, &dup_records, 1);
        assert_ne!(dup_json, base_json);
        assert!(matches!(
            RegistryBundle::from_json_str(&dup_json),
            Err(RegistryError::MalformedBundleJson { reason })
                if reason.contains("duplicate JSON object key")
        ));
    }

    #[test]
    fn verify_bundle_rejects_records_from_revoked_expired_or_unauthorized_keys() {
        let k_root =
            MaintainerSigner::from_seed_refs("brec-root", &[0xb6u8; 32], &[0xc6u8; 32]).unwrap();
        let k_rev =
            MaintainerSigner::from_seed_refs("brec-rev", &[0xb7u8; 32], &[0xc7u8; 32]).unwrap();
        let k_exp =
            MaintainerSigner::from_seed_refs("brec-exp", &[0xb8u8; 32], &[0xc8u8; 32]).unwrap();
        let k_scoped =
            MaintainerSigner::from_seed_refs("brec-scoped", &[0xb9u8; 32], &[0xc9u8; 32]).unwrap();

        let mut base = TrustedE6Registry::new();
        base.register_public_key(
            k_root.key_id(),
            "release-maintainer",
            k_root.ed25519_public_key_hex(),
            k_root.ml_dsa_87_public_key_hex(),
            None,
            vec![],
        )
        .unwrap();

        // 1. Record signed by a revoked key in bundle.records.
        let mut prod_rev = base.clone();
        prod_rev
            .register_public_key(
                k_rev.key_id(),
                "release-maintainer",
                k_rev.ed25519_public_key_hex(),
                k_rev.ml_dsa_87_public_key_hex(),
                None,
                vec![],
            )
            .unwrap();
        let rec_rev = k_rev
            .sign_record(
                "rec-from-revoked",
                "core.fan.set_duty",
                EvidenceLevel::E6,
                sample_hw(),
                sample_sha256(),
                sample_commit(),
                2,
                "signed before revocation",
            )
            .unwrap();
        prod_rev.revoke_key(k_rev.key_id(), "compromised").unwrap();
        let mut records_rev = BTreeMap::new();
        records_rev.insert(rec_rev.record_id.clone(), rec_rev);
        let bundle_rev = k_root
            .sign_bundle(
                prod_rev.registry_epoch(),
                prod_rev.keys().clone(),
                records_rev,
            )
            .unwrap();
        assert_eq!(
            base.verify_bundle(&bundle_rev),
            Err(RegistryError::KeyRevoked {
                key_id: k_rev.key_id().to_string(),
                revoked_at_epoch: 3,
            })
        );

        // 2. Record signed by an expired key past expires_at_epoch in bundle.records.
        let mut prod_exp = base.clone();
        prod_exp
            .register_public_key(
                k_exp.key_id(),
                "release-maintainer",
                k_exp.ed25519_public_key_hex(),
                k_exp.ml_dsa_87_public_key_hex(),
                Some(2),
                vec![],
            )
            .unwrap();
        let rec_exp = k_exp
            .sign_record(
                "rec-from-expired",
                "core.fan.set_duty",
                EvidenceLevel::E6,
                sample_hw(),
                sample_sha256(),
                sample_commit(),
                3,
                "signed after expiry epoch 2",
            )
            .unwrap();
        let mut records_exp = BTreeMap::new();
        records_exp.insert(rec_exp.record_id.clone(), rec_exp);
        let bundle_exp = k_root
            .sign_bundle(3, prod_exp.keys().clone(), records_exp)
            .unwrap();
        assert_eq!(
            base.verify_bundle(&bundle_exp),
            Err(RegistryError::KeyExpired {
                key_id: k_exp.key_id().to_string(),
                expires_at_epoch: 2,
                target_epoch: 3,
            })
        );

        // 3. Record signed by an unauthorized (out-of-scope) key in bundle.records.
        let mut prod_scoped = base.clone();
        prod_scoped
            .register_public_key(
                k_scoped.key_id(),
                "thermal-maintainer",
                k_scoped.ed25519_public_key_hex(),
                k_scoped.ml_dsa_87_public_key_hex(),
                None,
                vec!["core.thermal".to_string()],
            )
            .unwrap();
        let rec_unauth = k_scoped
            .sign_record(
                "rec-from-unauth",
                "core.fan.set_duty",
                EvidenceLevel::E6,
                sample_hw(),
                sample_sha256(),
                sample_commit(),
                2,
                "out-of-scope capability",
            )
            .unwrap();
        let mut records_scoped = BTreeMap::new();
        records_scoped.insert(rec_unauth.record_id.clone(), rec_unauth);
        let bundle_scoped = k_root
            .sign_bundle(
                prod_scoped.registry_epoch(),
                prod_scoped.keys().clone(),
                records_scoped,
            )
            .unwrap();
        assert_eq!(
            base.verify_bundle(&bundle_scoped),
            Err(RegistryError::KeyScopeViolation {
                key_id: k_scoped.key_id().to_string(),
                capability_id: "core.fan.set_duty".to_string(),
            })
        );
    }

    #[test]
    fn durable_trust_floor_save_atomic_handles_concurrent_writers_monotonically() {
        let dir = TempDirGuard::new("ucc_e6_floor_concurrent");
        let floor_path = dir.path().join("trust_floor.json");
        let threads = 8usize;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(threads));

        let outcomes: Vec<Result<(), RegistryError>> = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(threads);
            for idx in 0..threads {
                let path = floor_path.as_path();
                let bar = std::sync::Arc::clone(&barrier);
                handles.push(s.spawn(move || {
                    let floor =
                        DurableTrustFloor::new(E6_REGISTRY_SCHEMA_VERSION, idx as u64 + 1).unwrap();
                    bar.wait();
                    floor.save_atomic(path)
                }));
            }
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });

        let mut ok_count = 0usize;
        for res in outcomes {
            match res {
                Ok(()) => ok_count += 1,
                Err(RegistryError::RollbackDetected { .. }) => {}
                Err(other) => panic!("unexpected concurrent save_atomic error: {other:?}"),
            }
        }
        assert!(ok_count >= 1, "at least one concurrent save must succeed");

        let final_floor = DurableTrustFloor::load(&floor_path).unwrap();
        assert_eq!(final_floor.last_registry_epoch, threads as u64);
    }

    #[cfg(unix)]
    #[test]
    fn durable_trust_floor_rejects_symlinks_and_directory_paths() {
        use std::os::unix::fs::symlink;

        let floor = DurableTrustFloor::new(E6_REGISTRY_SCHEMA_VERSION, 2).unwrap();

        // (a) Symlink at floor_path rejected by both load and save_atomic.
        let dir_sym_floor = TempDirGuard::new("ucc_e6_floor_symlink_path");
        let target_file = dir_sym_floor.path().join("real_floor.json");
        let existing_floor = DurableTrustFloor::new(E6_REGISTRY_SCHEMA_VERSION, 1).unwrap();
        existing_floor.save_atomic(&target_file).unwrap();
        let sym_floor_path = dir_sym_floor.path().join("trust_floor.json");
        symlink(&target_file, &sym_floor_path).unwrap();

        assert!(matches!(
            DurableTrustFloor::load(&sym_floor_path),
            Err(RegistryError::IoError { ref reason })
                if reason.contains("refusing to follow symlink trust floor file")
        ));
        assert!(matches!(
            floor.save_atomic(&sym_floor_path),
            Err(RegistryError::IoError { ref reason })
                if reason.contains("refusing to follow symlink trust floor file")
        ));
        assert_eq!(
            DurableTrustFloor::load(&target_file).unwrap(),
            existing_floor,
            "symlink target must remain unmodified"
        );

        // (b) Symlink at .<file_name>.lock rejected by save_atomic.
        let dir_sym_lock = TempDirGuard::new("ucc_e6_floor_symlink_lock");
        let lock_target = dir_sym_lock.path().join("real_lock");
        fs::write(&lock_target, b"lock-target").unwrap();
        let lock_symlink = dir_sym_lock.path().join(".trust_floor.json.lock");
        symlink(&lock_target, &lock_symlink).unwrap();
        let floor_under_sym_lock = dir_sym_lock.path().join("trust_floor.json");

        assert!(matches!(
            floor.save_atomic(&floor_under_sym_lock),
            Err(RegistryError::IoError { ref reason })
                if reason.contains("refusing to follow symlink lock file")
        ));
        assert!(
            !floor_under_sym_lock.exists(),
            "floor file must not be created when lock path is a symlink"
        );

        // (c) Directory at floor_path rejected by both load and save_atomic.
        let dir_as_floor = TempDirGuard::new("ucc_e6_floor_dir_path");
        let floor_dir = dir_as_floor.path().join("trust_floor.json");
        fs::create_dir(&floor_dir).unwrap();

        assert!(matches!(
            DurableTrustFloor::load(&floor_dir),
            Err(RegistryError::IoError { ref reason })
                if reason.contains("is not a regular file")
        ));
        assert!(matches!(
            floor.save_atomic(&floor_dir),
            Err(RegistryError::IoError { ref reason })
                if reason.contains("is not a regular file")
        ));
    }

    #[test]
    fn durable_trust_floor_save_atomic_waits_for_external_os_file_lock() {
        let dir = TempDirGuard::new("ucc_e6_floor_external_lock");
        let floor_path = dir.path().join("trust_floor.json");
        let lock_path = dir.path().join(".trust_floor.json.lock");

        let external_lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        external_lock.lock().unwrap();

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let released = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let floor = DurableTrustFloor::new(E6_REGISTRY_SCHEMA_VERSION, 3).unwrap();

        let bar_worker = std::sync::Arc::clone(&barrier);
        let rel_worker = std::sync::Arc::clone(&released);
        let path_worker = floor_path.clone();
        let floor_worker = floor.clone();
        let handle = std::thread::spawn(move || {
            bar_worker.wait();
            floor_worker.save_atomic(&path_worker)?;
            assert!(
                rel_worker.load(Ordering::SeqCst),
                "save_atomic must not complete before external OS lock is released"
            );
            Ok::<(), RegistryError>(())
        });

        barrier.wait();
        std::thread::sleep(std::time::Duration::from_millis(80));
        assert!(
            !floor_path.exists(),
            "floor file must not appear while external OS lock is still held"
        );
        released.store(true, Ordering::SeqCst);
        drop(external_lock);

        handle
            .join()
            .unwrap()
            .expect("save_atomic must succeed once external OS lock is released");
        assert_eq!(DurableTrustFloor::load(&floor_path).unwrap(), floor);
    }

    #[test]
    fn rotate_at_exact_expiry_epoch_then_export_rotation_handoff_fails_with_key_expired() {
        let k_old =
            MaintainerSigner::from_seed_refs("rot-exp-old", &[0xbau8; 32], &[0xcau8; 32]).unwrap();
        let k_new =
            MaintainerSigner::from_seed_refs("rot-exp-new", &[0xbbu8; 32], &[0xcbu8; 32]).unwrap();

        let mut reg = TrustedE6Registry::new();
        // Epoch 1: register k_old with expires_at_epoch == 1.
        reg.register_public_key(
            k_old.key_id(),
            "release-maintainer",
            k_old.ed25519_public_key_hex(),
            k_old.ml_dsa_87_public_key_hex(),
            Some(1),
            vec![],
        )
        .unwrap();
        assert_eq!(reg.registry_epoch(), 1);

        // Rotation at self.registry_epoch == expires_at_epoch (1 == 1) succeeds and advances to 2.
        reg.rotate_key(
            k_old.key_id(),
            k_new.key_id(),
            "release-maintainer",
            k_new.ed25519_public_key_hex(),
            k_new.ml_dsa_87_public_key_hex(),
            None,
            vec![],
        )
        .expect("rotation at exact expires_at_epoch must succeed");
        assert_eq!(reg.registry_epoch(), 2);

        // Exporting a rotation handoff bundle signed by k_old at epoch 2 > 1 must fail with KeyExpired.
        assert_eq!(
            reg.export_rotation_handoff_bundle(&k_old),
            Err(RegistryError::KeyExpired {
                key_id: k_old.key_id().to_string(),
                expires_at_epoch: 1,
                target_epoch: 2,
            })
        );
    }

    #[test]
    fn durable_trust_floor_save_atomic_rejects_oversized_serialized_floor() {
        let dir = TempDirGuard::new("ucc_e6_floor_save_oversized");
        let floor_path = dir.path().join("trust_floor.json");

        let mut floor = DurableTrustFloor::new(E6_REGISTRY_SCHEMA_VERSION, 1).unwrap();
        let filler = "a".repeat(6000);
        for i in 0..200u32 {
            floor
                .retired_legacy_v2_key_ids
                .insert(format!("legacy-v2-{i:04}-{filler}"));
        }

        assert!(matches!(
            floor.save_atomic(&floor_path),
            Err(RegistryError::IoError { reason }) if reason.contains("exceeds maximum allowed size")
        ));
        assert!(
            !floor_path.exists(),
            "oversized trust floor must not be written to disk"
        );
        assert!(
            fs::read_dir(dir.path()).unwrap().next().is_none(),
            "oversized trust floor must fail before creating lock or temporary files"
        );
    }

    #[test]
    fn capability_id_rejects_leading_trailing_and_double_dots() {
        let k_root =
            MaintainerSigner::from_seed_refs("capid-root", &[0xbcu8; 32], &[0xccu8; 32]).unwrap();
        let mut reg = TrustedE6Registry::new();
        reg.register_public_key(
            k_root.key_id(),
            "release-maintainer",
            k_root.ed25519_public_key_hex(),
            k_root.ml_dsa_87_public_key_hex(),
            None,
            vec![],
        )
        .unwrap();

        let valid_rec = k_root
            .sign_record(
                "rec-valid-cap",
                "core.fan.set_duty",
                EvidenceLevel::E6,
                sample_hw(),
                sample_sha256(),
                sample_commit(),
                1,
                "valid capability id",
            )
            .unwrap();

        for invalid in [".core", "core.fan.", "core..fan", "."] {
            assert!(
                matches!(
                    k_root.sign_record(
                        "rec-bad-cap",
                        invalid,
                        EvidenceLevel::E6,
                        sample_hw(),
                        sample_sha256(),
                        sample_commit(),
                        1,
                        "invalid capability id",
                    ),
                    Err(RegistryError::InvalidField { ref field, .. })
                        if field == "capability_id"
                ),
                "sign_record must reject invalid capability_id `{invalid}`"
            );

            let mut tampered = valid_rec.clone();
            tampered.capability_id = invalid.to_string();
            assert!(
                matches!(
                    reg.verify_record(&tampered),
                    Err(RegistryError::InvalidField { ref field, .. })
                        if field == "capability_id"
                ),
                "verify_record must reject invalid capability_id `{invalid}`"
            );

            assert!(
                matches!(
                    reg.capability_coverage(invalid, &sample_hw(), EvidenceLevel::E6),
                    Err(RegistryError::InvalidField { ref field, .. })
                        if field == "capability_id"
                ),
                "capability_coverage must reject invalid capability_id `{invalid}`"
            );
        }
    }

    #[test]
    fn upgrade_v2_to_v3_with_known_v2_rejects_corrupted_signatures_and_invalid_v3_attestor() {
        let v2_anchor_sk = Ed25519SigningKey::from_bytes(&[0xd1u8; 32]);
        let v2_anchor_pk_hex = encode_hex(&v2_anchor_sk.verifying_key().to_bytes());
        let v3_signer =
            MaintainerSigner::from_seed_refs("upg-neg-v3", &[0xd2u8; 32], &[0xe2u8; 32]).unwrap();

        let mut known_v2_keys = BTreeMap::new();
        known_v2_keys.insert(
            "upg-neg-v2-root".to_string(),
            LegacySigningKeyRecordV2 {
                key_id: "upg-neg-v2-root".to_string(),
                ed25519_public_key_hex: v2_anchor_pk_hex.clone(),
                status: KeyStatus::Active,
                created_at_epoch: 1,
                revocation_reason: None,
            },
        );

        let build_upgrade = |registry_epoch: u64,
                             v3_status: KeyStatus,
                             v3_expires_at: Option<u64>,
                             v3_prefixes: Vec<String>| {
            let mut keys = BTreeMap::new();
            keys.insert(
                "upg-neg-v2-root".to_string(),
                VersionedKeyRecord::V2(LegacySigningKeyRecordV2 {
                    key_id: "upg-neg-v2-root".to_string(),
                    ed25519_public_key_hex: v2_anchor_pk_hex.clone(),
                    status: KeyStatus::RotatedOut {
                        rotated_at_epoch: 4,
                    },
                    created_at_epoch: 1,
                    revocation_reason: None,
                }),
            );
            keys.insert(
                v3_signer.key_id().to_string(),
                VersionedKeyRecord::V3(SigningKeyRecord {
                    key_id: v3_signer.key_id().to_string(),
                    ed25519_public_key_hex: v3_signer.ed25519_public_key_hex(),
                    ml_dsa_87_public_key_hex: v3_signer.ml_dsa_87_public_key_hex(),
                    key_fingerprint_sha256: v3_signer.key_fingerprint_sha256(),
                    owner_role: "release-maintainer".to_string(),
                    status: v3_status,
                    created_at_epoch: 5,
                    expires_at_epoch: v3_expires_at,
                    allowed_capability_prefixes: v3_prefixes,
                    revocation_reason: None,
                }),
            );
            let mut upgrade = UpgradeBundleV2ToV3 {
                target_schema_version: E6_REGISTRY_SCHEMA_VERSION,
                registry_epoch,
                signature_algorithm: SignatureAlgorithm::HybridEd25519MlDsa87,
                keys,
                v2_continuity_signer_key_id: "upg-neg-v2-root".to_string(),
                v2_continuity_ed25519_signature_hex: String::new(),
                v3_self_attestation_key_id: v3_signer.key_id().to_string(),
                v3_self_attestation_signature: HybridSignature {
                    ed25519_signature_hex: String::new(),
                    ml_dsa_87_signature_hex: String::new(),
                },
            };
            let payload = upgrade.canonical_signing_payload();
            upgrade.v2_continuity_ed25519_signature_hex =
                encode_hex(&v2_anchor_sk.sign(&payload).to_bytes());
            upgrade.v3_self_attestation_signature =
                v3_signer.sign_payload_hybrid(&payload).unwrap();
            upgrade
        };

        // 1. Corrupted v2_continuity_ed25519_signature_hex.
        let mut bad_v2_sig = build_upgrade(5, KeyStatus::Active, None, vec![]);
        bad_v2_sig.v2_continuity_ed25519_signature_hex =
            flip_first_hex_char(&bad_v2_sig.v2_continuity_ed25519_signature_hex);
        assert_eq!(
            bad_v2_sig
                .verify_and_upgrade_with_known_v2(
                    "upg-neg-v2-root",
                    &v2_anchor_pk_hex,
                    4,
                    &known_v2_keys,
                )
                .unwrap_err(),
            RegistryError::InvalidSignature {
                target: "v2_to_v3_upgrade_continuity".to_string(),
            }
        );

        // 2. Corrupted v3_self_attestation_signature.ed25519_signature_hex.
        let mut bad_v3_ed_sig = build_upgrade(5, KeyStatus::Active, None, vec![]);
        bad_v3_ed_sig
            .v3_self_attestation_signature
            .ed25519_signature_hex = flip_first_hex_char(
            &bad_v3_ed_sig
                .v3_self_attestation_signature
                .ed25519_signature_hex,
        );
        assert_eq!(
            bad_v3_ed_sig
                .verify_and_upgrade_with_known_v2(
                    "upg-neg-v2-root",
                    &v2_anchor_pk_hex,
                    4,
                    &known_v2_keys,
                )
                .unwrap_err(),
            RegistryError::InvalidSignature {
                target: "v2_to_v3_upgrade_self_attestation".to_string(),
            }
        );

        // 3. Scoped v3_self_attestation_key_id.
        let scoped_v3 = build_upgrade(5, KeyStatus::Active, None, vec!["core.thermal".to_string()]);
        assert_eq!(
            scoped_v3
                .verify_and_upgrade_with_known_v2(
                    "upg-neg-v2-root",
                    &v2_anchor_pk_hex,
                    4,
                    &known_v2_keys,
                )
                .unwrap_err(),
            RegistryError::KeyScopeViolation {
                key_id: v3_signer.key_id().to_string(),
                capability_id: "<upgrade-v2-to-v3>".to_string(),
            }
        );

        // 4. Expired v3_self_attestation_key_id (created=5, expires=5, bundle_epoch=6).
        let expired_v3 = build_upgrade(6, KeyStatus::Active, Some(5), vec![]);
        assert_eq!(
            expired_v3
                .verify_and_upgrade_with_known_v2(
                    "upg-neg-v2-root",
                    &v2_anchor_pk_hex,
                    4,
                    &known_v2_keys,
                )
                .unwrap_err(),
            RegistryError::KeyExpired {
                key_id: v3_signer.key_id().to_string(),
                expires_at_epoch: 5,
                target_epoch: 6,
            }
        );

        // 5. Non-active (RotatedOut) v3_self_attestation_key_id.
        let rotated_v3 = build_upgrade(
            6,
            KeyStatus::RotatedOut {
                rotated_at_epoch: 5,
            },
            None,
            vec![],
        );
        assert_eq!(
            rotated_v3
                .verify_and_upgrade_with_known_v2(
                    "upg-neg-v2-root",
                    &v2_anchor_pk_hex,
                    4,
                    &known_v2_keys,
                )
                .unwrap_err(),
            RegistryError::KeyNotActive {
                key_id: v3_signer.key_id().to_string(),
            }
        );
    }

    #[test]
    fn verify_bundle_and_key_ops_reject_rotated_revoked_or_scoped_bundle_signer() {
        let k_root =
            MaintainerSigner::from_seed_refs("bsig-root", &[0xd3u8; 32], &[0xe3u8; 32]).unwrap();
        let k_rot =
            MaintainerSigner::from_seed_refs("bsig-rot", &[0xd4u8; 32], &[0xe4u8; 32]).unwrap();
        let k_rot_new =
            MaintainerSigner::from_seed_refs("bsig-rot-new", &[0xd5u8; 32], &[0xe5u8; 32]).unwrap();
        let k_rev =
            MaintainerSigner::from_seed_refs("bsig-rev", &[0xd6u8; 32], &[0xe6u8; 32]).unwrap();
        let k_scoped =
            MaintainerSigner::from_seed_refs("bsig-scoped", &[0xd7u8; 32], &[0xe7u8; 32]).unwrap();
        let k_extra =
            MaintainerSigner::from_seed_refs("bsig-extra", &[0xd8u8; 32], &[0xe8u8; 32]).unwrap();

        let mut reg = TrustedE6Registry::new();
        // Epoch 1: active unrestricted root.
        reg.register_public_key(
            k_root.key_id(),
            "release-maintainer",
            k_root.ed25519_public_key_hex(),
            k_root.ml_dsa_87_public_key_hex(),
            None,
            vec![],
        )
        .unwrap();
        // Epoch 2 -> 3: register k_rot, then rotate to k_rot_new.
        reg.register_public_key(
            k_rot.key_id(),
            "release-maintainer",
            k_rot.ed25519_public_key_hex(),
            k_rot.ml_dsa_87_public_key_hex(),
            None,
            vec![],
        )
        .unwrap();
        reg.rotate_key(
            k_rot.key_id(),
            k_rot_new.key_id(),
            "release-maintainer",
            k_rot_new.ed25519_public_key_hex(),
            k_rot_new.ml_dsa_87_public_key_hex(),
            None,
            vec![],
        )
        .unwrap();
        // Epoch 4 -> 5: register k_rev, then revoke at epoch 5.
        reg.register_public_key(
            k_rev.key_id(),
            "release-maintainer",
            k_rev.ed25519_public_key_hex(),
            k_rev.ml_dsa_87_public_key_hex(),
            None,
            vec![],
        )
        .unwrap();
        reg.revoke_key(k_rev.key_id(), "compromised bundle signer")
            .unwrap();
        // Epoch 6: register scoped key.
        reg.register_public_key(
            k_scoped.key_id(),
            "thermal-maintainer",
            k_scoped.ed25519_public_key_hex(),
            k_scoped.ml_dsa_87_public_key_hex(),
            None,
            vec!["core.thermal".to_string()],
        )
        .unwrap();
        assert_eq!(reg.registry_epoch(), 6);

        // 1. verify_bundle rejects RotatedOut signer with KeyNotActive.
        let bundle_rot = k_rot
            .sign_bundle(7, reg.keys().clone(), BTreeMap::new())
            .unwrap();
        assert_eq!(
            reg.verify_bundle(&bundle_rot),
            Err(RegistryError::KeyNotActive {
                key_id: k_rot.key_id().to_string(),
            })
        );

        // 2. verify_bundle rejects Revoked signer with KeyRevoked.
        let bundle_rev = k_rev
            .sign_bundle(7, reg.keys().clone(), BTreeMap::new())
            .unwrap();
        assert_eq!(
            reg.verify_bundle(&bundle_rev),
            Err(RegistryError::KeyRevoked {
                key_id: k_rev.key_id().to_string(),
                revoked_at_epoch: 5,
            })
        );

        // 3. verify_bundle rejects scoped signer with KeyScopeViolation.
        let bundle_scoped = k_scoped
            .sign_bundle(7, reg.keys().clone(), BTreeMap::new())
            .unwrap();
        assert_eq!(
            reg.verify_bundle(&bundle_scoped),
            Err(RegistryError::KeyScopeViolation {
                key_id: k_scoped.key_id().to_string(),
                capability_id: "<bundle>".to_string(),
            })
        );

        // 4. export_signed_bundle and rotate_key distinguish KeyRevoked vs KeyNotActive.
        assert_eq!(
            reg.export_signed_bundle(&k_rot),
            Err(RegistryError::KeyNotActive {
                key_id: k_rot.key_id().to_string(),
            })
        );
        assert_eq!(
            reg.export_signed_bundle(&k_rev),
            Err(RegistryError::KeyRevoked {
                key_id: k_rev.key_id().to_string(),
                revoked_at_epoch: 5,
            })
        );
        assert_eq!(
            reg.rotate_key(
                k_rot.key_id(),
                k_extra.key_id(),
                "release-maintainer",
                k_extra.ed25519_public_key_hex(),
                k_extra.ml_dsa_87_public_key_hex(),
                None,
                vec![],
            ),
            Err(RegistryError::KeyNotActive {
                key_id: k_rot.key_id().to_string(),
            })
        );
        assert_eq!(
            reg.rotate_key(
                k_rev.key_id(),
                k_extra.key_id(),
                "release-maintainer",
                k_extra.ed25519_public_key_hex(),
                k_extra.ml_dsa_87_public_key_hex(),
                None,
                vec![],
            ),
            Err(RegistryError::KeyRevoked {
                key_id: k_rev.key_id().to_string(),
                revoked_at_epoch: 5,
            })
        );
    }

    #[test]
    fn maintainer_signer_rejects_identical_and_all_zero_seeds() {
        let zero = [0u8; 32];
        let seed_a = [0x12u8; 32];
        let mut seed_b = [0x12u8; 32];
        seed_b[31] ^= 0x01;

        // All-zero ed25519 seed rejected.
        assert!(matches!(
            MaintainerSigner::from_seed_refs("zero-ed", &zero, &seed_a),
            Err(RegistryError::InvalidField { ref field, .. }) if field == "ed25519_seed"
        ));
        assert!(matches!(
            MaintainerSigner::from_seed_bytes("zero-ed", zero, seed_a),
            Err(RegistryError::InvalidField { ref field, .. }) if field == "ed25519_seed"
        ));

        // All-zero ml_dsa_87 seed rejected.
        assert!(matches!(
            MaintainerSigner::from_seed_refs("zero-ml", &seed_a, &zero),
            Err(RegistryError::InvalidField { ref field, .. }) if field == "ml_dsa_87_seed"
        ));
        assert!(matches!(
            MaintainerSigner::from_seed_bytes("zero-ml", seed_a, zero),
            Err(RegistryError::InvalidField { ref field, .. }) if field == "ml_dsa_87_seed"
        ));

        // Both all-zero rejected.
        assert!(matches!(
            MaintainerSigner::from_seed_refs("both-zero", &zero, &zero),
            Err(RegistryError::InvalidField { .. })
        ));

        // Identical non-zero seeds rejected.
        assert!(matches!(
            MaintainerSigner::from_seed_refs("same-seeds", &seed_a, &seed_a),
            Err(RegistryError::InvalidField { ref field, .. }) if field == "ml_dsa_87_seed"
        ));
        assert!(matches!(
            MaintainerSigner::from_seed_bytes("same-seeds", seed_a, seed_a),
            Err(RegistryError::InvalidField { ref field, .. }) if field == "ml_dsa_87_seed"
        ));

        // Independent non-zero seeds (even differing by a single bit) succeed.
        let signer = MaintainerSigner::from_seed_refs("distinct-seeds", &seed_a, &seed_b)
            .expect("distinct non-zero seeds must succeed");
        assert_eq!(signer.key_id(), "distinct-seeds");
    }

    #[test]
    fn bundle_from_json_str_enforces_size_limit_and_skips_schema_probe_on_structural_errors() {
        // Oversized payload is rejected fail-closed before JSON parsing / SchemaProbe.
        let prefix = r#"{"schema_version":2,"pad":""#;
        let suffix = r#""}"#;
        let pad_len = MAX_BUNDLE_JSON_BYTES + 1 - prefix.len() - suffix.len();
        let oversized = format!("{prefix}{}{suffix}", "a".repeat(pad_len));
        assert_eq!(oversized.len(), MAX_BUNDLE_JSON_BYTES + 1);
        let err_oversized =
            RegistryBundle::from_json_str(&oversized).expect_err("oversized bundle JSON must fail");
        assert!(
            matches!(
                err_oversized,
                RegistryError::MalformedBundleJson { ref reason }
                    if reason.contains("exceeds maximum allowed size")
            ),
            "expected size-limit MalformedBundleJson, got: {err_oversized:?}"
        );

        // Truncated / syntactically invalid JSON returns MalformedBundleJson (not UnsupportedSchemaVersion).
        let truncated_v2 = r#"{"schema_version":2,"keys":{"#;
        assert!(matches!(
            RegistryBundle::from_json_str(truncated_v2),
            Err(RegistryError::MalformedBundleJson { .. })
        ));

        // Non-object JSON and object without schema_version return MalformedBundleJson.
        assert!(matches!(
            RegistryBundle::from_json_str("[1, 2, 3]"),
            Err(RegistryError::MalformedBundleJson { .. })
        ));
        assert!(matches!(
            RegistryBundle::from_json_str("{}"),
            Err(RegistryError::MalformedBundleJson { .. })
        ));
    }

    #[test]
    fn durable_trust_floor_save_atomic_over_corrupted_file_fails_without_overwriting() {
        let dir = TempDirGuard::new("ucc_e6_floor_corrupt_save");
        let floor_path = dir.path().join("trust_floor.json");
        let corrupted = b"{corrupted trust floor json";
        fs::write(&floor_path, corrupted).unwrap();

        let floor = DurableTrustFloor::new(E6_REGISTRY_SCHEMA_VERSION, 10).unwrap();
        let err = floor
            .save_atomic(&floor_path)
            .expect_err("save_atomic over corrupted floor file must fail closed");
        assert!(
            matches!(err, RegistryError::MalformedBundleJson { .. }),
            "expected MalformedBundleJson, got: {err:?}"
        );
        assert_eq!(
            fs::read(&floor_path).unwrap(),
            corrupted,
            "corrupted floor file must not be overwritten on failed save_atomic"
        );
    }

    #[test]
    fn decode_hex_fixed_and_zeroizing_reject_uppercase_hex() {
        let upper_32 = "AA".repeat(32);
        let mixed_32 = format!("{}Ab", "aa".repeat(31));
        let lower_32 = "aa".repeat(32);

        assert!(matches!(
            decode_hex_fixed::<32>(&upper_32, "test_hex"),
            Err(RegistryError::InvalidField { ref field, .. }) if field == "test_hex"
        ));
        assert!(matches!(
            decode_hex_fixed::<32>(&mixed_32, "test_hex"),
            Err(RegistryError::InvalidField { ref field, .. }) if field == "test_hex"
        ));
        assert_eq!(
            decode_hex_fixed::<32>(&lower_32, "test_hex").unwrap(),
            [0xAA; 32]
        );

        assert!(matches!(
            decode_hex_fixed_zeroizing::<32>(&upper_32, "test_secret_hex"),
            Err(RegistryError::InvalidField { ref field, .. }) if field == "test_secret_hex"
        ));
        assert!(matches!(
            decode_hex_fixed_zeroizing::<32>(&mixed_32, "test_secret_hex"),
            Err(RegistryError::InvalidField { ref field, .. }) if field == "test_secret_hex"
        ));
        assert_eq!(
            *decode_hex_fixed_zeroizing::<32>(&lower_32, "test_secret_hex").unwrap(),
            [0xAA; 32]
        );
    }

    #[test]
    fn upgrade_bundle_v2_to_v3_from_json_str_validates_size_and_target_schema_version() {
        let v2_anchor_sk = Ed25519SigningKey::from_bytes(&[0xc1u8; 32]);
        let v2_anchor_pk_hex = encode_hex(&v2_anchor_sk.verifying_key().to_bytes());
        let v3_signer =
            MaintainerSigner::from_seed_refs("maint-v3-from-json", &[0xc2u8; 32], &[0xd2u8; 32])
                .unwrap();

        let mut keys = BTreeMap::new();
        keys.insert(
            "maint-v2-root".to_string(),
            VersionedKeyRecord::V2(LegacySigningKeyRecordV2 {
                key_id: "maint-v2-root".to_string(),
                ed25519_public_key_hex: v2_anchor_pk_hex,
                status: KeyStatus::RotatedOut {
                    rotated_at_epoch: 4,
                },
                created_at_epoch: 1,
                revocation_reason: None,
            }),
        );
        keys.insert(
            v3_signer.key_id().to_string(),
            VersionedKeyRecord::V3(SigningKeyRecord {
                key_id: v3_signer.key_id().to_string(),
                ed25519_public_key_hex: v3_signer.ed25519_public_key_hex(),
                ml_dsa_87_public_key_hex: v3_signer.ml_dsa_87_public_key_hex(),
                key_fingerprint_sha256: v3_signer.key_fingerprint_sha256(),
                owner_role: "release-maintainer".to_string(),
                status: KeyStatus::Active,
                created_at_epoch: 5,
                expires_at_epoch: None,
                allowed_capability_prefixes: vec![],
                revocation_reason: None,
            }),
        );
        let mut upgrade = UpgradeBundleV2ToV3 {
            target_schema_version: E6_REGISTRY_SCHEMA_VERSION,
            registry_epoch: 5,
            signature_algorithm: SignatureAlgorithm::HybridEd25519MlDsa87,
            keys,
            v2_continuity_signer_key_id: "maint-v2-root".to_string(),
            v2_continuity_ed25519_signature_hex: String::new(),
            v3_self_attestation_key_id: v3_signer.key_id().to_string(),
            v3_self_attestation_signature: HybridSignature {
                ed25519_signature_hex: String::new(),
                ml_dsa_87_signature_hex: String::new(),
            },
        };
        let payload = upgrade.canonical_signing_payload();
        upgrade.v2_continuity_ed25519_signature_hex =
            encode_hex(&v2_anchor_sk.sign(&payload).to_bytes());
        upgrade.v3_self_attestation_signature = v3_signer.sign_payload_hybrid(&payload).unwrap();

        // 1. Valid bundle succeeds.
        let valid_json = serde_json::to_string(&upgrade).unwrap();
        let parsed = UpgradeBundleV2ToV3::from_json_str(&valid_json)
            .expect("valid UpgradeBundleV2ToV3 JSON must succeed");
        assert_eq!(parsed, upgrade);

        // 2. Oversized JSON (> MAX_BUNDLE_JSON_BYTES) fails closed before parsing.
        let prefix = r#"{"target_schema_version":3,"pad":""#;
        let suffix = r#""}"#;
        let pad_len = MAX_BUNDLE_JSON_BYTES + 1 - prefix.len() - suffix.len();
        let oversized = format!("{prefix}{}{suffix}", "a".repeat(pad_len));
        assert_eq!(oversized.len(), MAX_BUNDLE_JSON_BYTES + 1);
        let err_oversized = UpgradeBundleV2ToV3::from_json_str(&oversized)
            .expect_err("oversized UpgradeBundleV2ToV3 JSON must fail");
        assert!(
            matches!(
                err_oversized,
                RegistryError::MalformedBundleJson { ref reason }
                    if reason.contains("exceeds maximum allowed size")
            ),
            "expected size-limit MalformedBundleJson, got: {err_oversized:?}"
        );

        // 3. Wrong target_schema_version is rejected fail-closed.
        for bad_version in [2u32, E6_REGISTRY_SCHEMA_VERSION + 1] {
            let mut wrong_ver = upgrade.clone();
            wrong_ver.target_schema_version = bad_version;
            let wrong_json = serde_json::to_string(&wrong_ver).unwrap();
            let err_ver = UpgradeBundleV2ToV3::from_json_str(&wrong_json)
                .expect_err("wrong target_schema_version must fail");
            assert!(
                matches!(
                    err_ver,
                    RegistryError::UnsupportedSchemaVersion {
                        found,
                        expected: E6_REGISTRY_SCHEMA_VERSION
                    } if found == bad_version
                ),
                "expected UnsupportedSchemaVersion({bad_version}), got: {err_ver:?}"
            );
        }
    }

    #[test]
    fn durable_trust_floor_save_atomic_rejects_paths_without_file_name() {
        let floor = DurableTrustFloor::new(E6_REGISTRY_SCHEMA_VERSION, 1).unwrap();
        for invalid_path in [
            Path::new(""),
            Path::new("/"),
            Path::new("."),
            Path::new(".."),
        ] {
            let err = floor
                .save_atomic(invalid_path)
                .expect_err("save_atomic must reject path without a file name");
            assert!(
                matches!(
                    err,
                    RegistryError::IoError { ref reason }
                        if reason.contains("does not have a valid file name")
                ),
                "expected IoError for path {}, got: {err:?}",
                invalid_path.display()
            );
        }

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let dir = TempDirGuard::new("ucc_e6_floor_non_utf8");
            let non_utf8_name =
                OsString::from_vec(vec![b'f', b'l', b'o', b'o', b'r', b'_', 0xff, b'.', b'j']);
            let non_utf8_path = dir.path().join(non_utf8_name);
            floor
                .save_atomic(&non_utf8_path)
                .expect("save_atomic must handle non-UTF-8 file names losslessly");
            let loaded = DurableTrustFloor::load(&non_utf8_path)
                .expect("load must read floor saved at non-UTF-8 file name");
            assert_eq!(loaded, floor);
        }
    }

    #[test]
    fn sign_record_and_verify_record_reject_zero_registry_epoch() {
        let signer =
            MaintainerSigner::from_seed_refs("epoch0-signer", &[0xe1u8; 32], &[0xf1u8; 32])
                .unwrap();
        let expected_err = RegistryError::InvalidField {
            field: "registry_epoch".to_owned(),
            reason: "registry_epoch must be >= 1".to_owned(),
        };

        assert_eq!(
            signer
                .sign_record(
                    "rec-epoch-0",
                    "core.fan.set_duty",
                    EvidenceLevel::E6,
                    sample_hw(),
                    sample_sha256(),
                    sample_commit(),
                    0,
                    "zero epoch must fail",
                )
                .err(),
            Some(expected_err.clone())
        );

        let mut reg = TrustedE6Registry::new();
        reg.register_public_key(
            signer.key_id(),
            "release-maintainer",
            signer.ed25519_public_key_hex(),
            signer.ml_dsa_87_public_key_hex(),
            None,
            vec![],
        )
        .unwrap();
        let mut tampered = signer
            .sign_record(
                "rec-epoch-1",
                "core.fan.set_duty",
                EvidenceLevel::E6,
                sample_hw(),
                sample_sha256(),
                sample_commit(),
                1,
                "valid epoch 1",
            )
            .unwrap();
        tampered.registry_epoch = 0;
        assert_eq!(reg.verify_record(&tampered).err(), Some(expected_err));
    }

    #[test]
    fn with_durable_floor_and_anchors_rejects_invalid_anchor_sets() {
        let k1 = MaintainerSigner::from_seed_refs("anc-k1", &[0xe2u8; 32], &[0xf2u8; 32]).unwrap();
        let k_dup_ed =
            MaintainerSigner::from_seed_refs("anc-dup-ed", &[0xe2u8; 32], &[0xf3u8; 32]).unwrap();
        let k_dup_ml =
            MaintainerSigner::from_seed_refs("anc-dup-ml", &[0xe3u8; 32], &[0xf2u8; 32]).unwrap();

        let make_rec = |signer: &MaintainerSigner, created_at_epoch: u64| SigningKeyRecord {
            key_id: signer.key_id().to_string(),
            ed25519_public_key_hex: signer.ed25519_public_key_hex(),
            ml_dsa_87_public_key_hex: signer.ml_dsa_87_public_key_hex(),
            key_fingerprint_sha256: signer.key_fingerprint_sha256(),
            owner_role: "release-maintainer".to_string(),
            status: KeyStatus::Active,
            created_at_epoch,
            expires_at_epoch: None,
            allowed_capability_prefixes: vec![],
            revocation_reason: None,
        };

        let base_floor = DurableTrustFloor::new(E6_REGISTRY_SCHEMA_VERSION, 2).unwrap();

        // 1. MapKeyMismatch
        let mut mismatch_anchors = BTreeMap::new();
        mismatch_anchors.insert("wrong-map-key".to_string(), make_rec(&k1, 1));
        assert_eq!(
            TrustedE6Registry::with_durable_floor_and_anchors(base_floor.clone(), mismatch_anchors)
                .err(),
            Some(RegistryError::MapKeyMismatch {
                map_key: "wrong-map-key".to_string(),
                inner_id: k1.key_id().to_string(),
            })
        );

        // 2. Reuse of retired_legacy_v2_key_ids
        let mut floor_retired_id = base_floor.clone();
        floor_retired_id
            .retired_legacy_v2_key_ids
            .insert(k1.key_id().to_string());
        let mut single_anchor = BTreeMap::new();
        single_anchor.insert(k1.key_id().to_string(), make_rec(&k1, 1));
        assert_eq!(
            TrustedE6Registry::with_durable_floor_and_anchors(
                floor_retired_id,
                single_anchor.clone()
            )
            .err(),
            Some(RegistryError::DuplicateKeyId {
                key_id: k1.key_id().to_string(),
            })
        );

        // 3. Reuse of retired_legacy_v2_ed25519_keys
        let mut floor_retired_ed = base_floor.clone();
        floor_retired_ed
            .retired_legacy_v2_ed25519_keys
            .insert(k1.ed25519_public_key_hex());
        assert_eq!(
            TrustedE6Registry::with_durable_floor_and_anchors(floor_retired_ed, single_anchor)
                .err(),
            Some(RegistryError::DuplicatePublicKey {
                public_key_hex: k1.ed25519_public_key_hex(),
            })
        );

        // 4. Duplicate Ed25519 key across anchors
        let mut dup_ed_anchors = BTreeMap::new();
        dup_ed_anchors.insert(k1.key_id().to_string(), make_rec(&k1, 1));
        dup_ed_anchors.insert(k_dup_ed.key_id().to_string(), make_rec(&k_dup_ed, 1));
        assert_eq!(
            TrustedE6Registry::with_durable_floor_and_anchors(base_floor.clone(), dup_ed_anchors)
                .err(),
            Some(RegistryError::DuplicatePublicKey {
                public_key_hex: k1.ed25519_public_key_hex(),
            })
        );

        // 5. Duplicate ML-DSA-87 key across anchors
        let mut dup_ml_anchors = BTreeMap::new();
        dup_ml_anchors.insert(k1.key_id().to_string(), make_rec(&k1, 1));
        dup_ml_anchors.insert(k_dup_ml.key_id().to_string(), make_rec(&k_dup_ml, 1));
        assert_eq!(
            TrustedE6Registry::with_durable_floor_and_anchors(base_floor.clone(), dup_ml_anchors)
                .err(),
            Some(RegistryError::DuplicatePublicKey {
                public_key_hex: k1.ml_dsa_87_public_key_hex(),
            })
        );

        // 6. created_at_epoch > floor.last_registry_epoch
        let mut future_anchor = BTreeMap::new();
        future_anchor.insert(k1.key_id().to_string(), make_rec(&k1, 3));
        assert!(matches!(
            TrustedE6Registry::with_durable_floor_and_anchors(base_floor, future_anchor),
            Err(RegistryError::IllegalKeyTransition { ref key_id, ref reason })
                if key_id == k1.key_id() && reason.contains("exceeds bundle epoch")
        ));
    }

    #[test]
    fn fingerprint_mismatch_rejected_by_verifying_keys_and_bundle_exports() {
        let k1 = MaintainerSigner::from_seed_refs("fp-key", &[0xe4u8; 32], &[0xf4u8; 32]).unwrap();
        let k1_mismatched =
            MaintainerSigner::from_seed_refs("fp-key", &[0xe5u8; 32], &[0xf5u8; 32]).unwrap();
        let k2 = MaintainerSigner::from_seed_refs("fp-next", &[0xe6u8; 32], &[0xf6u8; 32]).unwrap();

        let mut reg = TrustedE6Registry::new();
        reg.register_public_key(
            k1.key_id(),
            "release-maintainer",
            k1.ed25519_public_key_hex(),
            k1.ml_dsa_87_public_key_hex(),
            None,
            vec![],
        )
        .unwrap();

        // 1. SigningKeyRecord::verifying_keys
        let mut tampered_rec = reg.keys().get(k1.key_id()).unwrap().clone();
        tampered_rec.key_fingerprint_sha256 = "0".repeat(64);
        assert_eq!(
            tampered_rec.verifying_keys().err(),
            Some(RegistryError::FingerprintMismatch {
                key_id: k1.key_id().to_string(),
            })
        );

        // 2. export_signed_bundle
        assert_eq!(
            reg.export_signed_bundle(&k1_mismatched),
            Err(RegistryError::FingerprintMismatch {
                key_id: k1.key_id().to_string(),
            })
        );

        // 3. export_rotation_handoff_bundle
        reg.rotate_key(
            k1.key_id(),
            k2.key_id(),
            "release-maintainer",
            k2.ed25519_public_key_hex(),
            k2.ml_dsa_87_public_key_hex(),
            None,
            vec![],
        )
        .unwrap();
        assert_eq!(
            reg.export_rotation_handoff_bundle(&k1_mismatched),
            Err(RegistryError::FingerprintMismatch {
                key_id: k1.key_id().to_string(),
            })
        );
    }

    #[test]
    fn insert_verified_record_rejects_duplicate_record_id_without_advancing_epoch() {
        let signer =
            MaintainerSigner::from_seed_refs("dup-rec-signer", &[0xe7u8; 32], &[0xf7u8; 32])
                .unwrap();
        let mut reg = TrustedE6Registry::new();
        reg.register_public_key(
            signer.key_id(),
            "release-maintainer",
            signer.ed25519_public_key_hex(),
            signer.ml_dsa_87_public_key_hex(),
            None,
            vec![],
        )
        .unwrap();

        let rec1 = signer
            .sign_record(
                "rec-dup-001",
                "core.fan.set_duty",
                EvidenceLevel::E6,
                sample_hw(),
                sample_sha256(),
                sample_commit(),
                reg.registry_epoch(),
                "initial record",
            )
            .unwrap();
        reg.insert_verified_record(rec1.clone())
            .expect("initial insert_verified_record must succeed");
        let epoch_after_first = reg.registry_epoch();
        assert_eq!(reg.records().len(), 1);

        let rec2 = signer
            .sign_record(
                "rec-dup-001",
                "core.fan.set_duty",
                EvidenceLevel::E6,
                sample_hw(),
                sample_sha256(),
                sample_commit(),
                epoch_after_first,
                "duplicate record_id at newer epoch",
            )
            .unwrap();
        assert_eq!(
            reg.insert_verified_record(rec2),
            Err(RegistryError::DuplicateRecordId {
                record_id: "rec-dup-001".to_string(),
            })
        );
        assert_eq!(
            reg.registry_epoch(),
            epoch_after_first,
            "registry_epoch must remain unchanged on DuplicateRecordId"
        );
        assert_eq!(reg.records().len(), 1);
        assert_eq!(reg.records().get("rec-dup-001"), Some(&rec1));
    }

    #[test]
    fn durable_trust_floor_save_atomic_serializes_concurrent_aliased_paths() {
        let dir = TempDirGuard::new("ucc_e6_floor_concurrent_alias");
        let subdir = dir.path().join("sub");
        fs::create_dir(&subdir).unwrap();
        let canonical_path = dir.path().join("trust_floor.json");
        let dot_aliased_path = dir.path().join(".").join("trust_floor.json");
        let parent_aliased_path = subdir.join("..").join("trust_floor.json");
        assert_ne!(canonical_path.as_os_str(), dot_aliased_path.as_os_str());
        assert_ne!(canonical_path, parent_aliased_path);

        let threads = 9usize;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(threads));

        let outcomes: Vec<Result<(), RegistryError>> = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(threads);
            for idx in 0..threads {
                let path = match idx % 3 {
                    0 => canonical_path.as_path(),
                    1 => dot_aliased_path.as_path(),
                    _ => parent_aliased_path.as_path(),
                };
                let bar = std::sync::Arc::clone(&barrier);
                handles.push(s.spawn(move || {
                    let floor =
                        DurableTrustFloor::new(E6_REGISTRY_SCHEMA_VERSION, idx as u64 + 1).unwrap();
                    bar.wait();
                    floor.save_atomic(path)
                }));
            }
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });

        let mut ok_count = 0usize;
        for res in outcomes {
            match res {
                Ok(()) => ok_count += 1,
                Err(RegistryError::RollbackDetected { .. }) => {}
                Err(other) => {
                    panic!("unexpected concurrent aliased save_atomic error: {other:?}")
                }
            }
        }
        assert!(ok_count >= 1, "at least one concurrent save must succeed");

        let final_floor = DurableTrustFloor::load(&canonical_path).unwrap();
        assert_eq!(final_floor.last_registry_epoch, threads as u64);
    }

    #[cfg(unix)]
    #[test]
    fn durable_trust_floor_load_and_save_atomic_reject_fifo_without_blocking() {
        let dir = TempDirGuard::new("ucc_e6_floor_fifo");
        let fifo_floor_path = dir.path().join("trust_floor.json");
        let status = match std::process::Command::new("mkfifo")
            .arg(&fifo_floor_path)
            .status()
        {
            Ok(status) => status,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let env_truthy = |name: &str| {
                    std::env::var(name).ok().is_some_and(|v| {
                        let trimmed = v.trim();
                        !trimmed.is_empty()
                            && !trimmed.eq_ignore_ascii_case("0")
                            && !trimmed.eq_ignore_ascii_case("false")
                    })
                };
                if env_truthy("CI") || env_truthy("UCC_REQUIRE_MKFIFO_TESTS") {
                    panic!("mkfifo binary is required in CI / UCC_REQUIRE_MKFIFO_TESTS=1: {e}");
                }
                eprintln!("skipping FIFO test: mkfifo not found in PATH ({e})");
                return;
            }
            Err(e) => panic!("failed to invoke mkfifo: {e}"),
        };
        assert!(
            status.success(),
            "mkfifo for trust floor path must succeed (status: {status})"
        );

        let floor = DurableTrustFloor::new(E6_REGISTRY_SCHEMA_VERSION, 2).unwrap();
        let start = std::time::Instant::now();
        assert!(matches!(
            DurableTrustFloor::load(&fifo_floor_path),
            Err(RegistryError::IoError { ref reason })
                if reason.contains("is not a regular file")
        ));
        assert!(matches!(
            floor.save_atomic(&fifo_floor_path),
            Err(RegistryError::IoError { ref reason })
                if reason.contains("is not a regular file")
        ));

        let dir_lock_fifo = TempDirGuard::new("ucc_e6_floor_lock_fifo");
        let fifo_lock_path = dir_lock_fifo.path().join(".trust_floor.json.lock");
        let lock_status = std::process::Command::new("mkfifo")
            .arg(&fifo_lock_path)
            .status()
            .expect("mkfifo already verified available");
        assert!(lock_status.success(), "mkfifo for lock path must succeed");
        let floor_under_fifo_lock = dir_lock_fifo.path().join("trust_floor.json");
        assert!(matches!(
            floor.save_atomic(&floor_under_fifo_lock),
            Err(RegistryError::IoError { ref reason })
                if reason.contains("is not a regular file")
        ));
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "FIFO rejection must complete without blocking"
        );
    }

    #[test]
    fn verify_bundle_rejects_rotated_signer_at_rotated_at_epoch_plus_two() {
        let k_root =
            MaintainerSigner::from_seed_refs("rot-gap-root", &[0x91u8; 32], &[0xa1u8; 32]).unwrap();
        let k_next =
            MaintainerSigner::from_seed_refs("rot-gap-next", &[0x92u8; 32], &[0xa2u8; 32]).unwrap();

        let mut reg = TrustedE6Registry::new();
        // Epoch 1: register active unrestricted root.
        reg.register_public_key(
            k_root.key_id(),
            "release-maintainer",
            k_root.ed25519_public_key_hex(),
            k_root.ml_dsa_87_public_key_hex(),
            None,
            vec![],
        )
        .unwrap();
        assert_eq!(reg.registry_epoch(), 1);

        let rotated_at_epoch = 1u64;
        let bundle_epoch = rotated_at_epoch + 2; // epoch 3 != rotated_at_epoch + 1
        let mut candidate_keys = reg.keys().clone();
        candidate_keys.get_mut(k_root.key_id()).unwrap().status =
            KeyStatus::RotatedOut { rotated_at_epoch };
        candidate_keys.insert(
            k_next.key_id().to_string(),
            SigningKeyRecord {
                key_id: k_next.key_id().to_string(),
                ed25519_public_key_hex: k_next.ed25519_public_key_hex(),
                ml_dsa_87_public_key_hex: k_next.ml_dsa_87_public_key_hex(),
                key_fingerprint_sha256: k_next.key_fingerprint_sha256(),
                owner_role: "release-maintainer".to_string(),
                status: KeyStatus::Active,
                created_at_epoch: 2,
                expires_at_epoch: None,
                allowed_capability_prefixes: vec![],
                revocation_reason: None,
            },
        );

        let bundle = k_root
            .sign_bundle(bundle_epoch, candidate_keys, BTreeMap::new())
            .unwrap();
        assert!(
            matches!(
                reg.verify_bundle(&bundle),
                Err(RegistryError::IllegalKeyTransition { ref key_id, ref reason })
                    if key_id == k_root.key_id()
                        && reason.contains("rotated out at epoch 1, cannot sign bundle@3")
            ),
            "expected IllegalKeyTransition for rotated signer at rotated_at_epoch + 2"
        );
    }

    #[test]
    fn verify_and_upgrade_with_known_v2_rejects_already_rotated_or_revoked_anchor() {
        let v2_anchor_sk = Ed25519SigningKey::from_bytes(&[0x93u8; 32]);
        let v2_anchor_pk_hex = encode_hex(&v2_anchor_sk.verifying_key().to_bytes());
        let v3_signer =
            MaintainerSigner::from_seed_refs("upg-rot-v3", &[0x94u8; 32], &[0xa4u8; 32]).unwrap();

        let mut keys = BTreeMap::new();
        keys.insert(
            "upg-rot-v2-root".to_string(),
            VersionedKeyRecord::V2(LegacySigningKeyRecordV2 {
                key_id: "upg-rot-v2-root".to_string(),
                ed25519_public_key_hex: v2_anchor_pk_hex.clone(),
                status: KeyStatus::RotatedOut {
                    rotated_at_epoch: 4,
                },
                created_at_epoch: 1,
                revocation_reason: None,
            }),
        );
        keys.insert(
            v3_signer.key_id().to_string(),
            VersionedKeyRecord::V3(SigningKeyRecord {
                key_id: v3_signer.key_id().to_string(),
                ed25519_public_key_hex: v3_signer.ed25519_public_key_hex(),
                ml_dsa_87_public_key_hex: v3_signer.ml_dsa_87_public_key_hex(),
                key_fingerprint_sha256: v3_signer.key_fingerprint_sha256(),
                owner_role: "release-maintainer".to_string(),
                status: KeyStatus::Active,
                created_at_epoch: 5,
                expires_at_epoch: None,
                allowed_capability_prefixes: vec![],
                revocation_reason: None,
            }),
        );

        let mut upgrade = UpgradeBundleV2ToV3 {
            target_schema_version: E6_REGISTRY_SCHEMA_VERSION,
            registry_epoch: 5,
            signature_algorithm: SignatureAlgorithm::HybridEd25519MlDsa87,
            keys,
            v2_continuity_signer_key_id: "upg-rot-v2-root".to_string(),
            v2_continuity_ed25519_signature_hex: String::new(),
            v3_self_attestation_key_id: v3_signer.key_id().to_string(),
            v3_self_attestation_signature: HybridSignature {
                ed25519_signature_hex: String::new(),
                ml_dsa_87_signature_hex: String::new(),
            },
        };
        let payload = upgrade.canonical_signing_payload();
        upgrade.v2_continuity_ed25519_signature_hex =
            encode_hex(&v2_anchor_sk.sign(&payload).to_bytes());
        upgrade.v3_self_attestation_signature = v3_signer.sign_payload_hybrid(&payload).unwrap();

        let mut known_rotated = BTreeMap::new();
        known_rotated.insert(
            "upg-rot-v2-root".to_string(),
            LegacySigningKeyRecordV2 {
                key_id: "upg-rot-v2-root".to_string(),
                ed25519_public_key_hex: v2_anchor_pk_hex.clone(),
                status: KeyStatus::RotatedOut {
                    rotated_at_epoch: 4,
                },
                created_at_epoch: 1,
                revocation_reason: None,
            },
        );
        assert_eq!(
            upgrade
                .verify_and_upgrade_with_known_v2(
                    "upg-rot-v2-root",
                    &v2_anchor_pk_hex,
                    4,
                    &known_rotated,
                )
                .unwrap_err(),
            RegistryError::KeyNotActive {
                key_id: "upg-rot-v2-root".to_string(),
            }
        );

        let mut known_revoked = BTreeMap::new();
        known_revoked.insert(
            "upg-rot-v2-root".to_string(),
            LegacySigningKeyRecordV2 {
                key_id: "upg-rot-v2-root".to_string(),
                ed25519_public_key_hex: v2_anchor_pk_hex.clone(),
                status: KeyStatus::Revoked {
                    revoked_at_epoch: 3,
                },
                created_at_epoch: 1,
                revocation_reason: Some("compromised legacy root".to_string()),
            },
        );
        assert_eq!(
            upgrade
                .verify_and_upgrade_with_known_v2(
                    "upg-rot-v2-root",
                    &v2_anchor_pk_hex,
                    4,
                    &known_revoked,
                )
                .unwrap_err(),
            RegistryError::KeyRevoked {
                key_id: "upg-rot-v2-root".to_string(),
                revoked_at_epoch: 3,
            }
        );
    }

    #[test]
    fn capability_coverage_preserves_rotated_out_historical_records_until_expiry_or_revocation() {
        let k_old =
            MaintainerSigner::from_seed_refs("cov-rot-old", &[0x91u8; 32], &[0x92u8; 32]).unwrap();
        let k_new =
            MaintainerSigner::from_seed_refs("cov-rot-new", &[0x93u8; 32], &[0x94u8; 32]).unwrap();
        let k_rev_old =
            MaintainerSigner::from_seed_refs("cov-rot-rev-old", &[0x95u8; 32], &[0x96u8; 32])
                .unwrap();
        let k_rev_new =
            MaintainerSigner::from_seed_refs("cov-rot-rev-new", &[0x97u8; 32], &[0x98u8; 32])
                .unwrap();

        let mut reg = TrustedE6Registry::new();

        // Register k_old with expires_at_epoch = Some(4) (epoch 0 -> 1).
        reg.register_public_key(
            k_old.key_id(),
            "release-maintainer",
            k_old.ed25519_public_key_hex(),
            k_old.ml_dsa_87_public_key_hex(),
            Some(4),
            vec![],
        )
        .unwrap();

        // Insert E6 record signed by k_old at epoch 1 (epoch 1 -> 2).
        let rec_old = k_old
            .sign_record(
                "rec-cov-rot-expiry",
                "core.fan.set_duty",
                EvidenceLevel::E6,
                sample_hw(),
                sample_sha256(),
                sample_commit(),
                reg.registry_epoch(),
                "signed before key rotation",
            )
            .unwrap();
        reg.insert_verified_record(rec_old.clone()).unwrap();

        // 1. Before rotate_key: capability_coverage returns Ok(Some(_)).
        assert_eq!(
            reg.capability_coverage("core.fan.set_duty", &sample_hw(), EvidenceLevel::E6)
                .unwrap()
                .map(|r| r.record_id.as_str()),
            Some("rec-cov-rot-expiry"),
            "active key record must be returned before rotate_key"
        );

        // Rotate k_old -> k_new (rotated_at_epoch = 2, registry_epoch advances to 3 <= exp 4).
        reg.rotate_key(
            k_old.key_id(),
            k_new.key_id(),
            "release-maintainer",
            k_new.ed25519_public_key_hex(),
            k_new.ml_dsa_87_public_key_hex(),
            None,
            vec![],
        )
        .unwrap();

        // 2. After rotate_key: rec_old.registry_epoch (1) <= rotated_at_epoch (2) and
        //    registry_epoch (3) <= expires_at_epoch (4), so capability_coverage returns Ok(Some(_)),
        //    while strict verify_record still rejects the rotated-out key.
        assert_eq!(
            reg.capability_coverage("core.fan.set_duty", &sample_hw(), EvidenceLevel::E6)
                .unwrap()
                .map(|r| r.record_id.as_str()),
            Some("rec-cov-rot-expiry"),
            "rotated-out historical record <= rotated_at_epoch must remain covered"
        );
        assert_eq!(
            reg.verify_record(&rec_old),
            Err(RegistryError::KeyNotActive {
                key_id: k_old.key_id().to_string(),
            })
        );

        // A record signed by k_old after rotated_at_epoch (3 > 2) must be rejected even under
        // capability_coverage's verification policy.
        let rec_after_rot = k_old
            .sign_record(
                "rec-cov-after-rot",
                "core.fan.set_duty",
                EvidenceLevel::E6,
                sample_hw(),
                sample_sha256(),
                sample_commit(),
                reg.registry_epoch(),
                "signed after rotation window",
            )
            .unwrap();
        assert_eq!(
            verify_record_against_keys(
                &rec_after_rot,
                reg.keys(),
                reg.registry_epoch(),
                RecordVerificationPolicy {
                    allow_rotated_out: true,
                    check_expiry_at_current_epoch: true,
                },
            ),
            Err(RegistryError::RecordEpochOutOfBounds {
                record_id: "rec-cov-after-rot".to_string(),
                key_id: k_old.key_id().to_string(),
                record_epoch: 3,
            })
        );

        // Advance registry_epoch from 3 -> 4 -> 5 (> k_old.expires_at_epoch == 4) via unrelated ops.
        reg.register_public_key(
            k_rev_old.key_id(),
            "release-maintainer",
            k_rev_old.ed25519_public_key_hex(),
            k_rev_old.ml_dsa_87_public_key_hex(),
            None,
            vec![],
        )
        .unwrap(); // epoch 3 -> 4
        let rec_rev = k_rev_old
            .sign_record(
                "rec-cov-rot-revoke",
                "core.thermal.limit",
                EvidenceLevel::E6,
                sample_hw(),
                sample_sha256(),
                sample_commit(),
                reg.registry_epoch(),
                "signed before rotation and revocation",
            )
            .unwrap();
        reg.insert_verified_record(rec_rev.clone()).unwrap(); // epoch 4 -> 5
        assert_eq!(reg.registry_epoch(), 5);

        // 3. After expires_at_epoch (4) is exceeded by self.registry_epoch (5): Ok(None).
        assert_eq!(
            reg.capability_coverage("core.fan.set_duty", &sample_hw(), EvidenceLevel::E0)
                .unwrap(),
            None,
            "rotated-out key expired at self.registry_epoch must not be covered"
        );

        // Confirm rec_rev is covered before and after rotate_key, then dropped after revoke_key.
        assert_eq!(
            reg.capability_coverage("core.thermal.limit", &sample_hw(), EvidenceLevel::E6)
                .unwrap()
                .map(|r| r.record_id.as_str()),
            Some("rec-cov-rot-revoke")
        );
        reg.rotate_key(
            k_rev_old.key_id(),
            k_rev_new.key_id(),
            "release-maintainer",
            k_rev_new.ed25519_public_key_hex(),
            k_rev_new.ml_dsa_87_public_key_hex(),
            None,
            vec![],
        )
        .unwrap();
        assert_eq!(
            reg.capability_coverage("core.thermal.limit", &sample_hw(), EvidenceLevel::E6)
                .unwrap()
                .map(|r| r.record_id.as_str()),
            Some("rec-cov-rot-revoke"),
            "non-expired rotated-out record must remain covered before revocation"
        );

        // 4. After revoke_key: capability_coverage returns Ok(None) and policy check rejects.
        reg.revoke_key(k_rev_old.key_id(), "post-rotation key compromise")
            .unwrap();
        assert_eq!(
            reg.capability_coverage("core.thermal.limit", &sample_hw(), EvidenceLevel::E0)
                .unwrap(),
            None,
            "revoked key record must not be covered"
        );
        assert!(matches!(
            verify_record_against_keys(
                &rec_rev,
                reg.keys(),
                reg.registry_epoch(),
                RecordVerificationPolicy {
                    allow_rotated_out: true,
                    check_expiry_at_current_epoch: true,
                },
            ),
            Err(RegistryError::KeyRevoked { .. })
        ));
    }

    #[test]
    fn hex_nibble_ct_matches_hex_nibble_exhaustively() {
        for b in 0u8..=255u8 {
            let (nibble, valid_mask) = hex_nibble_ct(b);
            match hex_nibble(b) {
                Some(expected) => {
                    assert_eq!(valid_mask, 0xff, "byte {b:#04x} must be valid");
                    assert_eq!(nibble, expected, "nibble mismatch for byte {b:#04x}");
                }
                None => {
                    assert_eq!(valid_mask, 0x00, "byte {b:#04x} must be invalid");
                    assert_eq!(nibble, 0, "invalid byte {b:#04x} must yield zero nibble");
                }
            }
        }
    }
}
