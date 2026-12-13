// SPDX-License-Identifier: GPL-3.0-or-later
//! Strict, fail-closed `HardwareSpec` v1 TOML parser, serializer, and validator.
//!
//! Uses only `std` and `BTreeMap`/`BTreeSet` (zero `HashMap`/`HashSet`, zero external deps).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::Path;

/// Hard upper bound on `HardwareSpec` TOML input size (1 MiB) to prevent OOM.
pub const MAX_SPEC_BYTES: u64 = 1024 * 1024;

/// Returns OS/architecture-correct `O_NOFOLLOW | O_NONBLOCK` open(2) flags on Unix.
#[cfg(unix)]
pub(crate) const fn unix_nofollow_nonblock_flags() -> Option<i32> {
    #[cfg(target_os = "linux")]
    {
        linux_nofollow_nonblock_flags()
    }
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        // O_NOFOLLOW (0x0100) | O_NONBLOCK (0x0004) on macOS and BSDs.
        Some(0x0100 | 0x0004)
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )))]
    {
        None
    }
}

/// Returns architecture-correct Linux UAPI `O_NOFOLLOW | O_NONBLOCK` open(2) flags.
///
/// Linux `asm/fcntl.h` defines different bit positions across architectures (e.g. `O_NOFOLLOW`
/// is `0x20000` on x86_64/riscv64/s390x/loongarch64, but `0x8000` on arm/aarch64/powerpc/m68k;
/// `O_NONBLOCK` is `0x0800` on most arches, `0x0080` on mips, and `0x4000` on sparc).
#[cfg(target_os = "linux")]
pub(crate) const fn linux_nofollow_nonblock_flags() -> Option<i32> {
    #[cfg(any(
        target_arch = "x86",
        target_arch = "x86_64",
        target_arch = "riscv32",
        target_arch = "riscv64",
        target_arch = "s390x",
        target_arch = "loongarch64"
    ))]
    {
        Some(0x20000 | 0x0800)
    }
    #[cfg(any(
        target_arch = "arm",
        target_arch = "aarch64",
        target_arch = "powerpc",
        target_arch = "powerpc64",
        target_arch = "m68k"
    ))]
    {
        Some(0x8000 | 0x0800)
    }
    #[cfg(any(target_arch = "mips", target_arch = "mips64"))]
    {
        Some(0x20000 | 0x0080)
    }
    #[cfg(any(target_arch = "sparc", target_arch = "sparc64"))]
    {
        Some(0x20000 | 0x4000)
    }
    #[cfg(not(any(
        target_arch = "x86",
        target_arch = "x86_64",
        target_arch = "riscv32",
        target_arch = "riscv64",
        target_arch = "s390x",
        target_arch = "loongarch64",
        target_arch = "arm",
        target_arch = "aarch64",
        target_arch = "powerpc",
        target_arch = "powerpc64",
        target_arch = "m68k",
        target_arch = "mips",
        target_arch = "mips64",
        target_arch = "sparc",
        target_arch = "sparc64"
    )))]
    {
        None
    }
}

fn is_disallowed_spec_control_char(c: char) -> bool {
    let is_bidi = matches!(
        c,
        '\u{061C}' | '\u{200E}'..='\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    );
    is_bidi || (c != '\t' && c != '\n' && c != '\r' && c.is_control())
}

fn validate_non_empty_clean_text(field: fmt::Arguments<'_>, value: &str) -> Result<(), SpecError> {
    if value.trim().is_empty() {
        return Err(SpecError::Validation(format!("{field} must be non-empty")));
    }
    if let Some(ctrl) = value.chars().find(|&c| is_disallowed_spec_control_char(c)) {
        return Err(SpecError::Validation(format!(
            "{field} contains disallowed control character U+{:04X}",
            ctrl as u32
        )));
    }
    Ok(())
}

/// Only supported `HardwareSpec` schema version.
pub const SUPPORTED_SCHEMA_VERSION: &str = "1.0.0";

/// Evidence classification (`E0..E6`) from `ARCHITECTURE_CONTRACTS.md` / `UCC_V1_1_TO_V2_0_MASTER_PLAN.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EvidenceLevel {
    E0,
    E1,
    E2,
    E3,
    E4,
    E5,
    E6,
}

impl EvidenceLevel {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "E0" => Some(Self::E0),
            "E1" => Some(Self::E1),
            "E2" => Some(Self::E2),
            "E3" => Some(Self::E3),
            "E4" => Some(Self::E4),
            "E5" => Some(Self::E5),
            "E6" => Some(Self::E6),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::E0 => "E0",
            Self::E1 => "E1",
            Self::E2 => "E2",
            Self::E3 => "E3",
            Self::E4 => "E4",
            Self::E5 => "E5",
            Self::E6 => "E6",
        }
    }
}

impl fmt::Display for EvidenceLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Metadata header (`[meta]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HardwareMeta {
    pub schema_version: String,
    pub vendor: String,
    pub chassis: String,
    pub ec_chip: String,
    pub evidence_floor: EvidenceLevel,
}

/// Scalar protocol and hardware safety limits (`[limits]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HardwareLimits {
    pub ec_read_addr_min: u16,
    pub ec_read_addr_max: u16,
    pub smrw_max_len: u16,
    pub smrw_table_limit: u16,
    pub pwup_max_level: u32,
    pub gpu_power_op_base_tgp: u32,
    pub gpu_power_op_dynamic_boost: u32,
    pub pwbt_max_eighth_watts: u32,
    pub pwdb_max_eighth_watts: u32,
    pub fan_duty_max_raw: u8,
    pub mux_mode_min: u32,
    pub mux_mode_max: u32,
    pub deadman_min_ms: u32,
    pub deadman_max_ms: u32,
    pub deadman_default_ms: u32,
    pub deadman_claim_flag: u32,
    pub deadman_max_gen_jump: u64,
}

/// Writable EC address range (`[[ec_write_range]]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EcWriteRange {
    pub start: u16,
    pub end: u16,
    pub manual_fan: bool,
    pub evidence: EvidenceLevel,
    pub description: String,
}

