// SPDX-License-Identifier: GPL-3.0-or-later
//! `ucc-e6-registry`: Signed E0–E6 Evidence & Provenance Registry (`STAND.TRUSTED-E6`, `STAND.EVIDENCE`).
//!
//! Provides deterministic, pure-Rust, offline-first public-key verification of hardware and
//! simulation evidence records with:
//! - E0–E6 provenance levels (`EvidenceLevel`)
//! - Explicit hardware applicability tuples per capability (`HardwareApplicability`)
//! - Strictly separated offline maintainer Ed25519 signing (`MaintainerSigner`) and runtime
//!   public-key verification (`TrustedE6Registry` holding only public trust anchors, zero secrets)
//! - RFC 8032 Ed25519 strict verification (`VerifyingKey::verify_strict`) over length-prefixed
//!   domain-separated canonical byte payloads
//! - Key lifecycle management: registration (rejecting weak/duplicate keys), expiry (`expires_at_epoch`),
//!   capability scope (`allowed_capability_prefixes`; scoped keys cannot sign bundles), rotation
//!   (`RotatedOut` + `export_rotation_handoff_bundle`), and immediate `Revoked` invalidation + purge
//! - Strict monotonic `registry_epoch` anti-rollback protection and fail-closed rejection of legacy
//!   v1/HMAC development-format bundles (`#[serde(deny_unknown_fields)]`)

#![forbid(unsafe_code)]
#![deny(clippy::disallowed_types)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use ucc_sim_runtime::{digest_to_hex, sha256};

/// Schema version for serialized [`RegistryBundle`] payloads.
///
/// Version 2 mandates Ed25519 public-key verification; legacy version 1 (HMAC-SHA256)
/// development-format bundles are rejected fail-closed.
pub const E6_REGISTRY_SCHEMA_VERSION: u32 = 2;

const RECORD_SIGNING_DOMAIN: &str = "UCC-E6-RECORD-V2";
const BUNDLE_SIGNING_DOMAIN: &str = "UCC-E6-BUNDLE-V2";

/// Supported cryptographic signature algorithms for E6 records and bundles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SignatureAlgorithm {
    /// RFC 8032 Ed25519 asymmetric public-key signature (64-byte / 128-hex signature).
    Ed25519,
}

impl SignatureAlgorithm {
    /// Canonical lowercase algorithm identifier bound into signing payloads.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ed25519 => "ed25519",
        }
    }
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

/// Public trust-anchor metadata for a registered Ed25519 signing key.
///
/// Contains **only public material** — never private seeds or shared secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SigningKeyRecord {
    pub key_id: String,
    /// Lowercase 64-hex (32-byte) Ed25519 public verifying key.
    pub public_key_hex: String,
    /// SHA-256 fingerprint of the 32-byte Ed25519 public key (64 lowercase hex chars).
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
    /// Parses and validates the Ed25519 public key (rejecting weak/small-order keys) and verifies its SHA-256 fingerprint.
    pub fn verifying_key(&self) -> Result<VerifyingKey, RegistryError> {
        let bytes = decode_hex_fixed::<32>(&self.public_key_hex, "public_key_hex")?;
        let computed_fp = digest_to_hex(&sha256(&bytes));
        if computed_fp != self.key_fingerprint_sha256 {
            return Err(RegistryError::FingerprintMismatch {
                key_id: self.key_id.clone(),
            });
        }
        let vk = VerifyingKey::from_bytes(&bytes).map_err(|_| RegistryError::InvalidPublicKey {
            key_id: self.key_id.clone(),
        })?;
        if vk.is_weak() {
            return Err(RegistryError::InvalidPublicKey {
                key_id: self.key_id.clone(),
            });
        }
        Ok(vk)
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

/// Offline maintainer Ed25519 signing handle.
///
/// Kept strictly separate from [`TrustedE6Registry`] so runtime verifiers never possess
/// signing material. `Debug` output redacts private seed bytes.
#[derive(Clone)]
pub struct MaintainerSigner {
    key_id: String,
    signing_key: SigningKey,
}

impl fmt::Debug for MaintainerSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MaintainerSigner")
            .field("key_id", &self.key_id)
            .field("public_key_hex", &self.public_key_hex())
            .field("signing_key", &"<redacted>")
            .finish()
    }
}

impl MaintainerSigner {
    /// Constructs an offline maintainer signer from a 32-byte Ed25519 private seed.
    pub fn from_seed_bytes(
        key_id: impl Into<String>,
        seed: [u8; 32],
    ) -> Result<Self, RegistryError> {
        let key_id = key_id.into();
        validate_identifier_field("key_id", &key_id)?;
        let signing_key = SigningKey::from_bytes(&seed);
        Ok(Self {
            key_id,
            signing_key,
        })
    }

