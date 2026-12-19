// SPDX-License-Identifier: GPL-3.0-or-later

//! Windows Power Management API (`powrprof.dll`) CPU tuning abstraction (`M15.3`).
//!
//! Provides a portable trait boundary ([`WindowsPowerTransport`]) and
//! [`WindowsPowerController`] for managing Windows processor power settings
//! (Energy Performance Preference / EPP, minimum and maximum processor throttle
//! percentages, maximum frequency in MHz, and processor boost mode) across AC
//! and DC power sources.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use thiserror::Error;

/// Binary-compatible Windows `GUID` structure (`repr(C)`), aliased to [`crate::WinGuid`].
pub type PowerGuid = crate::WinGuid;

/// Processor power settings subgroup (`{54533251-82BE-4824-96C1-47B60B740D00}`).
pub const GUID_PROCESSOR_SETTINGS_SUBGROUP: PowerGuid = PowerGuid::new(
    0x5453_3251,
    0x82BE,
    0x4824,
    [0x96, 0xC1, 0x47, 0xB6, 0x0B, 0x74, 0x0D, 0x00],
);

/// Processor energy performance preference policy / EPP (`{36687F9E-E3A5-4DBF-B1DC-15EB381C6863}`).
pub const GUID_PROCESSOR_PERF_ENERGY_PREFERENCE: PowerGuid = PowerGuid::new(
    0x3668_7F9E,
    0xE3A5,
    0x4DBF,
    [0xB1, 0xDC, 0x15, 0xEB, 0x38, 0x1C, 0x68, 0x63],
);

/// Minimum processor state percentage (`{893DEE8E-2BEF-41E0-89C6-B55D0929964C}`).
pub const GUID_PROCESSOR_THROTTLE_MINIMUM: PowerGuid = PowerGuid::new(
    0x893D_EE8E,
    0x2BEF,
    0x41E0,
    [0x89, 0xC6, 0xB5, 0x5D, 0x09, 0x29, 0x96, 0x4C],
);

/// Maximum processor state percentage (`{BC5038F7-23E0-4960-96DA-33ABAF5935EC}`).
pub const GUID_PROCESSOR_THROTTLE_MAXIMUM: PowerGuid = PowerGuid::new(
    0xBC50_38F7,
    0x23E0,
    0x4960,
    [0x96, 0xDA, 0x33, 0xAB, 0xAF, 0x59, 0x35, 0xEC],
);

/// Maximum processor frequency in MHz; `0` means unlimited (`{75B0AE3F-BCE0-45A7-8C89-C9611C25E100}`).
pub const GUID_PROCESSOR_FREQUENCY_MAXIMUM: PowerGuid = PowerGuid::new(
    0x75B0_AE3F,
    0xBCE0,
    0x45A7,
    [0x8C, 0x89, 0xC9, 0x61, 0x1C, 0x25, 0xE1, 0x00],
);

/// Processor performance boost mode (`{BE337238-0D82-4146-A960-4F3749D470C7}`).
pub const GUID_PROCESSOR_PERF_BOOST_MODE: PowerGuid = PowerGuid::new(
    0xBE33_7238,
    0x0D82,
    0x4146,
    [0xA9, 0x60, 0x4F, 0x37, 0x49, 0xD4, 0x70, 0xC7],
);

/// Windows 11 hybrid CPU Class 1 (P-core) EPP (`{36687F9E-E3A5-4DBF-B1DC-15EB381C6864}`).
pub const GUID_PROCESSOR_PERF_ENERGY_PREFERENCE1: PowerGuid = PowerGuid::new(
    0x3668_7F9E,
    0xE3A5,
    0x4DBF,
    [0xB1, 0xDC, 0x15, 0xEB, 0x38, 0x1C, 0x68, 0x64],
);

/// Windows 11 hybrid CPU Class 1 (P-core) minimum processor state (`{893DEE8E-2BEF-41E0-89C6-B55D0929964D}`).
pub const GUID_PROCESSOR_THROTTLE_MINIMUM1: PowerGuid = PowerGuid::new(
    0x893D_EE8E,
    0x2BEF,
    0x41E0,
    [0x89, 0xC6, 0xB5, 0x5D, 0x09, 0x29, 0x96, 0x4D],
);

/// Windows 11 hybrid CPU Class 1 (P-core) maximum processor state (`{BC5038F7-23E0-4960-96DA-33ABAF5935ED}`).
pub const GUID_PROCESSOR_THROTTLE_MAXIMUM1: PowerGuid = PowerGuid::new(
    0xBC50_38F7,
    0x23E0,
    0x4960,
    [0x96, 0xDA, 0x33, 0xAB, 0xAF, 0x59, 0x35, 0xED],
);

/// Windows 11 hybrid CPU Class 1 (P-core) maximum frequency in MHz (`{75B0AE3F-BCE0-45A7-8C89-C9611C25E101}`).
pub const GUID_PROCESSOR_FREQUENCY_MAXIMUM1: PowerGuid = PowerGuid::new(
    0x75B0_AE3F,
    0xBCE0,
    0x45A7,
    [0x8C, 0x89, 0xC9, 0x61, 0x1C, 0x25, 0xE1, 0x01],
);

/// Windows 11 hybrid CPU Class 1 (P-core) boost mode (`{BE337238-0D82-4146-A960-4F3749D470C8}`).
pub const GUID_PROCESSOR_PERF_BOOST_MODE1: PowerGuid = PowerGuid::new(
    0xBE33_7238,
    0x0D82,
    0x4146,
    [0xA9, 0x60, 0x4F, 0x37, 0x49, 0xD4, 0x70, 0xC8],
);

const WIN32_ERROR_FILE_NOT_FOUND: u32 = 2;

fn class1_setting_guid(setting: PowerGuid) -> Option<PowerGuid> {
    if setting == GUID_PROCESSOR_PERF_ENERGY_PREFERENCE {
        Some(GUID_PROCESSOR_PERF_ENERGY_PREFERENCE1)
    } else if setting == GUID_PROCESSOR_THROTTLE_MINIMUM {
        Some(GUID_PROCESSOR_THROTTLE_MINIMUM1)
    } else if setting == GUID_PROCESSOR_THROTTLE_MAXIMUM {
        Some(GUID_PROCESSOR_THROTTLE_MAXIMUM1)
    } else if setting == GUID_PROCESSOR_FREQUENCY_MAXIMUM {
        Some(GUID_PROCESSOR_FREQUENCY_MAXIMUM1)
    } else if setting == GUID_PROCESSOR_PERF_BOOST_MODE {
        Some(GUID_PROCESSOR_PERF_BOOST_MODE1)
    } else {
        None
    }
}