/// Atomic RMW bitmask & force-clear rule (`[[ec_rmw_rule]]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EcRmwRule {
    pub addr: u16,
    pub write_mask: u8,
    pub force_clear_mask: u8,
    pub forbidden_bits: u8,
    pub evidence: EvidenceLevel,
    pub notes: String,
}

/// Safe auto-fan reset rule (`[[safe_fan_auto_rule]]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafeFanAutoRule {
    pub addr: u16,
    pub clear_mask: u8,
    pub evidence: EvidenceLevel,
    pub notes: String,
}

/// Explicitly forbidden / read-only register range (`[[forbidden_register]]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForbiddenRegisterRange {
    pub start: u16,
    pub end: u16,
    pub evidence: EvidenceLevel,
    pub reason: String,
}

/// Zero-allocation view over an already-sorted slice, falling back to an owned sorted pointer `Vec`.
pub(crate) enum SortedView<'a, T> {
    Borrowed(&'a [T]),
    Owned(Vec<&'a T>),
}

impl<'a, T> SortedView<'a, T> {
    pub(crate) fn new<K: Ord, F: FnMut(&T) -> K>(slice: &'a [T], mut key: F) -> Self {
        if slice.is_sorted_by_key(&mut key) {
            Self::Borrowed(slice)
        } else {
            let mut v: Vec<&'a T> = slice.iter().collect();
            v.sort_by_key(|item| key(*item));
            Self::Owned(v)
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Borrowed(s) => s.len(),
            Self::Owned(v) => v.len(),
        }
    }

    pub(crate) fn iter(&self) -> SortedViewIter<'_, 'a, T> {
        match self {
            Self::Borrowed(s) => SortedViewIter::Borrowed(s.iter()),
            Self::Owned(v) => SortedViewIter::Owned(v.iter()),
        }
    }
}

pub(crate) enum SortedViewIter<'b, 'a, T> {
    Borrowed(std::slice::Iter<'a, T>),
    Owned(std::slice::Iter<'b, &'a T>),
}

impl<'a, T> Iterator for SortedViewIter<'_, 'a, T> {
    type Item = &'a T;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Borrowed(it) => it.next(),
            Self::Owned(it) => it.next().copied(),
        }
    }
}

/// Complete validated SSOT `HardwareSpec`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HardwareSpec {
    pub meta: HardwareMeta,
    pub limits: HardwareLimits,
    pub ec_write_ranges: Vec<EcWriteRange>,
    pub ec_rmw_rules: Vec<EcRmwRule>,
    pub safe_fan_auto_rules: Vec<SafeFanAutoRule>,
    pub forbidden_registers: Vec<ForbiddenRegisterRange>,
}

/// Error returned on parse, schema, validation, or I/O failure (strictly fail-closed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpecError {
    Io(String),
    Parse {
        line: usize,
        message: String,
    },
    UnknownCriticalField {
        section: String,
        key: String,
        line: usize,
    },
    DuplicateKey {
        section: String,
        key: String,
        line: usize,
    },
    MissingField {
        section: String,
        key: String,
    },
    Validation(String),
}

impl fmt::Display for SpecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(msg) => write!(f, "I/O error: {msg}"),
            Self::Parse { line, message } => write!(f, "parse error at line {line}: {message}"),
            Self::UnknownCriticalField { section, key, line } => write!(
                f,
                "fail-closed: unknown critical field `{key}` in section `{section}` at line {line}"
            ),
            Self::DuplicateKey { section, key, line } => write!(
                f,
                "duplicate key `{key}` in section `{section}` at line {line}"
            ),
            Self::MissingField { section, key } => {
                write!(f, "missing required field `{key}` in section `{section}`")
            }
            Self::Validation(msg) => write!(f, "validation error: {msg}"),
        }
    }
}

impl std::error::Error for SpecError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SectionKind {
    Meta,
    Limits,
    EcWriteRange,
    EcRmwRule,
    SafeFanAutoRule,
    ForbiddenRegister,
}

impl SectionKind {
    const fn name(self) -> &'static str {
        match self {
            Self::Meta => "meta",
            Self::Limits => "limits",
            Self::EcWriteRange => "ec_write_range",
            Self::EcRmwRule => "ec_rmw_rule",
            Self::SafeFanAutoRule => "safe_fan_auto_rule",
            Self::ForbiddenRegister => "forbidden_register",
        }
    }
}

