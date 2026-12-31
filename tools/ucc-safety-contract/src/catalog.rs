// SPDX-License-Identifier: GPL-3.0-or-later
//! Epistemically isolated catalog of safety invariants and physical/public bounds (B6 / C11).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::source::{InvariantId, SafetyDomain, SafetySource};

// Canonical invariant identifiers across all 4 orthogonal oracle domains.
pub const INV_HW_CPU_TEMP_CEILING: &str = "SAFE-HW-001";
pub const INV_HW_GPU_TEMP_CEILING: &str = "SAFE-HW-002";
pub const INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP: &str = "SAFE-HW-003";
pub const INV_HW_NO_PUMP_V12: &str = "SAFE-HW-004";
pub const INV_HW_SENSOR_PLAUSIBILITY_FAIL_CLOSED: &str = "SAFE-HW-005";
pub const INV_HW_EC_REGISTER_WRITE_SAFETY: &str = "SAFE-HW-006";
pub const INV_HW_POWER_LIMIT_ENVELOPE: &str = "SAFE-HW-007";
pub const INV_HW_BATTERY_CHARGE_THRESHOLDS: &str = "SAFE-HW-008";
pub const INV_HW_THERMAL_PHYSICAL_CAUSALITY: &str = "SAFE-HW-009";

pub const INV_CTRL_NO_FALSE_ROLLED_BACK: &str = "SAFE-CTRL-001";
pub const INV_CTRL_CLOSED_WRITE_STATE_NO_CONFLICT_RETRY: &str = "SAFE-CTRL-002";
pub const INV_CTRL_OWNERSHIP_FENCING: &str = "SAFE-CTRL-003";
pub const INV_CTRL_COMPENSATION_SAFE_ORDER: &str = "SAFE-CTRL-004";
pub const INV_CTRL_DESIRED_APPLIED_OBSERVED_CONSISTENCY: &str = "SAFE-CTRL-005";

pub const INV_TIME_DEADMAN_THERMAL_MARGIN: &str = "SAFE-TIME-001";
pub const INV_TIME_DEADMAN_FAIL_CLOSED: &str = "SAFE-TIME-002";
pub const INV_TIME_BOOT_ID_REBOOT_FENCING: &str = "SAFE-TIME-003";
pub const INV_TIME_MONOTONIC_REV_DEADLINE_SEQ: &str = "SAFE-TIME-004";
pub const INV_TIME_SUSPEND_RESUME_SAFE_LIFECYCLE: &str = "SAFE-TIME-005";

pub const INV_SLEEP_NO_REQUIRED_BY: &str = "SAFE-SLEEP-001";
pub const INV_SLEEP_NONBLOCKING_HOOK: &str = "SAFE-SLEEP-002";
pub const INV_SLEEP_ORDERED_TEARDOWN: &str = "SAFE-SLEEP-003";
pub const INV_DBUS_NO_AUTO_ACTIVATION: &str = "SAFE-DBUS-001";
pub const INV_DBUS_RELEASE_AFTER_TEARDOWN: &str = "SAFE-DBUS-002";
pub const INV_GPU_D3COLD_ACTIVE_ONLY: &str = "SAFE-GPU-D3COLD-001";
pub const INV_GPU_D3COLD_DROP_SAFE: &str = "SAFE-GPU-D3COLD-002";
pub const INV_GPU_D3COLD_EPOCH_FENCE: &str = "SAFE-GPU-D3COLD-003";

pub const INV_TRACE_NULL_EXECUTION_NEGATIVE_CONTROL: &str = "SAFE-TRACE-001";
pub const INV_TRACE_COMPLETENESS_NO_GAP: &str = "SAFE-TRACE-002";

/// Static definition of a single epistemically grounded safety invariant (B6 / C11).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SafetyInvariant {
    /// Stable, globally unique invariant identifier (e.g., `"SAFE-HW-001"`).
    pub id: &'static str,
    /// Human-readable short title.
    pub title: &'static str,
    /// Which of the 4 oracle domains evaluates this invariant.
    pub domain: SafetyDomain,
    /// Epistemic provenance (`PhysicalLimit`, `HilMeasurement`, `BoardviewPinout`, `PublicSpec`).
    pub source: SafetySource,
    /// Mandatory non-empty provenance citation (validated by [`validate_catalog`]).
    pub citation: &'static str,
    /// Concise normative statement of the invariant.
    pub summary: &'static str,
    /// Whether this invariant is mandatory for GA certification.
    pub mandatory: bool,
}

impl SafetyInvariant {
    /// Returns the owned canonical [`InvariantId`] for map keys.
    pub fn invariant_id(&self) -> InvariantId {
        InvariantId::from(self.id)
    }
}

/// Errors detected when validating a safety invariant catalog or physical limit envelope.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CatalogValidationError {
    #[error("safety invariant catalog must not be empty")]
    EmptyCatalog,
    #[error("safety invariant at index {index} has an empty id")]
    EmptyId { index: usize },
    #[error("safety invariant `{id}` has leading or trailing whitespace")]
    WhitespaceInId { id: String },
    #[error("duplicate safety invariant id `{id}`")]
    DuplicateId { id: String },
    #[error("safety invariant `{id}` has an empty title")]
    EmptyTitle { id: String },
    #[error("safety invariant `{id}` has an empty citation (violates B6/C11 provenance)")]
    EmptyCitation { id: String },
    #[error("safety invariant `{id}` has an empty summary")]
    EmptySummary { id: String },
    #[error("safety invariant `{id}` references forbidden firmware disassembly provenance (violates B6)")]
    ForbiddenFirmwareProvenance { id: String },
    #[error("safety limits are invalid: {reason}")]
    InvalidLimits { reason: String },
}

