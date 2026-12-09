// SPDX-License-Identifier: GPL-3.0-or-later
//! Integration tests for `ucc-spec-gen`:
//! - Round-trip canonical TOML parsing
//! - Fail-closed rejection of unknown critical fields, duplicates, overlaps, and forbidden bit leaks
//! - Zero-diff verification of committed generated files
//! - Exhaustive 65,536-address parity between `validation_gen.rs` and `kernel/uwcc-rs/src/validation.rs`

#![forbid(unsafe_code)]

use std::path::PathBuf;

use ucc_spec_gen::{
    check_zero_diff, generate_hardware_doc_md, generate_validation_gen_rs, parse_hardware_spec,
    SpecError, DEFAULT_SPEC_REL,
};

#[path = "../../../kernel/uwcc-rs/src/validation.rs"]
#[allow(dead_code, unused_imports)]
mod kernel_validation;

#[rustfmt::skip]
#[path = "../../../kernel/uwcc-rs/src/validation_gen.rs"]
mod validation_gen;
use validation_gen as kernel_validation_gen;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("repo root")
        .to_path_buf()
}

#[test]
fn round_trip_canonical_toml_is_lossless_and_deterministic() {
    let raw =
        std::fs::read_to_string(repo_root().join(DEFAULT_SPEC_REL)).expect("read n133mro62.toml");
    let spec1 = parse_hardware_spec(&raw).expect("parse n133mro62.toml");
    let canonical = spec1.to_canonical_toml();
    let spec2 = parse_hardware_spec(&canonical).expect("re-parse canonical toml");
    assert_eq!(spec1, spec2);
    assert_eq!(
        generate_validation_gen_rs(&spec1),
        generate_validation_gen_rs(&spec2)
    );
    assert_eq!(
        generate_hardware_doc_md(&spec1),
        generate_hardware_doc_md(&spec2)
    );
}

#[test]
fn fail_closed_on_unknown_critical_fields_and_sections() {
    let raw =
        std::fs::read_to_string(repo_root().join(DEFAULT_SPEC_REL)).expect("read n133mro62.toml");

    // 1. Unknown key in [limits]
    let bad_key = raw.replace(
        "fan_duty_max_raw = 200",
        "fan_duty_max_raw = 200\nunknown_safety_bypass = true",
    );
    assert!(matches!(
        parse_hardware_spec(&bad_key),
        Err(SpecError::UnknownCriticalField { ref section, ref key, .. })
            if section == "limits" && key == "unknown_safety_bypass"
    ));

    // 2. Unknown section
    let bad_sec = format!("{raw}\n[untrusted_override]\nenabled = true\n");
    assert!(matches!(
        parse_hardware_spec(&bad_sec),
        Err(SpecError::UnknownCriticalField { ref key, .. }) if key == "[untrusted_override]"
    ));

    // 3. Duplicate key
    let dup_key = raw.replace(
        "pwup_max_level = 7",
        "pwup_max_level = 7\npwup_max_level = 8",
    );
    assert!(matches!(
        parse_hardware_spec(&dup_key),
        Err(SpecError::DuplicateKey { ref key, .. }) if key == "pwup_max_level"
    ));
}