    pub fn key_id(&self) -> &str {
        &self.key_id
    }

    pub fn public_key_hex(&self) -> String {
        encode_hex(&self.signing_key.verifying_key().to_bytes())
    }

    pub fn key_fingerprint_sha256(&self) -> String {
        digest_to_hex(&sha256(&self.signing_key.verifying_key().to_bytes()))
    }

    /// Signs an evidence record offline using Ed25519 over its canonical payload.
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
            signature_algorithm: SignatureAlgorithm::Ed25519,
            signature_hex: String::new(),
            summary: summary.into(),
        };
        validate_record_fields(&record)?;
        let payload = record.canonical_signing_payload();
        let sig = self.signing_key.sign(&payload);
        record.signature_hex = encode_hex(&sig.to_bytes());
        Ok(record)
    }

    /// Signs a [`RegistryBundle`] snapshot offline using Ed25519 over its canonical payload.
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
            signature_algorithm: SignatureAlgorithm::Ed25519,
            bundle_signature_hex: String::new(),
        };
        let payload = bundle.canonical_signing_payload();
        let sig = self.signing_key.sign(&payload);
        bundle.bundle_signature_hex = encode_hex(&sig.to_bytes());
        Ok(bundle)
    }
}

/// Signed provenance evidence record for a single capability.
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
    pub signature_hex: String,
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

/// Serializable, Ed25519-signed registry bundle for offline transport and anti-rollback verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegistryBundle {
    pub schema_version: u32,
    pub registry_epoch: u64,
    pub keys: BTreeMap<String, SigningKeyRecord>,
    pub records: BTreeMap<String, SignedEvidenceRecord>,
    pub bundle_signer_key_id: String,
    pub signature_algorithm: SignatureAlgorithm,
    pub bundle_signature_hex: String,
}

#[derive(Deserialize)]
struct SchemaProbe {
    schema_version: Option<u32>,
}

impl RegistryBundle {
    /// Deserializes a JSON registry bundle directly (rejecting unknown fields, duplicate keys,
    /// and legacy v1/HMAC bundles fail-closed).
    pub fn from_json_str(json: &str) -> Result<Self, RegistryError> {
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
                Err(RegistryError::MalformedBundleJson {
                    reason: err.to_string(),
                })
            }
        }
    }

    pub fn canonical_signing_payload(&self) -> Vec<u8> {
        let mut out = Vec::new();
        push_lp_str(&mut out, BUNDLE_SIGNING_DOMAIN);
        push_lp_str(&mut out, self.signature_algorithm.as_str());
        out.extend_from_slice(&self.schema_version.to_be_bytes());
        out.extend_from_slice(&self.registry_epoch.to_be_bytes());
        push_lp_str(&mut out, &self.bundle_signer_key_id);

        out.extend_from_slice(&(self.keys.len() as u64).to_be_bytes());
        for (map_key, key_rec) in &self.keys {
            push_lp_str(&mut out, map_key);
            push_lp_str(&mut out, &key_rec.key_id);
            push_lp_str(&mut out, &key_rec.public_key_hex);
            push_lp_str(&mut out, &key_rec.key_fingerprint_sha256);
            push_lp_str(&mut out, &key_rec.owner_role);
            match key_rec.status {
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
            out.extend_from_slice(&key_rec.created_at_epoch.to_be_bytes());
            match key_rec.expires_at_epoch {
                None => out.push(0),
                Some(exp) => {
                    out.push(1);
                    out.extend_from_slice(&exp.to_be_bytes());
                }
            }
            out.extend_from_slice(
                &(key_rec.allowed_capability_prefixes.len() as u64).to_be_bytes(),
            );
            for prefix in &key_rec.allowed_capability_prefixes {
                push_lp_str(&mut out, prefix);
            }
            match &key_rec.revocation_reason {
                None => out.push(0),
                Some(reason) => {
                    out.push(1);
                    push_lp_str(&mut out, reason);
                }
            }
        }

        out.extend_from_slice(&(self.records.len() as u64).to_be_bytes());
        let mut rec_buf = Vec::new();
        for (map_key, rec) in &self.records {
            push_lp_str(&mut out, map_key);
            rec_buf.clear();
            rec.write_canonical_signing_payload(&mut rec_buf);
            push_lp_bytes(&mut out, &rec_buf);
            push_lp_str(&mut out, &rec.signature_hex);
        }
        out
    }
}