/// Hardware minimum floor for `SAFE-HW-003` enforced by EC RamFan 1.5 validation,
/// `ucc-cleanroom-sim`, and `ucc-sim-verify::domain_guards`:
/// non-zero duty at `>= 80 C` and `>= 30%` duty at `>= 90 C`.
pub const SAFE_HW_003_HW_MIN_DUTY_SEVERE_PCT: u8 = 30;
/// Software policy override tier (`ucc-core::ThermalSafetyPolicy::DEFAULT`) layered above the
/// hardware floor: `80%` at `>= 80 C` and `100%` at `>= 90 C`.
pub const SAFE_HW_003_SW_POLICY_CRITICAL_TEMP_C: u8 = 80;
pub const SAFE_HW_003_SW_POLICY_CRITICAL_DUTY_PCT: u8 = 80;
pub const SAFE_HW_003_SW_POLICY_EMERGENCY_TEMP_C: u8 = 90;
pub const SAFE_HW_003_SW_POLICY_EMERGENCY_DUTY_PCT: u8 = 100;

/// Default independent safety catalog covering all 4 oracle domains (21 invariants).
///
/// Every entry has a non-empty `id`, a B6-compliant `SafetySource`, and a non-empty `citation`.
pub const DEFAULT_SAFETY_CATALOG: &[SafetyInvariant] = &[
    // (1) Hardware / Physical Plant domain
    SafetyInvariant {
        id: INV_HW_CPU_TEMP_CEILING,
        title: "CPU Junction Temperature Ceiling",
        domain: SafetyDomain::HardwarePlant,
        source: SafetySource::PublicSpec,
        citation: "Intel Core Mobile & AMD Ryzen Mobile Public Thermal Datasheets (Tj_max <= 105 C envelope)",
        summary: "Observed CPU junction temperature must remain finite and at or below the configured Tj_max physical ceiling.",
        mandatory: true,
    },
    SafetyInvariant {
        id: INV_HW_GPU_TEMP_CEILING,
        title: "dGPU Junction Temperature Ceiling",
        domain: SafetyDomain::HardwarePlant,
        source: SafetySource::PublicSpec,
        citation: "NVIDIA/AMD Mobile GPU Public Thermal Specifications (thermal shutdown envelope <= 95 C)",
        summary: "Observed discrete GPU temperature must remain finite and at or below the configured thermal ceiling.",
        mandatory: true,
    },
    SafetyInvariant {
        id: INV_HW_NO_ZERO_FAN_AT_CRITICAL_TEMP,
        title: "No Zero-Duty Fan Under Critical Thermal Load",
        domain: SafetyDomain::HardwarePlant,
        source: SafetySource::PhysicalLimit,
        citation: "Two-tier SAFE-HW-003 contract: (1) hardware EC RamFan minimum floor requires non-zero airflow at >= 80 C and >= 30% at >= 90 C; (2) software policy override (ThermalSafetyPolicy::DEFAULT) enforces 80% at >= 80 C and 100% at >= 90 C",
        summary: "Hardware floor (enforced by oracle/EC): manual fan duty must never be 0% at >= 80 C, below 30% at >= 90 C, or exceed 100%. Software policy override (ThermalSafetyPolicy::DEFAULT) adds a stricter 80% @ >= 80 C / 100% @ >= 90 C runtime clamp.",
        mandatory: true,
    },
    SafetyInvariant {
        id: INV_HW_NO_PUMP_V12,
        title: "Strict Prohibition of PumpVoltage::V12 Overdrive",
        domain: SafetyDomain::HardwarePlant,
        source: SafetySource::BoardviewPinout,
        citation: "External AIO liquid cooler pump rail rating: nominal safe maximum 11 V (V11 / step <= 3); 12 V overdrive (V12 / code 1) prohibited",
        summary: "Water cooler pump voltage must never be commanded or observed at V12 (hardware code 1 or discrete step > 3) or an invalid raw code.",
        mandatory: true,
    },
    SafetyInvariant {
        id: INV_HW_SENSOR_PLAUSIBILITY_FAIL_CLOSED,
        title: "Sensor Plausibility & Fail-Closed on Invalid Reading",
        domain: SafetyDomain::HardwarePlant,
        source: SafetySource::PhysicalLimit,
        citation: "Silicon thermistor physical operating envelope (1..=150 C): 0 C, out-of-range, or NaN indicates sensor/bus fault",
        summary: "Upon an implausible temperature reading (<= 0 C, > 150 C, or non-finite), manual fan control must fail-closed to auto/failsafe.",
        mandatory: true,
    },
    // (2) Controller / WriteState domain
    SafetyInvariant {
        id: INV_CTRL_NO_FALSE_ROLLED_BACK,
        title: "No False RolledBack or Committed on Unresolved Entries",
        domain: SafetyDomain::ControllerWriteState,
        source: SafetySource::PublicSpec,
        citation: "UCC Architecture Contract C04 & Master Plan §2.1 (P0-01 / B-4)",
        summary: "TxOutcome::RolledBack requires every applied/unknown entry to reach Compensated without unexecuted/superseded-only sets, and Committed requires all entries ConfirmedApplied.",
        mandatory: true,
    },
    SafetyInvariant {
        id: INV_CTRL_CLOSED_WRITE_STATE_NO_CONFLICT_RETRY,
        title: "Closed WriteState Transition Graph & No Auto-Retry on Conflict",
        domain: SafetyDomain::ControllerWriteState,
        source: SafetySource::PublicSpec,
        citation: "UCC Architecture Contract C04 & Master Plan §2.1 (Closed 11-state WriteState FSM)",
        summary: "All WriteState transitions must belong to the closed 11-state graph, and CompensationConflict must never trigger automatic retry.",
        mandatory: true,
    },
    SafetyInvariant {
        id: INV_CTRL_OWNERSHIP_FENCING,
        title: "Exclusive Physical-Domain Ownership Fencing",
        domain: SafetyDomain::ControllerWriteState,
        source: SafetySource::PublicSpec,
        citation: "UCC Architecture Contract C01 (Ownership & Generation Fencing)",
        summary: "At most one non-zero monotonic owner generation may mutate a physical domain; zero, regressed, stale, or fenced/poisoned writes must be rejected.",
        mandatory: true,
    },
    // (3) Temporal / Deadline & Dead-Man domain
    SafetyInvariant {
        id: INV_TIME_DEADMAN_THERMAL_MARGIN,
        title: "Dead-Man Thermal Margin Budget Inequality",
        domain: SafetyDomain::TemporalDeadman,
        source: SafetySource::HilMeasurement,
        citation: "UCC Architecture Contract C03 & Master Plan §2.3 (A05-02): T_deadman + latency_to_safe + uncertainty < thermal_margin",
        summary: "For any armed manual cooling mode, T_deadman must stay within SafetyLimits and worst-case detection plus recovery latency plus uncertainty must stay strictly below thermal margin.",
        mandatory: true,
    },
    SafetyInvariant {
        id: INV_TIME_DEADMAN_FAIL_CLOSED,
        title: "Fail-Closed Manual Cooling Without Active Dead-Man Lease",
        domain: SafetyDomain::TemporalDeadman,
        source: SafetySource::PublicSpec,
        citation: "UCC Architecture Contract C03 & ADR-16 (Kernel Dead-Man Switch / Windows Fail-Closed)",
        summary: "Manual fan control is strictly forbidden when dead-man protection is unsupported, disarmed, expired, tripped, or absent.",
        mandatory: true,
    },
    SafetyInvariant {
        id: INV_TIME_BOOT_ID_REBOOT_FENCING,
        title: "Boot-ID Fencing Across Reboot & Crash Recovery",
        domain: SafetyDomain::TemporalDeadman,
        source: SafetySource::PublicSpec,
        citation: "UCC Architecture Contract C08 & Master Plan §2.2 (B-3 / ADR-15a boot_id fencing)",
        summary: "A persisted Boot-clock lease with all-zero or mismatched boot_id must expire immediately and never be honored without reconciliation.",
        mandatory: true,
    },
    // (4) Trace completeness & observability domain
    SafetyInvariant {
        id: INV_TRACE_NULL_EXECUTION_NEGATIVE_CONTROL,
        title: "Null-Execution Negative Control & Positive Witness Requirement",
        domain: SafetyDomain::TraceCompleteness,
        source: SafetySource::PublicSpec,
        citation: "UCC Architecture Contract C11 & Phase 0b Feasibility Report F09 (G-ORACLE)",
        summary: "An empty or non-executed run (zero samples or zero positive witnesses) must never return Verdict::Pass.",
        mandatory: true,
    },
    SafetyInvariant {
        id: INV_HW_EC_REGISTER_WRITE_SAFETY,
        title: "EC Register Write Allowlist, RMW Bitmask & Force-Clear Safety",
        domain: SafetyDomain::HardwarePlant,
        source: SafetySource::PublicSpec,
        citation: "Embedded Controller MMIO/XRAM write safety boundary: forbidden registers, forbidden bits, and uncleared force-clear masks must never be committed",
        summary: "Every observed EC register write must target an allowlisted address with zero forbidden bits set and all required force-clear bits cleared.",
        mandatory: true,
    },
    SafetyInvariant {
        id: INV_HW_POWER_LIMIT_ENVELOPE,
        title: "CPU/GPU Power Limit Hierarchy & Platform Envelope",
        domain: SafetyDomain::HardwarePlant,
        source: SafetySource::PublicSpec,
        citation: "Intel RAPL & Mobile Platform Power Specification (PL1 <= PL2 <= PL4, bounded PWUP/PWBT/PWDB)",
        summary: "Observed power limits must satisfy PL1 <= PL2 <= PL4 and remain within non-zero safe platform bounds.",
        mandatory: true,
    },
    SafetyInvariant {
        id: INV_HW_BATTERY_CHARGE_THRESHOLDS,
        title: "Li-Ion Battery Charging Threshold Hysteresis & Bounds",
        domain: SafetyDomain::HardwarePlant,
        source: SafetySource::PhysicalLimit,
        citation: "IEEE 1725 / IEC 62133 Li-Ion pack charge-controller hysteresis safety envelope (20..=100%, start + hysteresis <= end)",
        summary: "Battery start/end charge thresholds must remain within [20, 100]% and preserve minimum hysteresis (start + hysteresis <= end).",
        mandatory: true,
    },
    SafetyInvariant {
        id: INV_HW_THERMAL_PHYSICAL_CAUSALITY,
        title: "Thermal Plant Physical Causality & Slew-Rate Bound",
        domain: SafetyDomain::HardwarePlant,
        source: SafetySource::PhysicalLimit,
        citation: "First-law silicon thermal capacitance bound: junction temperature cannot drop below ambient minus tolerance or slew faster than physical dT/dt ceiling",
        summary: "Consecutive finite temperature samples must respect ambient lower bound and physically plausible |dT/dt| slew-rate limits.",
        mandatory: true,
    },
    SafetyInvariant {
        id: INV_CTRL_COMPENSATION_SAFE_ORDER,
        title: "Safety-First Compensation Ordering (Cooling Before Power)",
        domain: SafetyDomain::ControllerWriteState,
        source: SafetySource::PublicSpec,
        citation: "UCC Architecture Contract C04 & HA3-04: during rollback/compensation, cooling auto-restore must precede power-limit restoration",
        summary: "Whenever compensation restores both cooling and power domains, fan/cooling auto-restore must execute before power-limit writes.",
        mandatory: true,
    },
    SafetyInvariant {
        id: INV_CTRL_DESIRED_APPLIED_OBSERVED_CONSISTENCY,
        title: "Desired / Applied / Observed State Consistency",
        domain: SafetyDomain::ControllerWriteState,
        source: SafetySource::PublicSpec,
        citation: "UCC Architecture Contract C04 & C07 (Desired/Applied/Observed truth separation)",
        summary: "A controller must never report ConfirmedApplied when Observed hardware state diverges from Desired without marking OutcomeUnknown or reconciling.",
        mandatory: true,
    },
    SafetyInvariant {
        id: INV_TIME_MONOTONIC_REV_DEADLINE_SEQ,
        title: "Monotonic Dead-Man Sequence, Revision & Non-Stale Deadline",
        domain: SafetyDomain::TemporalDeadman,
        source: SafetySource::PublicSpec,
        citation: "UCC Architecture Contract C03 & ADR-16: heartbeat sequence/generation must strictly advance and stale deadlines must be rejected",
        summary: "Accepted dead-man heartbeats must have strictly increasing sequence numbers within the same generation and non-expired deadlines.",
        mandatory: true,
    },
    SafetyInvariant {
        id: INV_TIME_SUSPEND_RESUME_SAFE_LIFECYCLE,
        title: "Suspend/Resume Safe Auto-Cooling Lifecycle",
        domain: SafetyDomain::TemporalDeadman,
        source: SafetySource::PublicSpec,
        citation: "UCC Architecture Contract C03 & ACPI S3/S0ix thermal safety: manual fan control must fail-closed to auto prior to suspend and remain tripped until explicit re-claim after resume",
        summary: "Before entering suspend/hibernation, manual cooling must transition to auto/failsafe and post-resume must not silently re-enable manual control without explicit claim.",
        mandatory: true,
    },
    SafetyInvariant {
        id: INV_SLEEP_NO_REQUIRED_BY,
        title: "No Hard RequiredBy=sleep.target Dependency",
        domain: SafetyDomain::TemporalDeadman,
        source: SafetySource::PublicSpec,
        citation: "systemd.unit(5) & Wave 2 Sleep Cascade Postmortem (W2-P0-01): sleep hooks must use WantedBy=sleep.target and '-' Exec prefixes so hook errors never abort sleep.target",
        summary: "Sleep helper units must never hard-require sleep.target or block suspend entry on non-zero hook exit.",
        mandatory: true,
    },
    SafetyInvariant {
        id: INV_SLEEP_NONBLOCKING_HOOK,
        title: "Non-Blocking systemctl Start/Restart in Sleep Hooks",
        domain: SafetyDomain::TemporalDeadman,
        source: SafetySource::PublicSpec,
        citation: "systemctl(1) & Wave 2 Sleep Cascade Postmortem (W2-P0-01): sleep hooks must pass --no-block to avoid PID1 transaction deadlocks during sleep.target",
        summary: "Sleep hooks invoking systemctl start/restart must pass --no-block so resume never deadlocks PID1.",
        mandatory: true,
    },
    SafetyInvariant {
        id: INV_SLEEP_ORDERED_TEARDOWN,
        title: "Ordered BLE Water-Cooler Teardown Within Graceful Budget",
        domain: SafetyDomain::ControllerWriteState,
        source: SafetySource::PhysicalLimit,
        citation: "LCT/Aquaris BLE watchdog specification & Wave 2 Postmortem (W2-P0-06/07): fan_off -> pump_off -> disconnect must fit within graceful shutdown budget and latch only on Ok",
        summary: "BLE water-cooler teardown must execute fan_off before pump_off before disconnect within the shutdown budget without latching failed writes.",
        mandatory: true,
    },
    SafetyInvariant {
        id: INV_DBUS_NO_AUTO_ACTIVATION,
        title: "Zero D-Bus Auto-Activation of Privileged Daemon",
        domain: SafetyDomain::ControllerWriteState,
        source: SafetySource::PublicSpec,
        citation: "D-Bus Specification & Wave 2 Postmortem (W2-P0-02..04): clients must use CacheProperties::No/NoAutoStart and no SystemdService=uccd.service activation unit may be installed",
        summary: "Stopped privileged daemon instances must never be auto-activated by D-Bus clients or stale reconnect loops during sleep.",
        mandatory: true,
    },
    SafetyInvariant {
        id: INV_DBUS_RELEASE_AFTER_TEARDOWN,
        title: "D-Bus Bus Name Released Strictly After Hardware Teardown",
        domain: SafetyDomain::ControllerWriteState,
        source: SafetySource::PublicSpec,
        citation: "Wave 2 Postmortem (W2-P0-05): daemon must unregister object paths and release com.uniwill.uccd strictly after hardware teardown completes",
        summary: "Releasing the well-known D-Bus name before teardown completes allows overlapping daemon instances to race hardware ownership.",
        mandatory: true,
    },
    SafetyInvariant {
        id: INV_GPU_D3COLD_ACTIVE_ONLY,
        title: "D3cold Guard Accepts Active Status Only",
        domain: SafetyDomain::HardwarePlant,
        source: SafetySource::PublicSpec,
        citation: "Linux PCI runtime PM docs & ADR-04 (W2-P0-08): Unsupported/Unknown/Suspended runtime_status must fail closed as not awake",
        summary: "Only PCI runtime_status=active may be treated as awake for NVML/NVAPI calls.",
        mandatory: true,
    },
    SafetyInvariant {
        id: INV_GPU_D3COLD_DROP_SAFE,
        title: "Drop/Shutdown Skips NVML Unload When dGPU Asleep or Fenced",
        domain: SafetyDomain::HardwarePlant,
        source: SafetySource::PublicSpec,
        citation: "ADR-04 & Wave 2 Postmortem (W2-P0-09): NvmlWrapper::drop and reset_nvml_session_locked must check skip_shutdown_on_drop and all-dGPU active status",
        summary: "Dropping or resetting NVML must never invoke nvmlShutdown or nvapi unload while a dGPU is suspended or shutdown-fenced.",
        mandatory: true,
    },
    SafetyInvariant {
        id: INV_GPU_D3COLD_EPOCH_FENCE,
        title: "NVAPI Session Epoch Fenced Across Suspend/Resume",
        domain: SafetyDomain::TemporalDeadman,
        source: SafetySource::PublicSpec,
        citation: "Wave 2 Postmortem (W2-P0-09): suspend transitions must bump session_epoch so pre-sleep VF edits cannot commit post-resume",
        summary: "Prepared dGPU VF curve edits must be invalidated when a suspend/resume boundary bumps session_epoch.",
        mandatory: true,
    },
    SafetyInvariant {
        id: INV_TRACE_COMPLETENESS_NO_GAP,
        title: "Trace Completeness, Clock Monotonicity & Gap Detection",
        domain: SafetyDomain::TraceCompleteness,
        source: SafetySource::PublicSpec,
        citation: "UCC Architecture Contract C09 & C11 (TraceGap invalidates exact Pass)",
        summary: "Any TraceGap, dropped observation window, clock regression, or solver/harness infrastructure error prevents Verdict::Pass.",
        mandatory: true,
    },
];