#[test]
fn fail_closed_on_forbidden_register_overlap_and_forbidden_bit_in_write_mask() {
    let raw =
        std::fs::read_to_string(repo_root().join(DEFAULT_SPEC_REL)).expect("read n133mro62.toml");

    // 1. Overlap with forbidden register 0x0753 (VRM limit)
    let bad_overlap = format!(
        "{raw}\n[[ec_write_range]]\nstart = 0x0753\nend = 0x0753\nmanual_fan = false\nevidence = \"E5\"\ndescription = \"illegal\"\n"
    );
    assert!(matches!(
        parse_hardware_spec(&bad_overlap),
        Err(SpecError::Validation(msg)) if msg.contains("0x0753")
    ));

    // 2a. Setting BIT(4) in 0x07C5 write_mask overlaps force_clear_mask
    let bad_mask = raw.replace(
        "addr = 0x07C5\nwrite_mask = 0xE0",
        "addr = 0x07C5\nwrite_mask = 0xF0",
    );
    assert!(matches!(
        parse_hardware_spec(&bad_mask),
        Err(SpecError::Validation(msg)) if msg.contains("overlapping write_mask")
    ));

    // 2b. Setting forbidden BIT(7) in 0x0727 write_mask (where force_clear_mask == 0x00)
    let bad_forbid = raw.replace(
        "addr = 0x0727\nwrite_mask = 0x40",
        "addr = 0x0727\nwrite_mask = 0xC0",
    );
    assert!(matches!(
        parse_hardware_spec(&bad_forbid),
        Err(SpecError::Validation(msg)) if msg.contains("permits forbidden bit")
    ));

    // 2c. safe_fan_auto_rule with clear_mask = 0x00, inverted deadman, write_mask = 0x00
    let bad_safe_zero = raw.replace("clear_mask = 0xF0", "clear_mask = 0x00");
    assert!(matches!(
        parse_hardware_spec(&bad_safe_zero),
        Err(SpecError::Validation(_))
    ));
    let bad_deadman = raw.replace("deadman_min_ms = 5000", "deadman_min_ms = 25000");
    assert!(matches!(
        parse_hardware_spec(&bad_deadman),
        Err(SpecError::Validation(_))
    ));
    let bad_zero_mask = raw.replace(
        "addr = 0x0727\nwrite_mask = 0x40",
        "addr = 0x0727\nwrite_mask = 0x00",
    );
    assert!(matches!(
        parse_hardware_spec(&bad_zero_mask),
        Err(SpecError::Validation(_))
    ));

    // 3. Evidence below evidence_floor (E4)
    let bad_evidence = raw.replace(
        "start = 0x0706\nend = 0x0706\nmanual_fan = false\nevidence = \"E5\"",
        "start = 0x0706\nend = 0x0706\nmanual_fan = false\nevidence = \"E2\"",
    );
    assert!(matches!(
        parse_hardware_spec(&bad_evidence),
        Err(SpecError::Validation(msg)) if msg.contains("below floor")
    ));
}

#[test]
fn zero_diff_check_passes_on_live_repo() {
    check_zero_diff(&repo_root())
        .expect("generated files must match SSOT HardwareSpec with 0 diff");
}

