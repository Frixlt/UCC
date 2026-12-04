// SPDX-License-Identifier: GPL-3.0-or-later
//! `ucc-e6-registry`: Signed E0–E6 Evidence & Provenance Registry (`STAND.TRUSTED-E6`, `STAND.EVIDENCE`).
//!
//! Provides deterministic, pure-Rust, offline-first verification of hardware and simulation
//! evidence records with:
//! - E0–E6 provenance levels (`EvidenceLevel`)
//! - Explicit hardware applicability tuples per capability (`HardwareApplicability`)
//! - RFC 2104 HMAC-SHA256 keyed signature verification over canonical JSON payloads
//! - Key lifecycle management: registration, rotation (`RotatedOut`), and immediate `Revoked` invalidation
//! - Monotonic `registry_epoch` anti-rollback protection across bundle updates

#![forbid(unsafe_code)]
#![deny(clippy::disallowed_types)]

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use ucc_sim_runtime::{digest_to_hex, sha256, sha256_hex};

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
    /// Validates that all applicability fields are non-empty and free of control characters.
    pub fn validate(&self) -> Result<(), RegistryError> {
        for (field, val) in [
            ("board_id", &self.board_id),
            ("ec_model", &self.ec_model),
            ("firmware_revision", &self.firmware_revision),
            ("os_platform", &self.os_platform),
        ] {
            let trimmed = val.trim();
            if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control()) {
                return Err(RegistryError::InvalidField {
                    field: field.to_string(),
                    reason: "must be non-empty without control characters".to_string(),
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
    /// Lowercase 64-hex HMAC-SHA256 signature over canonical payload.
    pub signature_hex: String,
    pub summary: String,
}

impl SignedEvidenceRecord {
    /// Produces the deterministic canonical byte payload covered by `signature_hex`.
    pub fn canonical_signing_payload(&self) -> Vec<u8> {
        let mut out = String::with_capacity(256);
        out.push_str("UCC-E6-RECORD-V1\n");
        out.push_str(&self.record_id);
        out.push('\n');
        out.push_str(&self.capability_id);
        out.push('\n');
        out.push_str(&(self.evidence_level as u8).to_string());
        out.push('\n');
        out.push_str(&self.applicability.board_id);
        out.push('|');
        out.push_str(&self.applicability.ec_model);
        out.push('|');
        out.push_str(&self.applicability.firmware_revision);
        out.push('|');
        out.push_str(&self.applicability.os_platform);
        out.push('\n');
        out.push_str(&self.artifact_sha256);
        out.push('\n');
        out.push_str(&self.git_commit_sha);
        out.push('\n');
        out.push_str(&self.signer_key_id);
        out.push('\n');
        out.push_str(&self.registry_epoch.to_string());
        out.push('\n');
        out.push_str(&self.summary);
        out.into_bytes()
    }
}

/// Serializable registry bundle for offline transport and anti-rollback verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryBundle {
    pub schema_version: u32,
    pub registry_epoch: u64,
    pub keys: BTreeMap<String, SigningKeyRecord>,
    pub records: BTreeMap<String, SignedEvidenceRecord>,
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
    #[error("rollback detected: incoming epoch {incoming} < committed epoch {committed}")]
    RollbackDetected { incoming: u64, committed: u64 },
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

/// Pure-Rust RFC 2104 HMAC-SHA256 using `ucc_sim_runtime::sha256`.
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;
    let mut k_block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let hashed = sha256(key);
        k_block[..32].copy_from_slice(&hashed);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut i_pad = Vec::with_capacity(BLOCK_SIZE + message.len());
    let mut o_pad = Vec::with_capacity(BLOCK_SIZE + 32);
    for &b in &k_block {
        i_pad.push(b ^ 0x36);
        o_pad.push(b ^ 0x5c);
    }
    i_pad.extend_from_slice(message);
    let inner = sha256(&i_pad);
    o_pad.extend_from_slice(&inner);
    sha256(&o_pad)
}

/// Constant-time byte slice equality to prevent timing leaks on MAC verification.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn is_lower_hex_len(s: &str, expected_len: usize) -> bool {
    s.len() == expected_len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Stateful, anti-rollback trusted E0–E6 evidence registry.
#[derive(Debug, Clone)]
pub struct TrustedE6Registry {
    registry_epoch: u64,
    keys: BTreeMap<String, SigningKeyRecord>,
    key_secrets: BTreeMap<String, Vec<u8>>,
    records: BTreeMap<String, SignedEvidenceRecord>,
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

    /// Registers a new active signing key and advances `registry_epoch` by 1.
    pub fn register_key(
        &mut self,
        key_id: impl Into<String>,
        owner_role: impl Into<String>,
        secret: &[u8],
    ) -> Result<&SigningKeyRecord, RegistryError> {
        let key_id = key_id.into();
        let owner_role = owner_role.into();
        if key_id.trim().is_empty() || key_id.chars().any(|c| c.is_control()) {
            return Err(RegistryError::InvalidField {
                field: "key_id".to_string(),
                reason: "must be non-empty without control characters".to_string(),
            });
        }
        if owner_role.trim().is_empty() {
            return Err(RegistryError::InvalidField {
                field: "owner_role".to_string(),
                reason: "must be non-empty".to_string(),
            });
        }
        if secret.len() < 16 {
            return Err(RegistryError::InvalidField {
                field: "secret".to_string(),
                reason: "key material must be at least 16 bytes".to_string(),
            });
        }
        if self.keys.contains_key(&key_id) {
            return Err(RegistryError::DuplicateKey(key_id));
        }

        self.registry_epoch = self.registry_epoch.saturating_add(1);
        let rec = SigningKeyRecord {
            key_id: key_id.clone(),
            key_fingerprint_sha256: sha256_hex(secret),
            owner_role,
            status: KeyStatus::Active,
            created_at_epoch: self.registry_epoch,
            revocation_reason: None,
        };
        self.key_secrets.insert(key_id.clone(), secret.to_vec());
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
        if let KeyStatus::Revoked { revoked_at_epoch } = old_key.status {
            return Err(RegistryError::KeyRevoked {
                key_id: old_key_id.to_string(),
                revoked_at_epoch,
            });
        }
        let rotated_at = self.registry_epoch;
        let new_id = new_key_id.into();
        if self.keys.contains_key(&new_id) {
            return Err(RegistryError::DuplicateKey(new_id));
        }
        if new_secret.len() < 16 {
            return Err(RegistryError::InvalidField {
                field: "new_secret".to_string(),
                reason: "key material must be at least 16 bytes".to_string(),
            });
        }
        if let Some(old_mut) = self.keys.get_mut(old_key_id) {
            old_mut.status = KeyStatus::RotatedOut {
                rotated_at_epoch: rotated_at,
            };
        }
        self.register_key(new_id, owner_role, new_secret)
    }

    /// Permanently revokes `key_id` and advances `registry_epoch`.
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
        let Some(rec) = self.keys.get_mut(key_id) else {
            return Err(RegistryError::UnknownKey(key_id.to_string()));
        };
        self.registry_epoch = self.registry_epoch.saturating_add(1);
        rec.status = KeyStatus::Revoked {
            revoked_at_epoch: self.registry_epoch,
        };
        rec.revocation_reason = Some(reason);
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
        match key_rec.status {
            KeyStatus::Active => {}
            KeyStatus::RotatedOut { rotated_at_epoch } => {
                return Err(RegistryError::KeyRotatedOut {
                    key_id: signer_key_id,
                    rotated_at_epoch,
                    record_epoch: self.registry_epoch.saturating_add(1),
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
            .ok_or_else(|| RegistryError::MissingKeySecret(signer_key_id.clone()))?
            .clone();

        let next_epoch = self.registry_epoch.saturating_add(1);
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
        let mac = hmac_sha256(&secret, &record.canonical_signing_payload());
        record.signature_hex = digest_to_hex(&mac);
        self.verify_record(&record)?;

        self.registry_epoch = next_epoch;
        self.records.insert(record_id, record.clone());
        Ok(record)
    }

    fn validate_record_fields(record: &SignedEvidenceRecord) -> Result<(), RegistryError> {
        if record.record_id.trim().is_empty() || record.record_id.chars().any(|c| c.is_control()) {
            return Err(RegistryError::InvalidField {
                field: "record_id".to_string(),
                reason: "must be non-empty without control characters".to_string(),
            });
        }
        if record.capability_id.trim().is_empty()
            || record.capability_id.chars().any(|c| c.is_control())
        {
            return Err(RegistryError::InvalidField {
                field: "capability_id".to_string(),
                reason: "must be non-empty without control characters".to_string(),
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

    /// Cryptographically and structurally verifies a single [`SignedEvidenceRecord`].
    pub fn verify_record(&self, record: &SignedEvidenceRecord) -> Result<(), RegistryError> {
        Self::validate_record_fields(record)?;
        if !is_lower_hex_len(&record.signature_hex, 64) {
            return Err(RegistryError::InvalidSignature(record.record_id.clone()));
        }
        let key_rec = self
            .keys
            .get(&record.signer_key_id)
            .ok_or_else(|| RegistryError::UnknownKey(record.signer_key_id.clone()))?;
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
        let secret = self
            .key_secrets
            .get(&record.signer_key_id)
            .ok_or_else(|| RegistryError::MissingKeySecret(record.signer_key_id.clone()))?;
        let expected_hex = digest_to_hex(&hmac_sha256(secret, &record.canonical_signing_payload()));
        if !ct_eq(record.signature_hex.as_bytes(), expected_hex.as_bytes()) {
            return Err(RegistryError::InvalidSignature(record.record_id.clone()));
        }
        Ok(())
    }

    /// Exports the registry as a canonical [`RegistryBundle`].
    pub fn export_bundle(&self) -> RegistryBundle {
        RegistryBundle {
            schema_version: E6_REGISTRY_SCHEMA_VERSION,
            registry_epoch: self.registry_epoch,
            keys: self.keys.clone(),
            records: self.records.clone(),
        }
    }

    /// Exports the registry bundle as canonical JSON.
    pub fn export_bundle_json(&self) -> Result<String, RegistryError> {
        serde_json::to_string_pretty(&self.export_bundle())
            .map_err(|e| RegistryError::Serialization(e.to_string()))
    }

    /// Verifies and applies an incoming [`RegistryBundle`] with strict anti-rollback protection.
    /// Rejects any bundle whose `registry_epoch < self.registry_epoch` or containing any invalid
    /// or revoked-key record.
    pub fn apply_verified_bundle(&mut self, bundle: &RegistryBundle) -> Result<(), RegistryError> {
        if bundle.schema_version != E6_REGISTRY_SCHEMA_VERSION {
            return Err(RegistryError::UnsupportedSchema {
                found: bundle.schema_version,
                expected: E6_REGISTRY_SCHEMA_VERSION,
            });
        }
        if bundle.registry_epoch < self.registry_epoch {
            return Err(RegistryError::RollbackDetected {
                incoming: bundle.registry_epoch,
                committed: self.registry_epoch,
            });
        }
        // Build candidate state so validation is atomic (fail-closed on any invalid record).
        let candidate = TrustedE6Registry {
            registry_epoch: bundle.registry_epoch,
            keys: bundle.keys.clone(),
            key_secrets: self.key_secrets.clone(),
            records: bundle.records.clone(),
        };
        for record in candidate.records.values() {
            if record.registry_epoch > bundle.registry_epoch {
                return Err(RegistryError::InvalidField {
                    field: "registry_epoch".to_string(),
                    reason: format!(
                        "record `{}` epoch {} exceeds bundle epoch {}",
                        record.record_id, record.registry_epoch, bundle.registry_epoch
                    ),
                });
            }
            candidate.verify_record(record)?;
        }
        self.registry_epoch = candidate.registry_epoch;
        self.keys = candidate.keys;
        self.records = candidate.records;
        Ok(())
    }

    /// Evaluates capability coverage for an exact [`HardwareApplicability`] tuple and minimum [`EvidenceLevel`].
    pub fn capability_coverage_report(
        &self,
        target: &HardwareApplicability,
        required_capabilities: &[&str],
        min_level: EvidenceLevel,
    ) -> BTreeMap<String, CapabilityEvidenceVerdict> {
        let mut report = BTreeMap::new();
        for &cap in required_capabilities {
            let mut best_verified: Option<(&SignedEvidenceRecord, EvidenceLevel)> = None;
            let mut best_insufficient: Option<EvidenceLevel> = None;
            let mut last_rejection: Option<String> = None;

            for rec in self.records.values() {
                if rec.capability_id != cap || &rec.applicability != target {
                    continue;
                }
                match self.verify_record(rec) {
                    Ok(()) => {
                        if rec.evidence_level >= min_level {
                            let replace = best_verified.is_none_or(|(prev, lvl)| {
                                rec.evidence_level > lvl
                                    || (rec.evidence_level == lvl
                                        && rec.registry_epoch > prev.registry_epoch)
                            });
                            if replace {
                                best_verified = Some((rec, rec.evidence_level));
                            }
                        } else {
                            best_insufficient = Some(
                                best_insufficient
                                    .map_or(rec.evidence_level, |p| p.max(rec.evidence_level)),
                            );
                        }
                    }
                    Err(err) => {
                        last_rejection = Some(err.to_string());
                    }
                }
            }

            let verdict = if let Some((rec, level)) = best_verified {
                CapabilityEvidenceVerdict::Verified {
                    record_id: rec.record_id.clone(),
                    level,
                    registry_epoch: rec.registry_epoch,
                }
            } else if let Some(found) = best_insufficient {
                CapabilityEvidenceVerdict::InsufficientLevel {
                    found,
                    required: min_level,
                }
            } else if let Some(reason) = last_rejection {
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

        // Capture bundle before revocation, then revoke hil-key-1.
        let older_bundle = reg.export_bundle();
        reg.revoke_key("hil-key-1", "compromised lab key").unwrap();
        assert!(matches!(
            reg.verify_record(&rec1),
            Err(RegistryError::KeyRevoked { .. })
        ));

        // Anti-rollback must reject replaying the pre-revocation bundle.
        assert!(matches!(
            reg.apply_verified_bundle(&older_bundle),
            Err(RegistryError::RollbackDetected { .. })
        ));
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
}
