// SPDX-License-Identifier: GPL-3.0-or-later
//! Composite `OdmTdpStep` (`TDP -> ODM -> TDP` double-write and verified rollback, `M16 §1.5`).

use std::sync::Arc;

use ucc_contracts::{CasOutcome, ResourceKey, ResourceValue};

use crate::arbiter::HardwareDomain;
use crate::tx::{StepApplyOutcome, StepError, TxStep};

/// Hardware port for the composite `OdmTdpStep` (`TDP -> ODM -> TDP`, `M16 §1.5`).
pub trait OdmTdpHardwarePort: Send + Sync {
    fn read_tdp(&self) -> Result<Vec<u32>, String>;
    fn write_tdp(&self, channels: &[u32]) -> Result<(), String>;
    fn read_odm_mode(&self) -> Result<Option<u8>, String>;
    fn write_odm_mode(&self, mode: u8) -> Result<(), String>;
    fn current_resource_rev(&self) -> u64;
    fn is_thermal_override_active(&self) -> bool;
}

/// Composite `OdmTdpStep` encapsulating `TDP -> ODM -> TDP` double-write when ODM readback is
/// unavailable and full multi-channel TDP + ODM rollback with readback verification (`M16 §1.5`).
pub struct OdmTdpStep<P: OdmTdpHardwarePort> {
    port: Arc<P>,
    target_odm_mode: u8,
    target_tdp_channels: Vec<u32>,
}

impl<P: OdmTdpHardwarePort> OdmTdpStep<P> {
    /// Creates a new composite `OdmTdpStep`.
    #[must_use]
    pub fn new(port: Arc<P>, target_odm_mode: u8, target_tdp_channels: Vec<u32>) -> Self {
        Self {
            port,
            target_odm_mode,
            target_tdp_channels,
        }
    }

    fn encode_state(odm: Option<u8>, tdp: &[u32]) -> ResourceValue {
        let mut bytes = Vec::with_capacity(2 + tdp.len() * 4);
        match odm {
            Some(m) => {
                bytes.push(1);
                bytes.push(m);
            }
            None => {
                bytes.push(0);
                bytes.push(0);
            }
        }
        for &w in tdp {
            bytes.extend_from_slice(&w.to_le_bytes());
        }
        ResourceValue::Bytes(bytes)
    }

    fn decode_state_raw(val: &ResourceValue) -> Option<(Option<u8>, &[[u8; 4]])> {
        let ResourceValue::Bytes(bytes) = val else {
            return None;
        };
        if bytes.len() < 2 || (bytes.len() - 2) % 4 != 0 {
            return None;
        }
        let odm = match bytes[0] {
            0 => None,
            1 => Some(bytes[1]),
            _ => return None,
        };
        let (chunks, _) = bytes[2..].as_chunks::<4>();
        Some((odm, chunks))
    }

    fn tdp_matches_chunks(tdp: &[u32], chunks: &[[u8; 4]]) -> bool {
        tdp.len() == chunks.len()
            && tdp
                .iter()
                .zip(chunks)
                .all(|(&w, c)| w == u32::from_le_bytes(*c))
    }
}

impl<P: OdmTdpHardwarePort> TxStep for OdmTdpStep<P> {
    fn resource_key(&self) -> ResourceKey {
        ResourceKey::new("ec.odm_tdp")
    }

    fn domain(&self) -> HardwareDomain {
        HardwareDomain::Ec
    }

    fn planned_target(&self) -> ResourceValue {
        Self::encode_state(Some(self.target_odm_mode), &self.target_tdp_channels)
    }

    fn capture_baseline(&self) -> Result<ResourceValue, StepError> {
        let tdp = self.port.read_tdp().map_err(StepError::BaselineError)?;
        let odm = self
            .port
            .read_odm_mode()
            .map_err(StepError::BaselineError)?;
        Ok(Self::encode_state(odm, &tdp))
    }

    fn apply(&self) -> Result<StepApplyOutcome, StepError> {
        // 1st write fails before mutating EC -> safe ApplyError (ConfirmedNotApplied).
        self.port
            .write_tdp(&self.target_tdp_channels)
            .map_err(StepError::ApplyError)?;
        // Subsequent writes fail AFTER EC has already been mutated -> OutcomeUnknown (Timeout).
        self.port
            .write_odm_mode(self.target_odm_mode)
            .map_err(|e| StepError::Timeout(format!("partial odm write after tdp: {e}")))?;
        self.port
            .write_tdp(&self.target_tdp_channels)
            .map_err(|e| StepError::Timeout(format!("partial 2nd tdp write after odm: {e}")))?;
        Ok(StepApplyOutcome::Applied {
            target_value: self.planned_target(),
        })
    }