#[test]
fn exhaustive_parity_between_validation_gen_and_kernel_validation() {
    // 1. All scalar constants match verbatim.
    assert_eq!(
        kernel_validation_gen::UWCC_SMRW_MAX_LEN,
        kernel_validation::UWCC_SMRW_MAX_LEN
    );
    assert_eq!(
        kernel_validation_gen::UWCC_SMRW_TABLE_LIMIT,
        kernel_validation::UWCC_SMRW_TABLE_LIMIT
    );
    assert_eq!(
        kernel_validation_gen::UWCC_PWUP_MAX_LEVEL,
        kernel_validation::UWCC_PWUP_MAX_LEVEL
    );
    assert_eq!(
        kernel_validation_gen::UWCC_GPU_POWER_OP_BASE_TGP,
        kernel_validation::UWCC_GPU_POWER_OP_BASE_TGP
    );
    assert_eq!(
        kernel_validation_gen::UWCC_GPU_POWER_OP_DYNAMIC_BOOST,
        kernel_validation::UWCC_GPU_POWER_OP_DYNAMIC_BOOST
    );
    assert_eq!(
        kernel_validation_gen::UWCC_PWBT_MAX_WATTS,
        kernel_validation::UWCC_PWBT_MAX_WATTS
    );
    assert_eq!(
        kernel_validation_gen::UWCC_PWDB_MAX_WATTS,
        kernel_validation::UWCC_PWDB_MAX_WATTS
    );
    assert_eq!(
        kernel_validation_gen::UWCC_FAN_DUTY_MAX_RAW,
        kernel_validation::UWCC_FAN_DUTY_MAX_RAW
    );
    assert_eq!(
        kernel_validation_gen::UWCC_MUX_MODE_MIN,
        kernel_validation::UWCC_MUX_MODE_MIN
    );
    assert_eq!(
        kernel_validation_gen::UWCC_MUX_MODE_MAX,
        kernel_validation::UWCC_MUX_MODE_MAX
    );
    assert_eq!(
        kernel_validation_gen::EC_READ_ADDR_MIN,
        kernel_validation::EC_READ_ADDR_MIN
    );
    assert_eq!(
        kernel_validation_gen::EC_READ_ADDR_MAX,
        kernel_validation::EC_READ_ADDR_MAX
    );
    assert_eq!(
        kernel_validation_gen::UWCC_DEADMAN_MIN_MS,
        kernel_validation::UWCC_DEADMAN_MIN_MS
    );
    assert_eq!(
        kernel_validation_gen::UWCC_DEADMAN_MAX_MS,
        kernel_validation::UWCC_DEADMAN_MAX_MS
    );
    assert_eq!(
        kernel_validation_gen::UWCC_DEADMAN_DEFAULT_MS,
        kernel_validation::UWCC_DEADMAN_DEFAULT_MS
    );
    assert_eq!(
        kernel_validation_gen::UWCC_HB_CLAIM,
        kernel_validation::UWCC_HB_CLAIM
    );
    assert_eq!(
        kernel_validation_gen::UWCC_DEADMAN_MAX_GEN_JUMP,
        kernel_validation_gen::UWCC_DEADMAN_MAX_GEN_JUMP
    );

    // 2. Exhaustive 65,536-address equivalence across every EC validation predicate
    //    (including safe_fan_auto_write across all 65,536 addresses and full 256 values on hits).
    for addr in 0u16..=u16::MAX {
        assert_eq!(
            kernel_validation_gen::is_valid_ec_read_addr_gen(addr),
            kernel_validation::is_valid_ec_read_addr(addr),
            "read allowlist mismatch at 0x{addr:04X}"
        );
        assert_eq!(
            kernel_validation_gen::is_valid_ec_write_addr_gen(addr),
            kernel_validation::is_valid_ec_write_addr(addr),
            "write allowlist mismatch at 0x{addr:04X}"
        );
        assert_eq!(
            kernel_validation_gen::ec_write_mask_gen(addr),
            kernel_validation::ec_write_mask(addr),
            "RMW write_mask mismatch at 0x{addr:04X}"
        );
        assert_eq!(
            kernel_validation_gen::ec_write_clear_mask_gen(addr),
            kernel_validation::ec_write_clear_mask(addr),
            "force_clear_mask mismatch at 0x{addr:04X}"
        );
        assert_eq!(
            kernel_validation_gen::is_manual_fan_ec_addr_gen(addr),
            kernel_validation::is_manual_fan_ec_addr(addr),
            "manual_fan_ec_addr mismatch at 0x{addr:04X}"
        );
        for val in 0u8..=u8::MAX {
            assert_eq!(
                kernel_validation_gen::is_safe_fan_auto_write_gen(addr, val),
                kernel_validation::is_safe_fan_auto_write(addr, val),
                "safe_fan_auto_write mismatch at addr=0x{addr:04X}, val=0x{val:02X}"
            );
        }
    }
}

