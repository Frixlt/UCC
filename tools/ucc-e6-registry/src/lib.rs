// SPDX-License-Identifier: GPL-3.0-or-later
//! `ucc-e6-registry`: Signed E0–E6 Evidence & Provenance Registry (`STAND.TRUSTED-E6`, `STAND.EVIDENCE`).
//!
//! Provides deterministic, pure-Rust, offline-first verification of hardware and simulation
//! evidence records with:
//! - E0–E6 provenance levels (`EvidenceLevel`)
//! - Explicit hardware applicability tuples per capability (`HardwareApplicability`)
//! - RFC 2104 HMAC-SHA256 keyed signature verification over length-prefixed canonical byte payloads
//! - Key lifecycle management: registration, rotation (`RotatedOut`), and immediate `Revoked` invalidation
//! - Monotonic `registry_epoch` anti-rollback protection across authenticated bundle updates

#![forbid(unsafe_code)]
#![deny(clippy::disallowed_types)]

use std::collections::BTreeMap;
use std::fmt;
use std::hint::black_box;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use ucc_sim_runtime::{digest_to_hex, sha256, sha256_hex, Sha256Hasher};

/// Schema version for serialized [`RegistryBundle`] payloads.
pub const E6_REGISTRY_SCHEMA_VERSION: u32 = 1;

/// Provenance evidence tier (`E0` lowest .. `E6` highest hardware-signed proof).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum EvidenceLevel {
    /// E0: Unverified / design assumption.
    E0 = 0,
    /// E1: Static analysis or public specification.
    E1 = 1,
    /// E2: Unit / property / model-checking proof.
    E2 = 2,
    /// E3: Deterministic Mode A simulation twin proof.
    E3 = 3,
    /// E4: Concurrent Mode B / Driver-in-VM proof.
    E4 = 4,
    /// E5: Hardware-in-the-Loop (HIL) measurement.
    E5 = 5,
    /// E6: Independently signed & attested hardware proof.
    E6 = 6,
}

/// Hardware applicability tuple binding an evidence record to exact platform identity.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct HardwareApplicability {
    /// Board/chassis identifier (e.g. `"uniwill-n133mro62"`).
    pub board_id: String,
    /// Embedded controller model (e.g. `"IT5571"`).
    pub ec_model: String,
    /// Target firmware revision string (e.g. `"1.07.09"`).
    pub firmware_revision: String,
    /// Target OS platform (e.g. `"linux-x86_64"`, `"windows-x86_64"`).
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
            if val.trim().is_empty()
                || val != val.trim()
                || val.chars().any(|c| c.is_control())
                || val.contains('|')
            {
                return Err(RegistryError::InvalidField {
                    field: field.to_string(),
                    reason: "must be non-empty, trimmed, and free of control characters or `|`"
                        .to_string(),
                });
            }
        }
        Ok(())
    }
}

/// Lifecycle state of a signing key in the trusted registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyStatus {
    /// Key is currently active and accepted for signing new records.
    Active,
    /// Key was rotated out at `rotated_at_epoch`; valid only for historical records `<= rotated_at_epoch`.
    RotatedOut { rotated_at_epoch: u64 },
    /// Key is revoked; ALL records signed by this key fail verification immediately.
    Revoked { revoked_at_epoch: u64 },
}

/// Metadata for a registered signing key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SigningKeyRecord {
    pub key_id: String,
    /// SHA-256 fingerprint of the key material (64 lowercase hex chars).
    pub key_fingerprint_sha256: String,
    pub owner_role: String,
    pub status: KeyStatus,
    pub created_at_epoch: u64,
    pub revocation_reason: Option<String>,
}

/// Signed provenance evidence record for a single capability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedEvidenceRecord {
    pub record_id: String,
    pub capability_id: String,
    pub evidence_level: EvidenceLevel,
    pub applicability: HardwareApplicability,
    /// Lowercase 64-hex SHA-256 digest of the underlying evidence artifact.
    pub artifact_sha256: String,
    /// Lowercase 40-hex Git commit SHA at which the evidence was produced.
    pub git_commit_sha: String,
    pub signer_key_id: String,
    pub registry_epoch: u64,
    /// Lowercase 64-hex HMAC-SHA256 signature over canonical length-prefixed byte payload.
    pub signature_hex: String,
    pub summary: String,
}

const RECORD_SIGNING_DOMAIN: &str = "UCC-E6-RECORD-V1";
const BUNDLE_SIGNING_DOMAIN: &str = "UCC-E6-BUNDLE-V1";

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

fn hash_lp_bytes(hasher: &mut Sha256Hasher, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

fn hash_lp_str(hasher: &mut Sha256Hasher, s: &str) {
    hash_lp_bytes(hasher, s.as_bytes());
}

impl SignedEvidenceRecord {
    fn canonical_signing_payload_len(&self) -> usize {
        lp_len(RECORD_SIGNING_DOMAIN.len())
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

    fn feed_canonical_signing_payload(&self, hasher: &mut Sha256Hasher) {
        hash_lp_str(hasher, RECORD_SIGNING_DOMAIN);
        hash_lp_str(hasher, &self.record_id);
        hash_lp_str(hasher, &self.capability_id);
        hasher.update(&[self.evidence_level as u8]);
        hash_lp_str(hasher, &self.applicability.board_id);
        hash_lp_str(hasher, &self.applicability.ec_model);
        hash_lp_str(hasher, &self.applicability.firmware_revision);
        hash_lp_str(hasher, &self.applicability.os_platform);
        hash_lp_str(hasher, &self.artifact_sha256);
        hash_lp_str(hasher, &self.git_commit_sha);
        hash_lp_str(hasher, &self.signer_key_id);
        hasher.update(&self.registry_epoch.to_be_bytes());
        hash_lp_str(hasher, &self.summary);
    }

    /// Produces the deterministic, length-prefixed canonical byte payload covered by `signature_hex`.
    pub fn canonical_signing_payload(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.canonical_signing_payload_len());
        self.write_canonical_signing_payload(&mut out);
        out
    }
}

/// Serializable, HMAC-authenticated registry bundle for offline transport and anti-rollback verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryBundle {
    pub schema_version: u32,
    pub registry_epoch: u64,
    pub keys: BTreeMap<String, SigningKeyRecord>,
    pub records: BTreeMap<String, SignedEvidenceRecord>,
    pub bundle_signer_key_id: String,
    pub bundle_signature_hex: String,
}

impl RegistryBundle {
    fn canonical_signing_payload_len(&self) -> usize {
        let mut len = lp_len(BUNDLE_SIGNING_DOMAIN.len())
            + 4
            + 8
            + lp_len(self.bundle_signer_key_id.len())
            + 8;
        for (map_key, key_rec) in &self.keys {
            len += lp_len(map_key.len())
                + lp_len(key_rec.key_id.len())
                + lp_len(key_rec.key_fingerprint_sha256.len())
                + lp_len(key_rec.owner_role.len())
                + match key_rec.status {
                    KeyStatus::Active => 1,
                    KeyStatus::RotatedOut { .. } | KeyStatus::Revoked { .. } => 9,
                }
                + 8
                + match &key_rec.revocation_reason {
                    None => 1,
                    Some(reason) => 1 + lp_len(reason.len()),
                };
        }
        len += 8;
        for (map_key, rec) in &self.records {
            len += lp_len(map_key.len())
                + lp_len(rec.canonical_signing_payload_len())
                + lp_len(rec.signature_hex.len());
        }
        len
    }

    fn feed_canonical_signing_payload(&self, hasher: &mut Sha256Hasher) {
        hash_lp_str(hasher, BUNDLE_SIGNING_DOMAIN);
        hasher.update(&self.schema_version.to_be_bytes());
        hasher.update(&self.registry_epoch.to_be_bytes());
        hash_lp_str(hasher, &self.bundle_signer_key_id);

        hasher.update(&(self.keys.len() as u64).to_be_bytes());
        for (map_key, key_rec) in &self.keys {
            hash_lp_str(hasher, map_key);
            hash_lp_str(hasher, &key_rec.key_id);
            hash_lp_str(hasher, &key_rec.key_fingerprint_sha256);
            hash_lp_str(hasher, &key_rec.owner_role);
            match key_rec.status {
                KeyStatus::Active => hasher.update(&[0u8]),
                KeyStatus::RotatedOut { rotated_at_epoch } => {
                    hasher.update(&[1u8]);
                    hasher.update(&rotated_at_epoch.to_be_bytes());
                }
                KeyStatus::Revoked { revoked_at_epoch } => {
                    hasher.update(&[2u8]);
                    hasher.update(&revoked_at_epoch.to_be_bytes());
                }
            }
            hasher.update(&key_rec.created_at_epoch.to_be_bytes());
            match &key_rec.revocation_reason {
                None => hasher.update(&[0u8]),
                Some(reason) => {
                    hasher.update(&[1u8]);
                    hash_lp_str(hasher, reason);
                }
            }
        }

        hasher.update(&(self.records.len() as u64).to_be_bytes());
        for (map_key, rec) in &self.records {
            hash_lp_str(hasher, map_key);
            hasher.update(&(rec.canonical_signing_payload_len() as u64).to_be_bytes());
            rec.feed_canonical_signing_payload(hasher);
            hash_lp_str(hasher, &rec.signature_hex);
        }
    }

    /// Produces the deterministic, length-prefixed canonical byte payload covered by `bundle_signature_hex`.
    pub fn canonical_signing_payload(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.canonical_signing_payload_len());
        push_lp_str(&mut out, BUNDLE_SIGNING_DOMAIN);
        out.extend_from_slice(&self.schema_version.to_be_bytes());
        out.extend_from_slice(&self.registry_epoch.to_be_bytes());
        push_lp_str(&mut out, &self.bundle_signer_key_id);

        out.extend_from_slice(&(self.keys.len() as u64).to_be_bytes());
        for (map_key, key_rec) in &self.keys {
            push_lp_str(&mut out, map_key);
            push_lp_str(&mut out, &key_rec.key_id);
            push_lp_str(&mut out, &key_rec.key_fingerprint_sha256);
            push_lp_str(&mut out, &key_rec.owner_role);
            match key_rec.status {
                KeyStatus::Active => out.push(0u8),
                KeyStatus::RotatedOut { rotated_at_epoch } => {
                    out.push(1u8);
                    out.extend_from_slice(&rotated_at_epoch.to_be_bytes());
                }
                KeyStatus::Revoked { revoked_at_epoch } => {
                    out.push(2u8);
                    out.extend_from_slice(&revoked_at_epoch.to_be_bytes());
                }
            }
            out.extend_from_slice(&key_rec.created_at_epoch.to_be_bytes());
            match &key_rec.revocation_reason {
                None => out.push(0u8),
                Some(reason) => {
                    out.push(1u8);
                    push_lp_str(&mut out, reason);
                }
            }
        }

        out.extend_from_slice(&(self.records.len() as u64).to_be_bytes());
        for (map_key, rec) in &self.records {
            push_lp_str(&mut out, map_key);
            out.extend_from_slice(&(rec.canonical_signing_payload_len() as u64).to_be_bytes());
            rec.write_canonical_signing_payload(&mut out);
            push_lp_str(&mut out, &rec.signature_hex);
        }

        out
    }
}

/// Per-capability evaluation verdict against a required minimum [`EvidenceLevel`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CapabilityEvidenceVerdict {
    Verified {
        record_id: String,
        level: EvidenceLevel,
        registry_epoch: u64,
    },
    Missing,
    InsufficientLevel {
        found: EvidenceLevel,
        required: EvidenceLevel,
    },
    Rejected {
        reason: String,
    },
}