fn is_setting_absent_error(err: &WindowsPowerError) -> bool {
    matches!(
        err,
        WindowsPowerError::Unsupported(_)
            | WindowsPowerError::Win32Error {
                code: WIN32_ERROR_FILE_NOT_FOUND,
                ..
            }
    )
}

/// Active Windows power source selector (AC adapter vs. DC battery).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum WindowsPowerSource {
    Ac,
    Dc,
}

/// Windows processor performance boost mode values (`GUID_PROCESSOR_PERF_BOOST_MODE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum BoostMode {
    Disabled = 0,
    Enabled = 1,
    Aggressive = 2,
    EfficientEnabled = 3,
    EfficientAggressive = 4,
    AggressiveAtGuaranteed = 5,
    EfficientAggressiveAtGuaranteed = 6,
}

impl BoostMode {
    /// Converts a raw Windows `DWORD` boost mode value into [`BoostMode`].
    pub const fn from_raw(value: u32) -> Option<Self> {
        match value {
            0 => Some(Self::Disabled),
            1 => Some(Self::Enabled),
            2 => Some(Self::Aggressive),
            3 => Some(Self::EfficientEnabled),
            4 => Some(Self::EfficientAggressive),
            5 => Some(Self::AggressiveAtGuaranteed),
            6 => Some(Self::EfficientAggressiveAtGuaranteed),
            _ => None,
        }
    }

    /// Returns the raw Windows `DWORD` boost mode value.
    pub const fn as_raw(self) -> u32 {
        self as u32
    }
}

/// Errors returned by Windows Power Management API operations.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum WindowsPowerError {
    #[error("Windows Power Management API is unavailable")]
    Unavailable,
    #[error("Invalid power setting argument: {0}")]
    InvalidArgument(&'static str),
    #[error("Unsupported power setting value: {0}")]
    Unsupported(&'static str),
    #[error("Win32 {api} failed with error code {code:#010x}")]
    Win32Error { api: &'static str, code: u32 },
}

/// Maps a UCC EPP preference string to the standard Windows EPP percentage (`0..=100`).
pub fn epp_str_to_percent(epp: &str) -> Result<u32, WindowsPowerError> {
    let trimmed = epp.trim();
    if trimmed.eq_ignore_ascii_case("performance") {
        Ok(0)
    } else if trimmed.eq_ignore_ascii_case("balance_performance") {
        Ok(33)
    } else if trimmed.eq_ignore_ascii_case("balance_power") {
        Ok(66)
    } else if trimmed.eq_ignore_ascii_case("power") {
        Ok(100)
    } else {
        Err(WindowsPowerError::InvalidArgument(
            "EPP string must be one of performance, balance_performance, balance_power, power",
        ))
    }
}

/// Maps a Windows EPP percentage (`0..=100`) to the nearest UCC EPP preference string.
pub fn epp_percent_to_str(percent: u32) -> Result<&'static str, WindowsPowerError> {
    match percent {
        0..=16 => Ok("performance"),
        17..=49 => Ok("balance_performance"),
        50..=83 => Ok("balance_power"),
        84..=100 => Ok("power"),
        _ => Err(WindowsPowerError::InvalidArgument(
            "EPP percentage must be within 0..=100",
        )),
    }
}

/// Recorded write operation for deterministic mock verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowsPowerWrite {
    WriteValue {
        source: WindowsPowerSource,
        subgroup: PowerGuid,
        setting: PowerGuid,
        value: u32,
    },
    ApplyActiveScheme,
}

/// Scoped handle pinned to a single active Windows power scheme GUID for the duration
/// of a batched read/write/rollback/apply transaction.
pub trait ActiveSchemeScope {
    /// Reads a `DWORD` value index for `subgroup`/`setting` under `source` on the pinned scheme.
    fn read_value_index(
        &self,
        source: WindowsPowerSource,
        subgroup: PowerGuid,
        setting: PowerGuid,
    ) -> Result<u32, WindowsPowerError>;

    /// Writes a `DWORD` value index for `subgroup`/`setting` under `source` on the pinned scheme.
    fn write_value_index(
        &self,
        source: WindowsPowerSource,
        subgroup: PowerGuid,
        setting: PowerGuid,
        value: u32,
    ) -> Result<(), WindowsPowerError>;

    /// Re-applies the pinned Windows power scheme so written values take immediate effect.
    fn apply_scheme(&self) -> Result<(), WindowsPowerError>;
}

/// Low-level transport seam over Windows `powrprof.dll` power-scheme reads and writes.
pub trait WindowsPowerTransport: Send + Sync {
    /// Returns `true` when the active Windows power scheme is accessible.
    fn is_available(&self) -> bool;

    /// Reads a `DWORD` value index for `subgroup`/`setting` under `source` (AC or DC).
    fn read_value_index(
        &self,
        source: WindowsPowerSource,
        subgroup: PowerGuid,
        setting: PowerGuid,
    ) -> Result<u32, WindowsPowerError>;

    /// Writes a `DWORD` value index for `subgroup`/`setting` under `source` (AC or DC).
    fn write_value_index(
        &self,
        source: WindowsPowerSource,
        subgroup: PowerGuid,
        setting: PowerGuid,
        value: u32,
    ) -> Result<(), WindowsPowerError>;

    /// Re-applies the active Windows power scheme so written values take immediate effect.
    fn apply_active_scheme(&self) -> Result<(), WindowsPowerError>;

    /// Runs `op` against a single pinned active power scheme GUID across reads, writes,
    /// rollbacks, and the final scheme apply.
    ///
    /// The default implementation delegates directly to `self`'s trait methods so mock
    /// transports continue working unchanged.
    fn with_active_scheme(
        &self,
        op: &mut dyn FnMut(&dyn ActiveSchemeScope) -> Result<(), WindowsPowerError>,
    ) -> Result<(), WindowsPowerError> {
        struct DefaultSchemeScope<'a, T: WindowsPowerTransport + ?Sized>(&'a T);

