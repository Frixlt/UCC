// SPDX-License-Identifier: GPL-3.0-or-later
//! Deterministic codegen for `kernel/uwcc-rs/src/validation_gen.rs` (`no_std`)
//! and `docs/hardware/N133MRO62_GEN.md`, plus CI zero-diff verification.

use std::fmt::Write;
use std::fs;
use std::io::{self, Read, Write as IoWrite};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// Hard upper bound on generated file reads in `check_zero_diff` (4 MiB).
const MAX_GENERATED_BYTES: u64 = 4 * 1024 * 1024;

use crate::spec::{load_hardware_spec, HardwareSpec, SpecError};

/// Canonical relative path of the Uniwill N133MRO62 SSOT specification.
pub const DEFAULT_SPEC_REL: &str = "specs/hardware/uniwill/n133mro62.toml";

/// Canonical relative path of the generated `no_std` kernel validation module.
pub const DEFAULT_VALIDATION_GEN_REL: &str = "kernel/uwcc-rs/src/validation_gen.rs";

/// Canonical relative path of the generated hardware reference documentation.
pub const DEFAULT_DOC_OUT_REL: &str = "docs/hardware/N133MRO62_GEN.md";

/// A zero-diff mismatch reported by [`check_zero_diff`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpecDiff {
    pub path: String,
    pub reason: String,
}

fn is_unsafe_comment_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061C}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
        )
}

struct SanitizedLineComment<'a>(&'a str);

impl std::fmt::Display for SanitizedLineComment<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut start = 0usize;
        for (idx, c) in self.0.char_indices() {
            if is_unsafe_comment_char(c) {
                if idx > start {
                    f.write_str(&self.0[start..idx])?;
                }
                f.write_str(" ")?;
                start = idx + c.len_utf8();
            }
        }
        if start < self.0.len() {
            f.write_str(&self.0[start..])?;
        }
        Ok(())
    }
}

struct SanitizedInlineCode<'a>(&'a str);

impl std::fmt::Display for SanitizedInlineCode<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut start = 0usize;
        for (idx, c) in self.0.char_indices() {
            let rep = if is_unsafe_comment_char(c) {
                Some(" ")
            } else if c == '`' {
                Some("")
            } else {
                None
            };
            if let Some(r) = rep {
                if idx > start {
                    f.write_str(&self.0[start..idx])?;
                }
                if !r.is_empty() {
                    f.write_str(r)?;
                }
                start = idx + c.len_utf8();
            }
        }
        if start < self.0.len() {
            f.write_str(&self.0[start..])?;
        }
        Ok(())
    }
}

struct SanitizedMdCell<'a>(&'a str);

impl std::fmt::Display for SanitizedMdCell<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut start = 0usize;
        for (idx, c) in self.0.char_indices() {
            let rep = if is_unsafe_comment_char(c) {
                Some(" ")
            } else {
                match c {
                    '\\' => Some("\\\\"),
                    '|' => Some("\\|"),
                    '`' => Some("\\`"),
                    '[' => Some("\\["),
                    ']' => Some("\\]"),
                    '&' => Some("&amp;"),
                    '<' => Some("&lt;"),
                    '>' => Some("&gt;"),
                    _ => None,
                }
            };
            if let Some(r) = rep {
                if idx > start {
                    f.write_str(&self.0[start..idx])?;
                }
                f.write_str(r)?;
                start = idx + c.len_utf8();
            }
        }
        if start < self.0.len() {
            f.write_str(&self.0[start..])?;
        }
        Ok(())
    }
}

const fn sanitize_line_comment(s: &str) -> SanitizedLineComment<'_> {
    SanitizedLineComment(s)
}

const fn sanitize_md_cell(s: &str) -> SanitizedMdCell<'_> {
    SanitizedMdCell(s)
}

fn covers_all_u16<'a>(
    sorted_ranges: impl IntoIterator<Item = &'a crate::spec::EcWriteRange>,
) -> bool {
    let mut next_uncovered: u32 = 0;
    for r in sorted_ranges {
        let start = u32::from(r.start);
        let end = u32::from(r.end);
        if start > next_uncovered {
            return false;
        }
        if end >= next_uncovered {
            next_uncovered = end + 1;
        }
    }
    next_uncovered > u32::from(u16::MAX)
}