    fn verify_readback(&self, expected: &ResourceValue) -> Result<(), StepError> {
        let observed_tdp = self
            .port
            .read_tdp()
            .map_err(|e| StepError::Timeout(format!("post-mutation tdp readback failed: {e}")))?;
        let observed_odm = self
            .port
            .read_odm_mode()
            .map_err(|e| StepError::Timeout(format!("post-mutation odm readback failed: {e}")))?;
        let (expected_odm, expected_tdp_chunks) = Self::decode_state_raw(expected)
            .ok_or_else(|| StepError::ApplyError("corrupt expected odm_tdp state".to_string()))?;
        if !Self::tdp_matches_chunks(&observed_tdp, expected_tdp_chunks) {
            return Err(StepError::ReadbackMismatch {
                expected: expected.clone(),
                observed: Self::encode_state(observed_odm, &observed_tdp),
            });
        }
        if let (Some(obs_mode), Some(exp_mode)) = (observed_odm, expected_odm) {
            if obs_mode != exp_mode {
                return Err(StepError::ReadbackMismatch {
                    expected: expected.clone(),
                    observed: Self::encode_state(Some(obs_mode), &observed_tdp),
                });
            }
        }
        Ok(())
    }

    fn compensate(
        &self,
        baseline: &ResourceValue,
        target: &ResourceValue,
        expected_resource_rev: u64,
    ) -> CasOutcome {
        let actual_rev = self.port.current_resource_rev();
        if actual_rev != expected_resource_rev {
            return CasOutcome::StaleRev { actual_rev };
        }
        if self.port.is_thermal_override_active() {
            let obs_tdp = self.port.read_tdp().unwrap_or_default();
            let obs_odm = self.port.read_odm_mode().ok().flatten();
            return CasOutcome::Conflict {
                observed: Self::encode_state(obs_odm, &obs_tdp),
            };
        }
        let Some((base_odm, base_tdp_chunks)) = Self::decode_state_raw(baseline) else {
            return CasOutcome::Failed("invalid baseline encoding".to_string());
        };
        let Some((target_odm, target_tdp_chunks)) = Self::decode_state_raw(target) else {
            return CasOutcome::Failed("invalid target encoding".to_string());
        };
        let Ok(live_tdp) = self.port.read_tdp() else {
            return CasOutcome::Failed("failed reading live TDP before compensation".to_string());
        };
        let Ok(live_odm) = self.port.read_odm_mode() else {
            return CasOutcome::Failed("failed reading live ODM before compensation".to_string());
        };

        let live_at_base = Self::tdp_matches_chunks(&live_tdp, base_tdp_chunks);
        let odm_at_base = base_odm.is_none_or(|m| live_odm == Some(m));
        if live_at_base && odm_at_base {
            return CasOutcome::AlreadyBaseline;
        }
        let odm_conflict =
            matches!((live_odm, target_odm), (Some(l), Some(t)) if l != t && Some(l) != base_odm);
        if (!live_at_base && !Self::tdp_matches_chunks(&live_tdp, target_tdp_chunks))
            || odm_conflict
        {
            return CasOutcome::Conflict {
                observed: Self::encode_state(live_odm, &live_tdp),
            };
        }
        if let Some(mode) = base_odm {
            if let Err(e) = self.port.write_odm_mode(mode) {
                return CasOutcome::Failed(e);
            }
        }
        let base_tdp: Vec<u32> = base_tdp_chunks
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        if let Err(e) = self.port.write_tdp(&base_tdp) {
            return CasOutcome::Failed(e);
        }
        // Readback verification after rollback (`M16 §1.5`, `C04`).
        let Ok(post_tdp) = self.port.read_tdp() else {
            return CasOutcome::Failed("post-rollback TDP readback failed".to_string());
        };
        if post_tdp != base_tdp {
            return CasOutcome::Failed("post-rollback readback mismatch".to_string());
        }
        if let Some(mode) = base_odm {
            let Ok(post_odm) = self.port.read_odm_mode() else {
                return CasOutcome::Failed("post-rollback ODM readback failed".to_string());
            };
            if post_odm != Some(mode) {
                return CasOutcome::Failed("post-rollback readback mismatch".to_string());
            }
        }
        CasOutcome::Swapped
    }

    fn reconcile_with_winner(
        &self,
        _winner_gen: u64,
        _baseline: &ResourceValue,
    ) -> Result<(), StepError> {
        Ok(())
    }
}