/// Loads and validates a `HardwareSpec` TOML file from disk.
///
/// Rejects symlinks, non-regular files (FIFOs/devices/directories), and inputs exceeding
/// `MAX_SPEC_BYTES` (1 MiB).
pub fn load_hardware_spec(path: &Path) -> Result<HardwareSpec, SpecError> {
    let sym_meta = fs::symlink_metadata(path)
        .map_err(|e| SpecError::Io(format!("failed to stat {}: {e}", path.display())))?;
    if sym_meta.file_type().is_symlink() {
        return Err(SpecError::Io(format!(
            "refusing to read symlink spec path {}",
            path.display()
        )));
    }
    if !sym_meta.file_type().is_file() {
        return Err(SpecError::Io(format!(
            "refusing to read non-regular spec path {}",
            path.display()
        )));
    }
    let mut open_opts = fs::OpenOptions::new();
    open_opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        if let Some(flags) = unix_nofollow_nonblock_flags() {
            open_opts.custom_flags(flags);
        }
    }
    let file = open_opts
        .open(path)
        .map_err(|e| SpecError::Io(format!("failed to open {}: {e}", path.display())))?;
    let fd_meta = file
        .metadata()
        .map_err(|e| SpecError::Io(format!("failed to fstat {}: {e}", path.display())))?;
    if !fd_meta.file_type().is_file() {
        return Err(SpecError::Io(format!(
            "refusing to read non-regular opened spec {}",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if sym_meta.dev() != fd_meta.dev() || sym_meta.ino() != fd_meta.ino() {
            return Err(SpecError::Io(format!(
                "spec path {} changed identity between stat and open (TOCTOU rejected)",
                path.display()
            )));
        }
    }
    if fd_meta.len() > MAX_SPEC_BYTES {
        return Err(SpecError::Io(format!(
            "spec file {} exceeds maximum allowed size ({MAX_SPEC_BYTES} bytes)",
            path.display()
        )));
    }
    let mut bytes =
        Vec::with_capacity((fd_meta.len().min(MAX_SPEC_BYTES) as usize).saturating_add(1));
    file.take(MAX_SPEC_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| SpecError::Io(format!("failed to read {}: {e}", path.display())))?;
    if bytes.len() as u64 > MAX_SPEC_BYTES {
        return Err(SpecError::Io(format!(
            "spec file {} exceeds maximum allowed size ({MAX_SPEC_BYTES} bytes)",
            path.display()
        )));
    }
    let raw = String::from_utf8(bytes).map_err(|e| {
        SpecError::Io(format!(
            "spec file {} is not valid UTF-8: {e}",
            path.display()
        ))
    })?;
    parse_hardware_spec(&raw)
}

/// Parses and validates a `HardwareSpec` v1 TOML document.
///
/// Strictly fail-closed: unknown sections, unknown keys, duplicate keys,
/// missing required fields, malformed numbers/strings, or semantic violations
/// all return `Err(SpecError)`.
pub fn parse_hardware_spec(input: &str) -> Result<HardwareSpec, SpecError> {
    if (input.len() as u64) > MAX_SPEC_BYTES {
        return Err(SpecError::Validation(format!(
            "spec input size {} exceeds MAX_SPEC_BYTES ({MAX_SPEC_BYTES})",
            input.len()
        )));
    }
    let mut meta_map: Option<BTreeMap<&str, (usize, &str)>> = None;
    let mut limits_map: Option<BTreeMap<&str, (usize, &str)>> = None;
    let mut write_maps: Vec<BTreeMap<&str, (usize, &str)>> = Vec::new();
    let mut rmw_maps: Vec<BTreeMap<&str, (usize, &str)>> = Vec::new();
    let mut safe_auto_maps: Vec<BTreeMap<&str, (usize, &str)>> = Vec::new();
    let mut forbidden_maps: Vec<BTreeMap<&str, (usize, &str)>> = Vec::new();

    let mut current: Option<SectionKind> = None;

    for (idx, raw_line) in input.lines().enumerate() {
        let line_no = idx + 1;
        if let Some(ctrl) = raw_line.chars().find(|&c| c != '\t' && c.is_control()) {
            return Err(SpecError::Parse {
                line: line_no,
                message: format!(
                    "disallowed raw control character U+{:04X} in TOML input",
                    ctrl as u32
                ),
            });
        }
        let line = strip_comment_outside_quotes(raw_line).trim_matches([' ', '\t']);
        if line.is_empty() {
            continue;
        }

        if line.starts_with("[[") && line.ends_with("]]") {
            let name = line[2..line.len() - 2].trim_matches([' ', '\t']);
            match name {
                "ec_write_range" => {
                    write_maps.push(BTreeMap::new());
                    current = Some(SectionKind::EcWriteRange);
                }
                "ec_rmw_rule" => {
                    rmw_maps.push(BTreeMap::new());
                    current = Some(SectionKind::EcRmwRule);
                }
                "safe_fan_auto_rule" => {
                    safe_auto_maps.push(BTreeMap::new());
                    current = Some(SectionKind::SafeFanAutoRule);
                }
                "forbidden_register" => {
                    forbidden_maps.push(BTreeMap::new());
                    current = Some(SectionKind::ForbiddenRegister);
                }
                other => {
                    return Err(SpecError::UnknownCriticalField {
                        section: "<root>".to_string(),
                        key: format!("[[{other}]]"),
                        line: line_no,
                    });
                }
            }
            continue;
        }

        if line.starts_with('[') && line.ends_with(']') {
            let name = line[1..line.len() - 1].trim_matches([' ', '\t']);
            match name {
                "meta" => {
                    if meta_map.is_some() {
                        return Err(SpecError::DuplicateKey {
                            section: "<root>".to_string(),
                            key: "[meta]".to_string(),
                            line: line_no,
                        });
                    }
                    meta_map = Some(BTreeMap::new());
                    current = Some(SectionKind::Meta);
                }
                "limits" => {
                    if limits_map.is_some() {
                        return Err(SpecError::DuplicateKey {
                            section: "<root>".to_string(),
                            key: "[limits]".to_string(),
                            line: line_no,
                        });
                    }
                    limits_map = Some(BTreeMap::new());
                    current = Some(SectionKind::Limits);
                }
                other => {
                    return Err(SpecError::UnknownCriticalField {
                        section: "<root>".to_string(),
                        key: format!("[{other}]"),
                        line: line_no,
                    });
                }
            }
            continue;
        }

        let Some((raw_key, raw_val)) = line.split_once('=') else {
            return Err(SpecError::Parse {
                line: line_no,
                message: format!("expected `key = value` or section header, got `{line}`"),
            });
        };
        let key = raw_key.trim_matches([' ', '\t']);
        let val = raw_val.trim_matches([' ', '\t']);
        if key.is_empty() || val.is_empty() {
            return Err(SpecError::Parse {
                line: line_no,
                message: "empty key or value".to_string(),
            });
        }

        let Some(kind) = current else {
            return Err(SpecError::UnknownCriticalField {
                section: "<root>".to_string(),
                key: key.to_string(),
                line: line_no,
            });
        };

        let target = match kind {
            SectionKind::Meta => meta_map.as_mut().expect("meta initialized"),
            SectionKind::Limits => limits_map.as_mut().expect("limits initialized"),
            SectionKind::EcWriteRange => write_maps.last_mut().expect("ec_write_range initialized"),
            SectionKind::EcRmwRule => rmw_maps.last_mut().expect("ec_rmw_rule initialized"),
            SectionKind::SafeFanAutoRule => safe_auto_maps
                .last_mut()
                .expect("safe_fan_auto_rule initialized"),
            SectionKind::ForbiddenRegister => forbidden_maps
                .last_mut()
                .expect("forbidden_register initialized"),
        };

        if target.insert(key, (line_no, val)).is_some() {
            return Err(SpecError::DuplicateKey {
                section: kind.name().to_string(),
                key: key.to_string(),
                line: line_no,
            });
        }
    }

    let mut meta_raw = meta_map.ok_or_else(|| SpecError::MissingField {
        section: "<root>".to_string(),
        key: "[meta]".to_string(),
    })?;
    let meta = HardwareMeta {
        schema_version: take_string(&mut meta_raw, "meta", "schema_version")?,
        vendor: take_string(&mut meta_raw, "meta", "vendor")?,
        chassis: take_string(&mut meta_raw, "meta", "chassis")?,
        ec_chip: take_string(&mut meta_raw, "meta", "ec_chip")?,
        evidence_floor: take_evidence(&mut meta_raw, "meta", "evidence_floor")?,
    };
    ensure_no_unknown_keys(&meta_raw, "meta")?;

    let mut limits_raw = limits_map.ok_or_else(|| SpecError::MissingField {
        section: "<root>".to_string(),
        key: "[limits]".to_string(),
    })?;
    let limits = HardwareLimits {
        ec_read_addr_min: take_u16(&mut limits_raw, "limits", "ec_read_addr_min")?,
        ec_read_addr_max: take_u16(&mut limits_raw, "limits", "ec_read_addr_max")?,
        smrw_max_len: take_u16(&mut limits_raw, "limits", "smrw_max_len")?,
        smrw_table_limit: take_u16(&mut limits_raw, "limits", "smrw_table_limit")?,
        pwup_max_level: take_u32(&mut limits_raw, "limits", "pwup_max_level")?,
        gpu_power_op_base_tgp: take_u32(&mut limits_raw, "limits", "gpu_power_op_base_tgp")?,
        gpu_power_op_dynamic_boost: take_u32(
            &mut limits_raw,
            "limits",
            "gpu_power_op_dynamic_boost",
        )?,
        pwbt_max_eighth_watts: take_u32(&mut limits_raw, "limits", "pwbt_max_eighth_watts")?,
        pwdb_max_eighth_watts: take_u32(&mut limits_raw, "limits", "pwdb_max_eighth_watts")?,
        fan_duty_max_raw: take_u8(&mut limits_raw, "limits", "fan_duty_max_raw")?,
        mux_mode_min: take_u32(&mut limits_raw, "limits", "mux_mode_min")?,
        mux_mode_max: take_u32(&mut limits_raw, "limits", "mux_mode_max")?,
        deadman_min_ms: take_u32(&mut limits_raw, "limits", "deadman_min_ms")?,
        deadman_max_ms: take_u32(&mut limits_raw, "limits", "deadman_max_ms")?,
        deadman_default_ms: take_u32(&mut limits_raw, "limits", "deadman_default_ms")?,
        deadman_claim_flag: take_u32(&mut limits_raw, "limits", "deadman_claim_flag")?,
        deadman_max_gen_jump: take_u64(&mut limits_raw, "limits", "deadman_max_gen_jump")?,
    };
    ensure_no_unknown_keys(&limits_raw, "limits")?;

    let mut ec_write_ranges = Vec::with_capacity(write_maps.len());
    for mut map in write_maps {
        let item = EcWriteRange {
            start: take_u16(&mut map, "ec_write_range", "start")?,
            end: take_u16(&mut map, "ec_write_range", "end")?,
            manual_fan: take_bool(&mut map, "ec_write_range", "manual_fan")?,
            evidence: take_evidence(&mut map, "ec_write_range", "evidence")?,
            description: take_string(&mut map, "ec_write_range", "description")?,
        };
        ensure_no_unknown_keys(&map, "ec_write_range")?;
        ec_write_ranges.push(item);
    }

    let mut ec_rmw_rules = Vec::with_capacity(rmw_maps.len());
    for mut map in rmw_maps {
        let item = EcRmwRule {
            addr: take_u16(&mut map, "ec_rmw_rule", "addr")?,
            write_mask: take_u8(&mut map, "ec_rmw_rule", "write_mask")?,
            force_clear_mask: take_u8(&mut map, "ec_rmw_rule", "force_clear_mask")?,
            forbidden_bits: take_u8(&mut map, "ec_rmw_rule", "forbidden_bits")?,
            evidence: take_evidence(&mut map, "ec_rmw_rule", "evidence")?,
            notes: take_string(&mut map, "ec_rmw_rule", "notes")?,
        };
        ensure_no_unknown_keys(&map, "ec_rmw_rule")?;
        ec_rmw_rules.push(item);
    }

    let mut safe_fan_auto_rules = Vec::with_capacity(safe_auto_maps.len());
    for mut map in safe_auto_maps {
        let item = SafeFanAutoRule {
            addr: take_u16(&mut map, "safe_fan_auto_rule", "addr")?,
            clear_mask: take_u8(&mut map, "safe_fan_auto_rule", "clear_mask")?,
            evidence: take_evidence(&mut map, "safe_fan_auto_rule", "evidence")?,
            notes: take_string(&mut map, "safe_fan_auto_rule", "notes")?,
        };
        ensure_no_unknown_keys(&map, "safe_fan_auto_rule")?;
        safe_fan_auto_rules.push(item);
    }

    let mut forbidden_registers = Vec::with_capacity(forbidden_maps.len());
    for mut map in forbidden_maps {
        let item = ForbiddenRegisterRange {
            start: take_u16(&mut map, "forbidden_register", "start")?,
            end: take_u16(&mut map, "forbidden_register", "end")?,
            evidence: take_evidence(&mut map, "forbidden_register", "evidence")?,
            reason: take_string(&mut map, "forbidden_register", "reason")?,
        };
        ensure_no_unknown_keys(&map, "forbidden_register")?;
        forbidden_registers.push(item);
    }

    // Canonical deterministic ordering by address.
    ec_write_ranges.sort_by_key(|r| (r.start, r.end));
    ec_rmw_rules.sort_by_key(|r| r.addr);
    safe_fan_auto_rules.sort_by_key(|r| r.addr);
    forbidden_registers.sort_by_key(|r| (r.start, r.end));

    let spec = HardwareSpec {
        meta,
        limits,
        ec_write_ranges,
        ec_rmw_rules,
        safe_fan_auto_rules,
        forbidden_registers,
    };
    spec.validate()?;
    Ok(spec)
}

impl HardwareSpec {
    /// Enforces all structural, safety, and evidence-floor invariants (fail-closed).
    pub fn validate(&self) -> Result<(), SpecError> {
        if self.meta.schema_version != SUPPORTED_SCHEMA_VERSION {
            return Err(SpecError::Validation(format!(
                "unsupported schema_version `{}` (expected `{SUPPORTED_SCHEMA_VERSION}`)",
                self.meta.schema_version
            )));
        }
        validate_non_empty_clean_text(format_args!("meta.vendor"), &self.meta.vendor)?;
        validate_non_empty_clean_text(format_args!("meta.chassis"), &self.meta.chassis)?;
        validate_non_empty_clean_text(format_args!("meta.ec_chip"), &self.meta.ec_chip)?;

        let lim = &self.limits;
        if lim.ec_read_addr_min > lim.ec_read_addr_max {
            return Err(SpecError::Validation(
                "limits.ec_read_addr_min > limits.ec_read_addr_max".to_string(),
            ));
        }
        if lim.smrw_max_len == 0 || lim.smrw_max_len > lim.smrw_table_limit {
            return Err(SpecError::Validation(
                "limits.smrw_max_len must be in 1..=smrw_table_limit".to_string(),
            ));
        }
        if lim.pwup_max_level == 0 {
            return Err(SpecError::Validation(
                "limits.pwup_max_level must be > 0".to_string(),
            ));
        }
        if lim.gpu_power_op_base_tgp == 0
            || lim.gpu_power_op_dynamic_boost == 0
            || lim.gpu_power_op_base_tgp == lim.gpu_power_op_dynamic_boost
        {
            return Err(SpecError::Validation(
                "limits.gpu_power_op_base_tgp and gpu_power_op_dynamic_boost must be distinct non-zero opcodes"
                    .to_string(),
            ));
        }
        if lim.pwbt_max_eighth_watts == 0 || lim.pwdb_max_eighth_watts == 0 {
            return Err(SpecError::Validation(
                "limits.pwbt_max_eighth_watts and pwdb_max_eighth_watts must be > 0".to_string(),
            ));
        }
        if lim.fan_duty_max_raw == 0 {
            return Err(SpecError::Validation(
                "limits.fan_duty_max_raw must be > 0".to_string(),
            ));
        }
        if lim.mux_mode_min == 0 || lim.mux_mode_min > lim.mux_mode_max {
            return Err(SpecError::Validation(
                "limits.mux_mode_min must be in 1..=mux_mode_max".to_string(),
            ));
        }
        if lim.deadman_min_ms == 0
            || lim.deadman_min_ms > lim.deadman_default_ms
            || lim.deadman_default_ms > lim.deadman_max_ms
        {
            return Err(SpecError::Validation(
                "deadman timeouts must satisfy 0 < min <= default <= max".to_string(),
            ));
        }
        if !lim.deadman_claim_flag.is_power_of_two() {
            return Err(SpecError::Validation(
                "limits.deadman_claim_flag must be a single bit (power of two)".to_string(),
            ));
        }
        if lim.deadman_max_gen_jump == 0 {
            return Err(SpecError::Validation(
                "limits.deadman_max_gen_jump must be non-zero".to_string(),
            ));
        }
        if self.ec_write_ranges.is_empty() {
            return Err(SpecError::Validation(
                "at least one [[ec_write_range]] is required".to_string(),
            ));
        }

        // Validate forbidden register ranges via sorted interval sweep (O(F log F)).
        let mut forbidden_intervals: Vec<(u16, u16)> =
            Vec::with_capacity(self.forbidden_registers.len());
        for f in &self.forbidden_registers {
            if f.start > f.end {
                return Err(SpecError::Validation(format!(
                    "forbidden_register start 0x{:04X} > end 0x{:04X}",
                    f.start, f.end
                )));
            }
            validate_non_empty_clean_text(
                format_args!(
                    "forbidden_register 0x{:04X}..=0x{:04X} reason",
                    f.start, f.end
                ),
                &f.reason,
            )?;
            forbidden_intervals.push((f.start, f.end));
        }
        forbidden_intervals.sort_unstable();
        for pair in forbidden_intervals.windows(2) {
            if pair[1].0 <= pair[0].1 {
                let overlap = pair[1].0;
                return Err(SpecError::Validation(format!(
                    "overlapping forbidden_register entries at 0x{overlap:04X}"
                )));
            }
        }

        // Validate writable ranges: non-overlapping, within read bounds, >= evidence_floor, disjoint from forbidden.
        let mut writable_intervals: Vec<(u16, u16)> =
            Vec::with_capacity(self.ec_write_ranges.len());
        for r in &self.ec_write_ranges {
            if r.start > r.end {
                return Err(SpecError::Validation(format!(
                    "ec_write_range start 0x{:04X} > end 0x{:04X}",
                    r.start, r.end
                )));
            }
            if r.start < lim.ec_read_addr_min || r.end > lim.ec_read_addr_max {
                return Err(SpecError::Validation(format!(
                    "ec_write_range 0x{:04X}..=0x{:04X} outside readable range 0x{:04X}..=0x{:04X}",
                    r.start, r.end, lim.ec_read_addr_min, lim.ec_read_addr_max
                )));
            }
            if r.evidence < self.meta.evidence_floor {
                return Err(SpecError::Validation(format!(
                    "ec_write_range 0x{:04X}..=0x{:04X} evidence {} below floor {}",
                    r.start, r.end, r.evidence, self.meta.evidence_floor
                )));
            }
            validate_non_empty_clean_text(
                format_args!(
                    "ec_write_range 0x{:04X}..=0x{:04X} description",
                    r.start, r.end
                ),
                &r.description,
            )?;
            writable_intervals.push((r.start, r.end));
        }
        writable_intervals.sort_unstable();
        for pair in writable_intervals.windows(2) {
            if pair[1].0 <= pair[0].1 {
                let overlap = pair[1].0;
                return Err(SpecError::Validation(format!(
                    "overlapping ec_write_range entries at 0x{overlap:04X}"
                )));
            }
        }
        // Two-pointer disjointness check between sorted writable and forbidden intervals (O(F + R)).
        {
            let mut fi = 0usize;
            let mut wi = 0usize;
            while fi < forbidden_intervals.len() && wi < writable_intervals.len() {
                let (fs, fe) = forbidden_intervals[fi];
                let (ws, we) = writable_intervals[wi];
                if we < fs {
                    wi += 1;
                } else if fe < ws {
                    fi += 1;
                } else {
                    let overlap = fs.max(ws);
                    return Err(SpecError::Validation(format!(
                        "ec_write_range overlaps forbidden register 0x{overlap:04X}"
                    )));
                }
            }
        }

        let is_writable = |addr: u16| -> bool {
            let idx = writable_intervals.partition_point(|&(start, _)| start <= addr);
            idx > 0 && addr <= writable_intervals[idx - 1].1
        };

        // Validate RMW rules: unique addr, addr in writable allowlist, masks disjoint from force_clear & forbidden_bits.
        let mut rmw_by_addr: BTreeMap<u16, &EcRmwRule> = BTreeMap::new();
        for rule in &self.ec_rmw_rules {
            if rmw_by_addr.insert(rule.addr, rule).is_some() {
                return Err(SpecError::Validation(format!(
                    "duplicate ec_rmw_rule for 0x{:04X}",
                    rule.addr
                )));
            }
            if !is_writable(rule.addr) {
                return Err(SpecError::Validation(format!(
                    "ec_rmw_rule for 0x{:04X} is not in any ec_write_range",
                    rule.addr
                )));
            }
            if rule.write_mask == 0 {
                return Err(SpecError::Validation(format!(
                    "ec_rmw_rule for 0x{:04X} has zero write_mask",
                    rule.addr
                )));
            }
            if (rule.write_mask & rule.force_clear_mask) != 0 {
                return Err(SpecError::Validation(format!(
                    "ec_rmw_rule for 0x{:04X} has overlapping write_mask 0x{:02X} and force_clear_mask 0x{:02X}",
                    rule.addr, rule.write_mask, rule.force_clear_mask
                )));
            }
            if (rule.write_mask & rule.forbidden_bits) != 0 {
                return Err(SpecError::Validation(format!(
                    "ec_rmw_rule for 0x{:04X} permits forbidden bit(s): write_mask=0x{:02X}, forbidden_bits=0x{:02X}",
                    rule.addr, rule.write_mask, rule.forbidden_bits
                )));
            }
            if rule.evidence < self.meta.evidence_floor {
                return Err(SpecError::Validation(format!(
                    "ec_rmw_rule for 0x{:04X} evidence {} below floor {}",
                    rule.addr, rule.evidence, self.meta.evidence_floor
                )));
            }
            validate_non_empty_clean_text(
                format_args!("ec_rmw_rule for 0x{:04X} notes", rule.addr),
                &rule.notes,
            )?;
        }

        // Validate safe auto-fan reset rules.
        let mut seen_safe = BTreeSet::new();
        for rule in &self.safe_fan_auto_rules {
            if !seen_safe.insert(rule.addr) {
                return Err(SpecError::Validation(format!(
                    "duplicate safe_fan_auto_rule for 0x{:04X}",
                    rule.addr
                )));
            }
            if !is_writable(rule.addr) {
                return Err(SpecError::Validation(format!(
                    "safe_fan_auto_rule for 0x{:04X} must target a writable register",
                    rule.addr
                )));
            }
            if rule.clear_mask == 0 {
                return Err(SpecError::Validation(format!(
                    "safe_fan_auto_rule for 0x{:04X} has zero clear_mask",
                    rule.addr
                )));
            }
            if let Some(rmw) = rmw_by_addr.get(&rule.addr) {
                if (rule.clear_mask & !rmw.write_mask) != 0
                    || (rule.clear_mask & rmw.forbidden_bits) != 0
                {
                    return Err(SpecError::Validation(format!(
                        "safe_fan_auto_rule for 0x{:04X} clear_mask 0x{:02X} violates ec_rmw_rule (write_mask=0x{:02X}, forbidden_bits=0x{:02X})",
                        rule.addr, rule.clear_mask, rmw.write_mask, rmw.forbidden_bits
                    )));
                }
            }
            if rule.evidence < self.meta.evidence_floor {
                return Err(SpecError::Validation(format!(
                    "safe_fan_auto_rule for 0x{:04X} evidence {} below floor {}",
                    rule.addr, rule.evidence, self.meta.evidence_floor
                )));
            }
            validate_non_empty_clean_text(
                format_args!("safe_fan_auto_rule for 0x{:04X} notes", rule.addr),
                &rule.notes,
            )?;
        }

        Ok(())
    }

    /// Serializes this `HardwareSpec` back to canonical TOML (used for round-trip tests).
    #[must_use]
    pub fn to_canonical_toml(&self) -> String {
        use std::fmt::Write;
        let est_cap = 1024
            + (self.ec_write_ranges.len()
                + self.ec_rmw_rules.len()
                + self.safe_fan_auto_rules.len()
                + self.forbidden_registers.len())
                * 144;
        let mut out = String::with_capacity(est_cap);
        let _ = writeln!(out, "[meta]");
        let _ = writeln!(
            out,
            "schema_version = {}",
            QuotedToml(&self.meta.schema_version)
        );
        let _ = writeln!(out, "vendor = {}", QuotedToml(&self.meta.vendor));
        let _ = writeln!(out, "chassis = {}", QuotedToml(&self.meta.chassis));
        let _ = writeln!(out, "ec_chip = {}", QuotedToml(&self.meta.ec_chip));
        let _ = writeln!(out, "evidence_floor = \"{}\"", self.meta.evidence_floor);
        let _ = writeln!(out);

        let l = &self.limits;
        let _ = writeln!(out, "[limits]");
        let _ = writeln!(out, "ec_read_addr_min = 0x{:04X}", l.ec_read_addr_min);
        let _ = writeln!(out, "ec_read_addr_max = 0x{:04X}", l.ec_read_addr_max);
        let _ = writeln!(out, "smrw_max_len = {}", l.smrw_max_len);
        let _ = writeln!(out, "smrw_table_limit = 0x{:04X}", l.smrw_table_limit);
        let _ = writeln!(out, "pwup_max_level = {}", l.pwup_max_level);
        let _ = writeln!(out, "gpu_power_op_base_tgp = {}", l.gpu_power_op_base_tgp);
        let _ = writeln!(
            out,
            "gpu_power_op_dynamic_boost = {}",
            l.gpu_power_op_dynamic_boost
        );
        let _ = writeln!(out, "pwbt_max_eighth_watts = {}", l.pwbt_max_eighth_watts);
        let _ = writeln!(out, "pwdb_max_eighth_watts = {}", l.pwdb_max_eighth_watts);
        let _ = writeln!(out, "fan_duty_max_raw = {}", l.fan_duty_max_raw);
        let _ = writeln!(out, "mux_mode_min = {}", l.mux_mode_min);
        let _ = writeln!(out, "mux_mode_max = {}", l.mux_mode_max);
        let _ = writeln!(out, "deadman_min_ms = {}", l.deadman_min_ms);
        let _ = writeln!(out, "deadman_max_ms = {}", l.deadman_max_ms);
        let _ = writeln!(out, "deadman_default_ms = {}", l.deadman_default_ms);
        let _ = writeln!(out, "deadman_claim_flag = {}", l.deadman_claim_flag);
        let _ = writeln!(out, "deadman_max_gen_jump = {}", l.deadman_max_gen_jump);

        let write_ranges = SortedView::new(&self.ec_write_ranges, |r| (r.start, r.end));
        let rmw_rules = SortedView::new(&self.ec_rmw_rules, |r| r.addr);
        let safe_auto_rules = SortedView::new(&self.safe_fan_auto_rules, |r| r.addr);
        let forbidden_regs = SortedView::new(&self.forbidden_registers, |f| (f.start, f.end));

        for r in write_ranges.iter() {
            let _ = writeln!(out);
            let _ = writeln!(out, "[[ec_write_range]]");
            let _ = writeln!(out, "start = 0x{:04X}", r.start);
            let _ = writeln!(out, "end = 0x{:04X}", r.end);
            let _ = writeln!(out, "manual_fan = {}", r.manual_fan);
            let _ = writeln!(out, "evidence = \"{}\"", r.evidence);
            let _ = writeln!(out, "description = {}", QuotedToml(&r.description));
        }

        for r in rmw_rules.iter() {
            let _ = writeln!(out);
            let _ = writeln!(out, "[[ec_rmw_rule]]");
            let _ = writeln!(out, "addr = 0x{:04X}", r.addr);
            let _ = writeln!(out, "write_mask = 0x{:02X}", r.write_mask);
            let _ = writeln!(out, "force_clear_mask = 0x{:02X}", r.force_clear_mask);
            let _ = writeln!(out, "forbidden_bits = 0x{:02X}", r.forbidden_bits);
            let _ = writeln!(out, "evidence = \"{}\"", r.evidence);
            let _ = writeln!(out, "notes = {}", QuotedToml(&r.notes));
        }

        for r in safe_auto_rules.iter() {
            let _ = writeln!(out);
            let _ = writeln!(out, "[[safe_fan_auto_rule]]");
            let _ = writeln!(out, "addr = 0x{:04X}", r.addr);
            let _ = writeln!(out, "clear_mask = 0x{:02X}", r.clear_mask);
            let _ = writeln!(out, "evidence = \"{}\"", r.evidence);
            let _ = writeln!(out, "notes = {}", QuotedToml(&r.notes));
        }

        for f in forbidden_regs.iter() {
            let _ = writeln!(out);
            let _ = writeln!(out, "[[forbidden_register]]");
            let _ = writeln!(out, "start = 0x{:04X}", f.start);
            let _ = writeln!(out, "end = 0x{:04X}", f.end);
            let _ = writeln!(out, "evidence = \"{}\"", f.evidence);
            let _ = writeln!(out, "reason = {}", QuotedToml(&f.reason));
        }

        out
    }
}

struct QuotedToml<'a>(&'a str);

impl fmt::Display for QuotedToml<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use fmt::Write;
        f.write_char('"')?;
        let mut start = 0usize;
        for (idx, ch) in self.0.char_indices() {
            let replacement = match ch {
                '"' => Some("\\\""),
                '\\' => Some("\\\\"),
                '\n' => Some("\\n"),
                '\r' => Some("\\r"),
                '\t' => Some("\\t"),
                c if c.is_control() => Some(" "),
                _ => None,
            };
            if let Some(rep) = replacement {
                if idx > start {
                    f.write_str(&self.0[start..idx])?;
                }
                f.write_str(rep)?;
                start = idx + ch.len_utf8();
            }
        }
        if start < self.0.len() {
            f.write_str(&self.0[start..])?;
        }
        f.write_char('"')
    }
}