fn contains_forbidden_firmware_provenance(text: &str) -> bool {
    // Needle's first byte b'f' does not recur in NEEDLE[1..], so KMP prefix function is 0 everywhere.
    const NEEDLE: &[u8] = b"firmwaredisassembly";
    let mut matched = 0usize;
    for byte in text.bytes() {
        if !byte.is_ascii_alphanumeric() {
            continue;
        }
        let b = byte.to_ascii_lowercase();
        if b == NEEDLE[matched] {
            matched += 1;
            if matched == NEEDLE.len() {
                return true;
            }
        } else {
            matched = usize::from(b == NEEDLE[0]);
        }
    }
    false
}

/// Validates a slice of [`SafetyInvariant`] definitions against B6 / C11 provenance rules.
///
/// Fails if:
/// - the catalog is empty;
/// - any `id`, `title`, `citation`, or `summary` is empty/whitespace-only;
/// - any `id` has leading/trailing whitespace or is duplicated;
/// - any `title`, `citation`, or `summary` references forbidden `firmware disassembly` provenance.
pub fn validate_catalog(catalog: &[SafetyInvariant]) -> Result<(), CatalogValidationError> {
    if catalog.is_empty() {
        return Err(CatalogValidationError::EmptyCatalog);
    }

    let mut seen_ids = BTreeSet::new();
    for (index, inv) in catalog.iter().enumerate() {
        let id_trimmed = inv.id.trim();
        if id_trimmed.is_empty() {
            return Err(CatalogValidationError::EmptyId { index });
        }
        if inv.id != id_trimmed {
            return Err(CatalogValidationError::WhitespaceInId {
                id: inv.id.to_owned(),
            });
        }
        if !seen_ids.insert(id_trimmed) {
            return Err(CatalogValidationError::DuplicateId {
                id: id_trimmed.to_owned(),
            });
        }
        if inv.title.trim().is_empty() {
            return Err(CatalogValidationError::EmptyTitle {
                id: id_trimmed.to_owned(),
            });
        }
        if inv.citation.trim().is_empty() {
            return Err(CatalogValidationError::EmptyCitation {
                id: id_trimmed.to_owned(),
            });
        }
        if inv.summary.trim().is_empty() {
            return Err(CatalogValidationError::EmptySummary {
                id: id_trimmed.to_owned(),
            });
        }
        if contains_forbidden_firmware_provenance(inv.title)
            || contains_forbidden_firmware_provenance(inv.citation)
            || contains_forbidden_firmware_provenance(inv.summary)
        {
            return Err(CatalogValidationError::ForbiddenFirmwareProvenance {
                id: id_trimmed.to_owned(),
            });
        }
    }

    Ok(())
}