/// Deterministically generates `kernel/uwcc-rs/src/validation_gen.rs` (`no_std`).
#[must_use]
pub fn generate_validation_gen_rs(spec: &HardwareSpec) -> String {
    let l = &spec.limits;
    let est_cap = 2048
        + (spec.ec_write_ranges.len()
            + spec.ec_rmw_rules.len() * 2
            + spec.safe_fan_auto_rules.len())
            * 112;
    let mut out = String::with_capacity(est_cap);

    let _ = writeln!(out, "// SPDX-License-Identifier: GPL-2.0-only");
    let _ = writeln!(
        out,
        "// @generated by `tools/ucc-spec-gen` from `{DEFAULT_SPEC_REL}`."
    );
    let _ = writeln!(
        out,
        "// DO NOT EDIT MANUALLY — run `cargo run --manifest-path tools/Cargo.toml -p ucc-spec-gen -- --write`."
    );
    let _ = writeln!(
        out,
        "// HardwareSpec: vendor={}, chassis={}, ec_chip={}, schema={}, evidence_floor={}",
        sanitize_line_comment(&spec.meta.vendor),
        sanitize_line_comment(&spec.meta.chassis),
        sanitize_line_comment(&spec.meta.ec_chip),
        sanitize_line_comment(&spec.meta.schema_version),
        spec.meta.evidence_floor
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "#![allow(dead_code)]");
    let _ = writeln!(out);

    let _ = writeln!(
        out,
        "pub(crate) const SPEC_SCHEMA_VERSION: &str = {:?};",
        spec.meta.schema_version
    );
    let _ = writeln!(
        out,
        "pub(crate) const SPEC_VENDOR: &str = {:?};",
        spec.meta.vendor
    );
    let _ = writeln!(
        out,
        "pub(crate) const SPEC_CHASSIS: &str = {:?};",
        spec.meta.chassis
    );
    let _ = writeln!(
        out,
        "pub(crate) const SPEC_EC_CHIP: &str = {:?};",
        spec.meta.ec_chip
    );
    let _ = writeln!(out);

    let _ = writeln!(
        out,
        "pub(crate) const UWCC_SMRW_MAX_LEN: u16 = {};",
        l.smrw_max_len
    );
    let _ = writeln!(
        out,
        "pub(crate) const UWCC_SMRW_TABLE_LIMIT: u16 = 0x{:04X};",
        l.smrw_table_limit
    );
    let _ = writeln!(
        out,
        "pub(crate) const UWCC_PWUP_MAX_LEVEL: u32 = {};",
        l.pwup_max_level
    );
    let _ = writeln!(
        out,
        "pub(crate) const UWCC_GPU_POWER_OP_BASE_TGP: u32 = {};",
        l.gpu_power_op_base_tgp
    );
    let _ = writeln!(
        out,
        "pub(crate) const UWCC_GPU_POWER_OP_DYNAMIC_BOOST: u32 = {};",
        l.gpu_power_op_dynamic_boost
    );
    let _ = writeln!(
        out,
        "pub(crate) const UWCC_PWBT_MAX_WATTS: u32 = {};",
        l.pwbt_max_eighth_watts
    );
    let _ = writeln!(
        out,
        "pub(crate) const UWCC_PWDB_MAX_WATTS: u32 = {};",
        l.pwdb_max_eighth_watts
    );
    let _ = writeln!(
        out,
        "pub(crate) const UWCC_FAN_DUTY_MAX_RAW: u8 = {};",
        l.fan_duty_max_raw
    );
    let _ = writeln!(
        out,
        "pub(crate) const UWCC_MUX_MODE_MIN: u32 = {};",
        l.mux_mode_min
    );
    let _ = writeln!(
        out,
        "pub(crate) const UWCC_MUX_MODE_MAX: u32 = {};",
        l.mux_mode_max
    );
    let _ = writeln!(
        out,
        "pub(crate) const EC_READ_ADDR_MIN: u16 = 0x{:04X};",
        l.ec_read_addr_min
    );
    let _ = writeln!(
        out,
        "pub(crate) const EC_READ_ADDR_MAX: u16 = 0x{:04X};",
        l.ec_read_addr_max
    );
    let _ = writeln!(
        out,
        "pub(crate) const UWCC_DEADMAN_MIN_MS: u32 = {};",
        l.deadman_min_ms
    );
    let _ = writeln!(
        out,
        "pub(crate) const UWCC_DEADMAN_MAX_MS: u32 = {};",
        l.deadman_max_ms
    );
    let _ = writeln!(
        out,
        "pub(crate) const UWCC_DEADMAN_DEFAULT_MS: u32 = {};",
        l.deadman_default_ms
    );
    let _ = writeln!(
        out,
        "pub(crate) const UWCC_HB_CLAIM: u32 = {};",
        l.deadman_claim_flag
    );
    let _ = writeln!(
        out,
        "pub(crate) const UWCC_DEADMAN_MAX_GEN_JUMP: u64 = {};",
        l.deadman_max_gen_jump
    );
    let _ = writeln!(out);

    // is_valid_ec_read_addr_gen
    let _ = writeln!(out, "#[inline]");
    let _ = writeln!(
        out,
        "pub(crate) const fn is_valid_ec_read_addr_gen(addr: u16) -> bool {{"
    );
    if l.ec_read_addr_min == l.ec_read_addr_max {
        let _ = writeln!(out, "    addr == EC_READ_ADDR_MIN");
    } else {
        match (l.ec_read_addr_min == 0, l.ec_read_addr_max == u16::MAX) {
            (true, true) => {
                let _ = writeln!(out, "    let _ = addr;");
                let _ = writeln!(out, "    true");
            }
            (true, false) => {
                let _ = writeln!(out, "    addr <= EC_READ_ADDR_MAX");
            }
            (false, true) => {
                let _ = writeln!(out, "    addr >= EC_READ_ADDR_MIN");
            }
            (false, false) => {
                let _ = writeln!(
                    out,
                    "    addr >= EC_READ_ADDR_MIN && addr <= EC_READ_ADDR_MAX"
                );
            }
        }
    }
    let _ = writeln!(out, "}}");
    let _ = writeln!(out);

    // Sort local reference views for caller-independent deterministic output (0-alloc when already sorted).
    let write_ranges = crate::spec::SortedView::new(&spec.ec_write_ranges, |r| (r.start, r.end));
    let rmw_rules = crate::spec::SortedView::new(&spec.ec_rmw_rules, |r| r.addr);
    let safe_auto_rules = crate::spec::SortedView::new(&spec.safe_fan_auto_rules, |r| r.addr);

    // is_valid_ec_write_addr_gen
    let _ = writeln!(out, "#[inline]");
    let _ = writeln!(
        out,
        "pub(crate) const fn is_valid_ec_write_addr_gen(addr: u16) -> bool {{"
    );
    if write_ranges.is_empty() {
        let _ = writeln!(out, "    let _ = addr;");
        let _ = writeln!(out, "    false");
    } else if covers_all_u16(write_ranges.iter()) {
        let _ = writeln!(out, "    let _ = addr;");
        let _ = writeln!(out, "    true");
    } else {
        let _ = writeln!(out, "    match addr {{");
        for r in write_ranges.iter() {
            let desc = sanitize_line_comment(&r.description);
            if r.start == r.end {
                let _ = writeln!(out, "        // [{}] {}", r.evidence, desc);
                let _ = writeln!(out, "        0x{:04X} => true,", r.start);
            } else {
                let _ = writeln!(out, "        // [{}] {}", r.evidence, desc);
                let _ = writeln!(out, "        0x{:04X}..=0x{:04X} => true,", r.start, r.end);
            }
        }
        let _ = writeln!(out, "        _ => false,");
        let _ = writeln!(out, "    }}");
    }
    let _ = writeln!(out, "}}");
    let _ = writeln!(out);

    // ec_write_mask_gen
    let _ = writeln!(out, "#[inline]");
    let _ = writeln!(
        out,
        "pub(crate) const fn ec_write_mask_gen(addr: u16) -> u8 {{"
    );
    let _ = writeln!(out, "    match addr {{");
    for r in rmw_rules.iter() {
        let _ = writeln!(
            out,
            "        0x{:04X} => 0x{:02X}, // [{}] {}",
            r.addr,
            r.write_mask,
            r.evidence,
            sanitize_line_comment(&r.notes)
        );
    }
    if rmw_rules.len() < usize::from(u16::MAX) + 1 {
        let _ = writeln!(
            out,
            "        _ if is_valid_ec_write_addr_gen(addr) => 0xFF,"
        );
        let _ = writeln!(out, "        _ => 0x00,");
    }
    let _ = writeln!(out, "    }}");
    let _ = writeln!(out, "}}");
    let _ = writeln!(out);

    // ec_write_clear_mask_gen
    let clear_count = rmw_rules.iter().filter(|r| r.force_clear_mask != 0).count();
    let _ = writeln!(out, "#[inline]");
    let _ = writeln!(
        out,
        "pub(crate) const fn ec_write_clear_mask_gen(addr: u16) -> u8 {{"
    );
    if clear_count == 0 {
        let _ = writeln!(out, "    let _ = addr;");
        let _ = writeln!(out, "    0x00");
    } else {
        let _ = writeln!(out, "    match addr {{");
        for r in rmw_rules.iter().filter(|r| r.force_clear_mask != 0) {
            let _ = writeln!(
                out,
                "        0x{:04X} => 0x{:02X}, // [{}] {}",
                r.addr,
                r.force_clear_mask,
                r.evidence,
                sanitize_line_comment(&r.notes)
            );
        }
        if clear_count < usize::from(u16::MAX) + 1 {
            let _ = writeln!(out, "        _ => 0x00,");
        }
        let _ = writeln!(out, "    }}");
    }
    let _ = writeln!(out, "}}");
    let _ = writeln!(out);

    // is_manual_fan_ec_addr_gen (coalesce contiguous ranges to avoid clippy::manual_range_patterns)
    let mut manual_merged: Vec<(u16, u16)> = Vec::new();
    for r in write_ranges.iter().filter(|r| r.manual_fan) {
        if let Some(last) = manual_merged.last_mut() {
            if u32::from(r.start) <= u32::from(last.1) + 1 {
                if r.end > last.1 {
                    last.1 = r.end;
                }
                continue;
            }
        }
        manual_merged.push((r.start, r.end));
    }
    let _ = writeln!(out, "#[inline]");
    let _ = writeln!(
        out,
        "pub(crate) const fn is_manual_fan_ec_addr_gen(addr: u16) -> bool {{"
    );
    if manual_merged.is_empty() {
        let _ = writeln!(out, "    let _ = addr;");
        let _ = writeln!(out, "    false");
    } else if manual_merged.len() == 1 && manual_merged[0] == (0, u16::MAX) {
        let _ = writeln!(out, "    let _ = addr;");
        let _ = writeln!(out, "    true");
    } else {
        let mut arms = String::new();
        for (i, &(start, end)) in manual_merged.iter().enumerate() {
            if i > 0 {
                let _ = write!(arms, " | ");
            }
            if start == end {
                let _ = write!(arms, "0x{start:04X}");
            } else {
                let _ = write!(arms, "0x{start:04X}..=0x{end:04X}");
            }
        }
        let single_line_len = "matches!(addr, )".len() + arms.len();
        if single_line_len > 60 {
            let _ = writeln!(out, "    matches!(");
            let _ = writeln!(out, "        addr,");
            let _ = writeln!(out, "        {arms}");
            let _ = writeln!(out, "    )");
        } else {
            let _ = writeln!(out, "    matches!(addr, {arms})");
        }
    }
    let _ = writeln!(out, "}}");
    let _ = writeln!(out);

    // is_safe_fan_auto_write_gen
    let _ = writeln!(out, "#[inline]");
    let _ = writeln!(
        out,
        "pub(crate) const fn is_safe_fan_auto_write_gen(addr: u16, val: u8) -> bool {{"
    );
    if safe_auto_rules.is_empty() {
        let _ = writeln!(out, "    let _ = (addr, val);");
        let _ = writeln!(out, "    false");
    } else {
        let _ = writeln!(out, "    match addr {{");
        for r in safe_auto_rules.iter() {
            let comment = sanitize_line_comment(&r.notes);
            if r.clear_mask == u8::MAX {
                let _ = writeln!(
                    out,
                    "        0x{:04X} => val == 0, // [{}] {}",
                    r.addr, r.evidence, comment
                );
            } else {
                let _ = writeln!(
                    out,
                    "        0x{:04X} => (val & 0x{:02X}) == 0, // [{}] {}",
                    r.addr, r.clear_mask, r.evidence, comment
                );
            }
        }
        if safe_auto_rules.len() < usize::from(u16::MAX) + 1 {
            let _ = writeln!(out, "        _ => false,");
        }
        let _ = writeln!(out, "    }}");
    }
    let _ = writeln!(out, "}}");

    out
}