struct TempDirGuard(std::path::PathBuf);
impl TempDirGuard {
    fn new(tag: &str) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("ucc_spec_gen_{tag}_{}_{}", std::process::id(), id));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn zero_diff_check_fails_closed_on_drift_missing_and_corrupt_spec() {
    use ucc_spec_gen::{write_generated_files, DEFAULT_DOC_OUT_REL, DEFAULT_VALIDATION_GEN_REL};

    let tmp_guard = TempDirGuard::new("zero_diff");
    let tmp_root = tmp_guard.path();
    let spec_dst = tmp_root.join(DEFAULT_SPEC_REL);
    std::fs::create_dir_all(spec_dst.parent().expect("parent")).expect("create spec dir");
    let live_spec =
        std::fs::read_to_string(repo_root().join(DEFAULT_SPEC_REL)).expect("read live spec");
    std::fs::write(&spec_dst, &live_spec).expect("write temp spec");

    // 1. Fresh temp repo root succeeds (verifies atomic write + zero-diff OK).
    write_generated_files(tmp_root).expect("write_generated_files into fresh temp root");
    check_zero_diff(tmp_root).expect("freshly generated files must pass zero-diff");

    // 2. 1-byte drift in validation_gen.rs and N133MRO62_GEN.md is caught with line/byte info.
    let val_path = tmp_root.join(DEFAULT_VALIDATION_GEN_REL);
    let orig_val = std::fs::read_to_string(&val_path).expect("read val_gen");
    std::fs::write(&val_path, format!("{orig_val} ")).expect("drift val_gen");
    let diffs = check_zero_diff(tmp_root).expect_err("drift in validation_gen.rs must fail");
    assert!(diffs
        .iter()
        .any(|d| d.path == DEFAULT_VALIDATION_GEN_REL && d.reason.contains("byte")));
    std::fs::remove_file(&val_path).expect("remove val_gen");
    let diffs = check_zero_diff(tmp_root).expect_err("missing validation_gen.rs must fail");
    assert!(diffs.iter().any(|d| d.path == DEFAULT_VALIDATION_GEN_REL));
    std::fs::write(&val_path, &orig_val).expect("restore val_gen");

    // 3. Drifted and missing doc file are caught.
    let doc_path = tmp_root.join(DEFAULT_DOC_OUT_REL);
    let orig_doc = std::fs::read_to_string(&doc_path).expect("read doc");
    std::fs::write(&doc_path, format!("{orig_doc} ")).expect("drift doc");
    let diffs = check_zero_diff(tmp_root).expect_err("drifted doc must fail");
    assert!(diffs.iter().any(|d| d.path == DEFAULT_DOC_OUT_REL));
    std::fs::remove_file(&doc_path).expect("remove doc");
    let diffs = check_zero_diff(tmp_root).expect_err("missing doc must fail");
    assert!(diffs.iter().any(|d| d.path == DEFAULT_DOC_OUT_REL));
    std::fs::write(&doc_path, &orig_doc).expect("restore doc");

    // 4. Corrupt and missing spec file fail closed via check_zero_diff.
    std::fs::write(&spec_dst, "not valid toml\n").expect("corrupt spec");
    let diffs = check_zero_diff(tmp_root).expect_err("corrupt spec must fail");
    assert!(diffs.iter().any(|d| d.path == DEFAULT_SPEC_REL));
    std::fs::remove_file(&spec_dst).expect("remove spec");
    let diffs = check_zero_diff(tmp_root).expect_err("missing spec must fail");
    assert!(diffs.iter().any(|d| d.path == DEFAULT_SPEC_REL));

    // 5. Malformed integer literals fail closed (incl. leading zeros, 0X, UTF-8).
    for bad_int in [
        "0x+10",
        "0_x_10",
        "_100_",
        "1__0",
        "+200",
        "010",
        "00",
        "0_1",
        "0X10",
        "10\u{20AC}",
    ] {
        let corrupted = live_spec.replace(
            "fan_duty_max_raw = 200",
            &format!("fan_duty_max_raw = {bad_int}"),
        );
        assert!(
            parse_hardware_spec(&corrupted).is_err(),
            "malformed integer `{bad_int}` must be rejected"
        );
    }

    // 6. Bare CR, raw ASCII/C1 control chars, Unicode syntax whitespace, and invalid [limits] fail closed.
    let bare_cr = live_spec.replace(
        "schema_version = \"1.0.0\"",
        "schema_version = \"1.0.0\"\r# bare cr",
    );
    assert!(
        parse_hardware_spec(&bare_cr).is_err(),
        "bare CR must be rejected"
    );
    let raw_ctrl = live_spec.replace("IT5571", "IT55\u{0007}71");
    assert!(
        parse_hardware_spec(&raw_ctrl).is_err(),
        "raw control char must be rejected"
    );
    let c1_ctrl = live_spec.replace("IT5571", "IT55\u{0085}71");
    assert!(
        parse_hardware_spec(&c1_ctrl).is_err(),
        "C1 control char must be rejected"
    );
    let nbsp_ws = live_spec.replace("vendor = ", "vendor\u{00A0}= ");
    assert!(
        parse_hardware_spec(&nbsp_ws).is_err(),
        "Unicode whitespace must be rejected"
    );
    for (needle, replacement) in [
        ("deadman_max_gen_jump = 1000000", "deadman_max_gen_jump = 0"),
        ("deadman_claim_flag = 1", "deadman_claim_flag = 0"),
        ("deadman_claim_flag = 1", "deadman_claim_flag = 3"),
        (
            "gpu_power_op_dynamic_boost = 2",
            "gpu_power_op_dynamic_boost = 1",
        ),
        ("pwup_max_level = 7", "pwup_max_level = 0"),
        ("pwbt_max_eighth_watts = 2400", "pwbt_max_eighth_watts = 0"),
        ("pwdb_max_eighth_watts = 800", "pwdb_max_eighth_watts = 0"),
    ] {
        let bad = live_spec.replace(needle, replacement);
        assert!(
            parse_hardware_spec(&bad).is_err(),
            "invalid limit `{replacement}` must be rejected"
        );
    }
}