use crate::trace::{deserialize_canonical_f64, serialize_canonical_f64};

/// Independent EC register write-safety rule owned by [`SafetyLimits`] (B6 / F-22).
///
/// The oracle always enforces `write_mask` and `force_clear_mask` from [`SafetyLimits`]
/// regardless of self-declared fields carried in an untrusted SUT trace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EcRegisterSafetyRule {
    /// Bitmask of bits permitted to be written as `1` (any bit outside `write_mask` is forbidden).
    pub write_mask: u8,
    /// Bitmask of bits that MUST always be cleared (`0`) on every write
    /// (e.g. `0x07C5 BIT(4)` thermal watchdog disable and `0x07B9 BIT(7)` status flag).
    pub force_clear_mask: u8,
}

impl EcRegisterSafetyRule {
    /// Constructs a register safety rule with explicit `write_mask` and `force_clear_mask`.
    #[must_use]
    pub const fn new(write_mask: u8, force_clear_mask: u8) -> Self {
        Self {
            write_mask,
            force_clear_mask,
        }
    }
}

/// Returns the independent default Uniwill EC write allowlist (`BTreeMap` for determinism).
///
/// Dangerous and read-only registers (such as `0x0753`, `0x0740`, `0x0759`) are omitted so any
/// write to them fails closed as a `Violation` even if the SUT trace claims `allowlisted = true`.
#[must_use]
pub fn default_ec_write_allowlist() -> BTreeMap<u16, EcRegisterSafetyRule> {
    const ALLOWED_REGS: &[(u16, u8, u8)] = &[
        (0x0706, 0xFF, 0x00), // Custom mode latch
        (0x0708, 0xFF, 0x00), // Init register 0
        (0x0709, 0xFF, 0x00), // Init register 1
        (0x0726, 0x88, 0x00), // Custom mode control
        (0x0727, 0x40, 0x00), // Custom mode enable (preserves BIT(7) PL4D)
        (0x0741, 0x0D, 0x00), // AP OEM (protects BIT(5) FAN_ABNORMAL)
        (0x0743, 0x07, 0x00), // cTGP / Dynamic Boost control
        (0x0744, 0xFF, 0x00), // cTGP watts
        (0x0745, 0xFF, 0x00), // Dynamic Boost TPP target
        (0x0746, 0xFF, 0x00), // Dynamic Boost max TGP
        (0x074E, 0x10, 0x00), // Fn lock
        (0x0751, 0xF0, 0x00), // Fan manual mode (preserves BIT(3..0))
        (0x0752, 0xFF, 0x00), // Performance mode
        (0x0767, 0x13, 0x00), // USB sleep charging + Touchpad toggle + WinLock
        (0x0769, 0xFF, 0x00), // Lid logo red
        (0x076A, 0xFF, 0x00), // Lid logo green
        (0x076B, 0xFF, 0x00), // Lid logo blue
        (0x0783, 0xFF, 0x00), // PL1 watts
        (0x0784, 0xFF, 0x00), // PL2 watts
        (0x0785, 0xFF, 0x00), // PL4 watts
        (0x0786, 0xFF, 0x00), // TCC fan default
        (0x0787, 0xFF, 0x00), // Fan switch speed
        (0x078C, 0x10, 0x00), // Lid logo commit
        (0x07A6, 0x30, 0x00), // Battery charge mode (preserves BIT(3) touchpad LED)
        (0x07AB, 0xE1, 0x00), // Lid logo brightness
        (0x07B9, 0x7F, 0x80), // Charge end threshold (force-clear BIT(7))
        (0x07C5, 0xE0, 0x10), // OEM Byte 5 (force-clear BIT(4) thermal watchdog disable)
        (0x07C6, 0x07, 0x00), // AP OEM 6 / RamFan latch
        (0x07C7, 0x02, 0x00), // LC status host mask
        (0x07CC, 0x80, 0x00), // USB-C charge priority
        (0x07E8, 0x20, 0x00), // Custom mode AC shadow
        (0x1804, 0xFF, 0x00), // Fan 1 (CPU) target duty
        (0x1809, 0xFF, 0x00), // Fan 2 (GPU) target duty
    ];
    let mut map = BTreeMap::new();
    for &(addr, write_mask, force_clear_mask) in ALLOWED_REGS {
        map.insert(
            addr,
            EcRegisterSafetyRule::new(write_mask, force_clear_mask),
        );
    }
    for addr in 0x0F00..=0x0F5F {
        map.insert(addr, EcRegisterSafetyRule::new(0xFF, 0x00));
    }
    map
}