/// Deterministically generates `docs/hardware/N133MRO62_GEN.md`.
#[must_use]
pub fn generate_hardware_doc_md(spec: &HardwareSpec) -> String {
    let l = &spec.limits;
    let est_cap = 2048
        + (spec.ec_write_ranges.len()
            + spec.ec_rmw_rules.len()
            + spec.safe_fan_auto_rules.len()
            + spec.forbidden_registers.len())
            * 128;
    let mut out = String::with_capacity(est_cap);

    let _ = writeln!(
        out,
        "# Generated Hardware Register & Limits Reference: {} {} ({})",
        sanitize_md_cell(&spec.meta.vendor.to_uppercase()),
        sanitize_md_cell(&spec.meta.chassis.to_uppercase()),
        sanitize_md_cell(&spec.meta.ec_chip)
    );
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "> **Auto-generated** by `tools/ucc-spec-gen` from `{DEFAULT_SPEC_REL}` (schema `{}` | evidence floor `{}`). Do not edit manually.",
        SanitizedInlineCode(&spec.meta.schema_version),
        spec.meta.evidence_floor
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "## 1. Protocol & Hardware Limits");
    let _ = writeln!(out);
    let _ = writeln!(out, "| Constant | Value |");
    let _ = writeln!(out, "| :--- | :--- |");
    let _ = writeln!(
        out,
        "| `EC_READ_ADDR_MIN..=EC_READ_ADDR_MAX` | `0x{:04X}..=0x{:04X}` |",
        l.ec_read_addr_min, l.ec_read_addr_max
    );
    let _ = writeln!(
        out,
        "| `UWCC_SMRW_MAX_LEN` / `UWCC_SMRW_TABLE_LIMIT` | `{}` / `0x{:04X}` |",
        l.smrw_max_len, l.smrw_table_limit
    );
    let _ = writeln!(out, "| `UWCC_PWUP_MAX_LEVEL` | `{}` |", l.pwup_max_level);
    let _ = writeln!(
        out,
        "| `UWCC_GPU_POWER_OP_BASE_TGP` / `UWCC_GPU_POWER_OP_DYNAMIC_BOOST` | `{}` / `{}` |",
        l.gpu_power_op_base_tgp, l.gpu_power_op_dynamic_boost
    );
    let _ = writeln!(
        out,
        "| `UWCC_PWBT_MAX_WATTS` / `UWCC_PWDB_MAX_WATTS` (1/8 W) | `{}` / `{}` |",
        l.pwbt_max_eighth_watts, l.pwdb_max_eighth_watts
    );
    let _ = writeln!(
        out,
        "| `UWCC_FAN_DUTY_MAX_RAW` | `{}` |",
        l.fan_duty_max_raw
    );
    let _ = writeln!(
        out,
        "| `UWCC_MUX_MODE_MIN..=UWCC_MUX_MODE_MAX` | `{}..={}` |",
        l.mux_mode_min, l.mux_mode_max
    );
    let _ = writeln!(
        out,
        "| `UWCC_DEADMAN_MIN_MS` / `DEFAULT` / `MAX` | `{}` / `{}` / `{}` ms |",
        l.deadman_min_ms, l.deadman_default_ms, l.deadman_max_ms
    );
    let _ = writeln!(out, "| `UWCC_HB_CLAIM` | `{}` |", l.deadman_claim_flag);
    let _ = writeln!(
        out,
        "| `UWCC_DEADMAN_MAX_GEN_JUMP` | `{}` |",
        l.deadman_max_gen_jump
    );
    let _ = writeln!(out);

    let write_ranges = crate::spec::SortedView::new(&spec.ec_write_ranges, |r| (r.start, r.end));
    let rmw_rules = crate::spec::SortedView::new(&spec.ec_rmw_rules, |r| r.addr);
    let safe_auto_rules = crate::spec::SortedView::new(&spec.safe_fan_auto_rules, |r| r.addr);
    let forbidden_regs =
        crate::spec::SortedView::new(&spec.forbidden_registers, |f| (f.start, f.end));

    let _ = writeln!(out, "## 2. Writable EC Register Allowlist");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "| Address Range | Manual Fan | Evidence | Description |"
    );
    let _ = writeln!(out, "| :--- | :---: | :---: | :--- |");
    for r in write_ranges.iter() {
        if r.start == r.end {
            let _ = write!(out, "| `0x{:04X}`", r.start);
        } else {
            let _ = write!(out, "| `0x{:04X}..=0x{:04X}`", r.start, r.end);
        }
        let _ = writeln!(
            out,
            " | `{}` | `{}` | {} |",
            r.manual_fan,
            r.evidence,
            sanitize_md_cell(&r.description)
        );
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "## 3. Atomic RMW Masks & Force-Clear Bits");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "| Address | `write_mask` | `force_clear_mask` | `forbidden_bits` | Evidence | Notes |"
    );
    let _ = writeln!(out, "| :--- | :---: | :---: | :---: | :---: | :--- |");
    for r in rmw_rules.iter() {
        let _ = writeln!(
            out,
            "| `0x{:04X}` | `0x{:02X}` | `0x{:02X}` | `0x{:02X}` | `{}` | {} |",
            r.addr,
            r.write_mask,
            r.force_clear_mask,
            r.forbidden_bits,
            r.evidence,
            sanitize_md_cell(&r.notes)
        );
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "## 4. Safe Auto-Fan Reset Rules");
    let _ = writeln!(out);
    let _ = writeln!(out, "| Address | `clear_mask` | Evidence | Notes |");
    let _ = writeln!(out, "| :--- | :---: | :---: | :--- |");
    for r in safe_auto_rules.iter() {
        let _ = writeln!(
            out,
            "| `0x{:04X}` | `0x{:02X}` | `{}` | {} |",
            r.addr,
            r.clear_mask,
            r.evidence,
            sanitize_md_cell(&r.notes)
        );
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "## 5. Explicitly Forbidden / Read-Only Registers");
    let _ = writeln!(out);
    let _ = writeln!(out, "| Address Range | Evidence | Reason |");
    let _ = writeln!(out, "| :--- | :---: | :--- |");
    for f in forbidden_regs.iter() {
        if f.start == f.end {
            let _ = write!(out, "| `0x{:04X}`", f.start);
        } else {
            let _ = write!(out, "| `0x{:04X}..=0x{:04X}`", f.start, f.end);
        }
        let _ = writeln!(
            out,
            " | `{}` | {} |",
            f.evidence,
            sanitize_md_cell(&f.reason)
        );
    }

    out
}