        impl<T: WindowsPowerTransport + ?Sized> ActiveSchemeScope for DefaultSchemeScope<'_, T> {
            fn read_value_index(
                &self,
                source: WindowsPowerSource,
                subgroup: PowerGuid,
                setting: PowerGuid,
            ) -> Result<u32, WindowsPowerError> {
                self.0.read_value_index(source, subgroup, setting)
            }

            fn write_value_index(
                &self,
                source: WindowsPowerSource,
                subgroup: PowerGuid,
                setting: PowerGuid,
                value: u32,
            ) -> Result<(), WindowsPowerError> {
                self.0.write_value_index(source, subgroup, setting, value)
            }

            fn apply_scheme(&self) -> Result<(), WindowsPowerError> {
                self.0.apply_active_scheme()
            }
        }

        let scope = DefaultSchemeScope(self);
        op(&scope)
    }
}

type PowerSettingKey = (WindowsPowerSource, PowerGuid, PowerGuid);

/// Deterministic in-memory mock [`WindowsPowerTransport`] with write journal.
#[derive(Debug)]
pub struct MockWindowsPowerTransport {
    available: Mutex<bool>,
    fail_writes: Mutex<bool>,
    values: Mutex<BTreeMap<PowerSettingKey, u32>>,
    journal: Mutex<Vec<WindowsPowerWrite>>,
}

impl Default for MockWindowsPowerTransport {
    fn default() -> Self {
        Self::new(true)
    }
}

impl MockWindowsPowerTransport {
    /// Creates a mock power transport seeded with standard Windows defaults for AC and DC.
    pub fn new(available: bool) -> Self {
        let mut values = BTreeMap::new();
        for source in [WindowsPowerSource::Ac, WindowsPowerSource::Dc] {
            let epp_default = match source {
                WindowsPowerSource::Ac => 33,
                WindowsPowerSource::Dc => 66,
            };
            values.insert(
                (
                    source,
                    GUID_PROCESSOR_SETTINGS_SUBGROUP,
                    GUID_PROCESSOR_PERF_ENERGY_PREFERENCE,
                ),
                epp_default,
            );
            values.insert(
                (
                    source,
                    GUID_PROCESSOR_SETTINGS_SUBGROUP,
                    GUID_PROCESSOR_THROTTLE_MINIMUM,
                ),
                5,
            );
            values.insert(
                (
                    source,
                    GUID_PROCESSOR_SETTINGS_SUBGROUP,
                    GUID_PROCESSOR_THROTTLE_MAXIMUM,
                ),
                100,
            );
            values.insert(
                (
                    source,
                    GUID_PROCESSOR_SETTINGS_SUBGROUP,
                    GUID_PROCESSOR_FREQUENCY_MAXIMUM,
                ),
                0,
            );
            values.insert(
                (
                    source,
                    GUID_PROCESSOR_SETTINGS_SUBGROUP,
                    GUID_PROCESSOR_PERF_BOOST_MODE,
                ),
                BoostMode::Aggressive.as_raw(),
            );
        }

        Self {
            available: Mutex::new(available),
            fail_writes: Mutex::new(false),
            values: Mutex::new(values),
            journal: Mutex::new(Vec::new()),
        }
    }

    /// Toggles transport availability for error-path testing.
    pub fn set_available(&self, available: bool) {
        *self.available.lock().unwrap_or_else(|e| e.into_inner()) = available;
    }

    /// Forces subsequent writes and scheme applies to fail with [`WindowsPowerError::Unavailable`].
    pub fn set_fail_writes(&self, fail: bool) {
        *self.fail_writes.lock().unwrap_or_else(|e| e.into_inner()) = fail;
    }

    /// Directly seeds a setting value without recording a journal entry.
    pub fn seed_value(
        &self,
        source: WindowsPowerSource,
        subgroup: PowerGuid,
        setting: PowerGuid,
        value: u32,
    ) {
        self.values
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((source, subgroup, setting), value);
    }