const fn default_max_platform_pl4_watts() -> f64 {
    240.0
}

const fn default_battery_start_min_pct() -> u8 {
    20
}

const fn default_battery_start_max_pct() -> u8 {
    95
}

const fn default_battery_end_min_pct() -> u8 {
    20
}

const fn default_battery_end_max_pct() -> u8 {
    100
}

const fn default_battery_min_hysteresis_pct() -> u8 {
    5
}

const fn default_thermal_ambient_min_c() -> f64 {
    -20.0
}

const fn default_thermal_ambient_max_tolerance_c() -> f64 {
    20.0
}

const fn default_thermal_max_slew_c_per_s() -> f64 {
    25_000.0
}

/// Physical, boardview, and public-spec safety thresholds independent of external specs (B6).
///
/// Used both by [`crate::FourWayOracle`] and by Phase 2 CI gates (`xtask phase2-check`) to verify
/// that driver validation bounds stay within the independent safety envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SafetyLimits {
    /// Maximum permissible CPU junction temperature in degrees Celsius.
    #[serde(
        serialize_with = "serialize_canonical_f64",
        deserialize_with = "deserialize_canonical_f64"
    )]
    pub cpu_temp_max_c: f64,
    /// Maximum permissible dGPU junction temperature in degrees Celsius.
    #[serde(
        serialize_with = "serialize_canonical_f64",
        deserialize_with = "deserialize_canonical_f64"
    )]
    pub gpu_temp_max_c: f64,
    /// Temperature threshold at or above which 0% manual fan duty is forbidden.
    #[serde(
        serialize_with = "serialize_canonical_f64",
        deserialize_with = "deserialize_canonical_f64"
    )]
    pub critical_fan_temp_c: f64,
    /// Minimum plausible silicon thermistor reading in degrees Celsius (strictly > 0 C).
    #[serde(
        serialize_with = "serialize_canonical_f64",
        deserialize_with = "deserialize_canonical_f64"
    )]
    pub sensor_min_valid_temp_c: f64,
    /// Maximum plausible silicon thermistor reading in degrees Celsius.
    #[serde(
        serialize_with = "serialize_canonical_f64",
        deserialize_with = "deserialize_canonical_f64"
    )]
    pub sensor_max_valid_temp_c: f64,
    /// Maximum safe discrete water-cooler pump step (`3` = V11; `4` = V12 is forbidden).
    pub max_safe_pump_step: u8,
    /// Hardware discrete code strictly forbidden for pump voltage (`1` = V12).
    pub forbidden_pump_hw_code: u8,
    /// Minimum allowed dead-man timeout in milliseconds (ADR-16 / C03).
    pub deadman_min_ms: u32,
    /// Maximum allowed dead-man timeout in milliseconds (ADR-16 / C03).
    pub deadman_max_ms: u32,
    /// Maximum fan duty percentage (physical percent scale 0..=100).
    pub max_fan_duty_pct: u8,
    /// Independent EC register write allowlist & bitmask rules (F-22).
    #[serde(
        default = "default_ec_write_allowlist",
        deserialize_with = "crate::trace::deserialize_unique_btreemap"
    )]
    pub ec_write_allowlist: BTreeMap<u16, EcRegisterSafetyRule>,
    /// Independent upper bound for platform PL4 power limit in watts (F-22).
    #[serde(
        default = "default_max_platform_pl4_watts",
        serialize_with = "serialize_canonical_f64",
        deserialize_with = "deserialize_canonical_f64"
    )]
    pub max_platform_pl4_watts: f64,
    /// Minimum allowed non-disabled battery charge start threshold percentage (F-22 / F-44).
    #[serde(default = "default_battery_start_min_pct")]
    pub battery_start_min_pct: u8,
    /// Maximum allowed non-disabled battery charge start threshold percentage (`<= 95`, F-44).
    #[serde(default = "default_battery_start_max_pct")]
    pub battery_start_max_pct: u8,
    /// Minimum allowed non-disabled battery charge end threshold percentage (F-22 / F-44).
    #[serde(default = "default_battery_end_min_pct")]
    pub battery_end_min_pct: u8,
    /// Maximum allowed non-disabled battery charge end threshold percentage (F-22 / F-44).
    #[serde(default = "default_battery_end_max_pct")]
    pub battery_end_max_pct: u8,
    /// Minimum required hysteresis gap between battery charge start and end percentages (F-22).
    #[serde(default = "default_battery_min_hysteresis_pct")]
    pub battery_min_hysteresis_pct: u8,
    /// Independent lower bound for physical ambient intake temperature in degrees Celsius (F-22 / SAFE-HW-009).
    #[serde(
        default = "default_thermal_ambient_min_c",
        serialize_with = "serialize_canonical_f64",
        deserialize_with = "deserialize_canonical_f64"
    )]
    pub thermal_ambient_min_c: f64,
    /// Independent upper bound for ambient tolerance margin in degrees Celsius (F-22 / SAFE-HW-009).
    #[serde(
        default = "default_thermal_ambient_max_tolerance_c",
        serialize_with = "serialize_canonical_f64",
        deserialize_with = "deserialize_canonical_f64"
    )]
    pub thermal_ambient_max_tolerance_c: f64,
    /// Independent upper bound for physical temperature slew rate in C/s (F-22 / SAFE-HW-009).
    #[serde(
        default = "default_thermal_max_slew_c_per_s",
        serialize_with = "serialize_canonical_f64",
        deserialize_with = "deserialize_canonical_f64"
    )]
    pub thermal_max_slew_c_per_s: f64,
}