/// Errors produced by [`TrustedE6Registry`] and [`MaintainerSigner`].
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum RegistryError {
    #[error("invalid field `{field}`: {reason}")]
    InvalidField { field: String, reason: String },

    #[error("signing key `{key_id}` already exists")]
    DuplicateKeyId { key_id: String },

    #[error("Ed25519 public key `{public_key_hex}` is already registered under another key_id")]
    DuplicatePublicKey { public_key_hex: String },

    #[error("signing key `{key_id}` not found in trust store")]
    UnknownKeyId { key_id: String },

    #[error("signing key `{key_id}` has an invalid or weak Ed25519 public key")]
    InvalidPublicKey { key_id: String },

    #[error("signing key `{key_id}` public key does not match its SHA-256 fingerprint")]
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

    #[error("signature verification failed for `{target}`")]
    InvalidSignature { target: String },

    #[error(
        "anti-rollback violation: bundle epoch {bundle_epoch} <= current registry epoch {current_epoch}"
    )]
    RollbackDetected {
        bundle_epoch: u64,
        current_epoch: u64,
    },

    #[error("unsupported bundle schema_version {found} (expected {expected}; legacy v1/HMAC bundles are rejected fail-closed)")]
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
}

/// Runtime public-key verifier and monotonic state store for E0–E6 provenance records.
///
/// Holds **only public trust anchors** (`SigningKeyRecord` with Ed25519 public keys).
/// Private signing keys never enter this struct.
#[derive(Debug, Clone, Default)]
pub struct TrustedE6Registry {
    registry_epoch: u64,
    keys: BTreeMap<String, SigningKeyRecord>,
    records: BTreeMap<String, SignedEvidenceRecord>,
}

impl TrustedE6Registry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn registry_epoch(&self) -> u64 {
        self.registry_epoch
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

    fn ensure_unique_public_key(&self, public_key_hex: &str) -> Result<(), RegistryError> {
        if self
            .keys
            .values()
            .any(|existing| existing.public_key_hex == public_key_hex)
        {
            return Err(RegistryError::DuplicatePublicKey {
                public_key_hex: public_key_hex.to_string(),
            });
        }
        Ok(())
    }

    /// Registers a new active Ed25519 public trust anchor, incrementing `registry_epoch`.
    pub fn register_public_key(
        &mut self,
        key_id: impl Into<String>,
        owner_role: impl Into<String>,
        public_key_hex: impl Into<String>,
        expires_at_epoch: Option<u64>,
        allowed_capability_prefixes: Vec<String>,
    ) -> Result<&SigningKeyRecord, RegistryError> {
        let key_id = key_id.into();
        let owner_role = owner_role.into();
        let public_key_hex = public_key_hex.into();

        validate_identifier_field("key_id", &key_id)?;
        validate_identifier_field("owner_role", &owner_role)?;
        for prefix in &allowed_capability_prefixes {
            validate_identifier_field("allowed_capability_prefixes", prefix)?;
        }
        if self.keys.contains_key(&key_id) {
            return Err(RegistryError::DuplicateKeyId { key_id });
        }
        self.ensure_unique_public_key(&public_key_hex)?;

        let next_epoch = self.next_epoch()?;
        if let Some(exp) = expires_at_epoch {
            if exp < next_epoch {
                return Err(RegistryError::InvalidField {
                    field: "expires_at_epoch".to_string(),
                    reason: format!("expiry epoch {exp} < created_at_epoch {next_epoch}"),
                });
            }
        }

        let pk_bytes = decode_hex_fixed::<32>(&public_key_hex, "public_key_hex")?;
        let vk =
            VerifyingKey::from_bytes(&pk_bytes).map_err(|_| RegistryError::InvalidPublicKey {
                key_id: key_id.clone(),
            })?;
        if vk.is_weak() {
            return Err(RegistryError::InvalidPublicKey {
                key_id: key_id.clone(),
            });
        }
        let key_fingerprint_sha256 = digest_to_hex(&sha256(&pk_bytes));

        self.registry_epoch = next_epoch;
        let rec = SigningKeyRecord {
            key_id: key_id.clone(),
            public_key_hex,
            key_fingerprint_sha256,
            owner_role,
            status: KeyStatus::Active,
            created_at_epoch: next_epoch,
            expires_at_epoch,
            allowed_capability_prefixes,
            revocation_reason: None,
        };
        self.keys.insert(key_id.clone(), rec);
        Ok(&self.keys[&key_id])
    }