fn strip_comment_outside_quotes(line: &str) -> &str {
    if !line.as_bytes().contains(&b'#') {
        return line;
    }
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
        } else if ch == '"' {
            in_quotes = true;
        } else if ch == '#' {
            return &line[..idx];
        }
    }
    line
}

fn ensure_no_unknown_keys(
    map: &BTreeMap<&str, (usize, &str)>,
    section: &str,
) -> Result<(), SpecError> {
    if let Some((&key, &(line, _))) = map.iter().next() {
        return Err(SpecError::UnknownCriticalField {
            section: section.to_string(),
            key: key.to_string(),
            line,
        });
    }
    Ok(())
}

fn take_raw<'a>(
    map: &mut BTreeMap<&str, (usize, &'a str)>,
    section: &str,
    key: &str,
) -> Result<(usize, &'a str), SpecError> {
    map.remove(key).ok_or_else(|| SpecError::MissingField {
        section: section.to_string(),
        key: key.to_string(),
    })
}

fn parse_quoted_str(raw: &str, line: usize) -> Result<String, SpecError> {
    if !raw.starts_with('"') || !raw.ends_with('"') || raw.len() < 2 {
        return Err(SpecError::Parse {
            line,
            message: format!("expected double-quoted string, got `{raw}`"),
        });
    }
    let inner = &raw[1..raw.len() - 1];
    if !inner.as_bytes().contains(&b'\\') {
        for ch in inner.chars() {
            if ch == '"' {
                return Err(SpecError::Parse {
                    line,
                    message: "unescaped `\"` inside string".to_string(),
                });
            }
            if ch != '\t' && ch.is_control() {
                return Err(SpecError::Parse {
                    line,
                    message: format!(
                        "disallowed raw control character U+{:04X} inside string",
                        ch as u32
                    ),
                });
            }
        }
        return Ok(inner.to_owned());
    }
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            let esc = chars.next().ok_or_else(|| SpecError::Parse {
                line,
                message: "trailing backslash in string".to_string(),
            })?;
            match esc {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                other => {
                    return Err(SpecError::Parse {
                        line,
                        message: format!("unsupported escape `\\{other}`"),
                    });
                }
            }
        } else if ch == '"' {
            return Err(SpecError::Parse {
                line,
                message: "unescaped `\"` inside string".to_string(),
            });
        } else if ch != '\t' && ch.is_control() {
            return Err(SpecError::Parse {
                line,
                message: format!(
                    "disallowed raw control character U+{:04X} inside string",
                    ch as u32
                ),
            });
        } else {
            out.push(ch);
        }
    }
    Ok(out)
}