    /// Inspects the stored value for a setting without going through the controller.
    pub fn get_value(
        &self,
        source: WindowsPowerSource,
        subgroup: PowerGuid,
        setting: PowerGuid,
    ) -> Option<u32> {
        self.values
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(source, subgroup, setting))
            .copied()
    }

    /// Returns a snapshot of recorded write operations in exact execution order.
    pub fn journal(&self) -> Vec<WindowsPowerWrite> {
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Clears the recorded write journal.
    pub fn clear_journal(&self) {
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

impl WindowsPowerTransport for MockWindowsPowerTransport {
    fn is_available(&self) -> bool {
        *self.available.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn read_value_index(
        &self,
        source: WindowsPowerSource,
        subgroup: PowerGuid,
        setting: PowerGuid,
    ) -> Result<u32, WindowsPowerError> {
        if !self.is_available() {
            return Err(WindowsPowerError::Unavailable);
        }
        self.values
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(source, subgroup, setting))
            .copied()
            .ok_or(WindowsPowerError::Unsupported(
                "Requested power setting is not seeded in mock transport",
            ))
    }

    fn write_value_index(
        &self,
        source: WindowsPowerSource,
        subgroup: PowerGuid,
        setting: PowerGuid,
        value: u32,
    ) -> Result<(), WindowsPowerError> {
        if !self.is_available() || *self.fail_writes.lock().unwrap_or_else(|e| e.into_inner()) {
            return Err(WindowsPowerError::Unavailable);
        }
        self.values
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((source, subgroup, setting), value);
        self.journal.lock().unwrap_or_else(|e| e.into_inner()).push(
            WindowsPowerWrite::WriteValue {
                source,
                subgroup,
                setting,
                value,
            },
        );
        Ok(())
    }

    fn apply_active_scheme(&self) -> Result<(), WindowsPowerError> {
        if !self.is_available() || *self.fail_writes.lock().unwrap_or_else(|e| e.into_inner()) {
            return Err(WindowsPowerError::Unavailable);
        }
        self.journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(WindowsPowerWrite::ApplyActiveScheme);
        Ok(())
    }
}

/// High-level controller for Windows processor power management settings.
pub struct WindowsPowerController {
    transport: Arc<dyn WindowsPowerTransport>,
}

impl WindowsPowerController {
    /// Creates a controller backed by `transport`.
    pub fn new(transport: Arc<dyn WindowsPowerTransport>) -> Self {
        Self { transport }
    }

    /// Returns `true` if the underlying power transport is currently available.
    pub fn is_available(&self) -> bool {
        self.transport.is_available()
    }

    /// Reads the raw Windows EPP percentage (`0..=100`) for `source`.
    pub fn read_epp_percent(&self, source: WindowsPowerSource) -> Result<u32, WindowsPowerError> {
        let raw = self.transport.read_value_index(
            source,
            GUID_PROCESSOR_SETTINGS_SUBGROUP,
            GUID_PROCESSOR_PERF_ENERGY_PREFERENCE,
        )?;
        if raw > 100 {
            return Err(WindowsPowerError::Unsupported(
                "Windows returned EPP percentage outside 0..=100",
            ));
        }
        Ok(raw)
    }

    /// Reads the active EPP setting as a canonical UCC EPP string.
    pub fn read_epp_str(
        &self,
        source: WindowsPowerSource,
    ) -> Result<&'static str, WindowsPowerError> {
        let percent = self.read_epp_percent(source)?;
        epp_percent_to_str(percent)
    }

    fn write_and_apply_setting(
        &self,
        source: WindowsPowerSource,
        setting: PowerGuid,
        value: u32,
    ) -> Result<(), WindowsPowerError> {
        let class1 = class1_setting_guid(setting);
        self.transport.with_active_scheme(&mut |scheme| {
            let prev =
                match scheme.read_value_index(source, GUID_PROCESSOR_SETTINGS_SUBGROUP, setting) {
                    Ok(v) => Some(v),
                    Err(err) if is_setting_absent_error(&err) => None,
                    Err(err) => return Err(err),
                };
            let prev_c1 = match class1 {
                Some(c1_guid) => {
                    match scheme.read_value_index(source, GUID_PROCESSOR_SETTINGS_SUBGROUP, c1_guid)
                    {
                        Ok(v) => Some(v),
                        Err(err) if is_setting_absent_error(&err) => None,
                        Err(err) => return Err(err),
                    }
                }
                None => None,
            };
            if prev == Some(value) && prev_c1.is_none_or(|v| v == value) {
                return Ok(());
            }

            let wrote_primary = if prev != Some(value) {
                scheme.write_value_index(
                    source,
                    GUID_PROCESSOR_SETTINGS_SUBGROUP,
                    setting,
                    value,
                )?;
                true
            } else {
                false
            };

            let wrote_c1 = if let (Some(c1_guid), Some(old_c1)) = (class1, prev_c1) {
                if old_c1 != value {
                    match scheme.write_value_index(
                        source,
                        GUID_PROCESSOR_SETTINGS_SUBGROUP,
                        c1_guid,
                        value,
                    ) {
                        Ok(()) => true,
                        Err(err) if is_setting_absent_error(&err) => false,
                        Err(err) => {
                            if wrote_primary {
                                if let Some(old) = prev {
                                    let _ = scheme.write_value_index(
                                        source,
                                        GUID_PROCESSOR_SETTINGS_SUBGROUP,
                                        setting,
                                        old,
                                    );
                                }
                            }
                            return Err(err);
                        }
                    }
                } else {
                    false
                }
            } else {
                false
            };

            if let Err(err) = scheme.apply_scheme() {
                if wrote_c1 {
                    if let (Some(c1_guid), Some(old_c1)) = (class1, prev_c1) {
                        let _ = scheme.write_value_index(
                            source,
                            GUID_PROCESSOR_SETTINGS_SUBGROUP,
                            c1_guid,
                            old_c1,
                        );
                    }
                }
                if wrote_primary {
                    if let Some(old) = prev {
                        let _ = scheme.write_value_index(
                            source,
                            GUID_PROCESSOR_SETTINGS_SUBGROUP,
                            setting,
                            old,
                        );
                    }
                }
                return Err(err);
            }
            Ok(())
        })
    }

    /// Writes a validated Windows EPP percentage (`0..=100`) and re-applies the active scheme.
    pub fn set_epp_percent(
        &self,
        source: WindowsPowerSource,
        percent: u32,
    ) -> Result<(), WindowsPowerError> {
        if percent > 100 {
            return Err(WindowsPowerError::InvalidArgument(
                "EPP percentage must be within 0..=100",
            ));
        }
        self.write_and_apply_setting(source, GUID_PROCESSOR_PERF_ENERGY_PREFERENCE, percent)
    }

    /// Writes a UCC EPP preference string (`performance`, `balance_performance`, `balance_power`, `power`).
    pub fn set_epp_str(
        &self,
        source: WindowsPowerSource,
        epp: &str,
    ) -> Result<(), WindowsPowerError> {
        let percent = epp_str_to_percent(epp)?;
        self.set_epp_percent(source, percent)
    }

    /// Reads `(min_percent, max_percent)` processor throttle bounds for `source`.
    pub fn read_throttle_bounds(
        &self,
        source: WindowsPowerSource,
    ) -> Result<(u32, u32), WindowsPowerError> {
        let mut bounds = (0u32, 0u32);
        self.transport.with_active_scheme(&mut |scheme| {
            let min = scheme.read_value_index(
                source,
                GUID_PROCESSOR_SETTINGS_SUBGROUP,
                GUID_PROCESSOR_THROTTLE_MINIMUM,
            )?;
            let max = scheme.read_value_index(
                source,
                GUID_PROCESSOR_SETTINGS_SUBGROUP,
                GUID_PROCESSOR_THROTTLE_MAXIMUM,
            )?;
            bounds = (min, max);
            Ok(())
        })?;
        let (min, max) = bounds;
        if min > 100 || max > 100 {
            return Err(WindowsPowerError::Unsupported(
                "Windows returned throttle percentage outside 0..=100",
            ));
        }
        Ok((min, max))
    }

    /// Sets CPU minimum and maximum throttle percentages (`0..=100`, `min <= max`).
    ///
    /// Orders writes safely so the active minimum throttle never transiently exceeds
    /// the active maximum throttle: raises maximum first when `min_percent > current_max`,
    /// otherwise writes minimum first.
    pub fn set_throttle_bounds(
        &self,
        source: WindowsPowerSource,
        min_percent: u32,
        max_percent: u32,
    ) -> Result<(), WindowsPowerError> {
        if min_percent > 100 || max_percent > 100 {
            return Err(WindowsPowerError::InvalidArgument(
                "Throttle percentages must be within 0..=100",
            ));
        }
        if min_percent > max_percent {
            return Err(WindowsPowerError::InvalidArgument(
                "Minimum throttle percentage must not exceed maximum throttle percentage",
            ));
        }

        self.transport.with_active_scheme(&mut |scheme| {
            let prev_min = match scheme.read_value_index(
                source,
                GUID_PROCESSOR_SETTINGS_SUBGROUP,
                GUID_PROCESSOR_THROTTLE_MINIMUM,
            ) {
                Ok(v) => Some(v),
                Err(err) if is_setting_absent_error(&err) => None,
                Err(err) => return Err(err),
            };
            let prev_max = match scheme.read_value_index(
                source,
                GUID_PROCESSOR_SETTINGS_SUBGROUP,
                GUID_PROCESSOR_THROTTLE_MAXIMUM,
            ) {
                Ok(v) => Some(v),
                Err(err) if is_setting_absent_error(&err) => None,
                Err(err) => return Err(err),
            };
            let prev_min_c1 = match scheme.read_value_index(
                source,
                GUID_PROCESSOR_SETTINGS_SUBGROUP,
                GUID_PROCESSOR_THROTTLE_MINIMUM1,
            ) {
                Ok(v) => Some(v),
                Err(err) if is_setting_absent_error(&err) => None,
                Err(err) => return Err(err),
            };
            let prev_max_c1 = match scheme.read_value_index(
                source,
                GUID_PROCESSOR_SETTINGS_SUBGROUP,
                GUID_PROCESSOR_THROTTLE_MAXIMUM1,
            ) {
                Ok(v) => Some(v),
                Err(err) if is_setting_absent_error(&err) => None,
                Err(err) => return Err(err),
            };
            if prev_min == Some(min_percent)
                && prev_max == Some(max_percent)
                && prev_min_c1.is_none_or(|v| v == min_percent)
                && prev_max_c1.is_none_or(|v| v == max_percent)
            {
                return Ok(());
            }
            let current_max = prev_max.unwrap_or(100);
            let max_first = min_percent > current_max;

            let [(g1, v1, p1), (g2, v2, p2)] = if max_first {
                [
                    (GUID_PROCESSOR_THROTTLE_MAXIMUM, max_percent, prev_max),
                    (GUID_PROCESSOR_THROTTLE_MINIMUM, min_percent, prev_min),
                ]
            } else {
                [
                    (GUID_PROCESSOR_THROTTLE_MINIMUM, min_percent, prev_min),
                    (GUID_PROCESSOR_THROTTLE_MAXIMUM, max_percent, prev_max),
                ]
            };

            let c1_max_first = min_percent > prev_max_c1.unwrap_or(100);
            let [(c1_g1, c1_v1, c1_p1), (c1_g2, c1_v2, c1_p2)] = if c1_max_first {
                [
                    (GUID_PROCESSOR_THROTTLE_MAXIMUM1, max_percent, prev_max_c1),
                    (GUID_PROCESSOR_THROTTLE_MINIMUM1, min_percent, prev_min_c1),
                ]
            } else {
                [
                    (GUID_PROCESSOR_THROTTLE_MINIMUM1, min_percent, prev_min_c1),
                    (GUID_PROCESSOR_THROTTLE_MAXIMUM1, max_percent, prev_max_c1),
                ]
            };

            let mut wrote: Vec<(PowerGuid, u32)> = Vec::with_capacity(4);
            let rollback = |written: &[(PowerGuid, u32)]| {
                // Roll back in reverse write order so min never transiently exceeds max.
                for &(guid, old_val) in written.iter().rev() {
                    let _ = scheme.write_value_index(
                        source,
                        GUID_PROCESSOR_SETTINGS_SUBGROUP,
                        guid,
                        old_val,
                    );
                }
            };

            if p1 != Some(v1) {
                scheme.write_value_index(source, GUID_PROCESSOR_SETTINGS_SUBGROUP, g1, v1)?;
                if let Some(old1) = p1 {
                    wrote.push((g1, old1));
                }
            }

            if p2 != Some(v2) {
                if let Err(err) =
                    scheme.write_value_index(source, GUID_PROCESSOR_SETTINGS_SUBGROUP, g2, v2)
                {
                    rollback(&wrote);
                    return Err(err);
                }
                if let Some(old2) = p2 {
                    wrote.push((g2, old2));
                }
            }

            for (c1_guid, c1_val, c1_prev) in [(c1_g1, c1_v1, c1_p1), (c1_g2, c1_v2, c1_p2)] {
                if let Some(old_c1) = c1_prev {
                    if old_c1 != c1_val {
                        match scheme.write_value_index(
                            source,
                            GUID_PROCESSOR_SETTINGS_SUBGROUP,
                            c1_guid,
                            c1_val,
                        ) {
                            Ok(()) => wrote.push((c1_guid, old_c1)),
                            Err(err) if is_setting_absent_error(&err) => {}
                            Err(err) => {
                                rollback(&wrote);
                                return Err(err);
                            }
                        }
                    }
                }
            }

            if let Err(err) = scheme.apply_scheme() {
                rollback(&wrote);
                return Err(err);
            }
            Ok(())
        })
    }

    /// Reads the configured maximum processor frequency in MHz (`0` = unlimited).
    pub fn read_max_frequency_mhz(
        &self,
        source: WindowsPowerSource,
    ) -> Result<u32, WindowsPowerError> {
        self.transport.read_value_index(
            source,
            GUID_PROCESSOR_SETTINGS_SUBGROUP,
            GUID_PROCESSOR_FREQUENCY_MAXIMUM,
        )
    }

    /// Sets the maximum processor frequency in MHz (`0` = unlimited) and re-applies the active scheme.
    pub fn set_max_frequency_mhz(
        &self,
        source: WindowsPowerSource,
        max_mhz: u32,
    ) -> Result<(), WindowsPowerError> {
        self.write_and_apply_setting(source, GUID_PROCESSOR_FREQUENCY_MAXIMUM, max_mhz)
    }

    /// Reads the active processor performance boost mode for `source`.
    pub fn read_boost_mode(
        &self,
        source: WindowsPowerSource,
    ) -> Result<BoostMode, WindowsPowerError> {
        let raw = self.transport.read_value_index(
            source,
            GUID_PROCESSOR_SETTINGS_SUBGROUP,
            GUID_PROCESSOR_PERF_BOOST_MODE,
        )?;
        BoostMode::from_raw(raw).ok_or(WindowsPowerError::Unsupported(
            "Windows returned unrecognized boost mode value",
        ))
    }

    /// Writes the processor performance boost mode and re-applies the active scheme.
    pub fn set_boost_mode(
        &self,
        source: WindowsPowerSource,
        mode: BoostMode,
    ) -> Result<(), WindowsPowerError> {
        self.write_and_apply_setting(source, GUID_PROCESSOR_PERF_BOOST_MODE, mode.as_raw())
    }

    /// Convenience toggle for processor turbo/boost (`true` = `Aggressive`, `false` = `Disabled`).
    pub fn set_turbo_enabled(
        &self,
        source: WindowsPowerSource,
        enabled: bool,
    ) -> Result<(), WindowsPowerError> {
        let mode = if enabled {
            BoostMode::Aggressive
        } else {
            BoostMode::Disabled
        };
        self.set_boost_mode(source, mode)
    }
}

#[cfg(windows)]
mod win32 {
    use super::{
        ActiveSchemeScope, PowerGuid, WindowsPowerError, WindowsPowerSource, WindowsPowerTransport,
    };
    use std::ffi::c_void;
    use std::ptr;

    const ERROR_SUCCESS: u32 = 0;
    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;

    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(hmem: *mut c_void) -> *mut c_void;
        fn LoadLibraryExW(
            lp_lib_file_name: *const u16,
            h_file: *mut c_void,
            dw_flags: u32,
        ) -> *mut c_void;
        fn GetProcAddress(
            h_module: *mut c_void,
            lp_proc_name: *const std::ffi::c_char,
        ) -> *const c_void;
        fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
    }

    struct LibraryGuard(*mut c_void);

    impl LibraryGuard {
        fn disarm(mut self) {
            self.0 = ptr::null_mut();
        }
    }

    impl Drop for LibraryGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is a valid HMODULE returned by `LoadLibraryExW`.
                unsafe {
                    let _ = FreeLibrary(self.0);
                }
                self.0 = ptr::null_mut();
            }
        }
    }

    type FnPowerGetActiveScheme =
        unsafe extern "system" fn(*const c_void, *mut *mut PowerGuid) -> u32;
    type FnPowerReadValueIndex = unsafe extern "system" fn(
        *const c_void,
        *const PowerGuid,
        *const PowerGuid,
        *const PowerGuid,
        *mut u32,
    ) -> u32;
    type FnPowerWriteValueIndex = unsafe extern "system" fn(
        *const c_void,
        *const PowerGuid,
        *const PowerGuid,
        *const PowerGuid,
        u32,
    ) -> u32;
    type FnPowerSetActiveScheme = unsafe extern "system" fn(*const c_void, *const PowerGuid) -> u32;

    /// Lazily loaded `powrprof.dll` power-scheme function table (`W1-14`).
    ///
    /// Loaded on demand from `System32` (`LOAD_LIBRARY_SEARCH_SYSTEM32`) so binaries linking
    /// `Win32PowerTransport` avoid `raw-dylib` import-table failures across GNU/MSVC targets and
    /// headless SKUs while preventing DLL search-order hijacking.
    #[derive(Clone, Copy)]
    struct PowrProfApi {
        power_get_active_scheme: FnPowerGetActiveScheme,
        power_read_ac_value_index: FnPowerReadValueIndex,
        power_read_dc_value_index: FnPowerReadValueIndex,
        power_write_ac_value_index: FnPowerWriteValueIndex,
        power_write_dc_value_index: FnPowerWriteValueIndex,
        power_set_active_scheme: FnPowerSetActiveScheme,
    }

    impl PowrProfApi {
        fn load() -> Option<&'static Self> {
            static API: std::sync::OnceLock<Option<PowrProfApi>> = std::sync::OnceLock::new();
            API.get_or_init(|| {
                // UTF-16 "powrprof.dll\0"
                const POWRPROF_W: [u16; 13] = [
                    b'p' as u16,
                    b'o' as u16,
                    b'w' as u16,
                    b'r' as u16,
                    b'p' as u16,
                    b'r' as u16,
                    b'o' as u16,
                    b'f' as u16,
                    b'.' as u16,
                    b'd' as u16,
                    b'l' as u16,
                    b'l' as u16,
                    0,
                ];
                // SAFETY: `POWRPROF_W` is a valid NUL-terminated UTF-16 string; `LibraryGuard`
                // frees the module if any symbol lookup fails and disarms on success so the
                // module remains resident for the lifetime of the static `OnceLock`.
                let hmod = unsafe {
                    LoadLibraryExW(
                        POWRPROF_W.as_ptr(),
                        ptr::null_mut(),
                        LOAD_LIBRARY_SEARCH_SYSTEM32,
                    )
                };
                if hmod.is_null() {
                    return None;
                }
                let guard = LibraryGuard(hmod);
                let p_get_active =
                    unsafe { GetProcAddress(hmod, c"PowerGetActiveScheme".as_ptr()) };
                let p_read_ac = unsafe { GetProcAddress(hmod, c"PowerReadACValueIndex".as_ptr()) };
                let p_read_dc = unsafe { GetProcAddress(hmod, c"PowerReadDCValueIndex".as_ptr()) };
                let p_write_ac =
                    unsafe { GetProcAddress(hmod, c"PowerWriteACValueIndex".as_ptr()) };
                let p_write_dc =
                    unsafe { GetProcAddress(hmod, c"PowerWriteDCValueIndex".as_ptr()) };
                let p_set_active =
                    unsafe { GetProcAddress(hmod, c"PowerSetActiveScheme".as_ptr()) };
                if p_get_active.is_null()
                    || p_read_ac.is_null()
                    || p_read_dc.is_null()
                    || p_write_ac.is_null()
                    || p_write_dc.is_null()
                    || p_set_active.is_null()
                {
                    return None;
                }
                // SAFETY: All pointers are non-null exports resolved from `System32\powrprof.dll`
                // with exact Win32 `extern "system"` signatures.
                let api = unsafe {
                    Self {
                        power_get_active_scheme: std::mem::transmute::<
                            *const c_void,
                            FnPowerGetActiveScheme,
                        >(p_get_active),
                        power_read_ac_value_index: std::mem::transmute::<
                            *const c_void,
                            FnPowerReadValueIndex,
                        >(p_read_ac),
                        power_read_dc_value_index: std::mem::transmute::<
                            *const c_void,
                            FnPowerReadValueIndex,
                        >(p_read_dc),
                        power_write_ac_value_index: std::mem::transmute::<
                            *const c_void,
                            FnPowerWriteValueIndex,
                        >(p_write_ac),
                        power_write_dc_value_index: std::mem::transmute::<
                            *const c_void,
                            FnPowerWriteValueIndex,
                        >(p_write_dc),
                        power_set_active_scheme: std::mem::transmute::<
                            *const c_void,
                            FnPowerSetActiveScheme,
                        >(p_set_active),
                    }
                };
                guard.disarm();
                Some(api)
            })
            .as_ref()
        }
    }

    struct ActiveSchemeGuard {
        api: &'static PowrProfApi,
        ptr: *mut PowerGuid,
    }

    impl ActiveSchemeGuard {
        fn query() -> Result<Self, WindowsPowerError> {
            let api = PowrProfApi::load().ok_or(WindowsPowerError::Unavailable)?;
            let mut scheme_ptr: *mut PowerGuid = ptr::null_mut();
            let code = unsafe { (api.power_get_active_scheme)(ptr::null(), &mut scheme_ptr) };
            if code != ERROR_SUCCESS {
                return Err(WindowsPowerError::Win32Error {
                    api: "PowerGetActiveScheme",
                    code,
                });
            }
            if scheme_ptr.is_null() {
                return Err(WindowsPowerError::Unavailable);
            }
            Ok(Self {
                api,
                ptr: scheme_ptr,
            })
        }

        fn as_ptr(&self) -> *const PowerGuid {
            self.ptr as *const PowerGuid
        }
    }

    impl Drop for ActiveSchemeGuard {
        fn drop(&mut self) {
            if !self.ptr.is_null() {
                unsafe {
                    let _ = LocalFree(self.ptr.cast::<c_void>());
                }
                self.ptr = ptr::null_mut();
            }
        }
    }

    /// Native Windows `powrprof.dll` [`WindowsPowerTransport`] implementation.
    #[derive(Debug, Default, Clone, Copy)]
    pub struct Win32PowerTransport;

    impl Win32PowerTransport {
        pub fn new() -> Self {
            Self
        }
    }

    impl ActiveSchemeScope for ActiveSchemeGuard {
        fn read_value_index(
            &self,
            source: WindowsPowerSource,
            subgroup: PowerGuid,
            setting: PowerGuid,
        ) -> Result<u32, WindowsPowerError> {
            let mut value: u32 = 0;
            let (api, code) = match source {
                WindowsPowerSource::Ac => ("PowerReadACValueIndex", unsafe {
                    (self.api.power_read_ac_value_index)(
                        ptr::null(),
                        self.as_ptr(),
                        &subgroup,
                        &setting,
                        &mut value,
                    )
                }),
                WindowsPowerSource::Dc => ("PowerReadDCValueIndex", unsafe {
                    (self.api.power_read_dc_value_index)(
                        ptr::null(),
                        self.as_ptr(),
                        &subgroup,
                        &setting,
                        &mut value,
                    )
                }),
            };
            if code != ERROR_SUCCESS {
                return Err(WindowsPowerError::Win32Error { api, code });
            }
            Ok(value)
        }

        fn write_value_index(
            &self,
            source: WindowsPowerSource,
            subgroup: PowerGuid,
            setting: PowerGuid,
            value: u32,
        ) -> Result<(), WindowsPowerError> {
            let (api, code) = match source {
                WindowsPowerSource::Ac => ("PowerWriteACValueIndex", unsafe {
                    (self.api.power_write_ac_value_index)(
                        ptr::null(),
                        self.as_ptr(),
                        &subgroup,
                        &setting,
                        value,
                    )
                }),
                WindowsPowerSource::Dc => ("PowerWriteDCValueIndex", unsafe {
                    (self.api.power_write_dc_value_index)(
                        ptr::null(),
                        self.as_ptr(),
                        &subgroup,
                        &setting,
                        value,
                    )
                }),
            };
            if code != ERROR_SUCCESS {
                return Err(WindowsPowerError::Win32Error { api, code });
            }
            Ok(())
        }

        fn apply_scheme(&self) -> Result<(), WindowsPowerError> {
            let code = unsafe { (self.api.power_set_active_scheme)(ptr::null(), self.as_ptr()) };
            if code != ERROR_SUCCESS {
                return Err(WindowsPowerError::Win32Error {
                    api: "PowerSetActiveScheme",
                    code,
                });
            }
            Ok(())
        }
    }

    impl WindowsPowerTransport for Win32PowerTransport {
        fn is_available(&self) -> bool {
            ActiveSchemeGuard::query().is_ok()
        }

        fn read_value_index(
            &self,
            source: WindowsPowerSource,
            subgroup: PowerGuid,
            setting: PowerGuid,
        ) -> Result<u32, WindowsPowerError> {
            ActiveSchemeGuard::query()?.read_value_index(source, subgroup, setting)
        }

        fn write_value_index(
            &self,
            source: WindowsPowerSource,
            subgroup: PowerGuid,
            setting: PowerGuid,
            value: u32,
        ) -> Result<(), WindowsPowerError> {
            ActiveSchemeGuard::query()?.write_value_index(source, subgroup, setting, value)
        }

        fn apply_active_scheme(&self) -> Result<(), WindowsPowerError> {
            ActiveSchemeGuard::query()?.apply_scheme()
        }

        fn with_active_scheme(
            &self,
            op: &mut dyn FnMut(&dyn ActiveSchemeScope) -> Result<(), WindowsPowerError>,
        ) -> Result<(), WindowsPowerError> {
            let scheme = ActiveSchemeGuard::query()?;
            op(&scheme)
        }
    }
}