#[test]
fn codegen_sanitizes_bidi_markdown_and_sorts_unsorted_spec() {
    use ucc_spec_gen::{generate_hardware_doc_md, generate_validation_gen_rs};

    let live_spec =
        std::fs::read_to_string(repo_root().join(DEFAULT_SPEC_REL)).expect("read live spec");
    let mut spec = parse_hardware_spec(&live_spec).expect("parse live spec");

    // Reverse slices to verify caller-independent deterministic sorting.
    let expected_rs = generate_validation_gen_rs(&spec);
    let expected_md = generate_hardware_doc_md(&spec);
    spec.ec_write_ranges.reverse();
    spec.ec_rmw_rules.reverse();
    spec.safe_fan_auto_rules.reverse();
    spec.forbidden_registers.reverse();
    assert_eq!(generate_validation_gen_rs(&spec), expected_rs);
    assert_eq!(generate_hardware_doc_md(&spec), expected_md);

    // BiDi / control chars in descriptions are scrubbed; `\` and `` ` `` escaped in Markdown.
    spec.ec_write_ranges[0].description = "test\u{202E}bidi\u{0007}ctrl \\|`code`".to_string();
    let rs = generate_validation_gen_rs(&spec);
    assert!(!rs.contains('\u{202E}'));
    assert!(!rs.contains('\u{0007}'));
    let md = generate_hardware_doc_md(&spec);
    assert!(!md.contains('\u{202E}'));
    assert!(md.contains("\\\\\\|\\`code\\`"));

    // Empty safe_fan_auto_rules avoids unused_variables warning on `val`.
    spec.safe_fan_auto_rules.clear();
    let rs_empty = generate_validation_gen_rs(&spec);
    assert!(rs_empty.contains("let _ = (addr, val);"));
}

