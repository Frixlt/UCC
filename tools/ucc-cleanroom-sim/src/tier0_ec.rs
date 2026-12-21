// SPDX-License-Identifier: GPL-3.0-or-later
//! Tier 0 functional behavioral EC model (`Tier0EcModel`) for Phase 2 (`v1.1.3`).
//!
//! Provides a high-level, register-independent behavioral model of the Uniwill/MECHREVO
//! Embedded Controller covering:
//! - Performance modes (`Office`, `Balanced`, `Turbo`, `Custom0x1a`)
//! - Fan control modes (`Auto`, `Manual`, `RamFan15` 16-point CPU/GPU tables)
//! - CPU TDP (`PL1`/`PL2`/`PL4`) and GPU `cTGP`/`Dynamic Boost` limits
//! - Battery charging modes (`0x00`/`0x10`/`0x20`), stop threshold (`0` or `20..=100`),
//!   inhibit status, and preserved touchpad LED flag
//! - Autonomous thermal safety override with strict monotonic `boot_ns` causality (`C08`).

use std::fmt;

use crate::it5571::{ActuatorChange, TimestampedActuatorEvent};

/// Maximum raw PWM duty value (`CTR = 200` on IT5571 hardware).
pub const EC_FAN_DUTY_MAX_RAW: u8 = 200;
/// Minimum non-zero battery charge start threshold (`0x07D0`, %).
pub const EC_CHARGE_START_MIN_PCT: u8 = 20;
/// Maximum battery charge start threshold (`0x07D0`, %).
pub const EC_CHARGE_START_MAX_PCT: u8 = 95;
/// Minimum non-zero battery charge end threshold (`0x07B9`, %).
pub const EC_CHARGE_END_MIN_PCT: u8 = 20;
/// Maximum battery charge end threshold (`0x07B9`, %).
pub const EC_CHARGE_END_MAX_PCT: u8 = 100;
/// Minimum required hysteresis gap between active `0x07D0` start and `0x07B9` end thresholds
/// (`SAFE-HW-008`, matches `ucc_safety_contract::SafetyLimits::battery_min_hysteresis_pct`).
pub const EC_CHARGE_MIN_HYSTERESIS_PCT: u8 = 5;
/// Number of points per channel in a RamFan 1.5 curve table.
pub const RAMFAN_TABLE_POINTS: usize = 16;
/// Default temperature (°C) at which autonomous EC thermal override triggers.
pub const DEFAULT_THERMAL_OVERRIDE_C: u8 = 95;
/// Default temperature (°C) at which autonomous EC thermal override releases.
pub const DEFAULT_THERMAL_RELEASE_C: u8 = 85;
/// WMI safety event code emitted when autonomous thermal override engages.
pub const EC_WMI_SAFETY_CODE: u8 = 0xBB;

/// Converts a raw IT5571 PWM duty (`0..=200`) to a percentage (`0..=100%`), failing closed
/// on out-of-range raw values to prevent silent `.min(100)` scaling hazards.
#[allow(clippy::cast_possible_truncation)]
pub const fn fan_duty_raw_to_pct(raw_duty: u8) -> Result<u8, EcModelError> {
    if raw_duty > EC_FAN_DUTY_MAX_RAW {
        return Err(EcModelError::FanDutyOutOfRange {
            raw_duty,
            max_duty: EC_FAN_DUTY_MAX_RAW,
        });
    }
    // SAFETY (mathematical): raw_duty <= 200 => (raw_duty * 100 + 100) / 200 <= 100 <= u8::MAX.
    Ok(((raw_duty as u16 * 100 + 100) / 200) as u8)
}

/// Fail-closed conversion from percentage fan duty (`0..=100%`) to EC raw PWM duty (`0..=200`).
pub const fn fan_duty_pct_to_raw(pct: u8) -> Result<u8, EcModelError> {
    if pct > 100 {
        return Err(EcModelError::FanDutyOutOfRange {
            raw_duty: pct,
            max_duty: 100,
        });
    }
    Ok(pct * 2)
}

/// High-level EC performance profile mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EcPerfMode {
    /// Quiet / power-saving mode (EC `0x0752 = 1`).
    Office,
    /// Balanced / enthusiast mode (EC `0x0752 = 2`).
    Balanced,
    /// Performance / overboost mode (EC `0x0752 = 3`).
    Turbo,
    /// Uniwill `0x1A` Custom mode (`CUME` active on `0x0727 BIT(6)` + `0x0726 BIT(7)`).
    Custom0x1a,
}

impl EcPerfMode {
    /// Maps an EC `0x0752` profile code (`1..=3`) to [`EcPerfMode`].
    pub fn from_code(code: u8) -> Result<Self, EcModelError> {
        match code {
            1 => Ok(Self::Office),
            2 => Ok(Self::Balanced),
            3 => Ok(Self::Turbo),
            _ => Err(EcModelError::InvalidPerfModeCode { code }),
        }
    }

    /// Returns the base `0x0752` profile code (`1..=3`).
    #[must_use]
    pub const fn base_code(self) -> u8 {
        match self {
            Self::Office => 1,
            Self::Balanced => 2,
            Self::Turbo | Self::Custom0x1a => 3,
        }
    }
}

/// Battery charging current profile (`0x07A6 BIT(5:4)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EcChargeMode {
    /// High-capacity / normal charge current (`0x00`).
    Normal,
    /// Balanced / moderate charge current (`0x10`).
    Moderate,
    /// Stationary / silent reduced charge current (`0x20`).
    Silent,
}

impl EcChargeMode {
    /// Decodes `0x07A6 BIT(5:4)` (`val & 0x30`), rejecting invalid `0x30`.
    pub fn from_bits(bits: u8) -> Result<Self, EcModelError> {
        match bits & 0x30 {
            0x00 => Ok(Self::Normal),
            0x10 => Ok(Self::Moderate),
            0x20 => Ok(Self::Silent),
            raw => Err(EcModelError::InvalidChargeModeBits { raw }),
        }
    }

    /// Encodes into `0x07A6 BIT(5:4)`.
    #[must_use]
    pub const fn to_bits(self) -> u8 {
        match self {
            Self::Normal => 0x00,
            Self::Moderate => 0x10,
            Self::Silent => 0x20,
        }
    }
}

/// Single 16-point curve for one RamFan 1.5 channel (CPU or GPU).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RamFanChannelTable {
    /// Rising temperature thresholds (°C), `0xFF` for unused trailing slots.
    pub up_temp_c: [u8; RAMFAN_TABLE_POINTS],
    /// Falling temperature thresholds (°C), `0xFF` for unused trailing slots.
    pub down_temp_c: [u8; RAMFAN_TABLE_POINTS],
    /// Raw PWM duty (`0..=200`) per step.
    pub duty_raw: [u8; RAMFAN_TABLE_POINTS],
}

impl Default for RamFanChannelTable {
    fn default() -> Self {
        Self {
            up_temp_c: [
                40, 48, 55, 62, 68, 74, 80, 86, 92, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            ],
            down_temp_c: [
                36, 44, 51, 58, 64, 70, 76, 82, 88, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            ],
            duty_raw: [
                0, 50, 70, 90, 110, 130, 150, 170, 200, 200, 200, 200, 200, 200, 200, 200,
            ],
        }
    }
}

