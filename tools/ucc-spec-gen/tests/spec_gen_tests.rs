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
#[allow(dead_code)]
mod kernel_validation;

#[path = "../../../kernel/uwcc-rs/src/validation_gen.rs"]
mod kernel_validation_gen;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("repo root")
        .to_path_buf()
}

#[test]
fn round_trip_canonical_toml_is_lossless_and_deterministic() {
    let raw = std::fs::read_to_string(repo_root().join(DEFAULT_SPEC_REL))
        .expect("read n133mro62.toml");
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
    let raw = std::fs::read_to_string(repo_root().join(DEFAULT_SPEC_REL))
        .expect("read n133mro62.toml");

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
    let raw = std::fs::read_to_string(repo_root().join(DEFAULT_SPEC_REL))
        .expect("read n133mro62.toml");

    // 1. Overlap with forbidden register 0x0753 (VRM limit)
    let bad_overlap = format!(
        "{raw}\n[[ec_write_range]]\nstart = 0x0753\nend = 0x0753\nmanual_fan = false\nevidence = \"E5\"\ndescription = \"illegal\"\n"
    );
    assert!(matches!(
        parse_hardware_spec(&bad_overlap),
        Err(SpecError::Validation(msg)) if msg.contains("0x0753")
    ));

    // 2. Setting forbidden BIT(4) in 0x07C5 write_mask
    let bad_mask = raw.replace(
        "addr = 0x07C5\nwrite_mask = 0xE0",
        "addr = 0x07C5\nwrite_mask = 0xF0",
    );
    assert!(matches!(
        parse_hardware_spec(&bad_mask),
        Err(SpecError::Validation(msg)) if msg.contains("0x07C5")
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
    check_zero_diff(&repo_root()).expect("generated files must match SSOT HardwareSpec with 0 diff");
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

    // 2. Exhaustive 65,536-address equivalence across every EC validation predicate.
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
    }

    // 3. Exhaustive safe_fan_auto_write check across all key fan registers and all 256 byte values.
    for addr in [0x0751u16, 0x07C6, 0x0786, 0x0787, 0x1804, 0x1809, 0x07A6] {
        for val in 0u8..=u8::MAX {
            assert_eq!(
                kernel_validation_gen::is_safe_fan_auto_write_gen(addr, val),
                kernel_validation::is_safe_fan_auto_write(addr, val),
                "safe_fan_auto_write mismatch at addr=0x{addr:04X}, val=0x{val:02X}"
            );
        }
    }
}

#[test]
fn zero_diff_check_fails_closed_on_drift_missing_and_corrupt_spec() {
    use ucc_spec_gen::{
        write_generated_files, DEFAULT_DOC_OUT_REL, DEFAULT_VALIDATION_GEN_REL,
    };

    let tmp_root = std::env::temp_dir().join(format!(
        "ucc_spec_gen_test_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_root);
    let spec_dst = tmp_root.join(DEFAULT_SPEC_REL);
    std::fs::create_dir_all(spec_dst.parent().expect("parent")).expect("create spec dir");
    let live_spec = std::fs::read_to_string(repo_root().join(DEFAULT_SPEC_REL)).expect("read live spec");
    std::fs::write(&spec_dst, &live_spec).expect("write temp spec");

    // 1. Fresh temp repo root succeeds (verifies val_path parent creation + zero-diff OK).
    write_generated_files(&tmp_root).expect("write_generated_files into fresh temp root");
    check_zero_diff(&tmp_root).expect("freshly generated files must pass zero-diff");

    // 2. 1-byte drift in validation_gen.rs is caught.
    let val_path = tmp_root.join(DEFAULT_VALIDATION_GEN_REL);
    let orig_val = std::fs::read_to_string(&val_path).expect("read val_gen");
    std::fs::write(&val_path, format!("{orig_val} ")).expect("drift val_gen");
    let diffs = check_zero_diff(&tmp_root).expect_err("drift in validation_gen.rs must fail");
    assert!(diffs.iter().any(|d| d.path == DEFAULT_VALIDATION_GEN_REL));
    std::fs::write(&val_path, &orig_val).expect("restore val_gen");

    // 3. Missing doc file is caught.
    let doc_path = tmp_root.join(DEFAULT_DOC_OUT_REL);
    std::fs::remove_file(&doc_path).expect("remove doc");
    let diffs = check_zero_diff(&tmp_root).expect_err("missing doc must fail");
    assert!(diffs.iter().any(|d| d.path == DEFAULT_DOC_OUT_REL));

    // 4. Malformed integer literals fail closed.
    for bad_int in ["0x+10", "0_x_10", "_100_", "1__0", "+200"] {
        let corrupted = live_spec.replace("fan_duty_max_raw = 200", &format!("fan_duty_max_raw = {bad_int}"));
        assert!(
            parse_hardware_spec(&corrupted).is_err(),
            "malformed integer `{bad_int}` must be rejected"
        );
    }

    let _ = std::fs::remove_dir_all(&tmp_root);
}