/// Writes both generated outputs to disk under `repo_root`.
pub fn write_generated_files(repo_root: &Path) -> Result<(), SpecError> {
    let mut canon_root = None;
    let spec_path = ensure_safe_repo_target(repo_root, DEFAULT_SPEC_REL, false, &mut canon_root)?;
    let spec = load_hardware_spec(&spec_path)?;
    let val_rs = generate_validation_gen_rs(&spec);
    let doc_md = generate_hardware_doc_md(&spec);

    let val_path =
        ensure_safe_repo_target(repo_root, DEFAULT_VALIDATION_GEN_REL, true, &mut canon_root)?;
    let doc_path = ensure_safe_repo_target(repo_root, DEFAULT_DOC_OUT_REL, true, &mut canon_root)?;

    write_atomic(&val_path, val_rs.as_bytes())?;
    write_atomic(&doc_path, doc_md.as_bytes())?;
    Ok(())
}

fn ensure_safe_repo_target(
    repo_root: &Path,
    rel: &str,
    create_parents: bool,
    canon_root_cache: &mut Option<std::path::PathBuf>,
) -> Result<std::path::PathBuf, SpecError> {
    let mut cur = repo_root.to_path_buf();
    let rel_path = Path::new(rel);
    for comp in rel_path.components() {
        cur.push(comp);
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(SpecError::Io(format!(
                    "refusing to traverse symlink component {}",
                    cur.display()
                )));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(SpecError::Io(format!(
                    "failed to stat {}: {e}",
                    cur.display()
                )));
            }
        }
    }
    if create_parents {
        if let Some(parent) = cur.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                SpecError::Io(format!("failed to create {}: {e}", parent.display()))
            })?;
        }
    }
    if let Some(parent) = cur.parent() {
        if parent.exists() {
            let canon_root = match canon_root_cache {
                Some(p) => p.as_path(),
                None => {
                    let resolved = fs::canonicalize(repo_root).map_err(|e| {
                        SpecError::Io(format!(
                            "failed to canonicalize repo root {}: {e}",
                            repo_root.display()
                        ))
                    })?;
                    canon_root_cache.insert(resolved).as_path()
                }
            };
            let canon_parent = fs::canonicalize(parent).map_err(|e| {
                SpecError::Io(format!("failed to canonicalize {}: {e}", parent.display()))
            })?;
            if !canon_parent.starts_with(canon_root) {
                return Err(SpecError::Io(format!(
                    "target parent {} escapes repository root {}",
                    canon_parent.display(),
                    canon_root.display()
                )));
            }
        }
    }
    Ok(cur)
}