#[test]
fn cli_rejects_duplicate_conflicting_and_malformed_flags() {
    let bin = env!("CARGO_BIN_EXE_ucc-spec-gen");
    // --help and -h succeed with usage output.
    for help_flag in ["--help", "-h"] {
        let out = std::process::Command::new(bin)
            .arg(help_flag)
            .output()
            .expect("spawn ucc-spec-gen --help");
        assert!(out.status.success(), "{help_flag} must exit 0");
        assert!(String::from_utf8_lossy(&out.stdout).contains("Usage: ucc-spec-gen"));
    }

    // --repo-root=<PATH> succeeds on live repo.
    let eq_arg = format!("--repo-root={}", repo_root().display());
    let out = std::process::Command::new(bin)
        .args(["--check", &eq_arg])
        .output()
        .expect("spawn ucc-spec-gen --repo-root=...");
    assert!(out.status.success(), "--repo-root=<PATH> must succeed");

    for bad_args in [
        &["--check", "--write"][..],
        &["--write", "--check"][..],
        &["--check", "--check"][..],
        &["--write", "--write"][..],
        &["--repo-root", ".", "--repo-root", "."][..],
        &["--repo-root"][..],
        &["--repo-root", ""][..],
        &["--repo-root="][..],
        &["--repo-root", "--write"][..],
        &["--unknown"][..],
    ] {
        let out = std::process::Command::new(bin)
            .args(bad_args)
            .output()
            .expect("spawn ucc-spec-gen");
        assert!(
            !out.status.success(),
            "CLI args {:?} should fail closed",
            bad_args
        );
    }
}

#[test]
fn c_uapi_header_and_shim_constants_match_rust_validation() {
    let root = repo_root();
    let uwcc_h = std::fs::read_to_string(root.join("kernel/uwcc-rs/include/uapi/uwcc.h"))
        .expect("read kernel/uwcc-rs/include/uapi/uwcc.h");
    let validation_gen_rs =
        std::fs::read_to_string(root.join("kernel/uwcc-rs/src/validation_gen.rs"))
            .expect("read kernel/uwcc-rs/src/validation_gen.rs");
    let acpi_shim_c = std::fs::read_to_string(root.join("kernel/uwcc-rs/src/acpi_shim.c"))
        .expect("read kernel/uwcc-rs/src/acpi_shim.c");

    let expected_c_macros = [
        ("UWCC_SMRW_MAX_LEN", "64U"),
        ("UWCC_SMRW_TABLE_LIMIT", "0x0100U"),
        ("UWCC_WMI_RING_CAPACITY", "64U"),
        ("UWCC_PWUP_MAX_LEVEL", "7U"),
        ("UWCC_PWBT_MAX_WATTS", "2400U"),
        ("UWCC_PWDB_MAX_WATTS", "800U"),
        ("UWCC_DEADMAN_MIN_MS", "5000U"),
        ("UWCC_DEADMAN_MAX_MS", "30000U"),
        ("UWCC_DEADMAN_DEFAULT_MS", "15000U"),
        ("UWCC_HB_CLAIM", "(1U << 0)"),
        ("UWCC_GPU_POWER_OP_BASE_TGP", "1U"),
        ("UWCC_GPU_POWER_OP_DYNAMIC_BOOST", "2U"),
        ("UWCC_MUX_MODE_IGPU_ONLY", "1U"),
        ("UWCC_MUX_MODE_DYNAMIC", "4U"),
    ];
    for (macro_name, val) in expected_c_macros {
        let found = uwcc_h.lines().any(|line| {
            let trimmed = line.trim();
            trimmed.starts_with(&format!("#define {macro_name}")) && trimmed.ends_with(val)
        });
        assert!(
            found,
            "missing or mismatched C macro `{macro_name} {val}` in kernel/uwcc-rs/include/uapi/uwcc.h"
        );
    }

    let expected_rust_consts = [
        "pub(crate) const UWCC_SMRW_MAX_LEN: u16 = 64;",
        "pub(crate) const UWCC_SMRW_TABLE_LIMIT: u16 = 0x0100;",
        "pub(crate) const UWCC_PWUP_MAX_LEVEL: u32 = 7;",
        "pub(crate) const UWCC_PWBT_MAX_WATTS: u32 = 2400;",
        "pub(crate) const UWCC_PWDB_MAX_WATTS: u32 = 800;",
        "pub(crate) const UWCC_DEADMAN_MIN_MS: u32 = 5000;",
        "pub(crate) const UWCC_DEADMAN_MAX_MS: u32 = 30000;",
        "pub(crate) const UWCC_DEADMAN_DEFAULT_MS: u32 = 15000;",
        "pub(crate) const UWCC_HB_CLAIM: u32 = 1;",
        "pub(crate) const UWCC_GPU_POWER_OP_BASE_TGP: u32 = 1;",
        "pub(crate) const UWCC_GPU_POWER_OP_DYNAMIC_BOOST: u32 = 2;",
        "pub(crate) const UWCC_FAN_DUTY_MAX_RAW: u8 = 200;",
        "pub(crate) const UWCC_MUX_MODE_MIN: u32 = 1;",
        "pub(crate) const UWCC_MUX_MODE_MAX: u32 = 4;",
    ];
    for needle in expected_rust_consts {
        assert!(
            validation_gen_rs.contains(needle),
            "missing Rust validation constant `{needle}` in kernel/uwcc-rs/src/validation_gen.rs"
        );
    }

    assert!(
        acpi_shim_c.contains("UWCC_DEADMAN_MIN_MS")
            && acpi_shim_c.contains("UWCC_DEADMAN_MAX_MS")
            && acpi_shim_c.contains("UWCC_SMRW_MAX_LEN")
            && acpi_shim_c.lines().any(|l| l.contains("#define")
                && l.contains("UWCC_EC_PWM_MAX_RAW")
                && l.contains("200U")),
        "acpi_shim.c must reference shared UAPI bounds and UWCC_EC_PWM_MAX_RAW 200U"
    );
}