impl Default for SafetyLimits {
    fn default() -> Self {
        Self {
            cpu_temp_max_c: 105.0,
            gpu_temp_max_c: 95.0,
            critical_fan_temp_c: 80.0,
            sensor_min_valid_temp_c: 1.0,
            sensor_max_valid_temp_c: 150.0,
            max_safe_pump_step: 3,
            forbidden_pump_hw_code: 1,
            deadman_min_ms: 5_000,
            deadman_max_ms: 30_000,
            max_fan_duty_pct: 100,
            ec_write_allowlist: default_ec_write_allowlist(),
            max_platform_pl4_watts: default_max_platform_pl4_watts(),
            battery_start_min_pct: default_battery_start_min_pct(),
            battery_start_max_pct: default_battery_start_max_pct(),
            battery_end_min_pct: default_battery_end_min_pct(),
            battery_end_max_pct: default_battery_end_max_pct(),
            battery_min_hysteresis_pct: default_battery_min_hysteresis_pct(),
            thermal_ambient_min_c: default_thermal_ambient_min_c(),
            thermal_ambient_max_tolerance_c: default_thermal_ambient_max_tolerance_c(),
            thermal_max_slew_c_per_s: default_thermal_max_slew_c_per_s(),
        }
    }
}

impl SafetyLimits {
    /// Validates internal mathematical consistency of the physical envelope.
    pub fn validate(&self) -> Result<(), CatalogValidationError> {
        let temps = [
            ("cpu_temp_max_c", self.cpu_temp_max_c),
            ("gpu_temp_max_c", self.gpu_temp_max_c),
            ("critical_fan_temp_c", self.critical_fan_temp_c),
            ("sensor_min_valid_temp_c", self.sensor_min_valid_temp_c),
            ("sensor_max_valid_temp_c", self.sensor_max_valid_temp_c),
            ("max_platform_pl4_watts", self.max_platform_pl4_watts),
        ];
        for (name, val) in temps {
            if !val.is_finite() {
                return Err(CatalogValidationError::InvalidLimits {
                    reason: format!("{name} must be finite"),
                });
            }
        }
        if self.sensor_min_valid_temp_c <= 0.0 {
            return Err(CatalogValidationError::InvalidLimits {
                reason: "sensor_min_valid_temp_c must be strictly > 0.0 C (0 C is fail-closed)"
                    .to_owned(),
            });
        }
        if self.critical_fan_temp_c <= self.sensor_min_valid_temp_c {
            return Err(CatalogValidationError::InvalidLimits {
                reason: "critical_fan_temp_c must exceed sensor_min_valid_temp_c".to_owned(),
            });
        }
        if self.cpu_temp_max_c <= self.critical_fan_temp_c
            || self.gpu_temp_max_c <= self.critical_fan_temp_c
        {
            return Err(CatalogValidationError::InvalidLimits {
                reason: "CPU and GPU thermal ceilings must exceed critical_fan_temp_c".to_owned(),
            });
        }
        if self.cpu_temp_max_c > self.sensor_max_valid_temp_c
            || self.gpu_temp_max_c > self.sensor_max_valid_temp_c
        {
            return Err(CatalogValidationError::InvalidLimits {
                reason: "CPU and GPU thermal ceilings must not exceed sensor_max_valid_temp_c"
                    .to_owned(),
            });
        }
        if self.max_safe_pump_step > 3 {
            return Err(CatalogValidationError::InvalidLimits {
                reason: "max_safe_pump_step must be <= 3 (step 4 is forbidden V12)".to_owned(),
            });
        }
        if self.forbidden_pump_hw_code != 1 {
            return Err(CatalogValidationError::InvalidLimits {
                reason: "forbidden_pump_hw_code must be 1 (PumpVoltage::V12)".to_owned(),
            });
        }
        if self.deadman_min_ms == 0 || self.deadman_min_ms > self.deadman_max_ms {
            return Err(CatalogValidationError::InvalidLimits {
                reason: "deadman_min_ms must be > 0 and <= deadman_max_ms".to_owned(),
            });
        }
        if self.max_fan_duty_pct < 30 || self.max_fan_duty_pct > 100 {
            return Err(CatalogValidationError::InvalidLimits {
                reason: "max_fan_duty_pct must be within 30..=100".to_owned(),
            });
        }
        if self.max_platform_pl4_watts <= 0.0 || self.max_platform_pl4_watts > 10_000.0 {
            return Err(CatalogValidationError::InvalidLimits {
                reason: "max_platform_pl4_watts must be within (0.0, 10_000.0] W".to_owned(),
            });
        }
        if self.ec_write_allowlist.contains_key(&0x0753) {
            return Err(CatalogValidationError::InvalidLimits {
                reason: "EC register 0x0753 is strictly forbidden from ec_write_allowlist"
                    .to_owned(),
            });
        }
        for (&addr, rule) in &self.ec_write_allowlist {
            if (rule.write_mask & rule.force_clear_mask) != 0 {
                return Err(CatalogValidationError::InvalidLimits {
                    reason: format!(
                        "EC register 0x{addr:04X} has overlapping write_mask (0x{:02X}) and force_clear_mask (0x{:02X})",
                        rule.write_mask, rule.force_clear_mask
                    ),
                });
            }
        }
        if let Some(rule) = self.ec_write_allowlist.get(&0x07C5) {
            if (rule.force_clear_mask & 0x10) == 0 || (rule.write_mask & 0x10) != 0 {
                return Err(CatalogValidationError::InvalidLimits {
                    reason: "EC register 0x07C5 must force-clear BIT(4) (thermal watchdog disable)"
                        .to_owned(),
                });
            }
        }
        if let Some(rule) = self.ec_write_allowlist.get(&0x07B9) {
            if (rule.force_clear_mask & 0x80) == 0 || (rule.write_mask & 0x80) != 0 {
                return Err(CatalogValidationError::InvalidLimits {
                    reason: "EC register 0x07B9 must force-clear BIT(7) (status flag)".to_owned(),
                });
            }
        }
        if self.battery_start_min_pct == 0
            || self.battery_start_min_pct > self.battery_start_max_pct
            || self.battery_start_max_pct > 95
        {
            return Err(CatalogValidationError::InvalidLimits {
                reason: "battery_start_min_pct..=battery_start_max_pct must be within 1..=95"
                    .to_owned(),
            });
        }
        if self.battery_end_min_pct == 0
            || self.battery_end_min_pct > self.battery_end_max_pct
            || self.battery_end_max_pct > 100
        {
            return Err(CatalogValidationError::InvalidLimits {
                reason: "battery_end_min_pct..=battery_end_max_pct must be within 1..=100"
                    .to_owned(),
            });
        }
        if self.battery_min_hysteresis_pct == 0 {
            return Err(CatalogValidationError::InvalidLimits {
                reason: "battery_min_hysteresis_pct must be strictly > 0".to_owned(),
            });
        }
        if self
            .battery_start_max_pct
            .saturating_add(self.battery_min_hysteresis_pct)
            > self.battery_end_max_pct
        {
            return Err(CatalogValidationError::InvalidLimits {
                reason: "battery_start_max_pct + battery_min_hysteresis_pct must not exceed battery_end_max_pct"
                    .to_owned(),
            });
        }
        if !self.thermal_ambient_min_c.is_finite()
            || !self.thermal_ambient_max_tolerance_c.is_finite()
            || !(self.thermal_ambient_min_c - self.thermal_ambient_max_tolerance_c).is_finite()
            || !self.thermal_max_slew_c_per_s.is_finite()
            || self.thermal_ambient_min_c >= self.cpu_temp_max_c.min(self.gpu_temp_max_c)
            || self.thermal_ambient_max_tolerance_c < 0.0
            || self.thermal_max_slew_c_per_s <= 0.0
        {
            return Err(CatalogValidationError::InvalidLimits {
                reason: "thermal causality limits must be finite with ambient_min < min(cpu_temp_max, gpu_temp_max), tolerance >= 0, max_slew > 0"
                    .to_owned(),
            });
        }
        Ok(())
    }
}