impl RamFanChannelTable {
    /// Returns `true` when this table uses the shifted-by-1 Uniwill RamFan 1.5 hardware layout
    /// (`up_temp_c[0..m]` paired with `down_temp_c[1..=m]`, `m <= 15`, `up_temp_c[15] == 0xFF`).
    ///
    /// Also detects shifted hardware tables when `down_temp_c[0]` is left untouched (e.g. EC
    /// default `36 °C`), because production `write_fan_table` skips writing `DownT[0]`.
    #[inline]
    #[must_use]
    const fn is_shifted_hardware_layout(&self) -> bool {
        if self.down_temp_c[0] == 0xFF {
            return true;
        }
        if self.up_temp_c[RAMFAN_TABLE_POINTS - 1] != 0xFF {
            return false;
        }
        if self.up_temp_c[0] == 0xFF && self.down_temp_c[1] == 0xFF {
            return true;
        }
        let mut i = 0;
        while i + 1 < RAMFAN_TABLE_POINTS {
            if self.up_temp_c[i] != 0xFF
                && self.up_temp_c[i + 1] == 0xFF
                && self.down_temp_c[i + 1] != 0xFF
            {
                return true;
            }
            i += 1;
        }
        false
    }

    /// Validates duty bounds (`0..=200`), non-all-zero curve, hysteresis (`down < up`) on active
    /// steps (supporting both shifted-by-1 hardware RamFan 1.5 layout and aligned table layout),
    /// and `SAFE-HW-003` thermal safety floors (`> 0` at `>= 80 °C`, `>= 60` raw / `30%` at `>= 90 °C`).
    pub fn validate(&self) -> Result<(), EcModelError> {
        for &duty in &self.duty_raw {
            if duty > EC_FAN_DUTY_MAX_RAW {
                return Err(EcModelError::FanDutyOutOfRange {
                    raw_duty: duty,
                    max_duty: EC_FAN_DUTY_MAX_RAW,
                });
            }
        }

        let active_end = if self.is_shifted_hardware_layout() {
            // Shifted-by-1 hardware layout (matches `ucc-hardware::uwcc::ramfan::encode_fan_table`):
            // - `up_temp_c[0..m]` holds rising thresholds (`m <= 15`), `up_temp_c[15]` is `0xFF`;
            // - `down_temp_c[0]` is unused (`0xFF`);
            // - `down_temp_c[1..=m]` holds falling thresholds with `down[i] < up[i - 1]`.
            if self.up_temp_c[RAMFAN_TABLE_POINTS - 1] != 0xFF {
                return Err(EcModelError::InvalidRamFanHysteresis {
                    step: RAMFAN_TABLE_POINTS - 1,
                    up_temp_c: self.up_temp_c[RAMFAN_TABLE_POINTS - 1],
                    down_temp_c: self.down_temp_c[RAMFAN_TABLE_POINTS - 1],
                });
            }
            let mut sentinel_seen = false;
            let mut active = 0usize;
            let mut prev_up: Option<u8> = None;
            let mut prev_down: Option<u8> = None;
            for i in 0..(RAMFAN_TABLE_POINTS - 1) {
                let up = self.up_temp_c[i];
                let down = self.down_temp_c[i + 1];
                let is_up_sentinel = up == 0xFF;
                let is_down_sentinel = down == 0xFF;
                if is_up_sentinel != is_down_sentinel {
                    return Err(EcModelError::InvalidRamFanHysteresis {
                        step: i + 1,
                        up_temp_c: up,
                        down_temp_c: down,
                    });
                }
                if is_up_sentinel {
                    sentinel_seen = true;
                    continue;
                }
                if sentinel_seen {
                    return Err(EcModelError::InvalidRamFanHysteresis {
                        step: i + 1,
                        up_temp_c: up,
                        down_temp_c: down,
                    });
                }
                if down > up || (down == up && !(i == 0 && up == 0)) {
                    return Err(EcModelError::InvalidRamFanHysteresis {
                        step: i + 1,
                        up_temp_c: up,
                        down_temp_c: down,
                    });
                }
                if let (Some(pu), Some(pd)) = (prev_up, prev_down) {
                    if up < pu || down < pd {
                        return Err(EcModelError::InvalidRamFanHysteresis {
                            step: i + 1,
                            up_temp_c: up,
                            down_temp_c: down,
                        });
                    }
                }
                prev_up = Some(up);
                prev_down = Some(down);
                active = i + 1;
            }
            active.max(1)
        } else {
            let mut sentinel_seen = false;
            let mut active = 1usize; // Step 0 is always reachable.
            let mut prev_up: Option<u8> = None;
            let mut prev_down: Option<u8> = None;

            for i in 1..RAMFAN_TABLE_POINTS {
                let up = self.up_temp_c[i];
                let down = self.down_temp_c[i];
                let is_up_sentinel = up == 0xFF;
                let is_down_sentinel = down == 0xFF;
                if is_up_sentinel != is_down_sentinel {
                    return Err(EcModelError::InvalidRamFanHysteresis {
                        step: i,
                        up_temp_c: up,
                        down_temp_c: down,
                    });
                }
                if is_up_sentinel {
                    sentinel_seen = true;
                    continue;
                }
                if sentinel_seen {
                    return Err(EcModelError::InvalidRamFanHysteresis {
                        step: i,
                        up_temp_c: up,
                        down_temp_c: down,
                    });
                }
                if down >= up {
                    return Err(EcModelError::InvalidRamFanHysteresis {
                        step: i,
                        up_temp_c: up,
                        down_temp_c: down,
                    });
                }
                if let (Some(pu), Some(pd)) = (prev_up, prev_down) {
                    if up < pu || down < pd {
                        return Err(EcModelError::InvalidRamFanHysteresis {
                            step: i,
                            up_temp_c: up,
                            down_temp_c: down,
                        });
                    }
                }
                prev_up = Some(up);
                prev_down = Some(down);
                active = i + 1;
            }
            active
        };

        if self.duty_raw[..active_end].iter().all(|&d| d == 0) {
            return Err(EcModelError::AllZeroFanTable);
        }

        // SAFE-HW-003 per-step bounds:
        // - never 0% at >= 80 °C;
        // - never < 30% (< 60 raw) at >= 90 °C.
        for i in 0..active_end {
            let up = self.up_temp_c[i];
            if up == 0xFF {
                continue;
            }
            if up >= 90 && self.duty_raw[i] < 60 {
                return Err(EcModelError::UnsafeHighTempFanDuty {
                    step: i,
                    temp_c: up,
                    raw_duty: self.duty_raw[i],
                    min_duty: 60,
                });
            }
            if up >= 80 && self.duty_raw[i] == 0 {
                return Err(EcModelError::UnsafeHighTempFanDuty {
                    step: i,
                    temp_c: up,
                    raw_duty: self.duty_raw[i],
                    min_duty: 2,
                });
            }
        }

        // Also check effective evaluated duty at 80 °C and 90 °C so tables whose highest
        // breakpoint is < 80 °C or < 90 °C (or single-step curves) cannot bypass SAFE-HW-003.
        let (step80, duty80) = self.evaluate(80, 0);
        if duty80 == 0 {
            return Err(EcModelError::UnsafeHighTempFanDuty {
                step: step80,
                temp_c: 80,
                raw_duty: duty80,
                min_duty: 2,
            });
        }
        let (step90, duty90) = self.evaluate(90, 0);
        if duty90 < 60 {
            return Err(EcModelError::UnsafeHighTempFanDuty {
                step: step90,
                temp_c: 90,
                raw_duty: duty90,
                min_duty: 60,
            });
        }
        Ok(())
    }