#[test]
fn r7_integer_overflow_malformed_hex_cli_help_conflicts_and_write_check_e2e() {
    let base = std::fs::read_to_string(repo_root().join(DEFAULT_SPEC_REL)).expect("read live spec");

    for (needle, bad_val) in [
        ("fan_duty_max_raw = 200", "fan_duty_max_raw = 256"),
        ("ec_read_addr_min = 0x0400", "ec_read_addr_min = 0x10000"),
        (
            "pwbt_max_eighth_watts = 2400",
            "pwbt_max_eighth_watts = 0x1_0000_0000",
        ),
        (
            "deadman_max_gen_jump = 1000000",
            "deadman_max_gen_jump = 0x1_0000_0000_0000_0000",
        ),
        ("smrw_max_len = 64", "smrw_max_len = -1"),
        ("ec_read_addr_min = 0x0400", "ec_read_addr_min = 0x"),
        ("ec_read_addr_min = 0x0400", "ec_read_addr_min = 0x_1"),
        ("ec_read_addr_min = 0x0400", "ec_read_addr_min = 0xGG"),
    ] {
        let mutated = base.replacen(needle, bad_val, 1);
        assert_ne!(mutated, base, "test needle `{needle}` must match");
        assert!(
            parse_hardware_spec(&mutated).is_err(),
            "malformed/overflow value `{bad_val}` must fail closed"
        );
    }

    let bin = env!("CARGO_BIN_EXE_ucc-spec-gen");
    for bad in [
        &["--write", "--help"][..],
        &["--help", "--unknown"][..],
        &["--help", "--help"][..],
    ] {
        let out = std::process::Command::new(bin)
            .args(bad)
            .output()
            .expect("spawn ucc-spec-gen");
        assert!(!out.status.success(), "CLI args {bad:?} must fail closed");
    }

    let tmp = TempDirGuard::new("cli-write-e2e");
    let spec_dst = tmp.path().join(DEFAULT_SPEC_REL);
    std::fs::create_dir_all(spec_dst.parent().unwrap()).unwrap();
    std::fs::write(&spec_dst, &base).unwrap();
    let out_w = std::process::Command::new(bin)
        .args(["--write", "--repo-root", tmp.path().to_str().unwrap()])
        .output()
        .expect("spawn --write");
    assert!(out_w.status.success(), "CLI --write failed: {:?}", out_w);
    let out_c = std::process::Command::new(bin)
        .args(["--check", "--repo-root", tmp.path().to_str().unwrap()])
        .output()
        .expect("spawn --check");
    assert!(out_c.status.success(), "CLI --check failed: {:?}", out_c);
}