fn write_atomic(target: &Path, data: &[u8]) -> Result<(), SpecError> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("generated");
    let pid = std::process::id();

    let mut created = None;
    for _ in 0..32 {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = target.with_file_name(format!(".{file_name}.tmp.{pid}.{seq}"));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => {
                created = Some((candidate, f));
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(SpecError::Io(format!(
                    "failed to create temporary file {}: {e}",
                    candidate.display()
                )));
            }
        }
    }
    let (tmp_path, mut file) = created.ok_or_else(|| {
        SpecError::Io(format!(
            "failed to allocate unique temporary file for {} after 32 attempts",
            target.display()
        ))
    })?;

    if let Err(e) = file.write_all(data).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(SpecError::Io(format!(
            "failed to write/sync temporary file {}: {e}",
            tmp_path.display()
        )));
    }
    drop(file);

    if let Err(e) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(SpecError::Io(format!(
            "failed to rename {} to {}: {e}",
            tmp_path.display(),
            target.display()
        )));
    }
    Ok(())
}

fn read_regular_bounded(path: &Path) -> Result<Vec<u8>, String> {
    let sym_meta = fs::symlink_metadata(path).map_err(|e| format!("failed to stat: {e}"))?;
    if sym_meta.file_type().is_symlink() {
        return Err("refusing to read symlink generated file".to_string());
    }
    if !sym_meta.file_type().is_file() {
        return Err("refusing to read non-regular generated file".to_string());
    }
    let mut open_opts = fs::OpenOptions::new();
    open_opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        if let Some(flags) = crate::spec::unix_nofollow_nonblock_flags() {
            open_opts.custom_flags(flags);
        }
    }
    let file = open_opts
        .open(path)
        .map_err(|e| format!("failed to open: {e}"))?;
    let fd_meta = file
        .metadata()
        .map_err(|e| format!("failed to fstat: {e}"))?;
    if !fd_meta.file_type().is_file() {
        return Err("refusing to read non-regular opened generated file".to_string());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if sym_meta.dev() != fd_meta.dev() || sym_meta.ino() != fd_meta.ino() {
            return Err("generated file changed identity between stat and open".to_string());
        }
    }
    if fd_meta.len() > MAX_GENERATED_BYTES {
        return Err(format!(
            "refusing to read oversized generated file `{}` (> {MAX_GENERATED_BYTES} bytes)",
            path.display()
        ));
    }
    let mut bytes = Vec::with_capacity(
        usize::try_from(fd_meta.len().min(MAX_GENERATED_BYTES))
            .unwrap_or(0)
            .saturating_add(1),
    );
    file.take(MAX_GENERATED_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("failed to read: {e}"))?;
    if bytes.len() as u64 > MAX_GENERATED_BYTES {
        return Err(format!(
            "generated file exceeds maximum allowed size ({MAX_GENERATED_BYTES} bytes)"
        ));
    }
    Ok(bytes)
}