    /// Evaluates the target raw PWM duty for `temp_c` given the previous step index.
    ///
    /// Clamps out of `0xFF` sentinel slots first so a stale `prev_step` can never lock up,
    /// and never steps down on the same call that climbed up.
    #[must_use]
    pub fn evaluate(&self, temp_c: u8, prev_step: usize) -> (usize, u8) {
        if self.is_shifted_hardware_layout() {
            // Shifted-by-1 hardware layout: active steps are `0..active` where `up[i]` is the
            // rising threshold of step `i` (`0..15`) and `down[i + 1]` is its falling threshold.
            let mut active = 0usize;
            while active + 1 < RAMFAN_TABLE_POINTS
                && self.up_temp_c[active] != 0xFF
                && self.down_temp_c[active + 1] != 0xFF
            {
                active += 1;
            }
            if active == 0 {
                return (0, self.duty_raw[0].min(EC_FAN_DUTY_MAX_RAW));
            }
            let mut step = prev_step.min(active - 1);
            let start_step = step;
            while step + 1 < active {
                let up = self.up_temp_c[step + 1];
                if temp_c < up {
                    break;
                }
                step += 1;
            }
            if step == start_step {
                while step > 0 {
                    let down = self.down_temp_c[step + 1];
                    if temp_c > down {
                        break;
                    }
                    step -= 1;
                }
            }
            return (step, self.duty_raw[step].min(EC_FAN_DUTY_MAX_RAW));
        }

        let mut step = prev_step.min(RAMFAN_TABLE_POINTS - 1);
        while step > 0 && (self.up_temp_c[step] == 0xFF || self.down_temp_c[step] == 0xFF) {
            step -= 1;
        }
        let start_step = step;
        // Climb up while temperature meets/exceeds next rising threshold.
        while step + 1 < RAMFAN_TABLE_POINTS {
            let up = self.up_temp_c[step + 1];
            let down = self.down_temp_c[step + 1];
            if up == 0xFF || down == 0xFF || temp_c < up {
                break;
            }
            step += 1;
        }
        // Step down only if we did not just climb on this sample.
        if step == start_step {
            while step > 0 {
                let down = self.down_temp_c[step];
                if down != 0xFF && temp_c > down {
                    break;
                }
                step -= 1;
            }
        }
        (step, self.duty_raw[step].min(EC_FAN_DUTY_MAX_RAW))
    }
}

/// Complete 96-byte RamFan 1.5 table pair (CPU + GPU).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RamFanTable {
    pub cpu: RamFanChannelTable,
    pub gpu: RamFanChannelTable,
}

impl RamFanTable {
    /// Validates both CPU and GPU tables.
    pub fn validate(&self) -> Result<(), EcModelError> {
        self.cpu.validate()?;
        self.gpu.validate()?;
        Ok(())
    }
}

/// Active fan control mode of the EC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EcFanControlMode {
    /// Autonomous EC firmware fan curve.
    Auto,
    /// Host manual PWM duty (`0x0751 BIT(7) = 1`).
    Manual,
    /// Host-loaded RamFan 1.5 table (`0x07C6 BIT(2) = 1`).
    RamFan15,
}

/// CPU TDP and GPU power limits tracked by both Tier 0 and Tier 1 EC models.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EcPowerLimits {
    pub pl1_w: u8,
    pub pl2_w: u8,
    pub pl4_w: u8,
    pub pl4_double_scale: bool,
    pub ctgp_enabled: bool,
    pub ctgp_offset_w: u8,
    pub dynamic_boost_enabled: bool,
    pub dynamic_boost_w: u8,
}

impl Default for EcPowerLimits {
    fn default() -> Self {
        Self {
            pl1_w: 55,
            pl2_w: 115,
            pl4_w: 175,
            pl4_double_scale: false,
            ctgp_enabled: false,
            ctgp_offset_w: 0,
            dynamic_boost_enabled: false,
            dynamic_boost_w: 0,
        }
    }
}

/// Battery charging state tracked by both Tier 0 and Tier 1 EC models.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EcChargingState {
    pub mode: EcChargeMode,
    /// Lower charge start threshold (`0x07D0`): `0` = disabled, or `20..=95`.
    pub start_threshold_pct: u8,
    /// Upper charge stop threshold (`0x07B9`): `0` = disabled (charge to 100%), or `20..=100`.
    pub end_threshold_pct: u8,
    /// EC-managed inhibit status (`0x07B9 BIT(7)`).
    pub limit_reached: bool,
    /// Preserved unrelated status flag (`0x07A6 BIT(3)` touchpad LED).
    pub touchpad_led_bit: bool,
}

impl Default for EcChargingState {
    fn default() -> Self {
        Self {
            mode: EcChargeMode::Normal,
            start_threshold_pct: 0,
            end_threshold_pct: 0,
            limit_reached: false,
            touchpad_led_bit: false,
        }
    }
}

/// Canonical observable state snapshot shared by [`Tier0EcModel`] and
/// [`crate::tier1_ec::Tier1EcModel`] for differential parity verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EcObservableState {
    pub perf_mode: EcPerfMode,
    pub custom_ac_shadow: bool,
    pub ap_exist: bool,
    pub fan_mode: EcFanControlMode,
    pub fan_boost: bool,
    pub split_tables: bool,
    pub cpu_fan_duty_raw: u8,
    pub gpu_fan_duty_raw: u8,
    pub thermal_watchdog_enabled: bool,
    pub thermal_override_active: bool,
    pub power: EcPowerLimits,
    pub charging: EcChargingState,
    pub pwup_level: u8,
    pub lc_connected: bool,
}

/// Error returned by Tier 0 / Tier 1 EC behavioral models.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EcModelError {
    InvalidPerfModeCode {
        code: u8,
    },
    InvalidChargeModeBits {
        raw: u8,
    },
    InvalidChargeStartThreshold {
        start_pct: u8,
        end_pct: u8,
    },
    InvalidChargeEndThreshold {
        pct: u8,
    },
    FanDutyOutOfRange {
        raw_duty: u8,
        max_duty: u8,
    },
    AllZeroFanTable,
    UnsafeHighTempFanDuty {
        step: usize,
        temp_c: u8,
        raw_duty: u8,
        min_duty: u8,
    },
    InvalidRamFanHysteresis {
        step: usize,
        up_temp_c: u8,
        down_temp_c: u8,
    },
    InvalidThermalThresholds {
        override_c: u8,
        release_c: u8,
    },
    InvalidPwupLevel {
        level: u8,
    },
    ReadOnlyOrForbiddenRegister {
        addr: u16,
    },
    InvalidRegisterValue {
        addr: u16,
        value: u8,
    },
    XramOutOfBounds {
        addr: u16,
    },
    NonMonotonicTimestamp {
        prev_ns: u64,
        given_ns: u64,
    },
}

impl fmt::Display for EcModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPerfModeCode { code } => {
                write!(
                    f,
                    "invalid EC performance mode code {code} (expected 1..=3)"
                )
            }
            Self::InvalidChargeModeBits { raw } => {
                write!(
                    f,
                    "invalid 0x07A6 charge mode bits 0x{raw:02X} (0x30 is forbidden)"
                )
            }
            Self::InvalidChargeStartThreshold { start_pct, end_pct } => {
                write!(
                    f,
                    "invalid 0x07D0 charge start threshold {start_pct}% for end threshold {end_pct}% (expected 0, or 20..=95 with active end > 0 and end >= start + 5)"
                )
            }
            Self::InvalidChargeEndThreshold { pct } => {
                write!(
                    f,
                    "invalid 0x07B9 charge end threshold {pct}% (expected 0 or 20..=100)"
                )
            }
            Self::FanDutyOutOfRange { raw_duty, max_duty } => {
                write!(f, "fan duty {raw_duty} exceeds max {max_duty}")
            }
            Self::AllZeroFanTable => {
                write!(
                    f,
                    "RamFan 1.5 table must contain at least one non-zero duty point"
                )
            }
            Self::UnsafeHighTempFanDuty {
                step,
                temp_c,
                raw_duty,
                min_duty,
            } => write!(
                f,
                "RamFan step {step} at {temp_c} C has unsafe raw duty {raw_duty} < min {min_duty}"
            ),
            Self::InvalidRamFanHysteresis {
                step,
                up_temp_c,
                down_temp_c,
            } => {
                write!(
                    f,
                    "invalid RamFan hysteresis/monotonicity/sentinel at step {step} (up={up_temp_c}C, down={down_temp_c}C)"
                )
            }
            Self::InvalidThermalThresholds {
                override_c,
                release_c,
            } => {
                write!(
                    f,
                    "invalid thermal override thresholds: release={release_c}C must be < override={override_c}C"
                )
            }
            Self::InvalidPwupLevel { level } => {
                write!(f, "invalid PWUP level {level} (expected 0..=7)")
            }
            Self::ReadOnlyOrForbiddenRegister { addr } => {
                write!(f, "EC register 0x{addr:04X} is read-only or forbidden")
            }
            Self::InvalidRegisterValue { addr, value } => {
                write!(
                    f,
                    "invalid value 0x{value:02X} for EC register 0x{addr:04X}"
                )
            }
            Self::XramOutOfBounds { addr } => {
                write!(f, "EC XRAM address 0x{addr:04X} out of bounds")
            }
            Self::NonMonotonicTimestamp { prev_ns, given_ns } => {
                write!(
                    f,
                    "non-monotonic boot_ns: given {given_ns} < previous {prev_ns}"
                )
            }
        }
    }
}