/// Fail-closed errors returned by [`TrustedE6Registry`].
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum RegistryError {
    #[error("invalid field `{field}`: {reason}")]
    InvalidField { field: String, reason: String },
    #[error("unsupported registry schema version {found} (expected {expected})")]
    UnsupportedSchema { found: u32, expected: u32 },
    #[error("rollback detected: incoming epoch {incoming} <= committed epoch {committed}")]
    RollbackDetected { incoming: u64, committed: u64 },
    #[error("registry epoch overflow at u64::MAX")]
    EpochOverflow,
    #[error("duplicate key id `{0}`")]
    DuplicateKey(String),
    #[error("unknown signing key `{0}`")]
    UnknownKey(String),
    #[error("signing key `{key_id}` is revoked (epoch {revoked_at_epoch})")]
    KeyRevoked {
        key_id: String,
        revoked_at_epoch: u64,
    },
    #[error("signing key `{key_id}` was rotated out at epoch {rotated_at_epoch} (record epoch {record_epoch})")]
    KeyRotatedOut {
        key_id: String,
        rotated_at_epoch: u64,
        record_epoch: u64,
    },
    #[error("missing secret verifier material for key `{0}`")]
    MissingKeySecret(String),
    #[error("invalid signature for record `{0}`")]
    InvalidSignature(String),
    #[error("duplicate record id `{0}`")]
    DuplicateRecord(String),
    #[error("serialization error: {0}")]
    Serialization(String),
}

fn hmac_sha256_stream(key: &[u8], feed: impl FnOnce(&mut Sha256Hasher)) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;
    let mut k_block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let mut hashed = sha256(key);
        k_block[..32].copy_from_slice(&hashed);
        zeroize_bytes(&mut hashed);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut i_pad = [0u8; BLOCK_SIZE];
    let mut o_pad = [0u8; BLOCK_SIZE];
    for ((ip, op), &b) in i_pad.iter_mut().zip(o_pad.iter_mut()).zip(k_block.iter()) {
        *ip = b ^ 0x36;
        *op = b ^ 0x5c;
    }

    let mut inner_hasher = Sha256Hasher::new();
    inner_hasher.update(&i_pad);
    feed(&mut inner_hasher);
    let mut inner = inner_hasher.finalize();

    let mut outer_hasher = Sha256Hasher::new();
    outer_hasher.update(&o_pad);
    outer_hasher.update(&inner);
    let mac = outer_hasher.finalize();

    zeroize_bytes(&mut k_block);
    zeroize_bytes(&mut i_pad);
    zeroize_bytes(&mut o_pad);
    zeroize_bytes(&mut inner);

    mac
}

/// Pure-Rust RFC 2104 HMAC-SHA256 using `ucc_sim_runtime::Sha256Hasher`.
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    hmac_sha256_stream(key, |h| h.update(message))
}

/// Constant-time byte slice equality to prevent timing leaks on MAC verification.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= black_box(x ^ y);
    }
    black_box(diff) == 0
}

fn zeroize_bytes(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        *b = black_box(0u8);
    }
    black_box(bytes);
}