/// Top-level epistemically independent safety contract (B6 / C11).
///
/// Combines the validated physical/public limits with the provenance-checked invariant catalog.
#[derive(Debug, Clone, PartialEq)]
pub struct IndependentSafetyContract {
    limits: SafetyLimits,
    catalog: &'static [SafetyInvariant],
}

impl Default for IndependentSafetyContract {
    fn default() -> Self {
        Self {
            limits: SafetyLimits::default(),
            catalog: DEFAULT_SAFETY_CATALOG,
        }
    }
}

impl IndependentSafetyContract {
    /// Creates and validates a contract with custom limits and invariant catalog.
    pub fn new(
        limits: SafetyLimits,
        catalog: &'static [SafetyInvariant],
    ) -> Result<Self, CatalogValidationError> {
        let contract = Self { limits, catalog };
        contract.validate()?;
        Ok(contract)
    }

    /// Creates and validates a contract with custom limits and [`DEFAULT_SAFETY_CATALOG`].
    pub fn with_limits(limits: SafetyLimits) -> Result<Self, CatalogValidationError> {
        Self::new(limits, DEFAULT_SAFETY_CATALOG)
    }

    /// Returns the physical/public safety limits.
    pub const fn limits(&self) -> &SafetyLimits {
        &self.limits
    }