#[cfg(windows)]
pub use win32::Win32PowerTransport;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_power_class1_hybrid_guids_mirror_writes_and_rollbacks() {
        let transport = Arc::new(MockWindowsPowerTransport::new(true));
        transport.seed_value(
            WindowsPowerSource::Ac,
            GUID_PROCESSOR_SETTINGS_SUBGROUP,
            GUID_PROCESSOR_PERF_ENERGY_PREFERENCE1,
            33,
        );
        transport.seed_value(
            WindowsPowerSource::Ac,
            GUID_PROCESSOR_SETTINGS_SUBGROUP,
            GUID_PROCESSOR_THROTTLE_MINIMUM1,
            5,
        );
        transport.seed_value(
            WindowsPowerSource::Ac,
            GUID_PROCESSOR_SETTINGS_SUBGROUP,
            GUID_PROCESSOR_THROTTLE_MAXIMUM1,
            100,
        );
        transport.seed_value(
            WindowsPowerSource::Ac,
            GUID_PROCESSOR_SETTINGS_SUBGROUP,
            GUID_PROCESSOR_FREQUENCY_MAXIMUM1,
            0,
        );
        transport.seed_value(
            WindowsPowerSource::Ac,
            GUID_PROCESSOR_SETTINGS_SUBGROUP,
            GUID_PROCESSOR_PERF_BOOST_MODE1,
            BoostMode::Aggressive.as_raw(),
        );

        let controller = WindowsPowerController::new(Arc::clone(&transport) as _);

        controller
            .set_epp_percent(WindowsPowerSource::Ac, 0)
            .unwrap();
        assert_eq!(
            transport.get_value(
                WindowsPowerSource::Ac,
                GUID_PROCESSOR_SETTINGS_SUBGROUP,
                GUID_PROCESSOR_PERF_ENERGY_PREFERENCE1
            ),
            Some(0)
        );

        controller
            .set_throttle_bounds(WindowsPowerSource::Ac, 15, 85)
            .unwrap();
        assert_eq!(
            transport.get_value(
                WindowsPowerSource::Ac,
                GUID_PROCESSOR_SETTINGS_SUBGROUP,
                GUID_PROCESSOR_THROTTLE_MINIMUM1
            ),
            Some(15)
        );
        assert_eq!(
            transport.get_value(
                WindowsPowerSource::Ac,
                GUID_PROCESSOR_SETTINGS_SUBGROUP,
                GUID_PROCESSOR_THROTTLE_MAXIMUM1
            ),
            Some(85)
        );

        controller
            .set_max_frequency_mhz(WindowsPowerSource::Ac, 4200)
            .unwrap();
        assert_eq!(
            transport.get_value(
                WindowsPowerSource::Ac,
                GUID_PROCESSOR_SETTINGS_SUBGROUP,
                GUID_PROCESSOR_FREQUENCY_MAXIMUM1
            ),
            Some(4200)
        );

        controller
            .set_boost_mode(WindowsPowerSource::Ac, BoostMode::Disabled)
            .unwrap();
        assert_eq!(
            transport.get_value(
                WindowsPowerSource::Ac,
                GUID_PROCESSOR_SETTINGS_SUBGROUP,
                GUID_PROCESSOR_PERF_BOOST_MODE1
            ),
            Some(BoostMode::Disabled.as_raw())
        );

        // Verify rollback restores both Class 0 and Class 1 on apply failure.
        struct FailApplyWrapper(Arc<MockWindowsPowerTransport>);
        impl WindowsPowerTransport for FailApplyWrapper {
            fn is_available(&self) -> bool {
                self.0.is_available()
            }
            fn read_value_index(
                &self,
                source: WindowsPowerSource,
                subgroup: PowerGuid,
                setting: PowerGuid,
            ) -> Result<u32, WindowsPowerError> {
                self.0.read_value_index(source, subgroup, setting)
            }
            fn write_value_index(
                &self,
                source: WindowsPowerSource,
                subgroup: PowerGuid,
                setting: PowerGuid,
                value: u32,
            ) -> Result<(), WindowsPowerError> {
                self.0.write_value_index(source, subgroup, setting, value)
            }
            fn apply_active_scheme(&self) -> Result<(), WindowsPowerError> {
                Err(WindowsPowerError::Win32Error {
                    api: "PowerSetActiveScheme",
                    code: 5,
                })
            }
        }
        let failing =
            WindowsPowerController::new(Arc::new(FailApplyWrapper(Arc::clone(&transport))));
        assert!(failing.set_epp_percent(WindowsPowerSource::Ac, 50).is_err());
        assert_eq!(
            transport.get_value(
                WindowsPowerSource::Ac,
                GUID_PROCESSOR_SETTINGS_SUBGROUP,
                GUID_PROCESSOR_PERF_ENERGY_PREFERENCE
            ),
            Some(0)
        );
        assert_eq!(
            transport.get_value(
                WindowsPowerSource::Ac,
                GUID_PROCESSOR_SETTINGS_SUBGROUP,
                GUID_PROCESSOR_PERF_ENERGY_PREFERENCE1
            ),
            Some(0)
        );
    }

    #[test]
    fn class0_read_access_denied_fails_closed_before_write() {
        let transport = Arc::new(MockWindowsPowerTransport::new(true));
        struct FailClass0Read {
            inner: Arc<MockWindowsPowerTransport>,
            writes: std::sync::atomic::AtomicUsize,
        }
        impl WindowsPowerTransport for FailClass0Read {
            fn is_available(&self) -> bool {
                self.inner.is_available()
            }
            fn read_value_index(
                &self,
                _source: WindowsPowerSource,
                _subgroup: PowerGuid,
                _setting: PowerGuid,
            ) -> Result<u32, WindowsPowerError> {
                Err(WindowsPowerError::Win32Error {
                    api: "PowerReadACValueIndex",
                    code: 5,
                })
            }
            fn write_value_index(
                &self,
                _source: WindowsPowerSource,
                _subgroup: PowerGuid,
                _setting: PowerGuid,
                _value: u32,
            ) -> Result<(), WindowsPowerError> {
                self.writes
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
            fn apply_active_scheme(&self) -> Result<(), WindowsPowerError> {
                Ok(())
            }
        }
        let fail = Arc::new(FailClass0Read {
            inner: transport,
            writes: std::sync::atomic::AtomicUsize::new(0),
        });
        let ctrl = WindowsPowerController::new(Arc::clone(&fail) as Arc<dyn WindowsPowerTransport>);
        assert!(ctrl.set_epp_percent(WindowsPowerSource::Ac, 50).is_err());
        assert!(ctrl
            .set_throttle_bounds(WindowsPowerSource::Ac, 20, 80)
            .is_err());
        assert_eq!(fail.writes.load(std::sync::atomic::Ordering::SeqCst), 0);
    }
}
