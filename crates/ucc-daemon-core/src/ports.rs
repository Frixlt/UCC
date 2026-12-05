// SPDX-License-Identifier: GPL-3.0-or-later
//! Hardware & domain command dispatch port (`ActionHardwarePort`) for `ActionExecutor` (`M16.PORTS`,
//! issues #34 and #35).
//!
//! Ensures hardware-backed `CoreCommand` variants never report `ActionOutcome::Applied` or publish
//! synthetic `Observation::write_through` values until a bound production or test hardware port
//! confirms the underlying operation.

use serde_json::Value;
use ucc_contracts::{
    ActionError, ActionErrorCode, AuthContext, CoreCommand, LeaseSpec, SessionIdentity,
};

/// Hardware & domain execution port injected into [`crate::ActionExecutor`] (`M16.PORTS`).
///
/// Implementations (e.g., `uccd` facade wiring or deterministic recording mocks in tests) perform
/// real hardware I/O or config/domain mutations and return `Ok(...)` only when the operation has
/// been confirmed according to its contract.
pub trait ActionHardwarePort: Send + Sync {
    /// Applies display backlight brightness (`0..=100` %).
    fn set_display_brightness(&self, percent: u8) -> Result<(), ActionError> {
        let _ = percent;
        Err(unbound_error("core.display.set_brightness"))
    }

    /// Enables or disables the hardware webcam switch.
    fn set_webcam(&self, enabled: bool) -> Result<(), ActionError> {
        let _ = enabled;
        Err(unbound_error("core.display.set_webcam"))
    }

    /// Enables or disables the hardware Fn-Lock switch.
    fn set_fn_lock_status(&self, enabled: bool) -> Result<(), ActionError> {
        let _ = enabled;
        Err(unbound_error("core.display.set_fn_lock"))
    }

    /// Applies a temporary profile (`SetTempProfile`) to hardware before `StateStore` converges.
    fn apply_temp_profile(&self, profile_id: &str) -> Result<(), ActionError> {
        let _ = profile_id;
        Err(unbound_error("core.profile.set_temp"))
    }

    /// Restores the base profile after temporary profile leases are revoked (`ClearTempProfile`).
    fn clear_temp_profile(&self) -> Result<(), ActionError> {
        Err(unbound_error("core.profile.clear_temp"))
    }

    /// Executes any of the 24 hardware/config domain `CoreCommand` variants (profiles, fan curves,
    /// charging, keyboard/lightbar, water cooler, NVIDIA power offset, MUX boot mode, power
    /// requests/settings) after `ActionExecutor` has enforced pre-auth, safety, privilege,
    /// `ReadOnlyPreview`, idempotency, and lifecycle/ownership gates.
    fn execute_domain_command(
        &self,
        cmd: &CoreCommand,
        auth: &AuthContext,
        session: Option<&SessionIdentity>,
        lease: Option<&LeaseSpec>,
        now_awake_ns: u64,
    ) -> Result<Value, ActionError> {
        let _ = (auth, session, lease, now_awake_ns);
        Err(unbound_error(
            ucc_contracts::ActionPayload::Core(cmd.clone()).action_id_str(),
        ))
    }
}

/// Fail-closed default [`ActionHardwarePort`] that rejects every hardware-backed command with
/// [`ActionErrorCode::CapabilityUnavailable`].
#[derive(Debug, Default, Clone, Copy)]
pub struct UnboundHardwarePort;

impl ActionHardwarePort for UnboundHardwarePort {}

fn unbound_error(action_id: &str) -> ActionError {
    ActionError::non_retryable(
        ActionErrorCode::CapabilityUnavailable,
        format!("action '{action_id}' requires hardware controller binding in facade"),
    )
}