impl std::error::Error for EcModelError {}

/// Validates a `0x07D0` charge start threshold (`0`, or `20..=95` with active `end_pct > 0` and
/// `end_pct >= start_pct + EC_CHARGE_MIN_HYSTERESIS_PCT`, matching `SAFE-HW-008`).
pub const fn validate_charge_start_pct(start_pct: u8, end_pct: u8) -> Result<(), EcModelError> {
    if start_pct == 0 {
        return Ok(());
    }
    if start_pct < EC_CHARGE_START_MIN_PCT || start_pct > EC_CHARGE_START_MAX_PCT {
        return Err(EcModelError::InvalidChargeStartThreshold { start_pct, end_pct });
    }
    if end_pct == 0 || end_pct < start_pct.saturating_add(EC_CHARGE_MIN_HYSTERESIS_PCT) {
        return Err(EcModelError::InvalidChargeStartThreshold { start_pct, end_pct });
    }
    Ok(())
}

/// Validates a `0x07B9` charge end threshold (`0` or `20..=100`).
pub const fn validate_charge_end_pct(pct: u8) -> Result<(), EcModelError> {
    if pct == 0 || (pct >= EC_CHARGE_END_MIN_PCT && pct <= EC_CHARGE_END_MAX_PCT) {
        Ok(())
    } else {
        Err(EcModelError::InvalidChargeEndThreshold { pct })
    }
}

/// Deterministic stock EC auto fan curve shared between Tier 0 and Tier 1.
#[must_use]
pub const fn stock_auto_duty_raw(temp_c: u8) -> u8 {
    match temp_c {
        0..=44 => 0,
        45..=54 => 56,
        55..=64 => 84,
        65..=74 => 116,
        75..=84 => 152,
        85..=94 => 180,
        _ => EC_FAN_DUTY_MAX_RAW,
    }
}

/// Tier 0 high-level functional behavioral EC model.
#[derive(Debug, Clone)]
pub struct Tier0EcModel {
    perf_mode: EcPerfMode,
    base_perf_mode: EcPerfMode,
    custom_ac_shadow: bool,
    ap_exist: bool,
    fan_mode: EcFanControlMode,
    fan_boost: bool,
    split_tables: bool,
    manual_cpu_duty_raw: u8,
    manual_gpu_duty_raw: u8,
    applied_cpu_duty_raw: u8,
    applied_gpu_duty_raw: u8,
    last_cpu_temp_c: u8,
    last_gpu_temp_c: u8,
    last_boot_ns: Option<u64>,
    ramfan_table: RamFanTable,
    ramfan_cpu_step: usize,
    ramfan_gpu_step: usize,
    thermal_watchdog_enabled: bool,
    thermal_override_active: bool,
    thermal_override_c: u8,
    thermal_release_c: u8,
    power: EcPowerLimits,
    charging: EcChargingState,
    battery_soc_pct: u8,
    pwup_level: u8,
    lc_connected: bool,
}

impl Default for Tier0EcModel {
    fn default() -> Self {
        Self::new()
    }
}

impl Tier0EcModel {
    /// Creates a new clean-room Tier 0 EC model in stock `Balanced` / `Auto` state.
    #[must_use]
    pub fn new() -> Self {
        Self {
            perf_mode: EcPerfMode::Balanced,
            base_perf_mode: EcPerfMode::Balanced,
            custom_ac_shadow: false,
            ap_exist: false,
            fan_mode: EcFanControlMode::Auto,
            fan_boost: false,
            split_tables: false,
            manual_cpu_duty_raw: 0,
            manual_gpu_duty_raw: 0,
            applied_cpu_duty_raw: 0,
            applied_gpu_duty_raw: 0,
            last_cpu_temp_c: 0,
            last_gpu_temp_c: 0,
            last_boot_ns: None,
            ramfan_table: RamFanTable::default(),
            ramfan_cpu_step: 0,
            ramfan_gpu_step: 0,
            thermal_watchdog_enabled: true,
            thermal_override_active: false,
            thermal_override_c: DEFAULT_THERMAL_OVERRIDE_C,
            thermal_release_c: DEFAULT_THERMAL_RELEASE_C,
            power: EcPowerLimits::default(),
            charging: EcChargingState::default(),
            battery_soc_pct: 50,
            pwup_level: 0,
            lc_connected: false,
        }
    }

    /// Returns the last committed monotonic `boot_ns` timestamp, if any.
    #[must_use]
    pub const fn last_boot_ns(&self) -> Option<u64> {
        self.last_boot_ns
    }

    /// Returns `(override_c, release_c)` thermal override thresholds.
    #[must_use]
    pub const fn thermal_thresholds(&self) -> (u8, u8) {
        (self.thermal_override_c, self.thermal_release_c)
    }

    /// Configures thermal override `(override_c, release_c)`, requiring `release_c < override_c`.
    pub fn set_thermal_thresholds(
        &mut self,
        override_c: u8,
        release_c: u8,
    ) -> Result<(), EcModelError> {
        if release_c >= override_c || override_c == 0 {
            return Err(EcModelError::InvalidThermalThresholds {
                override_c,
                release_c,
            });
        }
        self.thermal_override_c = override_c;
        self.thermal_release_c = release_c;
        Ok(())
    }

    /// Returns a canonical observable snapshot for differential verification against Tier 1.
    #[must_use]
    pub const fn observe(&self) -> EcObservableState {
        EcObservableState {
            perf_mode: self.perf_mode,
            custom_ac_shadow: self.custom_ac_shadow,
            ap_exist: self.ap_exist,
            fan_mode: self.fan_mode,
            fan_boost: self.fan_boost,
            split_tables: self.split_tables,
            cpu_fan_duty_raw: self.applied_cpu_duty_raw,
            gpu_fan_duty_raw: self.applied_gpu_duty_raw,
            thermal_watchdog_enabled: self.thermal_watchdog_enabled,
            thermal_override_active: self.thermal_override_active,
            power: self.power,
            charging: self.charging,
            pwup_level: self.pwup_level,
            lc_connected: self.lc_connected,
        }
    }

    /// Sets `AP_EXIST` host presence flag (`0x0741 BIT(0)`).
    pub fn set_ap_exist(&mut self, enabled: bool) {
        self.ap_exist = enabled;
    }