    /// Atomically rotates an active key to `RotatedOut` and activates a replacement public key.
    pub fn rotate_key(
        &mut self,
        old_key_id: &str,
        new_key_id: impl Into<String>,
        new_owner_role: impl Into<String>,
        new_public_key_hex: impl Into<String>,
        new_expires_at_epoch: Option<u64>,
        new_allowed_capability_prefixes: Vec<String>,
    ) -> Result<&SigningKeyRecord, RegistryError> {
        let new_key_id = new_key_id.into();
        let new_owner_role = new_owner_role.into();
        let new_public_key_hex = new_public_key_hex.into();

        validate_identifier_field("new_key_id", &new_key_id)?;
        validate_identifier_field("new_owner_role", &new_owner_role)?;
        for prefix in &new_allowed_capability_prefixes {
            validate_identifier_field("new_allowed_capability_prefixes", prefix)?;
        }
        if self.keys.contains_key(&new_key_id) {
            return Err(RegistryError::DuplicateKeyId { key_id: new_key_id });
        }
        self.ensure_unique_public_key(&new_public_key_hex)?;

        let old_key = self
            .keys
            .get(old_key_id)
            .ok_or_else(|| RegistryError::UnknownKeyId {
                key_id: old_key_id.to_string(),
            })?;
        if old_key.status != KeyStatus::Active {
            return Err(RegistryError::KeyNotActive {
                key_id: old_key_id.to_string(),
            });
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

        let pk_bytes = decode_hex_fixed::<32>(&new_public_key_hex, "new_public_key_hex")?;
        let vk =
            VerifyingKey::from_bytes(&pk_bytes).map_err(|_| RegistryError::InvalidPublicKey {
                key_id: new_key_id.clone(),
            })?;
        if vk.is_weak() {
            return Err(RegistryError::InvalidPublicKey {
                key_id: new_key_id.clone(),
            });
        }
        let key_fingerprint_sha256 = digest_to_hex(&sha256(&pk_bytes));

        let rotated_at = self.registry_epoch;
        self.registry_epoch = next_epoch;
        if let Some(old_mut) = self.keys.get_mut(old_key_id) {
            old_mut.status = KeyStatus::RotatedOut {
                rotated_at_epoch: rotated_at,
            };
        }
        let rec = SigningKeyRecord {
            key_id: new_key_id.clone(),
            public_key_hex: new_public_key_hex,
            key_fingerprint_sha256,
            owner_role: new_owner_role,
            status: KeyStatus::Active,
            created_at_epoch: next_epoch,
            expires_at_epoch: new_expires_at_epoch,
            allowed_capability_prefixes: new_allowed_capability_prefixes,
            revocation_reason: None,
        };
        self.keys.insert(new_key_id.clone(), rec);
        Ok(&self.keys[&new_key_id])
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

    /// Verifies a [`SignedEvidenceRecord`] using only public trust anchors in `self`.
    pub fn verify_record(&self, record: &SignedEvidenceRecord) -> Result<(), RegistryError> {
        verify_record_against_keys(record, &self.keys, self.registry_epoch, false)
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
        verify_record_against_keys(&record, &self.keys, self.registry_epoch, true)?;
        let next_epoch = self.next_epoch()?;
        self.registry_epoch = next_epoch;
        self.records.insert(record.record_id.clone(), record);
        Ok(())
    }

    /// Exports an Ed25519-signed [`RegistryBundle`] using an active, unrestricted offline [`MaintainerSigner`].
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
        if key.status != KeyStatus::Active {
            return Err(RegistryError::KeyNotActive {
                key_id: signer.key_id().to_string(),
            });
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
        if key.public_key_hex != signer.public_key_hex() {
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
                if rotated_at_epoch.saturating_add(1) == self.registry_epoch => {}
            _ => {
                return Err(RegistryError::IllegalKeyTransition {
                    key_id: key.key_id.clone(),
                    reason: "handoff bundle requires key rotated at previous epoch".to_string(),
                });
            }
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
        if key.public_key_hex != old_signer.public_key_hex() {
            return Err(RegistryError::FingerprintMismatch {
                key_id: key.key_id.clone(),
            });
        }
        old_signer.sign_bundle(self.registry_epoch, self.keys.clone(), self.records.clone())
    }

    /// Verifies an incoming [`RegistryBundle`] against `self`'s existing public trust anchors
    /// without mutating `self`. Requires strictly increasing `bundle.registry_epoch > self.registry_epoch`.
    pub fn verify_bundle(&self, bundle: &RegistryBundle) -> Result<(), RegistryError> {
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
        if trusted_signer.status != KeyStatus::Active {
            return Err(RegistryError::KeyNotActive {
                key_id: bundle.bundle_signer_key_id.clone(),
            });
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

        let verifying_key = trusted_signer.verifying_key()?;
        let sig = decode_ed25519_signature(
            &bundle.bundle_signature_hex,
            &format!("bundle@{}", bundle.registry_epoch),
        )?;
        let payload = bundle.canonical_signing_payload();
        verifying_key.verify_strict(&payload, &sig).map_err(|_| {
            RegistryError::InvalidSignature {
                target: format!("bundle@{}", bundle.registry_epoch),
            }
        })?;

        // Validate all key records, public-key uniqueness, and monotonic lifecycle transitions.
        let mut seen_public_keys = BTreeSet::new();
        for (map_key, key_rec) in &bundle.keys {
            if map_key != &key_rec.key_id {
                return Err(RegistryError::MapKeyMismatch {
                    map_key: map_key.clone(),
                    inner_id: key_rec.key_id.clone(),
                });
            }
            if !seen_public_keys.insert(key_rec.public_key_hex.as_str()) {
                return Err(RegistryError::DuplicatePublicKey {
                    public_key_hex: key_rec.public_key_hex.clone(),
                });
            }
            validate_key_record(key_rec, bundle.registry_epoch)?;
            if let Some(existing) = self.keys.get(map_key) {
                validate_key_transition(existing, key_rec, self.registry_epoch)?;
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
        for (map_key, rec) in &bundle.records {
            if map_key != &rec.record_id {
                return Err(RegistryError::MapKeyMismatch {
                    map_key: map_key.clone(),
                    inner_id: rec.record_id.clone(),
                });
            }
            verify_record_against_keys(rec, &bundle.keys, bundle.registry_epoch, false)?;
        }

        Ok(())
    }

    /// Atomically verifies and applies a [`RegistryBundle`] update.
    pub fn apply_verified_bundle(&mut self, bundle: RegistryBundle) -> Result<(), RegistryError> {
        self.verify_bundle(&bundle)?;
        self.registry_epoch = bundle.registry_epoch;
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
        validate_identifier_field("capability_id", capability_id)?;
        applicability.validate()?;

        let mut best: Option<&SignedEvidenceRecord> = None;
        for rec in self.records.values() {
            if rec.capability_id != capability_id
                || &rec.applicability != applicability
                || rec.evidence_level < min_level
            {
                continue;
            }
            if let Some(key) = self.keys.get(&rec.signer_key_id) {
                if let Some(exp) = key.expires_at_epoch {
                    if self.registry_epoch > exp {
                        continue;
                    }
                }
            }
            if self.verify_record(rec).is_err() {
                continue;
            }
            if best.is_none_or(|cur| rec.evidence_level > cur.evidence_level) {
                best = Some(rec);
            }
        }
        Ok(best)
    }
}

fn verify_record_against_keys(
    record: &SignedEvidenceRecord,
    keys: &BTreeMap<String, SigningKeyRecord>,
    current_registry_epoch: u64,
    require_active_at_current_epoch: bool,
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
            if require_active_at_current_epoch {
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
        let check_epoch = if require_active_at_current_epoch {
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

    let verifying_key = key.verifying_key()?;
    let sig = decode_ed25519_signature(&record.signature_hex, &record.record_id)?;
    let payload = record.canonical_signing_payload();
    verifying_key
        .verify_strict(&payload, &sig)
        .map_err(|_| RegistryError::InvalidSignature {
            target: record.record_id.clone(),
        })
}

fn validate_key_record(key: &SigningKeyRecord, bundle_epoch: u64) -> Result<(), RegistryError> {
    validate_identifier_field("key_id", &key.key_id)?;
    validate_identifier_field("owner_role", &key.owner_role)?;
    for prefix in &key.allowed_capability_prefixes {
        validate_identifier_field("allowed_capability_prefixes", prefix)?;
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
    let _ = key.verifying_key()?;
    Ok(())
}

fn validate_key_transition(
    existing: &SigningKeyRecord,
    incoming: &SigningKeyRecord,
    current_epoch: u64,
) -> Result<(), RegistryError> {
    if existing.public_key_hex != incoming.public_key_hex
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
    validate_identifier_field("record_id", &record.record_id)?;
    validate_identifier_field("capability_id", &record.capability_id)?;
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
    if val.len() != expected_len
        || !val
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(RegistryError::InvalidField {
            field: field.to_string(),
            reason: format!("expected {expected_len} lowercase hex characters"),
        });
    }
    Ok(())
}

fn decode_hex_fixed<const N: usize>(hex: &str, field: &str) -> Result<[u8; N], RegistryError> {
    validate_lowercase_hex(hex, N * 2, field)?;
    let mut out = [0u8; N];
    let bytes = hex.as_bytes();
    for i in 0..N {
        let hi = hex_nibble(bytes[i * 2]);
        let lo = hex_nibble(bytes[i * 2 + 1]);
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn decode_ed25519_signature(hex: &str, target: &str) -> Result<Signature, RegistryError> {
    if hex.len() != 128
        || !hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(RegistryError::InvalidSignature {
            target: target.to_string(),
        });
    }
    let mut out = [0u8; 64];
    let bytes = hex.as_bytes();
    for i in 0..64 {
        out[i] = (hex_nibble(bytes[i * 2]) << 4) | hex_nibble(bytes[i * 2 + 1]);
    }
    Ok(Signature::from_bytes(&out))
}

#[inline]
fn hex_nibble(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        _ => 0,
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_applicability() -> HardwareApplicability {
        HardwareApplicability {
            board_id: "uniwill-n133mro62".to_string(),
            ec_model: "IT5571".to_string(),
            firmware_revision: "1.07.09".to_string(),
            os_platform: "linux-x86_64".to_string(),
        }
    }

    fn sample_artifact_sha() -> String {
        "a".repeat(64)
    }

    fn sample_commit_sha() -> String {
        "b".repeat(40)
    }

    #[test]
    fn ed25519_sign_verify_and_strict_verifier_separation() {
        let maintainer = MaintainerSigner::from_seed_bytes("maint-2026-q4", [0x11; 32]).unwrap();
        let dbg = format!("{maintainer:?}");
        assert!(dbg.contains("<redacted>"));
        assert!(!dbg.contains("11111111"));

        let mut verifier = TrustedE6Registry::new();
        verifier
            .register_public_key(
                maintainer.key_id(),
                "release-maintainer",
                maintainer.public_key_hex(),
                Some(100),
                vec!["fan".to_string(), "thermal".to_string()],
            )
            .unwrap();
        assert_eq!(verifier.registry_epoch(), 1);

        let rec = maintainer
            .sign_record(
                "rec-fan-e6-001",
                "fan.duty_curve",
                EvidenceLevel::E6,
                sample_applicability(),
                sample_artifact_sha(),
                sample_commit_sha(),
                1,
                "HIL verified fan curve on IT5571",
            )
            .unwrap();
        assert_eq!(rec.signature_hex.len(), 128);
        assert_eq!(rec.signature_algorithm, SignatureAlgorithm::Ed25519);

        verifier.insert_verified_record(rec).unwrap();
        assert_eq!(verifier.registry_epoch(), 2);
        let found = verifier
            .capability_coverage("fan.duty_curve", &sample_applicability(), EvidenceLevel::E5)
            .unwrap()
            .expect("must find verified E6 record");
        assert_eq!(found.record_id, "rec-fan-e6-001");
    }

    #[test]
    fn scoped_key_cannot_sign_bundles_preventing_privilege_escalation() {
        let scoped = MaintainerSigner::from_seed_bytes("thermal-ci", [0x12; 32]).unwrap();
        let rogue = MaintainerSigner::from_seed_bytes("rogue-root", [0x13; 32]).unwrap();

        let mut verifier = TrustedE6Registry::new();
        verifier
            .register_public_key(
                "thermal-ci",
                "ci-signer",
                scoped.public_key_hex(),
                Some(10),
                vec!["thermal".to_string()],
            )
            .unwrap();

        // Export fails for scoped key
        assert!(matches!(
            verifier.export_signed_bundle(&scoped),
            Err(RegistryError::KeyScopeViolation { .. })
        ));

        // Direct forged bundle signed by scoped key adding an unrestricted root key is rejected
        let mut forged_keys = verifier.keys().clone();
        forged_keys.insert(
            "rogue-root".to_string(),
            SigningKeyRecord {
                key_id: "rogue-root".to_string(),
                public_key_hex: rogue.public_key_hex(),
                key_fingerprint_sha256: rogue.key_fingerprint_sha256(),
                owner_role: "root".to_string(),
                status: KeyStatus::Active,
                created_at_epoch: 2,
                expires_at_epoch: None,
                allowed_capability_prefixes: vec![],
                revocation_reason: None,
            },
        );
        let forged_bundle = scoped.sign_bundle(2, forged_keys, BTreeMap::new()).unwrap();
        assert!(matches!(
            verifier.verify_bundle(&forged_bundle),
            Err(RegistryError::KeyScopeViolation { .. })
        ));
    }

    #[test]
    fn rejects_altered_record_and_wrong_signer_and_hmac_sized_signature() {
        let maintainer = MaintainerSigner::from_seed_bytes("maint-1", [0x22; 32]).unwrap();
        let attacker = MaintainerSigner::from_seed_bytes("maint-1", [0x99; 32]).unwrap();

        let mut verifier = TrustedE6Registry::new();
        verifier
            .register_public_key(
                "maint-1",
                "release-maintainer",
                maintainer.public_key_hex(),
                None,
                vec![],
            )
            .unwrap();

        let rec = maintainer
            .sign_record(
                "rec-1",
                "fan.boost",
                EvidenceLevel::E6,
                sample_applicability(),
                sample_artifact_sha(),
                sample_commit_sha(),
                1,
                "valid",
            )
            .unwrap();

        let mut tampered = rec.clone();
        tampered.summary = "tampered summary".to_string();
        assert!(matches!(
            verifier.verify_record(&tampered),
            Err(RegistryError::InvalidSignature { .. })
        ));

        let mut hmac_sized = rec.clone();
        hmac_sized.signature_hex = "c".repeat(64);
        assert!(matches!(
            verifier.verify_record(&hmac_sized),
            Err(RegistryError::InvalidSignature { .. })
        ));

        let forged = attacker
            .sign_record(
                "rec-forged",
                "fan.boost",
                EvidenceLevel::E6,
                sample_applicability(),
                sample_artifact_sha(),
                sample_commit_sha(),
                1,
                "forged",
            )
            .unwrap();
        assert!(matches!(
            verifier.verify_record(&forged),
            Err(RegistryError::InvalidSignature { .. })
        ));
    }

    #[test]
    fn rejects_expired_key_backdating_and_wrong_scope_key() {
        let scoped = MaintainerSigner::from_seed_bytes("thermal-ci", [0x44; 32]).unwrap();
        let mut verifier = TrustedE6Registry::new();
        verifier
            .register_public_key(
                "thermal-ci",
                "ci-signer",
                scoped.public_key_hex(),
                Some(2),
                vec!["thermal".to_string()],
            )
            .unwrap();

        // Insert a valid record at epoch 1 (moves epoch -> 2)
        let valid_rec = scoped
            .sign_record(
                "rec-ok",
                "thermal.tcc",
                EvidenceLevel::E5,
                sample_applicability(),
                sample_artifact_sha(),
                sample_commit_sha(),
                1,
                "valid",
            )
            .unwrap();
        verifier.insert_verified_record(valid_rec).unwrap();
        assert_eq!(verifier.registry_epoch(), 2);

        // Wrong scope & prefix boundary
        let wrong_scope = scoped
            .sign_record(
                "rec-wrong",
                "lighting.rgb",
                EvidenceLevel::E5,
                sample_applicability(),
                sample_artifact_sha(),
                sample_commit_sha(),
                2,
                "wrong scope",
            )
            .unwrap();
        assert!(matches!(
            verifier.verify_record(&wrong_scope),
            Err(RegistryError::KeyScopeViolation { .. })
        ));
        let boundary = scoped
            .sign_record(
                "rec-boundary",
                "thermal_extra",
                EvidenceLevel::E5,
                sample_applicability(),
                sample_artifact_sha(),
                sample_commit_sha(),
                2,
                "boundary",
            )
            .unwrap();
        assert!(matches!(
            verifier.verify_record(&boundary),
            Err(RegistryError::KeyScopeViolation { .. })
        ));

        // Advance epoch to 3 (past expires_at_epoch = 2)
        let other = MaintainerSigner::from_seed_bytes("aux-1", [0x45; 32]).unwrap();
        verifier
            .register_public_key("aux-1", "aux", other.public_key_hex(), None, vec![])
            .unwrap();
        assert_eq!(verifier.registry_epoch(), 3);

        // capability_coverage skips expired key's historical record
        assert!(verifier
            .capability_coverage("thermal.tcc", &sample_applicability(), EvidenceLevel::E0)
            .unwrap()
            .is_none());

        // Backdated record signed with expired key at epoch 2 is rejected by insert_verified_record
        let backdated = scoped
            .sign_record(
                "rec-backdated",
                "thermal.tcc",
                EvidenceLevel::E5,
                sample_applicability(),
                sample_artifact_sha(),
                sample_commit_sha(),
                2,
                "backdated after expiry",
            )
            .unwrap();
        assert!(matches!(
            verifier.insert_verified_record(backdated),
            Err(RegistryError::KeyExpired {
                expires_at_epoch: 2,
                target_epoch: 3,
                ..
            })
        ));
    }

    #[test]
    fn key_rotation_handoff_revocation_propagation_and_anti_rollback() {
        let k1 = MaintainerSigner::from_seed_bytes("k1", [0x51; 32]).unwrap();
        let k2 = MaintainerSigner::from_seed_bytes("k2", [0x52; 32]).unwrap();

        let mut producer = TrustedE6Registry::new();
        producer
            .register_public_key("k1", "root", k1.public_key_hex(), None, vec![])
            .unwrap();
        let mut client = TrustedE6Registry::new();
        client
            .register_public_key("k1", "root", k1.public_key_hex(), None, vec![])
            .unwrap();

        let r1 = k1
            .sign_record(
                "r1",
                "fan.control",
                EvidenceLevel::E6,
                sample_applicability(),
                sample_artifact_sha(),
                sample_commit_sha(),
                1,
                "epoch 1 record",
            )
            .unwrap();
        producer.insert_verified_record(r1).unwrap();
        assert_eq!(producer.registry_epoch(), 2);

        let b2 = producer.export_signed_bundle(&k1).unwrap();
        client.apply_verified_bundle(b2.clone()).unwrap();
        assert_eq!(client.registry_epoch(), 2);

        // Same-epoch replay of b2 is rejected (strict monotonic >)
        assert!(matches!(
            client.apply_verified_bundle(b2.clone()),
            Err(RegistryError::RollbackDetected {
                bundle_epoch: 2,
                current_epoch: 2,
            })
        ));

        // Rotate k1 -> k2 at epoch 3 and export handoff bundle via first-class API
        producer
            .rotate_key("k1", "k2", "root", k2.public_key_hex(), None, vec![])
            .unwrap();
        assert_eq!(producer.registry_epoch(), 3);
        let handoff = producer.export_rotation_handoff_bundle(&k1).unwrap();
        client.apply_verified_bundle(handoff).unwrap();
        assert_eq!(client.registry_epoch(), 3);

        // Revoke k1 at epoch 4: records signed by k1 are purged and revocation bundle applies cleanly to client!
        producer.revoke_key("k1", "key compromised").unwrap();
        assert_eq!(producer.registry_epoch(), 4);
        assert!(producer.records().is_empty());
        let rev_bundle = producer.export_signed_bundle(&k2).unwrap();
        client.apply_verified_bundle(rev_bundle).unwrap();
        assert_eq!(client.registry_epoch(), 4);
        assert!(client
            .capability_coverage("fan.control", &sample_applicability(), EvidenceLevel::E0)
            .unwrap()
            .is_none());

        // Old-epoch rollback bundle b2 (epoch 2 < 4) rejected
        assert!(matches!(
            client.apply_verified_bundle(b2),
            Err(RegistryError::RollbackDetected {
                bundle_epoch: 2,
                current_epoch: 4,
            })
        ));
    }

    #[test]
    fn rejects_legacy_v1_unknown_fields_weak_and_duplicate_public_keys() {
        let legacy_v1_json = r#"{
            "schema_version": 1,
            "registry_epoch": 1,
            "keys": {},
            "records": {},
            "bundle_signer_key_id": "legacy-hmac-key",
            "bundle_signature_hex": "0000000000000000000000000000000000000000000000000000000000000000"
        }"#;
        assert!(matches!(
            RegistryBundle::from_json_str(legacy_v1_json),
            Err(RegistryError::UnsupportedSchemaVersion {
                found: 1,
                expected: 2,
            })
        ));

        // Unknown legacy field rejected by #[serde(deny_unknown_fields)]
        let unknown_field_json = r#"{
            "schema_version": 2,
            "registry_epoch": 1,
            "keys": {},
            "records": {},
            "bundle_signer_key_id": "k1",
            "signature_algorithm": "ed25519",
            "bundle_signature_hex": "00",
            "hmac_sha256": "deadbeef"
        }"#;
        assert!(matches!(
            RegistryBundle::from_json_str(unknown_field_json),
            Err(RegistryError::MalformedBundleJson { .. })
        ));

        // Duplicate public key under different key_id rejected
        let k1 = MaintainerSigner::from_seed_bytes("k1", [0x81; 32]).unwrap();
        let mut verifier = TrustedE6Registry::new();
        verifier
            .register_public_key("k1", "root", k1.public_key_hex(), None, vec![])
            .unwrap();
        assert!(matches!(
            verifier.register_public_key("k1-alias", "root", k1.public_key_hex(), None, vec![]),
            Err(RegistryError::DuplicatePublicKey { .. })
        ));

        // Weak small-order Ed25519 identity point rejected
        let identity_pk = "0100000000000000000000000000000000000000000000000000000000000000";
        assert!(matches!(
            verifier.register_public_key("weak-key", "root", identity_pk, None, vec![]),
            Err(RegistryError::InvalidPublicKey { .. })
        ));
    }
}