fn parse_digits_u64(digits: &str, radix: u64, raw: &str, line: usize) -> Result<u64, SpecError> {
    if digits.is_empty()
        || digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
    {
        return Err(SpecError::Parse {
            line,
            message: format!("malformed integer literal `{raw}`"),
        });
    }
    let mut acc = 0u64;
    for ch in digits.chars() {
        if ch == '_' {
            continue;
        }
        let digit = match ch {
            '0'..='9' => u64::from((ch as u8) - b'0'),
            'a'..='f' if radix == 16 => u64::from((ch as u8) - b'a' + 10),
            'A'..='F' if radix == 16 => u64::from((ch as u8) - b'A' + 10),
            _ => {
                return Err(SpecError::Parse {
                    line,
                    message: format!("invalid character `{ch}` in integer literal `{raw}`"),
                });
            }
        };
        acc = acc
            .checked_mul(radix)
            .and_then(|v| v.checked_add(digit))
            .ok_or_else(|| SpecError::Parse {
                line,
                message: format!("integer literal `{raw}` overflows u64"),
            })?;
    }
    Ok(acc)
}

fn parse_u64_lit(raw: &str, line: usize) -> Result<u64, SpecError> {
    if raw.starts_with('+') || raw.starts_with('-') {
        return Err(SpecError::Parse {
            line,
            message: format!("signed integer literal `{raw}` is not allowed"),
        });
    }
    if let Some(hex) = raw.strip_prefix("0x") {
        parse_digits_u64(hex, 16, raw, line)
    } else {
        if raw.starts_with('0') && raw.len() > 1 {
            return Err(SpecError::Parse {
                line,
                message: format!("leading zeros are not allowed in decimal integer `{raw}`"),
            });
        }
        parse_digits_u64(raw, 10, raw, line)
    }
}