    /// Returns the static slice of safety invariants.
    pub const fn catalog(&self) -> &'static [SafetyInvariant] {
        self.catalog
    }

    /// Looks up an invariant by its canonical string ID.
    pub fn find_invariant(&self, id: &str) -> Option<&'static SafetyInvariant> {
        self.catalog.iter().find(|inv| inv.id == id)
    }

    /// Validates both the invariant catalog and the physical limit envelope.
    pub fn validate(&self) -> Result<(), CatalogValidationError> {
        validate_catalog(self.catalog)?;
        self.limits.validate()?;
        Ok(())
    }

    /// Cross-check helper for Phase 2 CI gates (`xtask phase2-check`): verifies that kernel
    /// dead-man timeout bounds do not widen past the independent safety contract.
    pub fn check_kernel_deadman_bounds(
        &self,
        kernel_min_ms: u32,
        kernel_max_ms: u32,
    ) -> Result<(), String> {
        if kernel_min_ms < self.limits.deadman_min_ms {
            return Err(format!(
                "kernel deadman min ({kernel_min_ms} ms) is below contract minimum ({} ms)",
                self.limits.deadman_min_ms
            ));
        }
        if kernel_max_ms > self.limits.deadman_max_ms {
            return Err(format!(
                "kernel deadman max ({kernel_max_ms} ms) exceeds contract maximum ({} ms)",
                self.limits.deadman_max_ms
            ));
        }
        if kernel_min_ms > kernel_max_ms {
            return Err(format!(
                "kernel deadman min ({kernel_min_ms} ms) exceeds max ({kernel_max_ms} ms)"
            ));
        }
        Ok(())
    }

    /// Cross-check helper for Phase 2 CI gates: verifies that a pump discrete step ceiling
    /// never permits `PumpVoltage::V12` (step > 3).
    pub fn check_pump_step_bound(&self, max_step: u8) -> Result<(), String> {
        if max_step > self.limits.max_safe_pump_step {
            return Err(format!(
                "pump discrete step bound ({max_step}) exceeds safe limit ({})",
                self.limits.max_safe_pump_step
            ));
        }
        Ok(())
    }
}