    /// Sets the active performance mode. Entering `Custom0x1a` sets base mode to `Turbo`
    /// and optionally latches the AC-replug shadow (`0x07E8 BIT(5)`).
    pub fn set_perf_mode(&mut self, mode: EcPerfMode, latch_ac_shadow: bool) {
        self.perf_mode = mode;
        if mode == EcPerfMode::Custom0x1a {
            self.base_perf_mode = EcPerfMode::Turbo;
            self.custom_ac_shadow = latch_ac_shadow;
        } else {
            self.base_perf_mode = mode;
            self.custom_ac_shadow = false;
        }
    }

    /// Simulates AC adapter replug: drops `Custom0x1a` to `base_perf_mode` unless AC shadow is latched.
    pub fn on_ac_replug(&mut self) {
        if self.perf_mode == EcPerfMode::Custom0x1a && !self.custom_ac_shadow {
            self.perf_mode = self.base_perf_mode;
        }
    }

    /// Sets manual fan PWM duty on CPU and GPU channels (`0..=200` raw) and emits actuator events.
    pub fn set_manual_fan_duty(
        &mut self,
        cpu_duty_raw: u8,
        gpu_duty_raw: u8,
        boot_ns: u64,
    ) -> Result<Vec<TimestampedActuatorEvent>, EcModelError> {
        self.validate_boot_ns(boot_ns)?;
        if cpu_duty_raw > EC_FAN_DUTY_MAX_RAW {
            return Err(EcModelError::FanDutyOutOfRange {
                raw_duty: cpu_duty_raw,
                max_duty: EC_FAN_DUTY_MAX_RAW,
            });
        }
        if gpu_duty_raw > EC_FAN_DUTY_MAX_RAW {
            return Err(EcModelError::FanDutyOutOfRange {
                raw_duty: gpu_duty_raw,
                max_duty: EC_FAN_DUTY_MAX_RAW,
            });
        }
        self.last_boot_ns = Some(boot_ns);
        self.manual_cpu_duty_raw = cpu_duty_raw;
        self.manual_gpu_duty_raw = gpu_duty_raw;
        if self.thermal_override_active {
            return Ok(Vec::new());
        }
        self.fan_mode = EcFanControlMode::Manual;
        if self.fan_boost {
            Ok(self.apply_fan_duties(EC_FAN_DUTY_MAX_RAW, EC_FAN_DUTY_MAX_RAW, boot_ns))
        } else {
            Ok(self.apply_fan_duties(cpu_duty_raw, gpu_duty_raw, boot_ns))
        }
    }

    /// Applies a validated RamFan 1.5 table and switches to `RamFan15` mode.
    pub fn set_ramfan_table(
        &mut self,
        table: RamFanTable,
        split_tables: bool,
    ) -> Result<(), EcModelError> {
        table.validate()?;
        self.ramfan_table = table;
        self.split_tables = split_tables;
        self.ramfan_cpu_step = 0;
        self.ramfan_gpu_step = 0;
        if !self.thermal_override_active {
            self.fan_mode = EcFanControlMode::RamFan15;
        }
        Ok(())
    }

    /// Restores EC firmware automatic fan control and clears manual/boost flags
    /// (preserving `fan_boost = true` while `thermal_override_active` is active).
    pub fn restore_fans_auto(
        &mut self,
        cpu_temp_c: u8,
        gpu_temp_c: u8,
        boot_ns: u64,
    ) -> Result<Vec<TimestampedActuatorEvent>, EcModelError> {
        self.validate_boot_ns(boot_ns)?;
        self.fan_mode = EcFanControlMode::Auto;
        if !self.thermal_override_active {
            self.fan_boost = false;
        }
        self.step_thermal(boot_ns, cpu_temp_c, gpu_temp_c)
    }

    /// Toggles `Fan Boost` (`0x0751 BIT(6)`), immediately recomputing duties when disabled.
    /// While `thermal_override_active` is active, `fan_boost` remains forced `true`.
    pub fn set_fan_boost(
        &mut self,
        enabled: bool,
        boot_ns: u64,
    ) -> Result<Vec<TimestampedActuatorEvent>, EcModelError> {
        self.check_boot_ns(boot_ns)?;
        if self.thermal_override_active {
            self.fan_boost = true;
            return Ok(self.apply_fan_duties(EC_FAN_DUTY_MAX_RAW, EC_FAN_DUTY_MAX_RAW, boot_ns));
        }
        self.fan_boost = enabled;
        if enabled {
            Ok(self.apply_fan_duties(EC_FAN_DUTY_MAX_RAW, EC_FAN_DUTY_MAX_RAW, boot_ns))
        } else {
            let (target_cpu, target_gpu) = self.compute_current_fan_targets();
            Ok(self.apply_fan_duties(target_cpu, target_gpu, boot_ns))
        }
    }

    /// Updates CPU TDP limits (`PL1`/`PL2`/`PL4`).
    pub fn set_tdp_limits(&mut self, pl1_w: u8, pl2_w: u8, pl4_w: u8, pl4_double_scale: bool) {
        self.power.pl1_w = pl1_w;
        self.power.pl2_w = pl2_w;
        self.power.pl4_w = pl4_w;
        self.power.pl4_double_scale = pl4_double_scale;
    }

    /// Updates GPU `cTGP` offset and enable flag (`0x0743 BIT(2)` + `0x0744`).
    pub fn set_ctgp(&mut self, enabled: bool, offset_w: u8) {
        self.power.ctgp_enabled = enabled;
        if enabled {
            self.power.ctgp_offset_w = offset_w;
        }
    }

    /// Updates GPU `Dynamic Boost` (`0x0743 BIT(1:0)` + `0x0745`/`0x0746`).
    pub fn set_dynamic_boost(&mut self, enabled: bool, watts: u8) {
        self.power.dynamic_boost_enabled = enabled && watts > 0;
        self.power.dynamic_boost_w = if enabled { watts } else { 0 };
    }

    /// Sets the `0x07A6 BIT(3)` touchpad LED status bit (which charge-mode writes must preserve).
    pub fn set_touchpad_led_bit(&mut self, lit: bool) {
        self.charging.touchpad_led_bit = lit;
    }

    /// Sets battery charge current mode (`0x07A6 BIT(5:4)`), preserving `touchpad_led_bit`.
    pub fn set_charge_mode(&mut self, mode: EcChargeMode) {
        self.charging.mode = mode;
    }

    /// Sets battery charge start threshold (`0x07D0`, `0` or `20..=95` with active `end_threshold > 0`
    /// and `end_threshold >= start + 5` per `SAFE-HW-008`), updating inhibit hysteresis state.
    pub fn set_charge_start_threshold(&mut self, pct: u8) -> Result<(), EcModelError> {
        validate_charge_start_pct(pct, self.charging.end_threshold_pct)?;
        self.charging.start_threshold_pct = pct;
        self.recompute_charge_inhibit();
        Ok(())
    }

    /// Sets battery charge stop threshold (`0x07B9`, `0` or `20..=100`), enforcing consistency with
    /// any active `0x07D0` start threshold and updating inhibit hysteresis state.
    pub fn set_charge_end_threshold(&mut self, pct: u8) -> Result<(), EcModelError> {
        validate_charge_end_pct(pct)?;
        validate_charge_start_pct(self.charging.start_threshold_pct, pct)?;
        self.charging.end_threshold_pct = pct;
        // Hardware 0x07B9 write mask force-clears BIT(7) (CHARGE_CTRL_REACHED) before EC recomputes.
        self.charging.limit_reached = false;
        self.recompute_charge_inhibit();
        Ok(())
    }

    /// Updates simulated battery state of charge (%) and recomputes `limit_reached`.
    pub fn set_battery_soc(&mut self, soc_pct: u8) {
        self.battery_soc_pct = soc_pct.min(100);
        self.recompute_charge_inhibit();
    }