fn take_string(
    map: &mut BTreeMap<&str, (usize, &str)>,
    section: &str,
    key: &str,
) -> Result<String, SpecError> {
    let (line, raw) = take_raw(map, section, key)?;
    parse_quoted_str(raw, line)
}

fn take_evidence(
    map: &mut BTreeMap<&str, (usize, &str)>,
    section: &str,
    key: &str,
) -> Result<EvidenceLevel, SpecError> {
    let (line, raw) = take_raw(map, section, key)?;
    if raw.len() == 4 && raw.starts_with('"') && raw.ends_with('"') {
        if let Some(ev) = EvidenceLevel::parse(&raw[1..3]) {
            return Ok(ev);
        }
    }
    let s = parse_quoted_str(raw, line)?;
    EvidenceLevel::parse(&s).ok_or_else(|| SpecError::Parse {
        line,
        message: format!("invalid evidence level `{s}` (expected E0..E6)"),
    })
}

fn take_bool(
    map: &mut BTreeMap<&str, (usize, &str)>,
    section: &str,
    key: &str,
) -> Result<bool, SpecError> {
    let (line, raw) = take_raw(map, section, key)?;
    match raw {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(SpecError::Parse {
            line,
            message: format!("expected boolean `true` or `false`, got `{raw}`"),
        }),
    }
}