/// Performs CI zero-diff verification against `repo_root`.
///
/// Returns `Ok(())` iff both `kernel/uwcc-rs/src/validation_gen.rs` and
/// `docs/hardware/N133MRO62_GEN.md` exist and match the generated output byte-for-byte.
pub fn check_zero_diff(repo_root: &Path) -> Result<(), Vec<SpecDiff>> {
    let mut canon_root = None;
    let spec_path =
        match ensure_safe_repo_target(repo_root, DEFAULT_SPEC_REL, false, &mut canon_root) {
            Ok(p) => p,
            Err(e) => {
                return Err(vec![SpecDiff {
                    path: DEFAULT_SPEC_REL.to_string(),
                    reason: e.to_string(),
                }]);
            }
        };
    let spec = match load_hardware_spec(&spec_path) {
        Ok(s) => s,
        Err(e) => {
            return Err(vec![SpecDiff {
                path: DEFAULT_SPEC_REL.to_string(),
                reason: e.to_string(),
            }]);
        }
    };

    let expected_files = [
        (
            DEFAULT_VALIDATION_GEN_REL,
            generate_validation_gen_rs(&spec),
        ),
        (DEFAULT_DOC_OUT_REL, generate_hardware_doc_md(&spec)),
    ];

    let mut diffs = Vec::new();
    for (rel, expected) in expected_files {
        let full = match ensure_safe_repo_target(repo_root, rel, false, &mut canon_root) {
            Ok(p) => p,
            Err(e) => {
                diffs.push(SpecDiff {
                    path: rel.to_string(),
                    reason: format!("unsafe generated file path: {e}"),
                });
                continue;
            }
        };
        match read_regular_bounded(&full) {
            Ok(actual) if actual == expected.as_bytes() => {}
            Ok(actual) => {
                let exp_bytes = expected.as_bytes();
                let first_diff = exp_bytes
                    .iter()
                    .zip(actual.iter())
                    .position(|(a, b)| a != b)
                    .unwrap_or_else(|| exp_bytes.len().min(actual.len()));
                let line_no = exp_bytes[..first_diff.min(exp_bytes.len())]
                    .iter()
                    .filter(|&&b| b == b'\n')
                    .count()
                    + 1;
                diffs.push(SpecDiff {
                    path: rel.to_string(),
                    reason: format!(
                        "generated file content drifted from SSOT HardwareSpec at line {line_no}, byte {first_diff} (expected {} bytes, actual {} bytes; run `ucc-spec-gen --write`)",
                        exp_bytes.len(),
                        actual.len()
                    ),
                });
            }
            Err(e) => diffs.push(SpecDiff {
                path: rel.to_string(),
                reason: format!("missing or unreadable generated file: {e}"),
            }),
        }
    }

    if diffs.is_empty() {
        Ok(())
    } else {
        Err(diffs)
    }
}