    /// Sets liquid-cooler connected state and PWUP level (`0..=7`).
    pub fn set_liquid_cooler(
        &mut self,
        connected: bool,
        pwup_level: u8,
        boot_ns: u64,
    ) -> Result<Vec<TimestampedActuatorEvent>, EcModelError> {
        self.validate_boot_ns(boot_ns)?;
        if pwup_level > 7 {
            return Err(EcModelError::InvalidPwupLevel { level: pwup_level });
        }
        self.last_boot_ns = Some(boot_ns);
        self.lc_connected = connected;
        if self.pwup_level != pwup_level {
            self.pwup_level = pwup_level;
            Ok(vec![TimestampedActuatorEvent {
                boot_ns,
                change: ActuatorChange::PowerLevel { level: pwup_level },
            }])
        } else {
            Ok(Vec::new())
        }
    }

    /// Attempts to toggle thermal watchdog; hardware enforces it stays enabled (`0x07C5 BIT(4)` clear).
    pub fn attempt_disable_thermal_watchdog(&mut self) {
        self.thermal_watchdog_enabled = true;
    }

    /// Steps autonomous EC thermal management for `(cpu_temp_c, gpu_temp_c)` at `boot_ns`.
    ///
    /// Rejects non-monotonic `boot_ns` (`C08`). On overheat (`>= thermal_override_c`),
    /// autonomously overrides manual/RamFan control back to `Auto` at maximum duty (`200` raw)
    /// and emits timestamped actuator + safety WMI events.
    pub fn step_thermal(
        &mut self,
        boot_ns: u64,
        cpu_temp_c: u8,
        gpu_temp_c: u8,
    ) -> Result<Vec<TimestampedActuatorEvent>, EcModelError> {
        self.check_boot_ns(boot_ns)?;
        self.last_cpu_temp_c = cpu_temp_c;
        self.last_gpu_temp_c = gpu_temp_c;

        let max_temp = cpu_temp_c.max(gpu_temp_c);

        if self.thermal_watchdog_enabled && max_temp >= self.thermal_override_c {
            let newly_engaged = !self.thermal_override_active;
            self.thermal_override_active = true;
            self.fan_mode = EcFanControlMode::Auto;
            self.fan_boost = true;
            let cap = usize::from(self.applied_cpu_duty_raw != EC_FAN_DUTY_MAX_RAW)
                + usize::from(self.applied_gpu_duty_raw != EC_FAN_DUTY_MAX_RAW)
                + usize::from(newly_engaged);
            let mut events = if cap == 0 {
                Vec::new()
            } else {
                Vec::with_capacity(cap)
            };
            self.apply_fan_duties_into(
                EC_FAN_DUTY_MAX_RAW,
                EC_FAN_DUTY_MAX_RAW,
                boot_ns,
                &mut events,
            );
            if newly_engaged {
                events.push(TimestampedActuatorEvent {
                    boot_ns,
                    change: ActuatorChange::WmiEventLatch {
                        code: EC_WMI_SAFETY_CODE,
                    },
                });
            }
            return Ok(events);
        }

        if self.thermal_override_active && max_temp <= self.thermal_release_c {
            self.thermal_override_active = false;
            self.fan_boost = false;
        }

        let (target_cpu, target_gpu) = self.compute_current_fan_targets();
        Ok(self.apply_fan_duties(target_cpu, target_gpu, boot_ns))
    }

    fn validate_boot_ns(&self, boot_ns: u64) -> Result<(), EcModelError> {
        if let Some(prev_ns) = self.last_boot_ns {
            if boot_ns < prev_ns {
                return Err(EcModelError::NonMonotonicTimestamp {
                    prev_ns,
                    given_ns: boot_ns,
                });
            }
        }
        Ok(())
    }

    fn check_boot_ns(&mut self, boot_ns: u64) -> Result<(), EcModelError> {
        self.validate_boot_ns(boot_ns)?;
        self.last_boot_ns = Some(boot_ns);
        Ok(())
    }

    fn compute_current_fan_targets(&mut self) -> (u8, u8) {
        if self.thermal_override_active || self.fan_boost {
            return (EC_FAN_DUTY_MAX_RAW, EC_FAN_DUTY_MAX_RAW);
        }
        let max_temp = self.last_cpu_temp_c.max(self.last_gpu_temp_c);
        match self.fan_mode {
            EcFanControlMode::Auto => {
                let duty = stock_auto_duty_raw(max_temp);
                (duty, duty)
            }
            EcFanControlMode::Manual => (self.manual_cpu_duty_raw, self.manual_gpu_duty_raw),
            EcFanControlMode::RamFan15 => {
                let (cpu_step, cpu_duty) = self
                    .ramfan_table
                    .cpu
                    .evaluate(self.last_cpu_temp_c, self.ramfan_cpu_step);
                self.ramfan_cpu_step = cpu_step;
                if self.split_tables {
                    let (gpu_step, gpu_duty) = self
                        .ramfan_table
                        .gpu
                        .evaluate(self.last_gpu_temp_c, self.ramfan_gpu_step);
                    self.ramfan_gpu_step = gpu_step;
                    (cpu_duty, gpu_duty)
                } else {
                    (cpu_duty, cpu_duty)
                }
            }
        }
    }

    fn recompute_charge_inhibit(&mut self) {
        let end = self.charging.end_threshold_pct;
        let start = self.charging.start_threshold_pct;
        if end == 0 {
            self.charging.limit_reached = false;
        } else if self.battery_soc_pct >= end {
            self.charging.limit_reached = true;
        } else if start != 0 {
            // Hysteresis band (`start < soc < end`): keep inhibit latched until SoC drops to `<= start`.
            if self.battery_soc_pct <= start {
                self.charging.limit_reached = false;
            }
        } else {
            self.charging.limit_reached = false;
        }
    }

    fn apply_fan_duties(
        &mut self,
        cpu_duty_raw: u8,
        gpu_duty_raw: u8,
        boot_ns: u64,
    ) -> Vec<TimestampedActuatorEvent> {
        let cap = usize::from(self.applied_cpu_duty_raw != cpu_duty_raw)
            + usize::from(self.applied_gpu_duty_raw != gpu_duty_raw);
        if cap == 0 {
            return Vec::new();
        }
        let mut events = Vec::with_capacity(cap);
        self.apply_fan_duties_into(cpu_duty_raw, gpu_duty_raw, boot_ns, &mut events);
        events
    }

