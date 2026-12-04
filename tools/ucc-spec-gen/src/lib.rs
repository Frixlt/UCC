// SPDX-License-Identifier: GPL-3.0-or-later
//! SSOT `HardwareSpec` v1 parser, fail-closed validator, and deterministic
//! code generator for `kernel/uwcc-rs/src/validation_gen.rs` and
//! `docs/hardware/N133MRO62_GEN.md`.

#![forbid(unsafe_code)]

pub mod codegen;
pub mod spec;

pub use codegen::{
    check_zero_diff, generate_hardware_doc_md, generate_validation_gen_rs, write_generated_files,
    SpecDiff, DEFAULT_DOC_OUT_REL, DEFAULT_SPEC_REL, DEFAULT_VALIDATION_GEN_REL,
};
pub use spec::{
    parse_hardware_spec, EcRmwRule, EcWriteRange, EvidenceLevel, ForbiddenRegisterRange,
    HardwareLimits, HardwareMeta, HardwareSpec, SafeFanAutoRule, SpecError,
    SUPPORTED_SCHEMA_VERSION,
};