fn is_lower_hex_len(s: &str, expected_len: usize) -> bool {
    s.len() == expected_len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn decode_lower_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

fn decode_lower_hex_32(s: &str) -> Option<[u8; 32]> {
    let bytes = s.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let (chunks, remainder) = bytes.as_chunks::<2>();
    if !remainder.is_empty() {
        return None;
    }
    let mut out = [0u8; 32];
    for (slot, &[hi_b, lo_b]) in out.iter_mut().zip(chunks) {
        let hi = decode_lower_hex_nibble(hi_b)?;
        let lo = decode_lower_hex_nibble(lo_b)?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

#[derive(Clone)]
struct SecretBytes(Vec<u8>);

impl SecretBytes {
    fn from_slice(bytes: &[u8]) -> Self {
        Self(bytes.to_vec())
    }

    fn as_slice(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for SecretBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<REDACTED>")
    }
}

impl Drop for SecretBytes {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

/// Stateful, anti-rollback trusted E0–E6 evidence registry.
#[derive(Clone)]
pub struct TrustedE6Registry {
    registry_epoch: u64,
    keys: BTreeMap<String, SigningKeyRecord>,
    key_secrets: BTreeMap<String, SecretBytes>,
    records: BTreeMap<String, SignedEvidenceRecord>,
}

impl fmt::Debug for TrustedE6Registry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TrustedE6Registry")
            .field("registry_epoch", &self.registry_epoch)
            .field("keys", &self.keys)
            .field(
                "key_secrets",
                &format_args!("<REDACTED ({} keys)>", self.key_secrets.len()),
            )
            .field("records", &self.records)
            .finish()
    }
}

impl Default for TrustedE6Registry {
    fn default() -> Self {
        Self::new()
    }
}

impl TrustedE6Registry {
    /// Creates an empty registry initialized at epoch `0`.
    pub fn new() -> Self {
        Self {
            registry_epoch: 0,
            keys: BTreeMap::new(),
            key_secrets: BTreeMap::new(),
            records: BTreeMap::new(),
        }
    }

    /// Current committed monotonic registry epoch.
    pub fn registry_epoch(&self) -> u64 {
        self.registry_epoch
    }

    /// Returns all registered key metadata records.
    pub fn keys(&self) -> &BTreeMap<String, SigningKeyRecord> {
        &self.keys
    }

    /// Returns all stored evidence records.
    pub fn records(&self) -> &BTreeMap<String, SignedEvidenceRecord> {
        &self.records
    }

    fn validate_key_id(key_id: &str) -> Result<(), RegistryError> {
        if key_id.trim().is_empty()
            || key_id != key_id.trim()
            || key_id.chars().any(|c| c.is_control())
        {
            return Err(RegistryError::InvalidField {
                field: "key_id".to_string(),
                reason: "must be non-empty, trimmed, and free of control characters".to_string(),
            });
        }
        Ok(())
    }

    fn validate_owner_role(owner_role: &str) -> Result<(), RegistryError> {
        if owner_role.trim().is_empty()
            || owner_role != owner_role.trim()
            || owner_role.chars().any(|c| c.is_control())
        {
            return Err(RegistryError::InvalidField {
                field: "owner_role".to_string(),
                reason: "must be non-empty, trimmed, and free of control characters".to_string(),
            });
        }
        Ok(())
    }

    /// Registers a new active signing key and advances `registry_epoch` by 1.
    pub fn register_key(
        &mut self,
        key_id: impl Into<String>,
        owner_role: impl Into<String>,
        secret: &[u8],
    ) -> Result<&SigningKeyRecord, RegistryError> {
        let key_id = key_id.into();
        let owner_role = owner_role.into();
        Self::validate_key_id(&key_id)?;
        Self::validate_owner_role(&owner_role)?;
        if secret.len() < 16 {
            return Err(RegistryError::InvalidField {
                field: "secret".to_string(),
                reason: "key material must be at least 16 bytes".to_string(),
            });
        }
        if self.keys.contains_key(&key_id) {
            return Err(RegistryError::DuplicateKey(key_id));
        }

        let next_epoch = self
            .registry_epoch
            .checked_add(1)
            .ok_or(RegistryError::EpochOverflow)?;
        self.registry_epoch = next_epoch;
        let rec = SigningKeyRecord {
            key_id: key_id.clone(),
            key_fingerprint_sha256: sha256_hex(secret),
            owner_role,
            status: KeyStatus::Active,
            created_at_epoch: next_epoch,
            revocation_reason: None,
        };
        self.key_secrets
            .insert(key_id.clone(), SecretBytes::from_slice(secret));
        self.keys.insert(key_id.clone(), rec);
        Ok(self.keys.get(&key_id).expect("inserted key must exist"))
    }

    /// Rotates `old_key_id` out and registers `new_key_id` as `Active`.
    /// Historical records signed by `old_key_id` at `<= old_epoch` remain verifiable;
    /// any new record signed by `old_key_id` after rotation is rejected.
    pub fn rotate_key(
        &mut self,
        old_key_id: &str,
        new_key_id: impl Into<String>,
        owner_role: impl Into<String>,
        new_secret: &[u8],
    ) -> Result<&SigningKeyRecord, RegistryError> {
        let old_key = self
            .keys
            .get(old_key_id)
            .ok_or_else(|| RegistryError::UnknownKey(old_key_id.to_string()))?;
        match old_key.status {
            KeyStatus::Active => {}
            KeyStatus::RotatedOut { rotated_at_epoch } => {
                return Err(RegistryError::KeyRotatedOut {
                    key_id: old_key_id.to_string(),
                    rotated_at_epoch,
                    record_epoch: self.registry_epoch,
                });
            }
            KeyStatus::Revoked { revoked_at_epoch } => {
                return Err(RegistryError::KeyRevoked {
                    key_id: old_key_id.to_string(),
                    revoked_at_epoch,
                });
            }
        }

        let new_id = new_key_id.into();
        let owner_role = owner_role.into();
        Self::validate_key_id(&new_id)?;
        Self::validate_owner_role(&owner_role)?;
        if new_secret.len() < 16 {
            return Err(RegistryError::InvalidField {
                field: "new_secret".to_string(),
                reason: "key material must be at least 16 bytes".to_string(),
            });
        }
        if self.keys.contains_key(&new_id) {
            return Err(RegistryError::DuplicateKey(new_id));
        }

        let rotated_at = self.registry_epoch;
        let next_epoch = self
            .registry_epoch
            .checked_add(1)
            .ok_or(RegistryError::EpochOverflow)?;

        if let Some(old_mut) = self.keys.get_mut(old_key_id) {
            old_mut.status = KeyStatus::RotatedOut {
                rotated_at_epoch: rotated_at,
            };
        }
        self.registry_epoch = next_epoch;
        let rec = SigningKeyRecord {
            key_id: new_id.clone(),
            key_fingerprint_sha256: sha256_hex(new_secret),
            owner_role,
            status: KeyStatus::Active,
            created_at_epoch: next_epoch,
            revocation_reason: None,
        };
        self.key_secrets
            .insert(new_id.clone(), SecretBytes::from_slice(new_secret));
        self.keys.insert(new_id.clone(), rec);
        Ok(self.keys.get(&new_id).expect("inserted key must exist"))
    }

    /// Permanently revokes `key_id`, zeroizes and removes its secret material, and advances `registry_epoch`.
    /// All records signed by `key_id` immediately fail verification.
    pub fn revoke_key(
        &mut self,
        key_id: &str,
        reason: impl Into<String>,
    ) -> Result<(), RegistryError> {
        let reason = reason.into();
        if reason.trim().is_empty() {
            return Err(RegistryError::InvalidField {
                field: "reason".to_string(),
                reason: "revocation reason must be non-empty".to_string(),
            });
        }
        let Some(rec) = self.keys.get(key_id) else {
            return Err(RegistryError::UnknownKey(key_id.to_string()));
        };
        if let KeyStatus::Revoked { revoked_at_epoch } = rec.status {
            return Err(RegistryError::KeyRevoked {
                key_id: key_id.to_string(),
                revoked_at_epoch,
            });
        }

        let next_epoch = self
            .registry_epoch
            .checked_add(1)
            .ok_or(RegistryError::EpochOverflow)?;
        if let Some(rec) = self.keys.get_mut(key_id) {
            rec.status = KeyStatus::Revoked {
                revoked_at_epoch: next_epoch,
            };
            rec.revocation_reason = Some(reason);
        }
        self.key_secrets.remove(key_id);
        self.registry_epoch = next_epoch;
        Ok(())
    }

    /// Provisions secret verifier material for an already-registered non-revoked key.
    pub fn provision_key_secret(
        &mut self,
        key_id: &str,
        secret: &[u8],
    ) -> Result<(), RegistryError> {
        let key_rec = self
            .keys
            .get(key_id)
            .ok_or_else(|| RegistryError::UnknownKey(key_id.to_string()))?;
        if let KeyStatus::Revoked { revoked_at_epoch } = key_rec.status {
            return Err(RegistryError::KeyRevoked {
                key_id: key_id.to_string(),
                revoked_at_epoch,
            });
        }
        if secret.len() < 16 {
            return Err(RegistryError::InvalidField {
                field: "secret".to_string(),
                reason: "key material must be at least 16 bytes".to_string(),
            });
        }
        let secret_fingerprint = sha256_hex(secret);
        if !ct_eq(
            secret_fingerprint.as_bytes(),
            key_rec.key_fingerprint_sha256.as_bytes(),
        ) {
            return Err(RegistryError::InvalidField {
                field: "key_fingerprint_sha256".to_string(),
                reason: format!(
                    "secret material fingerprint mismatch for key `{}`",
                    key_rec.key_id
                ),
            });
        }
        self.key_secrets
            .insert(key_id.to_string(), SecretBytes::from_slice(secret));
        Ok(())
    }

    /// Signs and inserts an evidence record using an `Active` key.
    #[allow(clippy::too_many_arguments)]
    pub fn sign_and_insert(
        &mut self,
        record_id: impl Into<String>,
        capability_id: impl Into<String>,
        evidence_level: EvidenceLevel,
        applicability: HardwareApplicability,
        artifact_sha256: impl Into<String>,
        git_commit_sha: impl Into<String>,
        signer_key_id: impl Into<String>,
        summary: impl Into<String>,
    ) -> Result<SignedEvidenceRecord, RegistryError> {
        let record_id = record_id.into();
        let capability_id = capability_id.into();
        let artifact_sha256 = artifact_sha256.into();
        let git_commit_sha = git_commit_sha.into();
        let signer_key_id = signer_key_id.into();
        let summary = summary.into();

        if self.records.contains_key(&record_id) {
            return Err(RegistryError::DuplicateRecord(record_id));
        }

        let key_rec = self
            .keys
            .get(&signer_key_id)
            .ok_or_else(|| RegistryError::UnknownKey(signer_key_id.clone()))?;
        let next_epoch = self
            .registry_epoch
            .checked_add(1)
            .ok_or(RegistryError::EpochOverflow)?;
        match key_rec.status {
            KeyStatus::Active => {}
            KeyStatus::RotatedOut { rotated_at_epoch } => {
                return Err(RegistryError::KeyRotatedOut {
                    key_id: signer_key_id,
                    rotated_at_epoch,
                    record_epoch: next_epoch,
                });
            }
            KeyStatus::Revoked { revoked_at_epoch } => {
                return Err(RegistryError::KeyRevoked {
                    key_id: signer_key_id,
                    revoked_at_epoch,
                });
            }
        }

        let secret = self
            .key_secrets
            .get(&signer_key_id)
            .ok_or_else(|| RegistryError::MissingKeySecret(signer_key_id.clone()))?;

        let mut record = SignedEvidenceRecord {
            record_id: record_id.clone(),
            capability_id,
            evidence_level,
            applicability,
            artifact_sha256,
            git_commit_sha,
            signer_key_id,
            registry_epoch: next_epoch,
            signature_hex: String::new(),
            summary,
        };
        Self::validate_record_fields(&record)?;
        if next_epoch < key_rec.created_at_epoch {
            return Err(RegistryError::InvalidField {
                field: "registry_epoch".to_string(),
                reason: format!(
                    "record `{}` epoch {} precedes signer key `{}` creation epoch {}",
                    record.record_id, next_epoch, key_rec.key_id, key_rec.created_at_epoch
                ),
            });
        }
        Self::verify_secret_fingerprint(key_rec, secret)?;
        let mac = hmac_sha256_stream(secret.as_slice(), |h| {
            record.feed_canonical_signing_payload(h);
        });
        record.signature_hex = digest_to_hex(&mac);

        self.registry_epoch = next_epoch;
        self.records.insert(record_id, record.clone());
        Ok(record)
    }

    fn validate_record_fields(record: &SignedEvidenceRecord) -> Result<(), RegistryError> {
        if record.record_id.trim().is_empty()
            || record.record_id != record.record_id.trim()
            || record.record_id.chars().any(|c| c.is_control())
        {
            return Err(RegistryError::InvalidField {
                field: "record_id".to_string(),
                reason: "must be non-empty, trimmed, and free of control characters".to_string(),
            });
        }
        if record.capability_id.trim().is_empty()
            || record.capability_id != record.capability_id.trim()
            || record.capability_id.chars().any(|c| c.is_control())
        {
            return Err(RegistryError::InvalidField {
                field: "capability_id".to_string(),
                reason: "must be non-empty, trimmed, and free of control characters".to_string(),
            });
        }
        record.applicability.validate()?;
        if !is_lower_hex_len(&record.artifact_sha256, 64) {
            return Err(RegistryError::InvalidField {
                field: "artifact_sha256".to_string(),
                reason: "must be 64 lowercase hex characters".to_string(),
            });
        }
        if !is_lower_hex_len(&record.git_commit_sha, 40) {
            return Err(RegistryError::InvalidField {
                field: "git_commit_sha".to_string(),
                reason: "must be 40 lowercase hex characters".to_string(),
            });
        }
        if record.summary.trim().is_empty() {
            return Err(RegistryError::InvalidField {
                field: "summary".to_string(),
                reason: "must be non-empty".to_string(),
            });
        }
        Ok(())
    }

    fn verify_secret_fingerprint(
        key_rec: &SigningKeyRecord,
        secret: &SecretBytes,
    ) -> Result<(), RegistryError> {
        let secret_fingerprint = sha256_hex(secret.as_slice());
        if !ct_eq(
            secret_fingerprint.as_bytes(),
            key_rec.key_fingerprint_sha256.as_bytes(),
        ) {
            return Err(RegistryError::InvalidField {
                field: "key_fingerprint_sha256".to_string(),
                reason: format!(
                    "secret material fingerprint mismatch for key `{}`",
                    key_rec.key_id
                ),
            });
        }
        Ok(())
    }

    fn verify_record_core(
        keys: &BTreeMap<String, SigningKeyRecord>,
        key_secrets: &BTreeMap<String, SecretBytes>,
        record: &SignedEvidenceRecord,
        max_epoch: u64,
        check_fingerprint: impl FnOnce(&SigningKeyRecord, &SecretBytes) -> Result<(), RegistryError>,
    ) -> Result<(), RegistryError> {
        Self::validate_record_fields(record)?;
        let provided_mac = decode_lower_hex_32(&record.signature_hex)
            .ok_or_else(|| RegistryError::InvalidSignature(record.record_id.clone()))?;
        let key_rec = keys
            .get(&record.signer_key_id)
            .ok_or_else(|| RegistryError::UnknownKey(record.signer_key_id.clone()))?;
        if record.registry_epoch < key_rec.created_at_epoch {
            return Err(RegistryError::InvalidField {
                field: "registry_epoch".to_string(),
                reason: format!(
                    "record `{}` epoch {} precedes signer key `{}` creation epoch {}",
                    record.record_id,
                    record.registry_epoch,
                    key_rec.key_id,
                    key_rec.created_at_epoch
                ),
            });
        }
        if record.registry_epoch > max_epoch {
            return Err(RegistryError::InvalidField {
                field: "registry_epoch".to_string(),
                reason: format!(
                    "record `{}` epoch {} exceeds registry epoch {}",
                    record.record_id, record.registry_epoch, max_epoch
                ),
            });
        }
        match key_rec.status {
            KeyStatus::Active => {}
            KeyStatus::RotatedOut { rotated_at_epoch } => {
                if record.registry_epoch > rotated_at_epoch {
                    return Err(RegistryError::KeyRotatedOut {
                        key_id: record.signer_key_id.clone(),
                        rotated_at_epoch,
                        record_epoch: record.registry_epoch,
                    });
                }
            }
            KeyStatus::Revoked { revoked_at_epoch } => {
                return Err(RegistryError::KeyRevoked {
                    key_id: record.signer_key_id.clone(),
                    revoked_at_epoch,
                });
            }
        }
        let secret = key_secrets
            .get(&record.signer_key_id)
            .ok_or_else(|| RegistryError::MissingKeySecret(record.signer_key_id.clone()))?;
        check_fingerprint(key_rec, secret)?;
        let expected_mac = hmac_sha256_stream(secret.as_slice(), |h| {
            record.feed_canonical_signing_payload(h);
        });
        if !ct_eq(&provided_mac, &expected_mac) {
            return Err(RegistryError::InvalidSignature(record.record_id.clone()));
        }
        Ok(())
    }

    fn verify_record_with_state(
        keys: &BTreeMap<String, SigningKeyRecord>,
        key_secrets: &BTreeMap<String, SecretBytes>,
        record: &SignedEvidenceRecord,
        max_epoch: u64,
        verify_fingerprint: bool,
    ) -> Result<(), RegistryError> {
        Self::verify_record_core(keys, key_secrets, record, max_epoch, |key_rec, secret| {
            if verify_fingerprint {
                Self::verify_secret_fingerprint(key_rec, secret)
            } else {
                Ok(())
            }
        })
    }

    /// Cryptographically and structurally verifies a single [`SignedEvidenceRecord`].
    pub fn verify_record(&self, record: &SignedEvidenceRecord) -> Result<(), RegistryError> {
        Self::verify_record_with_state(
            &self.keys,
            &self.key_secrets,
            record,
            self.registry_epoch,
            true,
        )
    }

    /// Exports the registry as an HMAC-authenticated canonical [`RegistryBundle`] signed by an `Active` key.
    pub fn export_bundle(&self, signer_key_id: &str) -> Result<RegistryBundle, RegistryError> {
        let key_rec = self
            .keys
            .get(signer_key_id)
            .ok_or_else(|| RegistryError::UnknownKey(signer_key_id.to_string()))?;
        match key_rec.status {
            KeyStatus::Active => {}
            KeyStatus::RotatedOut { rotated_at_epoch } => {
                return Err(RegistryError::KeyRotatedOut {
                    key_id: signer_key_id.to_string(),
                    rotated_at_epoch,
                    record_epoch: self.registry_epoch,
                });
            }
            KeyStatus::Revoked { revoked_at_epoch } => {
                return Err(RegistryError::KeyRevoked {
                    key_id: signer_key_id.to_string(),
                    revoked_at_epoch,
                });
            }
        }
        let secret = self
            .key_secrets
            .get(signer_key_id)
            .ok_or_else(|| RegistryError::MissingKeySecret(signer_key_id.to_string()))?;
        let secret_fingerprint = sha256_hex(secret.as_slice());
        if !ct_eq(
            secret_fingerprint.as_bytes(),
            key_rec.key_fingerprint_sha256.as_bytes(),
        ) {
            return Err(RegistryError::InvalidField {
                field: "key_fingerprint_sha256".to_string(),
                reason: format!(
                    "secret material fingerprint mismatch for key `{}`",
                    key_rec.key_id
                ),
            });
        }

        let records = self
            .records
            .iter()
            .filter(|(_, rec)| {
                !matches!(
                    self.keys.get(&rec.signer_key_id).map(|k| k.status),
                    Some(KeyStatus::Revoked { .. })
                )
            })
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        let mut bundle = RegistryBundle {
            schema_version: E6_REGISTRY_SCHEMA_VERSION,
            registry_epoch: self.registry_epoch,
            keys: self.keys.clone(),
            records,
            bundle_signer_key_id: signer_key_id.to_string(),
            bundle_signature_hex: String::new(),
        };
        let mac = hmac_sha256_stream(secret.as_slice(), |h| {
            bundle.feed_canonical_signing_payload(h);
        });
        bundle.bundle_signature_hex = digest_to_hex(&mac);
        Ok(bundle)
    }

    /// Exports the authenticated registry bundle as canonical JSON.
    pub fn export_bundle_json(&self, signer_key_id: &str) -> Result<String, RegistryError> {
        let bundle = self.export_bundle(signer_key_id)?;
        serde_json::to_string_pretty(&bundle)
            .map_err(|e| RegistryError::Serialization(e.to_string()))
    }

    fn validate_bundle_key_record(
        map_key: &str,
        key_rec: &SigningKeyRecord,
        bundle_epoch: u64,
    ) -> Result<(), RegistryError> {
        if map_key != key_rec.key_id {
            return Err(RegistryError::InvalidField {
                field: "keys".to_string(),
                reason: format!(
                    "map key `{map_key}` does not match key_id `{}`",
                    key_rec.key_id
                ),
            });
        }
        Self::validate_key_id(&key_rec.key_id)?;
        Self::validate_owner_role(&key_rec.owner_role)?;
        if !is_lower_hex_len(&key_rec.key_fingerprint_sha256, 64) {
            return Err(RegistryError::InvalidField {
                field: "key_fingerprint_sha256".to_string(),
                reason: format!(
                    "key `{}` fingerprint must be 64 lowercase hex characters",
                    key_rec.key_id
                ),
            });
        }
        if key_rec.created_at_epoch > bundle_epoch {
            return Err(RegistryError::InvalidField {
                field: "created_at_epoch".to_string(),
                reason: format!(
                    "key `{}` creation epoch {} exceeds bundle epoch {}",
                    key_rec.key_id, key_rec.created_at_epoch, bundle_epoch
                ),
            });
        }
        match key_rec.status {
            KeyStatus::Active => {
                if key_rec.revocation_reason.is_some() {
                    return Err(RegistryError::InvalidField {
                        field: "revocation_reason".to_string(),
                        reason: format!(
                            "active key `{}` must not carry revocation_reason",
                            key_rec.key_id
                        ),
                    });
                }
            }
            KeyStatus::RotatedOut { rotated_at_epoch } => {
                if rotated_at_epoch < key_rec.created_at_epoch || rotated_at_epoch > bundle_epoch {
                    return Err(RegistryError::InvalidField {
                        field: "rotated_at_epoch".to_string(),
                        reason: format!(
                            "key `{}` rotated_at_epoch {} outside [{}, {}]",
                            key_rec.key_id,
                            rotated_at_epoch,
                            key_rec.created_at_epoch,
                            bundle_epoch
                        ),
                    });
                }
                if key_rec.revocation_reason.is_some() {
                    return Err(RegistryError::InvalidField {
                        field: "revocation_reason".to_string(),
                        reason: format!(
                            "rotated-out key `{}` must not carry revocation_reason",
                            key_rec.key_id
                        ),
                    });
                }
            }
            KeyStatus::Revoked { revoked_at_epoch } => {
                if revoked_at_epoch < key_rec.created_at_epoch || revoked_at_epoch > bundle_epoch {
                    return Err(RegistryError::InvalidField {
                        field: "revoked_at_epoch".to_string(),
                        reason: format!(
                            "key `{}` revoked_at_epoch {} outside [{}, {}]",
                            key_rec.key_id,
                            revoked_at_epoch,
                            key_rec.created_at_epoch,
                            bundle_epoch
                        ),
                    });
                }
                if key_rec
                    .revocation_reason
                    .as_deref()
                    .is_none_or(|r| r.trim().is_empty())
                {
                    return Err(RegistryError::InvalidField {
                        field: "revocation_reason".to_string(),
                        reason: format!(
                            "revoked key `{}` must have non-empty revocation_reason",
                            key_rec.key_id
                        ),
                    });
                }
            }
        }
        Ok(())
    }

    fn verify_bundle_signature(&self, bundle: &RegistryBundle) -> Result<(), RegistryError> {
        let provided_mac = decode_lower_hex_32(&bundle.bundle_signature_hex).ok_or_else(|| {
            RegistryError::InvalidSignature(format!("bundle:{}", bundle.bundle_signer_key_id))
        })?;
        let signer_key = self
            .keys
            .get(&bundle.bundle_signer_key_id)
            .ok_or_else(|| RegistryError::UnknownKey(bundle.bundle_signer_key_id.clone()))?;
        match signer_key.status {
            KeyStatus::Active => {}
            KeyStatus::RotatedOut { rotated_at_epoch } => {
                return Err(RegistryError::KeyRotatedOut {
                    key_id: bundle.bundle_signer_key_id.clone(),
                    rotated_at_epoch,
                    record_epoch: bundle.registry_epoch,
                });
            }
            KeyStatus::Revoked { revoked_at_epoch } => {
                return Err(RegistryError::KeyRevoked {
                    key_id: bundle.bundle_signer_key_id.clone(),
                    revoked_at_epoch,
                });
            }
        }
        let secret = self
            .key_secrets
            .get(&bundle.bundle_signer_key_id)
            .ok_or_else(|| RegistryError::MissingKeySecret(bundle.bundle_signer_key_id.clone()))?;
        let secret_fingerprint = sha256_hex(secret.as_slice());
        if !ct_eq(
            secret_fingerprint.as_bytes(),
            signer_key.key_fingerprint_sha256.as_bytes(),
        ) {
            return Err(RegistryError::InvalidField {
                field: "key_fingerprint_sha256".to_string(),
                reason: format!(
                    "secret material fingerprint mismatch for key `{}`",
                    signer_key.key_id
                ),
            });
        }
        let expected_mac = hmac_sha256_stream(secret.as_slice(), |h| {
            bundle.feed_canonical_signing_payload(h);
        });
        if !ct_eq(&provided_mac, &expected_mac) {
            return Err(RegistryError::InvalidSignature(format!(
                "bundle:{}",
                bundle.bundle_signer_key_id
            )));
        }
        Ok(())
    }

    /// Verifies and applies an incoming [`RegistryBundle`] with strict authentication,
    /// anti-rollback protection, and monotonic key-lifecycle enforcement.
    /// Rejects any bundle whose `registry_epoch <= self.registry_epoch`, fails bundle-level
    /// HMAC authentication against an active trusted key in `self`, violates monotonic key
    /// transitions, or contains any invalid or revoked-key record.
    pub fn apply_verified_bundle(&mut self, bundle: &RegistryBundle) -> Result<(), RegistryError> {
        self.apply_verified_bundle_with_secrets(bundle, &[])
    }

    /// Verifies and applies an incoming [`RegistryBundle`] while atomically provisioning
    /// verifier secret material for non-revoked keys present in `bundle.keys`.
    ///
    /// This enables offline bundles that introduce a new key and records signed by that key
    /// in a single atomic transition without exposing unverified partial state.
    pub fn apply_verified_bundle_with_secrets(
        &mut self,
        bundle: &RegistryBundle,
        new_secrets: &[(&str, &[u8])],
    ) -> Result<(), RegistryError> {
        if bundle.schema_version != E6_REGISTRY_SCHEMA_VERSION {
            return Err(RegistryError::UnsupportedSchema {
                found: bundle.schema_version,
                expected: E6_REGISTRY_SCHEMA_VERSION,
            });
        }
        if bundle.registry_epoch <= self.registry_epoch {
            return Err(RegistryError::RollbackDetected {
                incoming: bundle.registry_epoch,
                committed: self.registry_epoch,
            });
        }

        // Authenticate bundle against an active trusted key in `self` before trusting any contents.
        self.verify_bundle_signature(bundle)?;

        // Validate every key entry in the incoming bundle.
        for (map_key, key_rec) in &bundle.keys {
            Self::validate_bundle_key_record(map_key, key_rec, bundle.registry_epoch)?;
        }

        // Enforce monotonic key-lifecycle transitions for all existing trusted keys.
        for (existing_id, existing_key) in &self.keys {
            let Some(incoming_key) = bundle.keys.get(existing_id) else {
                return Err(RegistryError::InvalidField {
                    field: "keys".to_string(),
                    reason: format!("bundle deletes existing key `{existing_id}`"),
                });
            };
            if !ct_eq(
                existing_key.key_fingerprint_sha256.as_bytes(),
                incoming_key.key_fingerprint_sha256.as_bytes(),
            ) {
                return Err(RegistryError::InvalidField {
                    field: "key_fingerprint_sha256".to_string(),
                    reason: format!("bundle alters fingerprint of existing key `{existing_id}`"),
                });
            }
            if incoming_key.owner_role != existing_key.owner_role {
                return Err(RegistryError::InvalidField {
                    field: "owner_role".to_string(),
                    reason: format!("bundle alters owner_role of existing key `{existing_id}`"),
                });
            }
            if incoming_key.created_at_epoch != existing_key.created_at_epoch {
                return Err(RegistryError::InvalidField {
                    field: "created_at_epoch".to_string(),
                    reason: format!("bundle alters creation epoch of existing key `{existing_id}`"),
                });
            }
            match (existing_key.status, incoming_key.status) {
                (KeyStatus::Active, KeyStatus::Active) => {}
                (KeyStatus::Active, KeyStatus::RotatedOut { rotated_at_epoch }) => {
                    if rotated_at_epoch < self.registry_epoch {
                        return Err(RegistryError::InvalidField {
                            field: "rotated_at_epoch".to_string(),
                            reason: format!(
                                "bundle backdates rotated_at_epoch for key `{existing_id}` to {rotated_at_epoch} (< committed epoch {})",
                                self.registry_epoch
                            ),
                        });
                    }
                }
                (KeyStatus::Active, KeyStatus::Revoked { revoked_at_epoch }) => {
                    if revoked_at_epoch <= self.registry_epoch {
                        return Err(RegistryError::InvalidField {
                            field: "revoked_at_epoch".to_string(),
                            reason: format!(
                                "bundle backdates revoked_at_epoch for key `{existing_id}` to {revoked_at_epoch} (<= committed epoch {})",
                                self.registry_epoch
                            ),
                        });
                    }
                }
                (
                    KeyStatus::RotatedOut { rotated_at_epoch },
                    KeyStatus::Revoked { revoked_at_epoch },
                ) => {
                    if revoked_at_epoch <= rotated_at_epoch
                        || revoked_at_epoch <= self.registry_epoch
                    {
                        return Err(RegistryError::InvalidField {
                            field: "revoked_at_epoch".to_string(),
                            reason: format!(
                                "bundle backdates revoked_at_epoch for rotated-out key `{existing_id}` to {revoked_at_epoch} (must exceed rotated_at_epoch {rotated_at_epoch} and committed epoch {})",
                                self.registry_epoch
                            ),
                        });
                    }
                }
                (
                    KeyStatus::RotatedOut {
                        rotated_at_epoch: old_rot,
                    },
                    KeyStatus::RotatedOut {
                        rotated_at_epoch: new_rot,
                    },
                ) => {
                    if new_rot != old_rot {
                        return Err(RegistryError::InvalidField {
                            field: "rotated_at_epoch".to_string(),
                            reason: format!(
                                "bundle alters rotated_at_epoch for key `{existing_id}` from {old_rot} to {new_rot}"
                            ),
                        });
                    }
                }
                (KeyStatus::RotatedOut { .. }, KeyStatus::Active) => {
                    return Err(RegistryError::InvalidField {
                        field: "status".to_string(),
                        reason: format!(
                            "bundle illegally transitions rotated-out key `{existing_id}` back to Active"
                        ),
                    });
                }
                (KeyStatus::Revoked { .. }, KeyStatus::Active | KeyStatus::RotatedOut { .. }) => {
                    return Err(RegistryError::InvalidField {
                        field: "status".to_string(),
                        reason: format!("bundle illegally un-revokes key `{existing_id}`"),
                    });
                }
                (
                    KeyStatus::Revoked {
                        revoked_at_epoch: old_rev,
                    },
                    KeyStatus::Revoked {
                        revoked_at_epoch: new_rev,
                    },
                ) => {
                    if new_rev != old_rev {
                        return Err(RegistryError::InvalidField {
                            field: "revoked_at_epoch".to_string(),
                            reason: format!(
                                "bundle alters revoked_at_epoch for key `{existing_id}` from {old_rev} to {new_rev}"
                            ),
                        });
                    }
                    if incoming_key.revocation_reason != existing_key.revocation_reason {
                        return Err(RegistryError::InvalidField {
                            field: "revocation_reason".to_string(),
                            reason: format!(
                                "bundle alters revocation_reason for key `{existing_id}`"
                            ),
                        });
                    }
                }
            }
        }

        if !matches!(
            bundle
                .keys
                .get(&bundle.bundle_signer_key_id)
                .map(|k| k.status),
            Some(KeyStatus::Active)
        ) {
            return Err(RegistryError::InvalidField {
                field: "bundle_signer_key_id".to_string(),
                reason: format!(
                    "bundle signer key `{}` must remain Active in incoming bundle",
                    bundle.bundle_signer_key_id
                ),
            });
        }

        // Build candidate state so validation is atomic (fail-closed on any invalid record).
        let mut candidate_secrets = self.key_secrets.clone();
        for (key_id, key_rec) in &bundle.keys {
            if matches!(key_rec.status, KeyStatus::Revoked { .. }) {
                candidate_secrets.remove(key_id);
            } else if let Some(secret) = candidate_secrets.get(key_id) {
                let secret_fingerprint = sha256_hex(secret.as_slice());
                if !ct_eq(
                    secret_fingerprint.as_bytes(),
                    key_rec.key_fingerprint_sha256.as_bytes(),
                ) {
                    return Err(RegistryError::InvalidField {
                        field: "key_fingerprint_sha256".to_string(),
                        reason: format!(
                            "secret material fingerprint mismatch for key `{}`",
                            key_rec.key_id
                        ),
                    });
                }
            }
        }

        for &(key_id, secret) in new_secrets {
            let key_rec = bundle
                .keys
                .get(key_id)
                .ok_or_else(|| RegistryError::UnknownKey(key_id.to_string()))?;
            if let KeyStatus::Revoked { revoked_at_epoch } = key_rec.status {
                return Err(RegistryError::KeyRevoked {
                    key_id: key_id.to_string(),
                    revoked_at_epoch,
                });
            }
            if secret.len() < 16 {
                return Err(RegistryError::InvalidField {
                    field: "secret".to_string(),
                    reason: "key material must be at least 16 bytes".to_string(),
                });
            }
            let secret_fingerprint = sha256_hex(secret);
            if !ct_eq(
                secret_fingerprint.as_bytes(),
                key_rec.key_fingerprint_sha256.as_bytes(),
            ) {
                return Err(RegistryError::InvalidField {
                    field: "key_fingerprint_sha256".to_string(),
                    reason: format!(
                        "secret material fingerprint mismatch for key `{}`",
                        key_rec.key_id
                    ),
                });
            }
            candidate_secrets.insert(key_id.to_string(), SecretBytes(secret.to_vec()));
        }

        for (map_key, record) in &bundle.records {
            if map_key != &record.record_id {
                return Err(RegistryError::InvalidField {
                    field: "records".to_string(),
                    reason: format!(
                        "map key `{map_key}` does not match record_id `{}`",
                        record.record_id
                    ),
                });
            }
            Self::verify_record_with_state(
                &bundle.keys,
                &candidate_secrets,
                record,
                bundle.registry_epoch,
                false,
            )?;
        }

        self.registry_epoch = bundle.registry_epoch;
        self.keys = bundle.keys.clone();
        self.key_secrets = candidate_secrets;
        self.records = bundle.records.clone();
        Ok(())
    }

    /// Evaluates capability coverage for an exact [`HardwareApplicability`] tuple and minimum [`EvidenceLevel`].
    pub fn capability_coverage_report(
        &self,
        target: &HardwareApplicability,
        required_capabilities: &[&str],
        min_level: EvidenceLevel,
    ) -> BTreeMap<String, CapabilityEvidenceVerdict> {
        #[derive(Default)]
        struct CapAcc<'a> {
            best_verified: Option<(&'a SignedEvidenceRecord, EvidenceLevel)>,
            best_insufficient: Option<EvidenceLevel>,
            last_rejection: Option<String>,
        }

        let mut accs: BTreeMap<&str, CapAcc<'_>> = BTreeMap::new();
        for &cap in required_capabilities {
            accs.entry(cap).or_default();
        }

        let mut report = BTreeMap::new();
        if accs.is_empty() {
            return report;
        }

        let mut fingerprint_cache: BTreeMap<&str, bool> = BTreeMap::new();

        for rec in self.records.values() {
            if &rec.applicability != target {
                continue;
            }
            let Some(acc) = accs.get_mut(rec.capability_id.as_str()) else {
                continue;
            };
            let verify_res = Self::verify_record_core(
                &self.keys,
                &self.key_secrets,
                rec,
                self.registry_epoch,
                |key_rec, secret| {
                    let ok = *fingerprint_cache
                        .entry(rec.signer_key_id.as_str())
                        .or_insert_with(|| {
                            let secret_fingerprint = sha256_hex(secret.as_slice());
                            ct_eq(
                                secret_fingerprint.as_bytes(),
                                key_rec.key_fingerprint_sha256.as_bytes(),
                            )
                        });
                    if !ok {
                        return Err(RegistryError::InvalidField {
                            field: "key_fingerprint_sha256".to_string(),
                            reason: format!(
                                "secret material fingerprint mismatch for key `{}`",
                                key_rec.key_id
                            ),
                        });
                    }
                    Ok(())
                },
            );
            match verify_res {
                Ok(()) => {
                    if rec.evidence_level >= min_level {
                        let replace = acc.best_verified.is_none_or(|(prev, lvl)| {
                            rec.evidence_level > lvl
                                || (rec.evidence_level == lvl
                                    && rec.registry_epoch > prev.registry_epoch)
                        });
                        if replace {
                            acc.best_verified = Some((rec, rec.evidence_level));
                        }
                    } else {
                        acc.best_insufficient = Some(
                            acc.best_insufficient
                                .map_or(rec.evidence_level, |p| p.max(rec.evidence_level)),
                        );
                    }
                }
                Err(err) => {
                    acc.last_rejection = Some(err.to_string());
                }
            }
        }

        for (cap, acc) in accs {
            let verdict = if let Some((rec, level)) = acc.best_verified {
                CapabilityEvidenceVerdict::Verified {
                    record_id: rec.record_id.clone(),
                    level,
                    registry_epoch: rec.registry_epoch,
                }
            } else if let Some(found) = acc.best_insufficient {
                CapabilityEvidenceVerdict::InsufficientLevel {
                    found,
                    required: min_level,
                }
            } else if let Some(reason) = acc.last_rejection {
                CapabilityEvidenceVerdict::Rejected { reason }
            } else {
                CapabilityEvidenceVerdict::Missing
            };
            report.insert(cap.to_string(), verdict);
        }
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_app() -> HardwareApplicability {
        HardwareApplicability {
            board_id: "uniwill-n133mro62".to_string(),
            ec_model: "IT5571".to_string(),
            firmware_revision: "1.07.09".to_string(),
            os_platform: "linux-x86_64".to_string(),
        }
    }

    fn sha_hex(ch: char, len: usize) -> String {
        std::iter::repeat_n(ch, len).collect()
    }

    #[test]
    fn rfc4231_hmac_sha256_test_cases_1_through_7() {
        // Test Case 1
        let k1 = [0x0bu8; 20];
        let d1 = b"Hi There";
        assert_eq!(
            digest_to_hex(&hmac_sha256(&k1, d1)),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );

        // Test Case 2
        let k2 = b"Jefe";
        let d2 = b"what do ya want for nothing?";
        assert_eq!(
            digest_to_hex(&hmac_sha256(k2, d2)),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );

        // Test Case 3
        let k3 = [0xaau8; 20];
        let d3 = [0xddu8; 50];
        assert_eq!(
            digest_to_hex(&hmac_sha256(&k3, &d3)),
            "773ea91e36800e46854db8ebd09181a72959098b3ef8c122d9635514ced565fe"
        );

        // Test Case 4
        let k4: Vec<u8> = (0x01u8..=0x19u8).collect();
        let d4 = [0xcdu8; 50];
        assert_eq!(
            digest_to_hex(&hmac_sha256(&k4, &d4)),
            "82558a389a443c0ea4cc819899f2083a85f0faa3e578f8077a2e3ff46729665b"
        );

        // Test Case 5 (RFC 4231 specifies 128-bit truncation prefix)
        let k5 = [0x0cu8; 20];
        let d5 = b"Test With Truncation";
        assert!(
            digest_to_hex(&hmac_sha256(&k5, d5)).starts_with("a3b6167473100ee06e0c796c2955552b")
        );

        // Test Case 6 (key length 131 > 64-byte SHA-256 block size)
        let k6 = [0xaau8; 131];
        let d6 = b"Test Using Larger Than Block-Size Key - Hash Key First";
        assert_eq!(
            digest_to_hex(&hmac_sha256(&k6, d6)),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );

        // Test Case 7 (key length 131 > 64 bytes and data length 152 > 64 bytes)
        let k7 = [0xaau8; 131];
        let d7 = b"This is a test using a larger than block-size key and a larger than block-size data. The key needs to be hashed before being used by the HMAC algorithm.";
        assert_eq!(
            digest_to_hex(&hmac_sha256(&k7, d7)),
            "9b09ffa71b942fcb27635fbcd5b0e944bfdc63644f0713938a7f51535c3a35e2"
        );
    }

    #[test]
    fn sign_verify_rotate_revoke_and_anti_rollback() {
        let mut reg = TrustedE6Registry::new();
        reg.register_key("hil-key-1", "hil-owner", b"super-secret-hil-key-0001")
            .unwrap();
        let rec1 = reg
            .sign_and_insert(
                "ev-fan-001",
                "fan.manual.deadman",
                EvidenceLevel::E6,
                sample_app(),
                sha_hex('a', 64),
                sha_hex('1', 40),
                "hil-key-1",
                "72h HIL deadman auto-restore verified",
            )
            .unwrap();
        assert!(reg.verify_record(&rec1).is_ok());

        // Tampered payload must fail signature verification.
        let mut tampered = rec1.clone();
        tampered.summary = "tampered summary".to_string();
        assert_eq!(
            reg.verify_record(&tampered),
            Err(RegistryError::InvalidSignature("ev-fan-001".to_string()))
        );

        // Key rotation preserves historical record validity but blocks future signing with old key.
        reg.rotate_key(
            "hil-key-1",
            "hil-key-2",
            "hil-owner",
            b"super-secret-hil-key-0002",
        )
        .unwrap();
        assert!(reg.verify_record(&rec1).is_ok());
        assert!(matches!(
            reg.sign_and_insert(
                "ev-fan-002",
                "fan.manual.deadman",
                EvidenceLevel::E6,
                sample_app(),
                sha_hex('b', 64),
                sha_hex('2', 40),
                "hil-key-1",
                "must be rejected after rotation",
            ),
            Err(RegistryError::KeyRotatedOut { .. })
        ));

        // Capture authenticated bundle before revocation, then revoke hil-key-1.
        let older_bundle = reg.export_bundle("hil-key-2").unwrap();
        reg.revoke_key("hil-key-1", "compromised lab key").unwrap();
        assert!(!reg.key_secrets.contains_key("hil-key-1"));
        assert!(matches!(
            reg.verify_record(&rec1),
            Err(RegistryError::KeyRevoked { .. })
        ));

        // Re-revoking an already-revoked key must fail with KeyRevoked without advancing epoch.
        let epoch_after_revoke = reg.registry_epoch();
        assert!(matches!(
            reg.revoke_key("hil-key-1", "duplicate revocation"),
            Err(RegistryError::KeyRevoked { .. })
        ));
        assert_eq!(reg.registry_epoch(), epoch_after_revoke);

        // Anti-rollback must reject replaying the pre-revocation bundle.
        assert!(matches!(
            reg.apply_verified_bundle(&older_bundle),
            Err(RegistryError::RollbackDetected { .. })
        ));
    }

    #[test]
    fn delimiter_and_control_char_injection_rejected() {
        let mut pipe_app = sample_app();
        pipe_app.board_id = "board|injected".to_string();
        assert!(matches!(
            pipe_app.validate(),
            Err(RegistryError::InvalidField { field, .. }) if field == "board_id"
        ));

        let mut newline_app = sample_app();
        newline_app.ec_model = "IT5571\nFAKE".to_string();
        assert!(matches!(
            newline_app.validate(),
            Err(RegistryError::InvalidField { field, .. }) if field == "ec_model"
        ));

        let mut untrimmed_app = sample_app();
        untrimmed_app.os_platform = " linux-x86_64".to_string();
        assert!(matches!(
            untrimmed_app.validate(),
            Err(RegistryError::InvalidField { field, .. }) if field == "os_platform"
        ));

        let mut reg = TrustedE6Registry::new();
        reg.register_key("k1", "qa", b"0123456789abcdef0123456789abcdef")
            .unwrap();
        assert!(matches!(
            reg.sign_and_insert(
                "ev-1\ninjected",
                "fan.deadman",
                EvidenceLevel::E5,
                sample_app(),
                sha_hex('a', 64),
                sha_hex('1', 40),
                "k1",
                "summary",
            ),
            Err(RegistryError::InvalidField { field, .. }) if field == "record_id"
        ));
        assert!(matches!(
            reg.sign_and_insert(
                "ev-1",
                "fan.deadman",
                EvidenceLevel::E5,
                pipe_app,
                sha_hex('a', 64),
                sha_hex('1', 40),
                "k1",
                "summary",
            ),
            Err(RegistryError::InvalidField { field, .. }) if field == "board_id"
        ));

        // Length-prefixing prevents boundary-shift ambiguity in canonical_signing_payload.
        let r_a = SignedEvidenceRecord {
            record_id: "ab".to_string(),
            capability_id: "c".to_string(),
            evidence_level: EvidenceLevel::E5,
            applicability: HardwareApplicability {
                board_id: "x".to_string(),
                ec_model: "yz".to_string(),
                firmware_revision: "1.0".to_string(),
                os_platform: "linux".to_string(),
            },
            artifact_sha256: sha_hex('a', 64),
            git_commit_sha: sha_hex('1', 40),
            signer_key_id: "k1".to_string(),
            registry_epoch: 2,
            signature_hex: sha_hex('0', 64),
            summary: "ok".to_string(),
        };
        let mut r_b = r_a.clone();
        r_b.record_id = "a".to_string();
        r_b.capability_id = "bc".to_string();
        assert_ne!(
            r_a.canonical_signing_payload(),
            r_b.canonical_signing_payload()
        );
    }

    #[test]
    fn rotate_key_atomicity_and_rerotation_rejection() {
        let mut reg = TrustedE6Registry::new();
        reg.register_key("k1", "qa", b"secret-key-material-0001")
            .unwrap();
        let epoch_before = reg.registry_epoch();

        // Failing rotate_key (bad new_id) must leave k1 Active and epoch unchanged.
        assert!(matches!(
            reg.rotate_key("k1", "bad\nid", "qa", b"secret-key-material-0002"),
            Err(RegistryError::InvalidField { field, .. }) if field == "key_id"
        ));
        assert_eq!(reg.keys().get("k1").unwrap().status, KeyStatus::Active);
        assert_eq!(reg.registry_epoch(), epoch_before);

        // Failing rotate_key (empty owner_role) must leave k1 Active.
        assert!(matches!(
            reg.rotate_key("k1", "k2", "   ", b"secret-key-material-0002"),
            Err(RegistryError::InvalidField { field, .. }) if field == "owner_role"
        ));
        assert_eq!(reg.keys().get("k1").unwrap().status, KeyStatus::Active);
        assert_eq!(reg.registry_epoch(), epoch_before);

        // Failing rotate_key (short secret) must leave k1 Active.
        assert!(matches!(
            reg.rotate_key("k1", "k2", "qa", b"short"),
            Err(RegistryError::InvalidField { field, .. }) if field == "new_secret"
        ));
        assert_eq!(reg.keys().get("k1").unwrap().status, KeyStatus::Active);
        assert_eq!(reg.registry_epoch(), epoch_before);

        // Valid rotation succeeds.
        reg.rotate_key("k1", "k2", "qa", b"secret-key-material-0002")
            .unwrap();
        assert!(matches!(
            reg.keys().get("k1").unwrap().status,
            KeyStatus::RotatedOut { .. }
        ));

        // Re-rotating an already RotatedOut key must fail with KeyRotatedOut.
        let epoch_after = reg.registry_epoch();
        assert!(matches!(
            reg.rotate_key("k1", "k3", "qa", b"secret-key-material-0003"),
            Err(RegistryError::KeyRotatedOut { .. })
        ));
        assert_eq!(reg.registry_epoch(), epoch_after);
        assert!(!reg.keys().contains_key("k3"));
    }

    #[test]
    fn apply_verified_bundle_valid_round_trip_and_revocation_propagation() {
        let mut sender = TrustedE6Registry::new();
        sender
            .register_key("k1", "hil", b"shared-secret-key-0001")
            .unwrap();
        sender
            .register_key("k2", "hil", b"shared-secret-key-0002")
            .unwrap();

        let mut receiver = sender.clone();

        // Sender adds a signed record and exports an authenticated JSON bundle.
        sender
            .sign_and_insert(
                "ev-001",
                "power.tdp",
                EvidenceLevel::E6,
                sample_app(),
                sha_hex('a', 64),
                sha_hex('1', 40),
                "k1",
                "Verified TDP envelope",
            )
            .unwrap();
        let json = sender.export_bundle_json("k2").unwrap();
        let parsed: RegistryBundle = serde_json::from_str(&json).unwrap();

        receiver.apply_verified_bundle(&parsed).unwrap();
        assert_eq!(receiver.registry_epoch(), sender.registry_epoch());
        assert!(receiver.records().contains_key("ev-001"));

        // Propagate key rotation + revocation of a separate key (k3) with no active records.
        let mut sender2 = TrustedE6Registry::new();
        sender2
            .register_key("k-admin", "admin", b"admin-secret-key-material-0001")
            .unwrap();
        sender2
            .register_key("k-lab", "lab", b"lab-secret-key-material-0002")
            .unwrap();
        let mut receiver2 = sender2.clone();

        sender2.revoke_key("k-lab", "decommissioned").unwrap();
        let revoke_bundle = sender2.export_bundle("k-admin").unwrap();
        receiver2.apply_verified_bundle(&revoke_bundle).unwrap();
        assert!(matches!(
            receiver2.keys().get("k-lab").unwrap().status,
            KeyStatus::Revoked { .. }
        ));
        assert!(!receiver2.key_secrets.contains_key("k-lab"));
    }

    #[test]
    fn apply_verified_bundle_rejects_unsigned_tampered_same_epoch_and_unrevocation() {
        let mut base = TrustedE6Registry::new();
        base.register_key("k1", "hil", b"shared-secret-key-0001")
            .unwrap();
        base.register_key("k2", "hil", b"shared-secret-key-0002")
            .unwrap();

        // Same-epoch bundle must be rejected as RollbackDetected.
        let same_epoch = base.export_bundle("k1").unwrap();
        assert!(matches!(
            base.apply_verified_bundle(&same_epoch),
            Err(RegistryError::RollbackDetected { .. })
        ));

        // Build a valid higher-epoch bundle from a clone.
        let mut next = base.clone();
        next.sign_and_insert(
            "ev-001",
            "power.tdp",
            EvidenceLevel::E5,
            sample_app(),
            sha_hex('a', 64),
            sha_hex('1', 40),
            "k1",
            "HIL run",
        )
        .unwrap();
        let valid_bundle = next.export_bundle("k2").unwrap();

        // Unsigned bundle rejected.
        let mut unsigned = valid_bundle.clone();
        unsigned.bundle_signature_hex.clear();
        assert!(matches!(
            base.apply_verified_bundle(&unsigned),
            Err(RegistryError::InvalidSignature(_))
        ));

        // Tampered bundle rejected.
        let mut tampered = valid_bundle.clone();
        tampered.registry_epoch += 1;
        assert!(matches!(
            base.apply_verified_bundle(&tampered),
            Err(RegistryError::InvalidSignature(_))
        ));

        // Un-revocation attack: revoke k1 in receiver, then craft a bundle signed by active k2
        // that attempts to set k1 back to Active or RotatedOut.
        let mut revoked_receiver = base.clone();
        revoked_receiver.revoke_key("k1", "compromised").unwrap();

        let mut unrevoke_active = valid_bundle.clone();
        unrevoke_active.registry_epoch = revoked_receiver.registry_epoch() + 1;
        unrevoke_active.bundle_signer_key_id = "k2".to_string();
        let mac = hmac_sha256(
            b"shared-secret-key-0002",
            &unrevoke_active.canonical_signing_payload(),
        );
        unrevoke_active.bundle_signature_hex = digest_to_hex(&mac);
        assert!(matches!(
            revoked_receiver.apply_verified_bundle(&unrevoke_active),
            Err(RegistryError::InvalidField { field, .. }) if field == "status"
        ));

        // Key deletion attack signed by active k2 must be rejected.
        let mut delete_key_bundle = revoked_receiver.export_bundle("k2").unwrap();
        delete_key_bundle.registry_epoch += 1;
        delete_key_bundle.keys.remove("k1");
        let mac_del = hmac_sha256(
            b"shared-secret-key-0002",
            &delete_key_bundle.canonical_signing_payload(),
        );
        delete_key_bundle.bundle_signature_hex = digest_to_hex(&mac_del);
        assert!(matches!(
            revoked_receiver.apply_verified_bundle(&delete_key_bundle),
            Err(RegistryError::InvalidField { field, .. }) if field == "keys"
        ));

        // Un-rotation & increasing rotated_at_epoch attacks must be rejected.
        let mut rotated_receiver = base.clone();
        rotated_receiver
            .rotate_key("k1", "k3", "hil", b"shared-secret-key-0003")
            .unwrap();
        let mut unrotate_bundle = rotated_receiver.export_bundle("k2").unwrap();
        unrotate_bundle.registry_epoch += 1;
        unrotate_bundle.keys.get_mut("k1").unwrap().status = KeyStatus::Active;
        let mac_unrot = hmac_sha256(
            b"shared-secret-key-0002",
            &unrotate_bundle.canonical_signing_payload(),
        );
        unrotate_bundle.bundle_signature_hex = digest_to_hex(&mac_unrot);
        assert!(matches!(
            rotated_receiver.apply_verified_bundle(&unrotate_bundle),
            Err(RegistryError::InvalidField { field, .. }) if field == "status"
        ));

        let mut bump_rot_bundle = rotated_receiver.export_bundle("k2").unwrap();
        bump_rot_bundle.registry_epoch += 1;
        if let KeyStatus::RotatedOut { rotated_at_epoch } =
            &mut bump_rot_bundle.keys.get_mut("k1").unwrap().status
        {
            *rotated_at_epoch += 1;
        }
        let mac_bump = hmac_sha256(
            b"shared-secret-key-0002",
            &bump_rot_bundle.canonical_signing_payload(),
        );
        bump_rot_bundle.bundle_signature_hex = digest_to_hex(&mac_bump);
        assert!(matches!(
            rotated_receiver.apply_verified_bundle(&bump_rot_bundle),
            Err(RegistryError::InvalidField { field, .. }) if field == "rotated_at_epoch"
        ));

        // Map-key mismatch in bundle.records must be rejected.
        let mut mismatched_rec_bundle = next.export_bundle("k2").unwrap();
        let rec = mismatched_rec_bundle.records.remove("ev-001").unwrap();
        mismatched_rec_bundle
            .records
            .insert("wrong-key".to_string(), rec);
        let mac_mm = hmac_sha256(
            b"shared-secret-key-0002",
            &mismatched_rec_bundle.canonical_signing_payload(),
        );
        mismatched_rec_bundle.bundle_signature_hex = digest_to_hex(&mac_mm);
        assert!(matches!(
            base.apply_verified_bundle(&mismatched_rec_bundle),
            Err(RegistryError::InvalidField { field, .. }) if field == "records"
        ));
    }

    #[test]
    fn verify_record_enforces_epoch_bounds_and_fingerprint() {
        let mut reg = TrustedE6Registry::new();
        reg.register_key("k1", "qa", b"0123456789abcdef0123456789abcdef")
            .unwrap();
        reg.register_key("k2", "qa", b"fedcba9876543210fedcba9876543210")
            .unwrap();

        // Record epoch preceding key creation epoch must fail.
        let mut early = SignedEvidenceRecord {
            record_id: "ev-early".to_string(),
            capability_id: "power.tdp".to_string(),
            evidence_level: EvidenceLevel::E5,
            applicability: sample_app(),
            artifact_sha256: sha_hex('a', 64),
            git_commit_sha: sha_hex('1', 40),
            signer_key_id: "k2".to_string(),
            registry_epoch: 1, // k2 was created at epoch 2
            signature_hex: String::new(),
            summary: "too early".to_string(),
        };
        early.signature_hex = digest_to_hex(&hmac_sha256(
            b"fedcba9876543210fedcba9876543210",
            &early.canonical_signing_payload(),
        ));
        assert!(matches!(
            reg.verify_record(&early),
            Err(RegistryError::InvalidField { field, .. }) if field == "registry_epoch"
        ));

        // Record epoch exceeding current registry_epoch must fail.
        let mut future = early.clone();
        future.record_id = "ev-future".to_string();
        future.registry_epoch = reg.registry_epoch() + 5;
        future.signature_hex = digest_to_hex(&hmac_sha256(
            b"fedcba9876543210fedcba9876543210",
            &future.canonical_signing_payload(),
        ));
        assert!(matches!(
            reg.verify_record(&future),
            Err(RegistryError::InvalidField { field, .. }) if field == "registry_epoch"
        ));

        // Fingerprint mismatch between secret and key metadata must fail.
        let valid = reg
            .sign_and_insert(
                "ev-ok",
                "power.tdp",
                EvidenceLevel::E5,
                sample_app(),
                sha_hex('c', 64),
                sha_hex('3', 40),
                "k2",
                "valid",
            )
            .unwrap();
        reg.keys.get_mut("k2").unwrap().key_fingerprint_sha256 = sha_hex('0', 64);
        assert!(matches!(
            reg.verify_record(&valid),
            Err(RegistryError::InvalidField { field, .. }) if field == "key_fingerprint_sha256"
        ));
    }

    #[test]
    fn epoch_overflow_at_u64_max_is_rejected_atomically() {
        let mut reg = TrustedE6Registry::new();
        reg.register_key("k1", "qa", b"0123456789abcdef0123456789abcdef")
            .unwrap();
        reg.registry_epoch = u64::MAX;

        assert_eq!(
            reg.register_key("k2", "qa", b"fedcba9876543210fedcba9876543210"),
            Err(RegistryError::EpochOverflow)
        );
        assert!(!reg.keys().contains_key("k2"));

        assert_eq!(
            reg.rotate_key("k1", "k2", "qa", b"fedcba9876543210fedcba9876543210"),
            Err(RegistryError::EpochOverflow)
        );
        assert_eq!(reg.keys().get("k1").unwrap().status, KeyStatus::Active);

        assert_eq!(
            reg.sign_and_insert(
                "ev-overflow",
                "power.tdp",
                EvidenceLevel::E5,
                sample_app(),
                sha_hex('a', 64),
                sha_hex('1', 40),
                "k1",
                "overflow test",
            ),
            Err(RegistryError::EpochOverflow)
        );
        assert!(!reg.records().contains_key("ev-overflow"));

        assert_eq!(
            reg.revoke_key("k1", "overflow test"),
            Err(RegistryError::EpochOverflow)
        );
        assert_eq!(reg.keys().get("k1").unwrap().status, KeyStatus::Active);
        assert!(reg.key_secrets.contains_key("k1"));
    }

    #[test]
    fn debug_impl_redacts_key_secrets() {
        let mut reg = TrustedE6Registry::new();
        let secret = b"ULTRA-SECRET-KEY-9876543210";
        reg.register_key("k1", "qa", secret).unwrap();

        let debug_out = format!("{reg:?}");
        assert!(debug_out.contains("<REDACTED (1 keys)>"));
        assert!(!debug_out.contains("ULTRA-SECRET"));
        assert!(!debug_out.contains("85, 76, 84, 82, 65"));
    }

    #[test]
    fn capability_coverage_enforces_applicability_and_min_level() {
        let mut reg = TrustedE6Registry::new();
        reg.register_key("k1", "qa", b"0123456789abcdef0123456789abcdef")
            .unwrap();
        reg.sign_and_insert(
            "ev-tdp",
            "power.tdp",
            EvidenceLevel::E5,
            sample_app(),
            sha_hex('c', 64),
            sha_hex('3', 40),
            "k1",
            "HIL TDP bounds",
        )
        .unwrap();
        reg.sign_and_insert(
            "ev-mux",
            "display.mux",
            EvidenceLevel::E3,
            sample_app(),
            sha_hex('d', 64),
            sha_hex('4', 40),
            "k1",
            "Mode A MUX check",
        )
        .unwrap();

        let report = reg.capability_coverage_report(
            &sample_app(),
            &["power.tdp", "display.mux", "cooler.ble"],
            EvidenceLevel::E5,
        );
        assert!(matches!(
            report.get("power.tdp"),
            Some(CapabilityEvidenceVerdict::Verified {
                level: EvidenceLevel::E5,
                ..
            })
        ));
        assert_eq!(
            report.get("display.mux"),
            Some(&CapabilityEvidenceVerdict::InsufficientLevel {
                found: EvidenceLevel::E3,
                required: EvidenceLevel::E5,
            })
        );
        assert_eq!(
            report.get("cooler.ble"),
            Some(&CapabilityEvidenceVerdict::Missing)
        );

        // Different board must report Missing (strict applicability binding).
        let mut other_board = sample_app();
        other_board.board_id = "other-chassis".to_string();
        let other_report =
            reg.capability_coverage_report(&other_board, &["power.tdp"], EvidenceLevel::E5);
        assert_eq!(
            other_report.get("power.tdp"),
            Some(&CapabilityEvidenceVerdict::Missing)
        );
    }

    #[test]
    fn revocation_propagation_filters_revoked_key_records() {
        let mut sender = TrustedE6Registry::new();
        sender
            .register_key("k-admin", "admin", b"admin-secret-key-material-0001")
            .unwrap();
        sender
            .register_key("k-lab", "lab", b"lab-secret-key-material-0002")
            .unwrap();
        let mut receiver = sender.clone();

        let lab_rec = sender
            .sign_and_insert(
                "ev-lab-001",
                "fan.manual.deadman",
                EvidenceLevel::E6,
                sample_app(),
                sha_hex('a', 64),
                sha_hex('1', 40),
                "k-lab",
                "Signed by lab key before compromise",
            )
            .unwrap();
        let initial_bundle = sender.export_bundle("k-admin").unwrap();
        receiver.apply_verified_bundle(&initial_bundle).unwrap();
        assert!(receiver.records().contains_key("ev-lab-001"));
        assert!(receiver.verify_record(&lab_rec).is_ok());

        sender
            .sign_and_insert(
                "ev-admin-001",
                "power.tdp",
                EvidenceLevel::E5,
                sample_app(),
                sha_hex('b', 64),
                sha_hex('2', 40),
                "k-admin",
                "Signed by admin key",
            )
            .unwrap();
        sender
            .revoke_key("k-lab", "compromised hardware token")
            .unwrap();

        let revoke_bundle = sender.export_bundle("k-admin").unwrap();
        assert!(!revoke_bundle.records.contains_key("ev-lab-001"));
        assert!(revoke_bundle.records.contains_key("ev-admin-001"));

        receiver.apply_verified_bundle(&revoke_bundle).unwrap();
        assert!(matches!(
            receiver.keys().get("k-lab").unwrap().status,
            KeyStatus::Revoked { .. }
        ));
        assert!(!receiver.key_secrets.contains_key("k-lab"));
        assert!(!receiver.records().contains_key("ev-lab-001"));
        assert!(receiver.records().contains_key("ev-admin-001"));
        assert!(matches!(
            receiver.verify_record(&lab_rec),
            Err(RegistryError::KeyRevoked { .. })
        ));
    }

    #[test]
    fn provision_key_secret_validates_and_enables_bundle_verification() {
        let mut sender = TrustedE6Registry::new();
        sender
            .register_key("k1", "admin", b"admin-secret-key-material-0001")
            .unwrap();
        let mut receiver = sender.clone();

        let k2_secret = b"newly-provisioned-key-secret-0002";
        sender.register_key("k2", "hil", k2_secret).unwrap();
        let key_sync_bundle = sender.export_bundle("k1").unwrap();
        receiver.apply_verified_bundle(&key_sync_bundle).unwrap();

        sender
            .sign_and_insert(
                "ev-k2-001",
                "power.tdp",
                EvidenceLevel::E6,
                sample_app(),
                sha_hex('e', 64),
                sha_hex('5', 40),
                "k2",
                "Signed by newly synced key",
            )
            .unwrap();
        let rec_bundle = sender.export_bundle("k1").unwrap();

        // Missing secret for k2 rejects bundle until provisioned.
        assert_eq!(
            receiver.apply_verified_bundle(&rec_bundle),
            Err(RegistryError::MissingKeySecret("k2".to_string()))
        );

        // Unknown key, short secret, and mismatched fingerprint are rejected.
        assert_eq!(
            receiver.provision_key_secret("missing-key", k2_secret),
            Err(RegistryError::UnknownKey("missing-key".to_string()))
        );
        assert!(matches!(
            receiver.provision_key_secret("k2", b"too-short"),
            Err(RegistryError::InvalidField { field, .. }) if field == "secret"
        ));
        assert!(matches!(
            receiver.provision_key_secret("k2", b"wrong-secret-material-0000000000"),
            Err(RegistryError::InvalidField { field, .. }) if field == "key_fingerprint_sha256"
        ));

        // Valid provisioning enables bundle application and verification.
        receiver.provision_key_secret("k2", k2_secret).unwrap();
        receiver.apply_verified_bundle(&rec_bundle).unwrap();
        assert!(receiver.records().contains_key("ev-k2-001"));

        // Provisioning a revoked key is rejected.
        receiver.revoke_key("k2", "retired").unwrap();
        assert!(matches!(
            receiver.provision_key_secret("k2", k2_secret),
            Err(RegistryError::KeyRevoked { .. })
        ));
    }

    #[test]
    fn apply_verified_bundle_rejects_backdated_epochs_and_metadata_mutation() {
        let mut reg = TrustedE6Registry::new();
        reg.register_key("k1", "hil", b"shared-secret-key-0001")
            .unwrap();
        reg.register_key("k2", "admin", b"shared-secret-key-0002")
            .unwrap();
        // Rotate k1 at epoch 2 (> created_at_epoch 1) so backdating is in-bounds of [1, bundle_epoch].
        reg.rotate_key("k1", "k3", "hil", b"shared-secret-key-0003")
            .unwrap();

        // Backdated rotated_at_epoch (2 -> 1) rejected.
        let mut backdate_rot = reg.export_bundle("k2").unwrap();
        backdate_rot.registry_epoch += 1;
        backdate_rot.keys.get_mut("k1").unwrap().status = KeyStatus::RotatedOut {
            rotated_at_epoch: 1,
        };
        let mac_rot = hmac_sha256(
            b"shared-secret-key-0002",
            &backdate_rot.canonical_signing_payload(),
        );
        backdate_rot.bundle_signature_hex = digest_to_hex(&mac_rot);
        assert!(matches!(
            reg.apply_verified_bundle(&backdate_rot),
            Err(RegistryError::InvalidField { field, .. }) if field == "rotated_at_epoch"
        ));

        // Mutated owner_role rejected.
        let mut bad_role = reg.export_bundle("k2").unwrap();
        bad_role.registry_epoch += 1;
        bad_role.keys.get_mut("k1").unwrap().owner_role = "tampered-role".to_string();
        let mac_role = hmac_sha256(
            b"shared-secret-key-0002",
            &bad_role.canonical_signing_payload(),
        );
        bad_role.bundle_signature_hex = digest_to_hex(&mac_role);
        assert!(matches!(
            reg.apply_verified_bundle(&bad_role),
            Err(RegistryError::InvalidField { field, .. }) if field == "owner_role"
        ));

        // Revoke k1 at epoch 4 (> created_at_epoch 1) and test backdated revoked_at_epoch & reason mutation.
        reg.revoke_key("k1", "original reason").unwrap();

        let mut backdate_rev = reg.export_bundle("k2").unwrap();
        backdate_rev.registry_epoch += 1;
        backdate_rev.keys.get_mut("k1").unwrap().status = KeyStatus::Revoked {
            revoked_at_epoch: 2,
        };
        let mac_rev = hmac_sha256(
            b"shared-secret-key-0002",
            &backdate_rev.canonical_signing_payload(),
        );
        backdate_rev.bundle_signature_hex = digest_to_hex(&mac_rev);
        assert!(matches!(
            reg.apply_verified_bundle(&backdate_rev),
            Err(RegistryError::InvalidField { field, .. }) if field == "revoked_at_epoch"
        ));

        let mut bad_reason = reg.export_bundle("k2").unwrap();
        bad_reason.registry_epoch += 1;
        bad_reason.keys.get_mut("k1").unwrap().revocation_reason =
            Some("rewritten reason".to_string());
        let mac_reason = hmac_sha256(
            b"shared-secret-key-0002",
            &bad_reason.canonical_signing_payload(),
        );
        bad_reason.bundle_signature_hex = digest_to_hex(&mac_reason);
        assert!(matches!(
            reg.apply_verified_bundle(&bad_reason),
            Err(RegistryError::InvalidField { field, .. }) if field == "revocation_reason"
        ));
    }

    #[test]
    fn apply_verified_bundle_rejects_non_active_bundle_signer() {
        let mut reg = TrustedE6Registry::new();
        reg.register_key("k1", "hil", b"shared-secret-key-0001")
            .unwrap();
        reg.register_key("k2", "admin", b"shared-secret-key-0002")
            .unwrap();

        // Bundle signed by k2 that marks k2 as RotatedOut in bundle.keys must be rejected.
        let mut rotated_signer = reg.export_bundle("k2").unwrap();
        rotated_signer.registry_epoch += 1;
        rotated_signer.keys.get_mut("k2").unwrap().status = KeyStatus::RotatedOut {
            rotated_at_epoch: reg.registry_epoch(),
        };
        let mac_rot = hmac_sha256(
            b"shared-secret-key-0002",
            &rotated_signer.canonical_signing_payload(),
        );
        rotated_signer.bundle_signature_hex = digest_to_hex(&mac_rot);
        assert!(matches!(
            reg.apply_verified_bundle(&rotated_signer),
            Err(RegistryError::InvalidField { field, .. }) if field == "bundle_signer_key_id"
        ));

        // Bundle signed by k2 that marks k2 as Revoked in bundle.keys must be rejected.
        let mut revoked_signer = reg.export_bundle("k2").unwrap();
        revoked_signer.registry_epoch += 1;
        let rev_epoch = revoked_signer.registry_epoch;
        let k2_meta = revoked_signer.keys.get_mut("k2").unwrap();
        k2_meta.status = KeyStatus::Revoked {
            revoked_at_epoch: rev_epoch,
        };
        k2_meta.revocation_reason = Some("self-revoked".to_string());
        let mac_rev = hmac_sha256(
            b"shared-secret-key-0002",
            &revoked_signer.canonical_signing_payload(),
        );
        revoked_signer.bundle_signature_hex = digest_to_hex(&mac_rev);
        assert!(matches!(
            reg.apply_verified_bundle(&revoked_signer),
            Err(RegistryError::InvalidField { field, .. }) if field == "bundle_signer_key_id"
        ));
    }

    #[test]
    fn apply_verified_bundle_with_secrets_atomic_new_key_and_records() {
        let mut sender = TrustedE6Registry::new();
        sender
            .register_key("k1", "admin", b"admin-secret-key-material-0001")
            .unwrap();
        let mut receiver = sender.clone();
        let receiver_epoch_before = receiver.registry_epoch();

        // Single offline bundle introduces k2 AND a record signed by k2.
        let k2_secret = b"offline-introduced-key-secret-0002";
        sender.register_key("k2", "hil", k2_secret).unwrap();
        sender
            .sign_and_insert(
                "ev-k2-atomic",
                "power.tdp",
                EvidenceLevel::E6,
                sample_app(),
                sha_hex('f', 64),
                sha_hex('6', 40),
                "k2",
                "Signed by k2 in the same bundle that introduces k2",
            )
            .unwrap();
        let bundle = sender.export_bundle("k1").unwrap();

        // Without new_secrets, apply_verified_bundle fails with MissingKeySecret and leaves receiver unchanged.
        assert_eq!(
            receiver.apply_verified_bundle(&bundle),
            Err(RegistryError::MissingKeySecret("k2".to_string()))
        );
        assert_eq!(receiver.registry_epoch(), receiver_epoch_before);
        assert!(!receiver.keys().contains_key("k2"));
        assert!(!receiver.records().contains_key("ev-k2-atomic"));

        // Unknown key in new_secrets fails atomically.
        assert_eq!(
            receiver.apply_verified_bundle_with_secrets(&bundle, &[("unknown-k", k2_secret)]),
            Err(RegistryError::UnknownKey("unknown-k".to_string()))
        );
        assert_eq!(receiver.registry_epoch(), receiver_epoch_before);
        assert!(!receiver.keys().contains_key("k2"));

        // Short secret (< 16 bytes) fails atomically.
        assert!(matches!(
            receiver.apply_verified_bundle_with_secrets(&bundle, &[("k2", b"short-secret")]),
            Err(RegistryError::InvalidField { field, .. }) if field == "secret"
        ));
        assert_eq!(receiver.registry_epoch(), receiver_epoch_before);
        assert!(!receiver.keys().contains_key("k2"));

        // Fingerprint-mismatched secret fails atomically.
        assert!(matches!(
            receiver.apply_verified_bundle_with_secrets(
                &bundle,
                &[("k2", b"wrong-secret-material-000000000000")],
            ),
            Err(RegistryError::InvalidField { field, .. }) if field == "key_fingerprint_sha256"
        ));
        assert_eq!(receiver.registry_epoch(), receiver_epoch_before);
        assert!(!receiver.keys().contains_key("k2"));

        // Revoked key in new_secrets fails atomically with KeyRevoked.
        let mut sender_rev = sender.clone();
        let k3_secret = b"revoked-key-secret-material-0003";
        sender_rev.register_key("k3", "lab", k3_secret).unwrap();
        sender_rev
            .revoke_key("k3", "compromised before sync")
            .unwrap();
        let rev_bundle = sender_rev.export_bundle("k1").unwrap();
        assert!(matches!(
            receiver.apply_verified_bundle_with_secrets(
                &rev_bundle,
                &[("k2", k2_secret), ("k3", k3_secret)],
            ),
            Err(RegistryError::KeyRevoked { key_id, .. }) if key_id == "k3"
        ));
        assert_eq!(receiver.registry_epoch(), receiver_epoch_before);
        assert!(!receiver.keys().contains_key("k2"));
        assert!(!receiver.key_secrets.contains_key("k2"));

        // Valid secret applies the bundle atomically, inserting k2, its secret, and its record.
        receiver
            .apply_verified_bundle_with_secrets(&bundle, &[("k2", k2_secret)])
            .unwrap();
        assert_eq!(receiver.registry_epoch(), sender.registry_epoch());
        assert!(receiver.keys().contains_key("k2"));
        assert!(receiver.key_secrets.contains_key("k2"));
        assert!(receiver.records().contains_key("ev-k2-atomic"));
        assert!(receiver
            .verify_record(receiver.records().get("ev-k2-atomic").unwrap())
            .is_ok());
    }

    #[test]
    fn apply_verified_bundle_rejects_backdated_status_transitions() {
        let mut reg = TrustedE6Registry::new();
        reg.register_key("k1", "hil", b"shared-secret-key-0001")
            .unwrap();
        reg.register_key("k2", "admin", b"shared-secret-key-0002")
            .unwrap();
        // Advance committed epoch to 3 so k1 (created at epoch 1) has room for backdating.
        reg.sign_and_insert(
            "ev-base",
            "power.tdp",
            EvidenceLevel::E5,
            sample_app(),
            sha_hex('a', 64),
            sha_hex('1', 40),
            "k2",
            "baseline record",
        )
        .unwrap();
        assert_eq!(reg.registry_epoch(), 3);

        // Active -> RotatedOut with rotated_at_epoch < self.registry_epoch (2 < 3) rejected.
        let mut backdate_active_rot = reg.export_bundle("k2").unwrap();
        backdate_active_rot.registry_epoch = 4;
        backdate_active_rot.keys.get_mut("k1").unwrap().status = KeyStatus::RotatedOut {
            rotated_at_epoch: 2,
        };
        let mac = hmac_sha256(
            b"shared-secret-key-0002",
            &backdate_active_rot.canonical_signing_payload(),
        );
        backdate_active_rot.bundle_signature_hex = digest_to_hex(&mac);
        assert!(matches!(
            reg.apply_verified_bundle(&backdate_active_rot),
            Err(RegistryError::InvalidField { field, .. }) if field == "rotated_at_epoch"
        ));

        // Active -> Revoked with revoked_at_epoch <= self.registry_epoch (3 <= 3) rejected.
        let mut backdate_active_rev = reg.export_bundle("k2").unwrap();
        backdate_active_rev.registry_epoch = 4;
        let k1_meta = backdate_active_rev.keys.get_mut("k1").unwrap();
        k1_meta.status = KeyStatus::Revoked {
            revoked_at_epoch: 3,
        };
        k1_meta.revocation_reason = Some("backdated active revocation".to_string());
        let mac = hmac_sha256(
            b"shared-secret-key-0002",
            &backdate_active_rev.canonical_signing_payload(),
        );
        backdate_active_rev.bundle_signature_hex = digest_to_hex(&mac);
        assert!(matches!(
            reg.apply_verified_bundle(&backdate_active_rev),
            Err(RegistryError::InvalidField { field, .. }) if field == "revoked_at_epoch"
        ));

        // Rotate k1 at epoch 3 (registry_epoch becomes 4), then test RotatedOut -> Revoked backdating.
        reg.rotate_key("k1", "k3", "hil", b"shared-secret-key-0003")
            .unwrap();
        assert_eq!(
            reg.keys().get("k1").unwrap().status,
            KeyStatus::RotatedOut {
                rotated_at_epoch: 3
            }
        );
        assert_eq!(reg.registry_epoch(), 4);

        // RotatedOut -> Revoked with revoked_at_epoch <= rotated_at_epoch (3 <= 3) rejected.
        let mut backdate_rot_rev_eq = reg.export_bundle("k2").unwrap();
        backdate_rot_rev_eq.registry_epoch = 5;
        let k1_meta = backdate_rot_rev_eq.keys.get_mut("k1").unwrap();
        k1_meta.status = KeyStatus::Revoked {
            revoked_at_epoch: 3,
        };
        k1_meta.revocation_reason = Some("backdated to rotated_at_epoch".to_string());
        let mac = hmac_sha256(
            b"shared-secret-key-0002",
            &backdate_rot_rev_eq.canonical_signing_payload(),
        );
        backdate_rot_rev_eq.bundle_signature_hex = digest_to_hex(&mac);
        assert!(matches!(
            reg.apply_verified_bundle(&backdate_rot_rev_eq),
            Err(RegistryError::InvalidField { field, .. }) if field == "revoked_at_epoch"
        ));

        // RotatedOut -> Revoked with revoked_at_epoch > rotated_at_epoch but <= self.registry_epoch (4 <= 4) rejected.
        let mut backdate_rot_rev_committed = reg.export_bundle("k2").unwrap();
        backdate_rot_rev_committed.registry_epoch = 5;
        let k1_meta = backdate_rot_rev_committed.keys.get_mut("k1").unwrap();
        k1_meta.status = KeyStatus::Revoked {
            revoked_at_epoch: 4,
        };
        k1_meta.revocation_reason = Some("backdated to committed epoch".to_string());
        let mac = hmac_sha256(
            b"shared-secret-key-0002",
            &backdate_rot_rev_committed.canonical_signing_payload(),
        );
        backdate_rot_rev_committed.bundle_signature_hex = digest_to_hex(&mac);
        assert!(matches!(
            reg.apply_verified_bundle(&backdate_rot_rev_committed),
            Err(RegistryError::InvalidField { field, .. }) if field == "revoked_at_epoch"
        ));

        // RotatedOut -> Revoked with revoked_at_epoch == 5 (> 3 and > 4) succeeds.
        let mut valid_rot_rev = reg.export_bundle("k2").unwrap();
        valid_rot_rev.registry_epoch = 5;
        let k1_meta = valid_rot_rev.keys.get_mut("k1").unwrap();
        k1_meta.status = KeyStatus::Revoked {
            revoked_at_epoch: 5,
        };
        k1_meta.revocation_reason = Some("valid monotonic revocation".to_string());
        let mac = hmac_sha256(
            b"shared-secret-key-0002",
            &valid_rot_rev.canonical_signing_payload(),
        );
        valid_rot_rev.bundle_signature_hex = digest_to_hex(&mac);
        reg.apply_verified_bundle(&valid_rot_rev).unwrap();
        assert_eq!(
            reg.keys().get("k1").unwrap().status,
            KeyStatus::Revoked {
                revoked_at_epoch: 5
            }
        );
    }
}