    fn apply_fan_duties_into(
        &mut self,
        cpu_duty_raw: u8,
        gpu_duty_raw: u8,
        boot_ns: u64,
        events: &mut Vec<TimestampedActuatorEvent>,
    ) {
        if self.applied_cpu_duty_raw != cpu_duty_raw {
            self.applied_cpu_duty_raw = cpu_duty_raw;
            events.push(TimestampedActuatorEvent {
                boot_ns,
                change: ActuatorChange::FanDuty {
                    channel: 0,
                    raw_duty: cpu_duty_raw,
                },
            });
        }
        if self.applied_gpu_duty_raw != gpu_duty_raw {
            self.applied_gpu_duty_raw = gpu_duty_raw;
            events.push(TimestampedActuatorEvent {
                boot_ns,
                change: ActuatorChange::FanDuty {
                    channel: 1,
                    raw_duty: gpu_duty_raw,
                },
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tier0_modes_and_ac_replug_shadow_semantics() {
        let mut ec = Tier0EcModel::new();
        ec.set_perf_mode(EcPerfMode::Custom0x1a, false);
        assert_eq!(ec.observe().perf_mode, EcPerfMode::Custom0x1a);
        ec.on_ac_replug();
        assert_eq!(ec.observe().perf_mode, EcPerfMode::Turbo);

        ec.set_perf_mode(EcPerfMode::Custom0x1a, true);
        ec.on_ac_replug();
        assert_eq!(ec.observe().perf_mode, EcPerfMode::Custom0x1a);
    }

    #[test]
    fn tier0_thermal_override_lockout_hysteresis_and_monotonic_clock() {
        let mut ec = Tier0EcModel::new();
        let _ = ec.set_manual_fan_duty(60, 60, 1_000).expect("manual");
        assert_eq!(ec.observe().fan_mode, EcFanControlMode::Manual);

        let evs = ec.step_thermal(2_000, 96, 70).expect("overheat");
        assert!(ec.observe().thermal_override_active);
        assert!(ec.observe().fan_boost);
        assert_eq!(ec.observe().fan_mode, EcFanControlMode::Auto);
        assert_eq!(ec.observe().cpu_fan_duty_raw, EC_FAN_DUTY_MAX_RAW);
        assert_eq!(ec.observe().gpu_fan_duty_raw, EC_FAN_DUTY_MAX_RAW);
        assert!(evs.iter().any(|e| e.boot_ns == 2_000
            && e.change
                == ActuatorChange::WmiEventLatch {
                    code: EC_WMI_SAFETY_CODE
                }));

        // Host cannot clear fan_boost during active thermal override.
        let _ = ec.set_fan_boost(false, 2_500).expect("boost locked");
        assert!(ec.observe().fan_boost);
        let _ = ec.restore_fans_auto(90, 70, 3_000).expect("hysteresis");
        assert!(ec.observe().thermal_override_active);
        assert!(ec.observe().fan_boost);

        // Non-monotonic timestamp fails closed (C08).
        assert_eq!(
            ec.step_thermal(2_999, 80, 65),
            Err(EcModelError::NonMonotonicTimestamp {
                prev_ns: 3_000,
                given_ns: 2_999,
            })
        );

        // Release at <= 85 C.
        let _ = ec.step_thermal(4_000, 85, 70).expect("release");
        assert!(!ec.observe().thermal_override_active);
        assert!(!ec.observe().fan_boost);
    }

    #[test]
    fn tier0_fan_boost_disable_immediately_restores_duty_and_respects_boost_precedence() {
        let mut ec = Tier0EcModel::new();
        let _ = ec.set_manual_fan_duty(60, 80, 1_000).unwrap();
        let _ = ec.set_fan_boost(true, 2_000).unwrap();
        assert_eq!(ec.observe().cpu_fan_duty_raw, 200);
        assert_eq!(ec.observe().gpu_fan_duty_raw, 200);

        // Manual write during boost keeps 200 raw applied (no 200->40->200 bounce).
        let bounce = ec.set_manual_fan_duty(40, 50, 2_500).unwrap();
        assert!(bounce.is_empty());
        assert_eq!(ec.observe().cpu_fan_duty_raw, 200);

        // Disabling boost immediately drops to stored manual duties and emits FanDuty events.
        let evs = ec.set_fan_boost(false, 3_000).unwrap();
        assert_eq!(evs.len(), 2);
        assert_eq!(ec.observe().cpu_fan_duty_raw, 40);
        assert_eq!(ec.observe().gpu_fan_duty_raw, 50);
    }

    #[test]
    fn tier0_fan_duty_ramfan_and_charging_boundaries() {
        assert_eq!(fan_duty_raw_to_pct(0), Ok(0));
        assert_eq!(fan_duty_raw_to_pct(100), Ok(50));
        assert_eq!(fan_duty_raw_to_pct(200), Ok(100));
        assert!(fan_duty_raw_to_pct(201).is_err());

        let mut ec = Tier0EcModel::new();
        assert!(ec.set_manual_fan_duty(200, 200, 100).is_ok());
        assert!(ec.set_manual_fan_duty(201, 0, 200).is_err());
        assert!(ec.set_manual_fan_duty(0, 201, 200).is_err());

        // All-zero and >200 RamFan tables rejected; stale prev_step never locks at sentinel 0xFF.
        let mut bad = RamFanTable::default();
        bad.cpu.duty_raw = [0; RAMFAN_TABLE_POINTS];
        assert_eq!(
            ec.set_ramfan_table(bad, false),
            Err(EcModelError::AllZeroFanTable)
        );
        let (step, duty) = RamFanChannelTable::default().evaluate(25, 12);
        assert_eq!(step, 0);
        assert_eq!(duty, 0);

        // Charging boundaries: 0 (off), 19 (err), 20 (ok), 100 (ok), 101 (err).
        ec.set_touchpad_led_bit(true);
        ec.set_charge_mode(EcChargeMode::Silent);
        assert!(ec.observe().charging.touchpad_led_bit);
        assert!(ec.set_charge_end_threshold(19).is_err());
        assert!(ec.set_charge_end_threshold(101).is_err());
        ec.set_charge_end_threshold(0).unwrap();
        ec.set_battery_soc(100);
        assert!(!ec.observe().charging.limit_reached);
        ec.set_charge_end_threshold(20).unwrap();
        assert!(ec.observe().charging.limit_reached);
        ec.set_charge_end_threshold(100).unwrap();
        ec.set_battery_soc(99);
        assert!(!ec.observe().charging.limit_reached);
    }
    #[test]
    fn tier0_wave2_ramfan_prefix_validation_pct_to_raw_and_atomic_clock() {
        assert_eq!(fan_duty_pct_to_raw(0), Ok(0));
        assert_eq!(fan_duty_pct_to_raw(50), Ok(100));
        assert_eq!(fan_duty_pct_to_raw(100), Ok(200));
        assert!(matches!(
            fan_duty_pct_to_raw(101),
            Err(EcModelError::FanDutyOutOfRange { .. })
        ));

        // Unreachable trailing 0xFF-gated non-zero slots must NOT bypass AllZeroFanTable.
        let mut t = RamFanTable::default();
        for i in 0..9 {
            t.cpu.duty_raw[i] = 0;
        }
        assert_eq!(t.validate(), Err(EcModelError::AllZeroFanTable));

        // Asymmetric 0xFF sentinel must be rejected.
        let mut asym = RamFanTable::default();
        asym.cpu.up_temp_c[9] = 90;
        asym.cpu.down_temp_c[9] = 0xFF;
        assert!(matches!(
            asym.validate(),
            Err(EcModelError::InvalidRamFanHysteresis { step: 9, .. })
        ));

        // Non-monotonic up_temp_c must be rejected.
        let mut nonmono = RamFanTable::default();
        nonmono.cpu.up_temp_c[2] = 75;
        nonmono.cpu.up_temp_c[3] = 60;
        assert!(matches!(
            nonmono.validate(),
            Err(EcModelError::InvalidRamFanHysteresis { step: 3, .. })
        ));

        // Rejected set_manual_fan_duty must NOT poison last_boot_ns.
        let mut ec = Tier0EcModel::new();
        ec.step_thermal(1_000, 50, 50).unwrap();
        assert!(ec.set_manual_fan_duty(201, 50, 9_000).is_err());
        assert_eq!(ec.last_boot_ns(), Some(1_000));
        assert!(ec.step_thermal(2_000, 50, 50).is_ok());
    }

    #[test]
    fn tier0_charge_start_07d0_validation_and_hysteresis() {
        let mut ec = Tier0EcModel::new();
        assert_eq!(ec.observe().charging.start_threshold_pct, 0);

        // Bounds on 0x07D0: 0 or 20..=95 allowed; 1..=19 and 96..=100 rejected.
        assert!(ec.set_charge_start_threshold(1).is_err());
        assert!(ec.set_charge_start_threshold(19).is_err());
        assert!(ec.set_charge_start_threshold(96).is_err());
        assert!(ec.set_charge_start_threshold(100).is_err());

        // Orphaned non-zero start threshold while end_threshold == 0 must fail closed.
        assert!(ec.set_charge_start_threshold(50).is_err());

        // Set end threshold to 80%, then validate SAFE-HW-008 >= 5% hysteresis ordering.
        ec.set_charge_end_threshold(80).unwrap();
        assert!(ec.set_charge_start_threshold(80).is_err());
        assert!(ec.set_charge_start_threshold(85).is_err());
        assert!(ec.set_charge_start_threshold(76).is_err());
        ec.set_charge_start_threshold(75).unwrap();
        assert_eq!(ec.observe().charging.start_threshold_pct, 75);
        ec.set_charge_start_threshold(60).unwrap();
        assert_eq!(ec.observe().charging.start_threshold_pct, 60);

        // Lowering end threshold below active start + 5% (or disabling end while start > 0) must fail closed.
        assert!(ec.set_charge_end_threshold(64).is_err());
        assert!(ec.set_charge_end_threshold(60).is_err());
        assert!(ec.set_charge_end_threshold(50).is_err());
        assert!(ec.set_charge_end_threshold(0).is_err());

        // Hysteresis behavior:
        // 1. Below end (55%) -> charging allowed (not inhibited).
        ec.set_battery_soc(55);
        assert!(!ec.observe().charging.limit_reached);
        // 2. Inside hysteresis band (70%) while rising -> still charging (not inhibited).
        ec.set_battery_soc(70);
        assert!(!ec.observe().charging.limit_reached);
        // 3. Reaches end threshold (80%) -> inhibit latches.
        ec.set_battery_soc(80);
        assert!(ec.observe().charging.limit_reached);
        // 4. Discharges into hysteresis band (70%, 61%) -> inhibit stays latched.
        ec.set_battery_soc(70);
        assert!(ec.observe().charging.limit_reached);
        ec.set_battery_soc(61);
        assert!(ec.observe().charging.limit_reached);
        // 5. Drops to <= start threshold (60%) -> inhibit clears and charging resumes.
        ec.set_battery_soc(60);
        assert!(!ec.observe().charging.limit_reached);
        // 6. Rises again to 75% -> remains uninhibited until reaching 80%.
        ec.set_battery_soc(75);
        assert!(!ec.observe().charging.limit_reached);

        // Disabling start threshold (0) restores direct end-threshold check.
        ec.set_charge_start_threshold(0).unwrap();
        ec.set_battery_soc(80);
        assert!(ec.observe().charging.limit_reached);
        ec.set_battery_soc(79);
        assert!(!ec.observe().charging.limit_reached);
    }

    #[test]
    fn tier0_rc_a3_02_shifted_ramfan_layout_and_safe_hw_003_bounds() {
        // 1. Shifted-by-1 Uniwill RamFan 1.5 hardware layout (matches ucc-hardware::ramfan::encode_fan_table):
        //    up[0..4] = [40, 60, 80, 90], up[4..16] = 0xFF;
        //    down[0] = 0xFF, down[1..=4] = [36, 56, 76, 86], down[5..16] = 0xFF.
        let mut shifted = RamFanChannelTable {
            up_temp_c: [
                40, 60, 80, 90, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
                0xFF,
            ],
            down_temp_c: [
                0xFF, 36, 56, 76, 86, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
                0xFF,
            ],
            duty_raw: [
                0, 40, 100, 160, 160, 160, 160, 160, 160, 160, 160, 160, 160, 160, 160, 160,
            ],
        };
        assert!(shifted.validate().is_ok());
        assert_eq!(shifted.evaluate(35, 0), (0, 0));
        assert_eq!(shifted.evaluate(60, 0), (1, 40));
        assert_eq!(shifted.evaluate(80, 1), (2, 100));
        assert_eq!(shifted.evaluate(92, 2), (3, 160));
        // Hysteresis: stays on step 3 at 87 C (> down[4]=86), drops to step 2 at 86 C.
        assert_eq!(shifted.evaluate(87, 3), (3, 160));
        assert_eq!(shifted.evaluate(86, 3), (2, 100));

        // 2. SAFE-HW-003: 0% duty at 80..89 C must be rejected.
        shifted.duty_raw[2] = 0;
        assert!(matches!(
            shifted.validate(),
            Err(EcModelError::UnsafeHighTempFanDuty { temp_c: 80, .. })
        ));

        // 3. SAFE-HW-003: table whose highest breakpoint is < 90 C with < 30% (< 60 raw) duty
        //    must be rejected because effective duty at 90 C is < 60 raw.
        let low_cap = RamFanChannelTable {
            up_temp_c: [
                40, 50, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
                0xFF, 0xFF,
            ],
            down_temp_c: [
                36, 46, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
                0xFF, 0xFF,
            ],
            duty_raw: [
                0, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20,
            ],
        };
        assert!(matches!(
            low_cap.validate(),
            Err(EcModelError::UnsafeHighTempFanDuty {
                temp_c: 90,
                raw_duty: 20,
                min_duty: 60,
                ..
            })
        ));
    }

    #[test]
    fn tier0_rc_a3_09_shifted_ramfan_untouched_down0_and_zero_c_floor() {
        // 1. 4-point shifted curve with untouched EC default down_temp_c[0] = 36.
        let shifted_4 = RamFanChannelTable {
            up_temp_c: [
                40, 60, 80, 90, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
                0xFF,
            ],
            down_temp_c: [
                36, 36, 56, 76, 86, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
                0xFF,
            ],
            duty_raw: [
                0, 40, 100, 160, 160, 160, 160, 160, 160, 160, 160, 160, 160, 160, 160, 160,
            ],
        };
        assert!(shifted_4.validate().is_ok());
        assert_eq!(shifted_4.evaluate(80, 0), (2, 100));
        assert_eq!(shifted_4.evaluate(86, 3), (2, 100));

        // 2. 1-point shifted curve with untouched down_temp_c[0] = 36.
        let shifted_1 = RamFanChannelTable {
            up_temp_c: [
                50, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
                0xFF, 0xFF,
            ],
            down_temp_c: [
                36, 46, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
                0xFF, 0xFF,
            ],
            duty_raw: [120; RAMFAN_TABLE_POINTS],
        };
        assert!(shifted_1.validate().is_ok());
        assert_eq!(shifted_1.evaluate(90, 0), (0, 120));

        // 3. 16-point shifted curve (m = 15 transitions, up[15] = 0xFF, down[15] != 0xFF)
        //    with untouched down_temp_c[0] = 36 and 0 C floor point (up[0] = 0, down[1] = 0).
        let mut shifted_16 = RamFanChannelTable {
            up_temp_c: [0xFF; RAMFAN_TABLE_POINTS],
            down_temp_c: [0xFF; RAMFAN_TABLE_POINTS],
            duty_raw: [0; RAMFAN_TABLE_POINTS],
        };
        shifted_16.down_temp_c[0] = 36;
        for i in 0..15 {
            let up = if i == 0 { 0 } else { (i as u8) * 6 + 10 };
            shifted_16.up_temp_c[i] = up;
            shifted_16.down_temp_c[i + 1] = up.saturating_sub(4);
            shifted_16.duty_raw[i] = ((i as u8) + 1) * 12;
        }
        shifted_16.duty_raw[15] = 180;
        assert!(shifted_16.validate().is_ok());
        assert_eq!(shifted_16.evaluate(95, 0), (14, 180));

        // 4. Invalid 0 C floor with down[1] > 0 must still fail closed.
        let mut bad_zero_floor = shifted_16;
        bad_zero_floor.down_temp_c[1] = 1;
        assert!(matches!(
            bad_zero_floor.validate(),
            Err(EcModelError::InvalidRamFanHysteresis {
                step: 1,
                up_temp_c: 0,
                down_temp_c: 1,
            })
        ));
    }
}