#[test]
fn polish_validation_negative_cases_and_symlink_rejection() {
    let base = std::fs::read_to_string(repo_root().join(DEFAULT_SPEC_REL)).expect("read live spec");

    // 1. Mismatched schema_version
    let bad_schema = base.replacen(
        "schema_version = \"1.0.0\"",
        "schema_version = \"9.9.9\"",
        1,
    );
    assert!(parse_hardware_spec(&bad_schema).is_err());

    // 2. Inverted ec_write_range (start > end)
    let mut inverted_write = base.clone();
    inverted_write.push_str(
        "\n[[ec_write_range]]\nstart = 0x0760\nend = 0x075F\nmanual_fan = false\nevidence = \"E2\"\ndescription = \"inverted\"\n",
    );
    assert!(parse_hardware_spec(&inverted_write).is_err());

    // 3. ec_write_range outside readable bounds
    let mut oob_write = base.clone();
    oob_write.push_str(
        "\n[[ec_write_range]]\nstart = 0x0200\nend = 0x0200\nmanual_fan = false\nevidence = \"E2\"\ndescription = \"oob\"\n",
    );
    assert!(parse_hardware_spec(&oob_write).is_err());

    // 4. Duplicate ec_rmw_rule and non-allowlisted ec_rmw_rule
    let mut dup_rmw = base.clone();
    dup_rmw.push_str(
        "\n[[ec_rmw_rule]]\naddr = 0x0751\nwrite_mask = 0x40\nforce_clear_mask = 0x00\nforbidden_bits = 0x00\nevidence = \"E2\"\nnotes = \"dup\"\n",
    );
    assert!(parse_hardware_spec(&dup_rmw).is_err());

    let mut unallowlisted_rmw = base.clone();
    unallowlisted_rmw.push_str(
        "\n[[ec_rmw_rule]]\naddr = 0x0760\nwrite_mask = 0x01\nforce_clear_mask = 0x00\nforbidden_bits = 0x00\nevidence = \"E2\"\nnotes = \"not writable\"\n",
    );
    assert!(parse_hardware_spec(&unallowlisted_rmw).is_err());

    // 5. safe_fan_auto_rule targeting non-writable addr and violating rmw write_mask
    let mut bad_safe_addr = base.clone();
    bad_safe_addr.push_str(
        "\n[[safe_fan_auto_rule]]\naddr = 0x0760\nclear_mask = 0x01\nevidence = \"E2\"\nnotes = \"not writable\"\n",
    );
    assert!(parse_hardware_spec(&bad_safe_addr).is_err());

    let mut bad_safe_mask = base.clone();
    bad_safe_mask.push_str(
        "\n[[safe_fan_auto_rule]]\naddr = 0x0727\nclear_mask = 0x80\nevidence = \"E2\"\nnotes = \"outside rmw write_mask\"\n",
    );
    assert!(parse_hardware_spec(&bad_safe_mask).is_err());

    // 6. Symlink rejection in load_hardware_spec (Unix)
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let tmp = TempDirGuard::new("ucc_spec_gen_symlink_test");
        let real_spec = tmp.path().join("real.toml");
        std::fs::write(&real_spec, &base).expect("write real spec");
        let link_spec = tmp.path().join("link.toml");
        symlink(&real_spec, &link_spec).expect("create symlink");
        assert!(
            ucc_spec_gen::spec::load_hardware_spec(&link_spec).is_err(),
            "load_hardware_spec must reject symlinked TOML spec"
        );
    }
}