fn take_u8(
    map: &mut BTreeMap<&str, (usize, &str)>,
    section: &str,
    key: &str,
) -> Result<u8, SpecError> {
    let (line, raw) = take_raw(map, section, key)?;
    let v = parse_u64_lit(raw, line)?;
    u8::try_from(v).map_err(|_| SpecError::Parse {
        line,
        message: format!("integer `{raw}` out of u8 range"),
    })
}

fn take_u16(
    map: &mut BTreeMap<&str, (usize, &str)>,
    section: &str,
    key: &str,
) -> Result<u16, SpecError> {
    let (line, raw) = take_raw(map, section, key)?;
    let v = parse_u64_lit(raw, line)?;
    u16::try_from(v).map_err(|_| SpecError::Parse {
        line,
        message: format!("integer `{raw}` out of u16 range"),
    })
}

fn take_u32(
    map: &mut BTreeMap<&str, (usize, &str)>,
    section: &str,
    key: &str,
) -> Result<u32, SpecError> {
    let (line, raw) = take_raw(map, section, key)?;
    let v = parse_u64_lit(raw, line)?;
    u32::try_from(v).map_err(|_| SpecError::Parse {
        line,
        message: format!("integer `{raw}` out of u32 range"),
    })
}

fn take_u64(
    map: &mut BTreeMap<&str, (usize, &str)>,
    section: &str,
    key: &str,
) -> Result<u64, SpecError> {
    let (line, raw) = take_raw(map, section, key)?;
    parse_u64_lit(raw, line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unicode_line_and_paragraph_separators() {
        assert!(is_disallowed_spec_control_char('\u{2028}'));
        assert!(is_disallowed_spec_control_char('\u{2029}'));
        assert!(validate_non_empty_clean_text(format_args!("notes"), "line\u{2028}sep").is_err());
        assert!(validate_non_empty_clean_text(format_args!("notes"), "para\u{2029}sep").is_err());
    }
}
