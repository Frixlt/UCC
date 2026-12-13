// SPDX-License-Identifier: GPL-3.0-or-later

//! `syn`-based Phase 2 kernel validation gates (`VALIDATION_GEN_ZERO_DIFF` and
//! `KERNEL_VALIDATION_SAFETY_BOUNDS`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use syn::visit::{self, Visit};
use syn::{
    Attribute, Expr, ExprStruct, FnArg, Item, ItemConst, ItemFn, ItemMod, Lit, Pat, Stmt, UseTree,
};

use super::rust_ast::{
    attr_has_path_override, collect_cfg_test_only_files, expr_is_cfg_test, has_cfg_test_attr,
    impl_item_attrs, item_attrs, normalize_lexical_path, path_is_unraw_ident, stmt_is_cfg_test,
    trait_item_attrs, unraw_ident,
};
use super::{
    check_existing_ancestors_no_symlinks, check_path_no_symlinks, Phase2GateReport,
    KERNEL_VALIDATION_REL_PATH, SAFETY_CONTRACT_SRC_REL_PATH, SPEC_GEN_MANIFEST_REL_PATH,
    VALIDATION_GEN_REL_PATH,
};

/// Upper/lower safety bounds verified against `kernel/uwcc-rs/src/validation.rs`
/// and `validation_gen.rs` (Contract C13).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KernelSafetyBounds {
    pub max_smrw_len: u64,
    pub max_smrw_table_limit: u64,
    pub max_pwup_level: u64,
    pub max_pwbt_eighth_watts: u64,
    pub max_pwdb_eighth_watts: u64,
    pub max_fan_duty_raw: u64,
    pub min_deadman_ms: u64,
    pub max_deadman_ms: u64,
    pub max_deadman_gen_jump: u64,
    pub min_ec_read_addr: u64,
    pub max_ec_read_addr: u64,
}

impl Default for KernelSafetyBounds {
    fn default() -> Self {
        Self {
            max_smrw_len: 64,
            max_smrw_table_limit: 0x0100,
            max_pwup_level: 7,
            max_pwbt_eighth_watts: 2400, // 300 W * 8
            max_pwdb_eighth_watts: 800,  // 100 W * 8
            max_fan_duty_raw: 200,       // IT5571 CTR = 200
            min_deadman_ms: 5_000,
            max_deadman_ms: 30_000,
            max_deadman_gen_jump: 1_000_000,
            min_ec_read_addr: 0x0400,
            max_ec_read_addr: 0x18FF,
        }
    }
}

/// Gate 3: Runs `ucc-spec-gen --check` to verify `validation_gen.rs` has zero drift.
pub fn check_validation_gen_zero_diff(repo_root: &Path) -> Phase2GateReport {
    const RULE: &str = "VALIDATION_GEN_ZERO_DIFF";
    let cargo = std::env::var_os("CARGO")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "cargo".into());
    let root = fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());

    let mut missing = Vec::new();
    for rel in [
        SPEC_GEN_MANIFEST_REL_PATH,
        VALIDATION_GEN_REL_PATH,
        "tools/Cargo.toml",
        "tools/Cargo.lock",
    ] {
        match check_path_no_symlinks(&root, rel) {
            Ok(Some(m)) if m.is_file() => {}
            Ok(_) => missing.push(format!("Missing {rel}")),
            Err(e) => missing.push(format!("{rel}: {e}")),
        }
    }
    if !missing.is_empty() {
        return Phase2GateReport::err(RULE, missing.join("; "));
    }

    let target_dir = match crate::resolve_cargo_target_dir(&root) {
        Ok(dir) => dir,
        Err(e) => return Phase2GateReport::err(RULE, e),
    };
    if let Err(e) = check_existing_ancestors_no_symlinks(&target_dir, "target_dir") {
        return Phase2GateReport::err(RULE, e);
    }

    let out = std::process::Command::new(&cargo)
        .args(["run", "--quiet", "--locked", "--offline", "--target-dir"])
        .arg(&target_dir)
        .arg("--manifest-path")
        .arg(root.join("tools/Cargo.toml"))
        .args(["-p", "ucc-spec-gen", "--", "--check", "--repo-root"])
        .arg(&root)
        .current_dir(&root)
        .output();

    match out {
        Ok(o) if o.status.success() => Phase2GateReport::from_violations(RULE, Vec::new()),
        Ok(o) => {
            let stderr = String::from_utf8_lossy(&o.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&o.stdout).trim().to_string();
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            Phase2GateReport::from_violations(
                RULE,
                vec![format!(
                    "ucc-spec-gen --check failed (exit {:?}): {detail}",
                    o.status.code()
                )],
            )
        }
        Err(e) => Phase2GateReport::err(
            RULE,
            format!("Failed spawning cargo run -p ucc-spec-gen: {e}"),
        ),
    }
}

/// Gate 4: Cross-checks `validation.rs` and `validation_gen.rs` against `KernelSafetyBounds`
/// tightened by `tools/ucc-safety-contract`.
pub fn check_kernel_validation_bounds(repo_root: &Path) -> Phase2GateReport {
    const RULE: &str = "KERNEL_VALIDATION_SAFETY_BOUNDS";
    let read_checked = |rel: &str| -> Result<String, String> {
        match check_path_no_symlinks(repo_root, rel)? {
            Some(m) if m.is_file() => {}
            _ => return Err(format!("Failed reading {rel}: file missing")),
        }
        crate::read_regular_to_string_nofollow(&repo_root.join(rel))
            .map_err(|e| format!("Failed reading {rel}: {e}"))
    };
    let content = match read_checked(KERNEL_VALIDATION_REL_PATH) {
        Ok(c) => c,
        Err(e) => return Phase2GateReport::err(RULE, e),
    };
    let gen_content = match read_checked(VALIDATION_GEN_REL_PATH) {
        Ok(c) => c,
        Err(e) => return Phase2GateReport::err(RULE, e),
    };

    let rs_files = match super::safety_contract::collect_contract_rs_files(repo_root) {
        Ok(f) => f,
        Err(e) => return Phase2GateReport::err(RULE, e),
    };
    let cfg_test_only = match collect_cfg_test_only_files(&rs_files) {
        Ok(set) => set,
        Err(e) => return Phase2GateReport::err(RULE, e),
    };

    let mut bounds = KernelSafetyBounds::default();
    let (mut saw_min, mut saw_max) = (false, false);
    let mut violations = Vec::new();
    for path in &rs_files {
        if cfg_test_only.contains(&normalize_lexical_path(path)) {
            continue;
        }
        let rel = path
            .strip_prefix(repo_root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let csrc = match crate::read_regular_to_string_nofollow(path) {
            Ok(s) => s,
            Err(e) => {
                return Phase2GateReport::err(
                    RULE,
                    format!("Failed reading {}: {e}", path.display()),
                )
            }
        };
        let Ok(file) = syn::parse_file(&csrc) else {
            return Phase2GateReport::err(
                RULE,
                format!("Failed parsing safety-contract AST: {}", path.display()),
            );
        };
        {
            let mut v = ContractBoundsVisitor::new(&rel);
            v.visit_file(&file);
            violations.extend(v.unresolved);
            for (name, val) in v.consts {
                match name.as_str() {
                    "MAX_PWUP_LEVEL" => bounds.max_pwup_level = bounds.max_pwup_level.min(val),
                    "MAX_PWBT_EIGHTH_WATTS" => {
                        bounds.max_pwbt_eighth_watts = bounds.max_pwbt_eighth_watts.min(val)
                    }
                    "MAX_PWDB_EIGHTH_WATTS" => {
                        bounds.max_pwdb_eighth_watts = bounds.max_pwdb_eighth_watts.min(val)
                    }
                    "MAX_FAN_DUTY_RAW" => {
                        bounds.max_fan_duty_raw = bounds.max_fan_duty_raw.min(val)
                    }
                    "MAX_DEADMAN_MS" => {
                        bounds.max_deadman_ms = bounds.max_deadman_ms.min(val);
                        saw_max = true;
                    }
                    "MIN_DEADMAN_MS" => {
                        bounds.min_deadman_ms = bounds.min_deadman_ms.max(val);
                        saw_min = true;
                    }
                    _ => {}
                }
            }
            for val in v.deadman_max_fields {
                bounds.max_deadman_ms = bounds.max_deadman_ms.min(val);
                saw_max = true;
            }
            for val in v.deadman_min_fields {
                bounds.min_deadman_ms = bounds.min_deadman_ms.max(val);
                saw_min = true;
            }
        }
    }
    if !saw_min {
        violations.push(format!(
            "{SAFETY_CONTRACT_SRC_REL_PATH}: missing `deadman_min_ms`/`MIN_DEADMAN_MS`"
        ));
    }
    if !saw_max {
        violations.push(format!(
            "{SAFETY_CONTRACT_SRC_REL_PATH}: missing `deadman_max_ms`/`MAX_DEADMAN_MS`"
        ));
    }
    let (gen_v, gen_vals) = validate_kernel_validation_source(
        VALIDATION_GEN_REL_PATH,
        "ec_write_clear_mask_gen",
        &gen_content,
        bounds,
        None,
    );
    violations.extend(gen_v);
    let (val_v, _) = validate_kernel_validation_source(
        KERNEL_VALIDATION_REL_PATH,
        "ec_write_clear_mask",
        &content,
        bounds,
        Some(&gen_vals),
    );
    violations.extend(val_v);
    Phase2GateReport::from_violations(RULE, violations)
}

/// Validates `kernel/uwcc-rs/src/validation.rs` source against `bounds`.
pub fn validate_kernel_validation_content(
    content: &str,
    bounds: KernelSafetyBounds,
) -> Vec<String> {
    validate_kernel_validation_source(
        KERNEL_VALIDATION_REL_PATH,
        "ec_write_clear_mask",
        content,
        bounds,
        None,
    )
    .0
}

fn eval_u64_lit(expr: &Expr) -> Option<u64> {
    match expr {
        Expr::Lit(el) => match &el.lit {
            Lit::Int(li) => li.base10_parse::<u64>().ok(),
            _ => None,
        },
        Expr::Paren(p) => eval_u64_lit(&p.expr),
        Expr::Group(g) => eval_u64_lit(&g.expr),
        Expr::Cast(_) => None,
        Expr::Binary(b) => {
            let l = eval_u64_lit(&b.left)?;
            let r = eval_u64_lit(&b.right)?;
            match b.op {
                syn::BinOp::Add(_) => l.checked_add(r),
                syn::BinOp::Sub(_) => l.checked_sub(r),
                syn::BinOp::Mul(_) => l.checked_mul(r),
                syn::BinOp::Div(_) => l.checked_div(r),
                syn::BinOp::BitOr(_) => Some(l | r),
                syn::BinOp::BitAnd(_) => Some(l & r),
                _ => None,
            }
        }
        _ => None,
    }
}

fn is_contract_bound_const(name: &str) -> bool {
    matches!(
        name,
        "MAX_PWUP_LEVEL"
            | "MAX_PWBT_EIGHTH_WATTS"
            | "MAX_PWDB_EIGHTH_WATTS"
            | "MAX_FAN_DUTY_RAW"
            | "MAX_DEADMAN_MS"
            | "MIN_DEADMAN_MS"
    )
}

struct ContractBoundsVisitor<'a> {
    rel: &'a str,
    consts: Vec<(String, u64)>,
    deadman_min_fields: Vec<u64>,
    deadman_max_fields: Vec<u64>,
    unresolved: Vec<String>,
}

impl<'a> ContractBoundsVisitor<'a> {
    fn new(rel: &'a str) -> Self {
        Self {
            rel,
            consts: Vec::new(),
            deadman_min_fields: Vec::new(),
            deadman_max_fields: Vec::new(),
            unresolved: Vec::new(),
        }
    }

    fn record_bound_const(&mut self, name: String, expr: &Expr) {
        if !is_contract_bound_const(&name) {
            return;
        }
        match eval_u64_lit(expr) {
            Some(v) => self.consts.push((name, v)),
            None => self.unresolved.push(format!(
                "{}: non-literal or unresolvable safety-contract bound constant `{name}`",
                self.rel
            )),
        }
    }
}

impl<'ast> Visit<'ast> for ContractBoundsVisitor<'_> {
    fn visit_file(&mut self, file: &'ast syn::File) {
        if !has_cfg_test_attr(&file.attrs) {
            visit::visit_file(self, file);
        }
    }
    fn visit_item(&mut self, item: &'ast Item) {
        if !has_cfg_test_attr(item_attrs(item)) {
            visit::visit_item(self, item);
        }
    }
    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        if !has_cfg_test_attr(impl_item_attrs(item)) {
            visit::visit_impl_item(self, item);
        }
    }
    fn visit_trait_item(&mut self, item: &'ast syn::TraitItem) {
        if !has_cfg_test_attr(trait_item_attrs(item)) {
            visit::visit_trait_item(self, item);
        }
    }
    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        if !stmt_is_cfg_test(stmt) {
            visit::visit_stmt(self, stmt);
        }
    }
    fn visit_arm(&mut self, arm: &'ast syn::Arm) {
        if !has_cfg_test_attr(&arm.attrs) {
            visit::visit_arm(self, arm);
        }
    }
    fn visit_expr(&mut self, expr: &'ast Expr) {
        if !expr_is_cfg_test(expr) {
            visit::visit_expr(self, expr);
        }
    }
    fn visit_field(&mut self, field: &'ast syn::Field) {
        if !has_cfg_test_attr(&field.attrs) {
            visit::visit_field(self, field);
        }
    }
    fn visit_variant(&mut self, variant: &'ast syn::Variant) {
        if !has_cfg_test_attr(&variant.attrs) {
            visit::visit_variant(self, variant);
        }
    }
    fn visit_field_value(&mut self, fv: &'ast syn::FieldValue) {
        if !has_cfg_test_attr(&fv.attrs) {
            visit::visit_field_value(self, fv);
        }
    }
    fn visit_item_const(&mut self, item: &'ast ItemConst) {
        if !has_cfg_test_attr(&item.attrs) {
            self.record_bound_const(unraw_ident(&item.ident), &item.expr);
            visit::visit_item_const(self, item);
        }
    }
    fn visit_impl_item_const(&mut self, item: &'ast syn::ImplItemConst) {
        if !has_cfg_test_attr(&item.attrs) {
            self.record_bound_const(unraw_ident(&item.ident), &item.expr);
            visit::visit_impl_item_const(self, item);
        }
    }
    fn visit_trait_item_const(&mut self, item: &'ast syn::TraitItemConst) {
        if !has_cfg_test_attr(&item.attrs) {
            if let Some((_, expr)) = &item.default {
                self.record_bound_const(unraw_ident(&item.ident), expr);
            }
            visit::visit_trait_item_const(self, item);
        }
    }
    fn visit_expr_struct(&mut self, es: &'ast ExprStruct) {
        for f in &es.fields {
            if has_cfg_test_attr(&f.attrs) {
                continue;
            }
            if let syn::Member::Named(id) = &f.member {
                match unraw_ident(id).as_str() {
                    "deadman_min_ms" => match eval_u64_lit(&f.expr) {
                        Some(v) => self.deadman_min_fields.push(v),
                        None => self.unresolved.push(format!(
                            "{}: non-literal or unresolvable safety-contract field `deadman_min_ms`",
                            self.rel
                        )),
                    },
                    "deadman_max_ms" => match eval_u64_lit(&f.expr) {
                        Some(v) => self.deadman_max_fields.push(v),
                        None => self.unresolved.push(format!(
                            "{}: non-literal or unresolvable safety-contract field `deadman_max_ms`",
                            self.rel
                        )),
                    },
                    _ => {}
                }
            }
        }
        visit::visit_expr_struct(self, es);
    }
}

struct ValidationHygieneVisitor<'a> {
    rel: &'a str,
    violations: &'a mut Vec<String>,
}

impl<'ast> Visit<'ast> for ValidationHygieneVisitor<'_> {
    fn visit_file(&mut self, file: &'ast syn::File) {
        if !has_cfg_test_attr(&file.attrs) {
            visit::visit_file(self, file);
        }
    }
    fn visit_item(&mut self, item: &'ast Item) {
        if !has_cfg_test_attr(item_attrs(item)) {
            visit::visit_item(self, item);
        }
    }
    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        if !has_cfg_test_attr(impl_item_attrs(item)) {
            visit::visit_impl_item(self, item);
        }
    }
    fn visit_trait_item(&mut self, item: &'ast syn::TraitItem) {
        if !has_cfg_test_attr(trait_item_attrs(item)) {
            visit::visit_trait_item(self, item);
        }
    }
    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        if !stmt_is_cfg_test(stmt) {
            visit::visit_stmt(self, stmt);
        }
    }
    fn visit_arm(&mut self, arm: &'ast syn::Arm) {
        if !has_cfg_test_attr(&arm.attrs) {
            visit::visit_arm(self, arm);
        }
    }
    fn visit_expr(&mut self, expr: &'ast Expr) {
        if !expr_is_cfg_test(expr) {
            visit::visit_expr(self, expr);
        }
    }
    fn visit_field(&mut self, field: &'ast syn::Field) {
        if !has_cfg_test_attr(&field.attrs) {
            visit::visit_field(self, field);
        }
    }
    fn visit_variant(&mut self, variant: &'ast syn::Variant) {
        if !has_cfg_test_attr(&variant.attrs) {
            visit::visit_variant(self, variant);
        }
    }
    fn visit_field_value(&mut self, fv: &'ast syn::FieldValue) {
        if !has_cfg_test_attr(&fv.attrs) {
            visit::visit_field_value(self, fv);
        }
    }
    fn visit_item_mod(&mut self, item: &'ast ItemMod) {
        if !has_cfg_test_attr(&item.attrs) {
            visit::visit_item_mod(self, item);
        }
    }
    fn visit_attribute(&mut self, attr: &'ast Attribute) {
        if attr_has_path_override(attr) {
            self.violations
                .push(format!("{}: forbidden `#[path]` attribute", self.rel));
        }
        visit::visit_attribute(self, attr);
    }
    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if mac
            .path
            .segments
            .last()
            .is_some_and(|s| unraw_ident(&s.ident) == "include")
        {
            self.violations
                .push(format!("{}: forbidden `include!` macro", self.rel));
        }
        visit::visit_macro(self, mac);
    }
}

fn validate_kernel_validation_source(
    rel_path: &str,
    clear_mask_fn: &str,
    content: &str,
    bounds: KernelSafetyBounds,
    gen_vals: Option<&BTreeMap<String, u64>>,
) -> (Vec<String>, BTreeMap<String, u64>) {
    let mut violations = Vec::new();
    let mut extracted = BTreeMap::new();
    let Ok(file) = syn::parse_file(content) else {
        violations.push(format!("{rel_path}: failed parsing Rust AST with syn"));
        return (violations, extracted);
    };

    if file.attrs.iter().any(attr_is_cfg_or_cfg_attr) {
        violations.push(format!(
            "{rel_path}: file-level `#![cfg]` or `#![cfg_attr]` attributes are forbidden"
        ));
    }

    let allow_ssot = rel_path == KERNEL_VALIDATION_REL_PATH;
    let mut gen_reexports = BTreeSet::new();
    let mut top_consts: BTreeMap<String, Result<u64, String>> = BTreeMap::new();
    let mut clear_mask_fns: Vec<&ItemFn> = Vec::new();

    ValidationHygieneVisitor {
        rel: rel_path,
        violations: &mut violations,
    }
    .visit_file(&file);

    for item in &file.items {
        if has_cfg_test_attr(item_attrs(item)) {
            continue;
        }
        match item {
            Item::Mod(m) => {
                let kind = if m.content.is_none() {
                    "external"
                } else {
                    "inline"
                };
                violations.push(format!("{rel_path}: {kind} `mod {}` is forbidden", m.ident));
            }
            Item::Macro(m) => {
                let name = m
                    .mac
                    .path
                    .segments
                    .last()
                    .map(|s| unraw_ident(&s.ident))
                    .unwrap_or_default();
                if name == "macro_rules" {
                    violations.push(format!("{rel_path}: `macro_rules!` is forbidden"));
                } else {
                    violations.push(format!(
                        "{rel_path}: top-level macro invocation `{name}!` is forbidden"
                    ));
                }
            }
            Item::Use(u) => {
                if u.attrs.iter().any(attr_is_cfg_or_cfg_attr) {
                    violations.push(format!(
                        "{rel_path}: top-level `use` must not use `#[cfg]` or `#[cfg_attr]` attributes"
                    ));
                    continue;
                }
                if allow_ssot {
                    collect_validation_gen_reexports(
                        rel_path,
                        u.leading_colon.is_some(),
                        &u.tree,
                        &mut Vec::new(),
                        &mut gen_reexports,
                        &mut violations,
                    );
                } else {
                    violations.push(format!(
                        "{rel_path}: unexpected top-level `use` item is forbidden"
                    ));
                }
            }
            Item::Const(c) => {
                let name = unraw_ident(&c.ident);
                if c.attrs.iter().any(attr_is_cfg_or_cfg_attr) {
                    violations.push(format!(
                        "{rel_path}: top-level `const {name}` must not use `#[cfg]` or `#[cfg_attr]` attributes"
                    ));
                    continue;
                }
                let entry = eval_u64_lit(&c.expr)
                    .ok_or_else(|| format!("non-literal safety constant `{name}`"));
                if top_consts.contains_key(&name) {
                    top_consts.insert(
                        name.clone(),
                        Err(format!("duplicate safety constant `{name}`")),
                    );
                } else {
                    top_consts.insert(name, entry);
                }
            }
            Item::Fn(f) => {
                let fn_name = unraw_ident(&f.sig.ident);
                if f.attrs.iter().any(attr_is_cfg_or_cfg_attr) {
                    violations.push(format!(
                        "{rel_path}: top-level `fn {fn_name}` must not use `#[cfg]` or `#[cfg_attr]` attributes"
                    ));
                    continue;
                }
                if fn_name == clear_mask_fn {
                    clear_mask_fns.push(f);
                }
            }
            _ => {}
        }
    }

    let bound_checks = [
        ("UWCC_SMRW_MAX_LEN", None, Some(bounds.max_smrw_len)),
        (
            "UWCC_SMRW_TABLE_LIMIT",
            None,
            Some(bounds.max_smrw_table_limit),
        ),
        ("UWCC_PWUP_MAX_LEVEL", None, Some(bounds.max_pwup_level)),
        (
            "UWCC_PWBT_MAX_WATTS",
            None,
            Some(bounds.max_pwbt_eighth_watts),
        ),
        (
            "UWCC_PWDB_MAX_WATTS",
            None,
            Some(bounds.max_pwdb_eighth_watts),
        ),
        ("UWCC_FAN_DUTY_MAX_RAW", None, Some(bounds.max_fan_duty_raw)),
        ("UWCC_DEADMAN_MIN_MS", Some(bounds.min_deadman_ms), None),
        ("UWCC_DEADMAN_MAX_MS", None, Some(bounds.max_deadman_ms)),
        (
            "UWCC_DEADMAN_MAX_GEN_JUMP",
            Some(1),
            Some(bounds.max_deadman_gen_jump),
        ),
        ("EC_READ_ADDR_MIN", Some(bounds.min_ec_read_addr), None),
        ("EC_READ_ADDR_MAX", None, Some(bounds.max_ec_read_addr)),
        ("UWCC_MUX_MODE_MIN", Some(1), None),
        ("UWCC_MUX_MODE_MAX", None, Some(4)),
    ];
    for (name, min_allowed, max_allowed) in bound_checks {
        match top_consts.get(name) {
            Some(Ok(actual)) => {
                let actual = *actual;
                extracted.insert(name.to_string(), actual);
                if allow_ssot && gen_reexports.contains(name) {
                    violations.push(format!("{rel_path}: duplicate safety constant `{name}`"));
                }
                if let Some(&gen_val) = gen_vals.and_then(|v| v.get(name)) {
                    if actual != gen_val {
                        violations.push(format!(
                            "{rel_path}: local safety constant `{name}` ({actual}) diverges from `{VALIDATION_GEN_REL_PATH}` ({gen_val})"
                        ));
                    }
                }
                if let Some(min_v) = min_allowed {
                    if actual < min_v {
                        violations.push(format!(
                            "{rel_path}: `{name}` relaxed to {actual} (min {min_v})"
                        ));
                    }
                }
                if let Some(max_v) = max_allowed {
                    if actual > max_v {
                        violations.push(format!(
                            "{rel_path}: `{name}` relaxed to {actual} (max {max_v})"
                        ));
                    }
                }
            }
            Some(Err(e)) => violations.push(format!("{rel_path}: {e}")),
            None if !(allow_ssot && gen_reexports.contains(name)) => {
                violations.push(format!(
                    "{rel_path}: missing required safety constant `{name}`"
                ));
            }
            None => {}
        }
    }

    let eff = |ex: &BTreeMap<String, u64>, n: &str, fb: u64| {
        ex.get(n).copied().or_else(|| {
            (allow_ssot && gen_reexports.contains(n))
                .then(|| gen_vals.and_then(|v| v.get(n).copied()).unwrap_or(fb))
        })
    };
    let mut eff_default = None;
    match top_consts.get("UWCC_DEADMAN_DEFAULT_MS") {
        Some(Ok(d)) => {
            if allow_ssot && gen_reexports.contains("UWCC_DEADMAN_DEFAULT_MS") {
                violations.push(format!(
                    "{rel_path}: duplicate `UWCC_DEADMAN_DEFAULT_MS` (re-exported and locally defined)"
                ));
            }
            if let Some(&gen_val) = gen_vals.and_then(|v| v.get("UWCC_DEADMAN_DEFAULT_MS")) {
                if *d != gen_val {
                    violations.push(format!(
                        "{rel_path}: local safety constant `UWCC_DEADMAN_DEFAULT_MS` ({d}) diverges from `{VALIDATION_GEN_REL_PATH}` ({gen_val})"
                    ));
                }
            }
            extracted.insert("UWCC_DEADMAN_DEFAULT_MS".to_string(), *d);
            eff_default = Some(*d);
        }
        Some(Err(e)) => violations.push(format!("{rel_path}: {e}")),
        None if allow_ssot && gen_reexports.contains("UWCC_DEADMAN_DEFAULT_MS") => {
            eff_default = gen_vals.and_then(|v| v.get("UWCC_DEADMAN_DEFAULT_MS").copied());
        }
        None => violations.push(format!(
            "{rel_path}: missing required safety constant `UWCC_DEADMAN_DEFAULT_MS`"
        )),
    }
    for (min_k, max_k, fb_lo, fb_hi) in [
        (
            "UWCC_DEADMAN_MIN_MS",
            "UWCC_DEADMAN_MAX_MS",
            bounds.min_deadman_ms,
            bounds.max_deadman_ms,
        ),
        (
            "EC_READ_ADDR_MIN",
            "EC_READ_ADDR_MAX",
            bounds.min_ec_read_addr,
            bounds.max_ec_read_addr,
        ),
        ("UWCC_MUX_MODE_MIN", "UWCC_MUX_MODE_MAX", 1, 4),
    ] {
        if let (Some(lo), Some(hi)) = (eff(&extracted, min_k, fb_lo), eff(&extracted, max_k, fb_hi))
        {
            if lo > hi {
                violations.push(format!(
                    "{rel_path}: inverted safety range `{min_k}` ({lo}) > `{max_k}` ({hi})"
                ));
            }
        }
    }
    if let (Some(d), Some(lo), Some(hi)) = (
        eff_default,
        eff(&extracted, "UWCC_DEADMAN_MIN_MS", bounds.min_deadman_ms),
        eff(&extracted, "UWCC_DEADMAN_MAX_MS", bounds.max_deadman_ms),
    ) {
        if d < lo || d > hi {
            violations.push(format!(
                "{rel_path}: `UWCC_DEADMAN_DEFAULT_MS` ({d}) outside [{lo}..={hi}]"
            ));
        }
    }

    match clear_mask_fns.len() {
        0 => violations.push(format!(
            "{rel_path}: missing required `{clear_mask_fn}` function"
        )),
        1 => validate_ec_write_clear_mask_fn(
            rel_path,
            clear_mask_fn,
            clear_mask_fns[0],
            allow_ssot,
            &mut violations,
        ),
        _ => violations.push(format!(
            "{rel_path}: duplicate `{clear_mask_fn}` definitions"
        )),
    }
    (violations, extracted)
}

fn is_ssot_validation_gen_prefix(leading_colon: bool, segs: &[String]) -> bool {
    !leading_colon && (segs == ["super", "validation_gen"] || segs == ["crate", "validation_gen"])
}

fn collect_validation_gen_reexports(
    rel_path: &str,
    leading_colon: bool,
    tree: &UseTree,
    prefix: &mut Vec<String>,
    out: &mut BTreeSet<String>,
    violations: &mut Vec<String>,
) {
    match tree {
        UseTree::Path(p) => {
            prefix.push(unraw_ident(&p.ident));
            collect_validation_gen_reexports(
                rel_path,
                leading_colon,
                &p.tree,
                prefix,
                out,
                violations,
            );
            prefix.pop();
        }
        UseTree::Group(g) => g.items.iter().for_each(|i| {
            collect_validation_gen_reexports(rel_path, leading_colon, i, prefix, out, violations)
        }),
        UseTree::Name(n) => {
            let name = unraw_ident(&n.ident);
            if is_ssot_validation_gen_prefix(leading_colon, prefix) {
                out.insert(name);
            } else {
                let mut full = prefix.clone();
                full.push(name);
                violations.push(format!(
                    "{rel_path}: unexpected foreign `use {}` is forbidden",
                    full.join("::")
                ));
            }
        }
        UseTree::Rename(r) => {
            let orig = unraw_ident(&r.ident);
            let rename = unraw_ident(&r.rename);
            if is_ssot_validation_gen_prefix(leading_colon, prefix) && orig == rename {
                out.insert(rename);
            } else {
                let mut full = prefix.clone();
                full.push(orig);
                violations.push(format!(
                    "{rel_path}: unexpected `use {} as {rename}` is forbidden",
                    full.join("::")
                ));
            }
        }
        UseTree::Glob(_) => {
            violations.push(format!(
                "{rel_path}: glob `use {}::*` is forbidden",
                prefix.join("::")
            ));
        }
    }
}

fn validate_ec_write_clear_mask_fn(
    rel_path: &str,
    fn_name: &str,
    func: &ItemFn,
    allow_ssot: bool,
    violations: &mut Vec<String>,
) {
    if func.sig.inputs.len() != 1 {
        violations.push(format!(
            "{rel_path}: `{fn_name}` must take exactly one register address parameter"
        ));
        return;
    }
    let Some(param_name) = func.sig.inputs.first().and_then(|arg| match arg {
        FnArg::Typed(pt) => match &*pt.pat {
            Pat::Ident(pi) => Some(unraw_ident(&pi.ident)),
            _ => None,
        },
        _ => None,
    }) else {
        violations.push(format!(
            "{rel_path}: `{fn_name}` parameter must be a named identifier"
        ));
        return;
    };
    let stmts: Vec<&Stmt> = func.block.stmts.iter().collect();
    if stmts.len() != 1 {
        violations.push(format!(
            "{rel_path}: `{fn_name}` must contain a single match or delegation expression"
        ));
        return;
    }
    let expr = match stmts[0] {
        Stmt::Expr(e, _) => e,
        _ => {
            violations.push(format!(
                "{rel_path}: `{fn_name}` body must be an expression"
            ));
            return;
        }
    };
    if allow_ssot {
        if let Expr::Call(call) = expr {
            if let Expr::Path(fp) = &*call.func {
                let segs: Vec<String> = fp
                    .path
                    .segments
                    .iter()
                    .map(|s| unraw_ident(&s.ident))
                    .collect();
                let is_ssot_call = fp.qself.is_none()
                    && segs.split_last().is_some_and(|(last, prefix)| {
                        last == "ec_write_clear_mask_gen"
                            && is_ssot_validation_gen_prefix(
                                fp.path.leading_colon.is_some(),
                                prefix,
                            )
                    });
                if is_ssot_call && call.args.len() == 1 {
                    if let Expr::Path(ap) = &call.args[0] {
                        if ap.qself.is_none() && path_is_unraw_ident(&ap.path, &param_name) {
                            return;
                        }
                    }
                }
            }
        }
    }
    let Expr::Match(em) = expr else {
        violations.push(format!(
            "{rel_path}: `{fn_name}` must be a `match` on register address"
        ));
        return;
    };
    if !matches!(
        &*em.expr,
        Expr::Path(ep) if ep.qself.is_none() && path_is_unraw_ident(&ep.path, &param_name)
    ) {
        violations.push(format!(
            "{rel_path}: `{fn_name}` must match directly on parameter `{param_name}`"
        ));
    }
    let (mut found_07c5, mut found_07b9) = (false, false);
    let (mut seen_07c5, mut seen_07b9) = (false, false);
    for arm in &em.arms {
        if arm.attrs.iter().any(attr_is_cfg_or_cfg_attr) {
            violations.push(format!(
                "{rel_path}: `{fn_name}` match arms must not use `#[cfg]` or `#[cfg_attr]` attributes"
            ));
            continue;
        }
        if arm.guard.is_some() {
            violations.push(format!(
                "{rel_path}: `{fn_name}` match arms must not use guards"
            ));
            continue;
        }
        let mut vals = Vec::new();
        if collect_pat_u64s(&arm.pat, &mut vals) {
            let mask = eval_u64_lit(&arm.body);
            for v in vals {
                if v == 0x07C5 {
                    if seen_07c5 || mask != Some(0x10) {
                        violations.push(format!(
                            "{rel_path}: `{fn_name}` invalid or duplicate `0x07C5` mapping (expected `0x07C5 => 0x10`)"
                        ));
                    } else {
                        found_07c5 = true;
                    }
                    seen_07c5 = true;
                } else if v == 0x07B9 {
                    if seen_07b9 || mask != Some(0x80) {
                        violations.push(format!(
                            "{rel_path}: `{fn_name}` invalid or duplicate `0x07B9` mapping (expected `0x07B9 => 0x80`)"
                        ));
                    } else {
                        found_07b9 = true;
                    }
                    seen_07b9 = true;
                }
            }
        } else if !(found_07c5 && found_07b9) {
            violations.push(format!(
                "{rel_path}: `{fn_name}` non-literal arm shadows required `0x07C5`/`0x07B9` mappings"
            ));
        }
    }
    if !found_07c5 {
        violations.push(format!(
            "{rel_path}: `{fn_name}` missing required `0x07C5 => 0x10` mapping"
        ));
    }
    if !found_07b9 {
        violations.push(format!(
            "{rel_path}: `{fn_name}` missing required `0x07B9 => 0x80` mapping"
        ));
    }
}

fn collect_pat_u64s(pat: &Pat, out: &mut Vec<u64>) -> bool {
    match pat {
        Pat::Lit(pl) => match &pl.lit {
            Lit::Int(li) => li.base10_parse::<u64>().ok().map(|v| out.push(v)).is_some(),
            _ => false,
        },
        Pat::Or(po) => po.cases.iter().all(|c| collect_pat_u64s(c, out)),
        Pat::Paren(pp) => collect_pat_u64s(&pp.pat, out),
        _ => false,
    }
}

fn attr_is_cfg_or_cfg_attr(attr: &Attribute) -> bool {
    attr.path()
        .segments
        .last()
        .is_some_and(|s| matches!(unraw_ident(&s.ident).as_str(), "cfg" | "cfg_attr"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn sample_consts() -> &'static str {
        r#"
pub(crate) const UWCC_SMRW_MAX_LEN: u16 = 64;
pub(crate) const UWCC_SMRW_TABLE_LIMIT: u16 = 0x0100;
pub(crate) const UWCC_PWUP_MAX_LEVEL: u32 = 7;
pub(crate) const UWCC_PWBT_MAX_WATTS: u32 = 2400;
pub(crate) const UWCC_PWDB_MAX_WATTS: u32 = 800;
pub(crate) const UWCC_FAN_DUTY_MAX_RAW: u8 = 200;
pub(crate) const UWCC_DEADMAN_MIN_MS: u32 = 5000;
pub(crate) const UWCC_DEADMAN_MAX_MS: u32 = 30000;
pub(crate) const UWCC_DEADMAN_DEFAULT_MS: u32 = 15000;
pub(crate) const UWCC_DEADMAN_MAX_GEN_JUMP: u64 = 1000000;
pub(crate) const EC_READ_ADDR_MIN: u16 = 0x0400;
pub(crate) const EC_READ_ADDR_MAX: u16 = 0x18FF;
pub(crate) const UWCC_MUX_MODE_MIN: u32 = 1;
pub(crate) const UWCC_MUX_MODE_MAX: u32 = 4;
"#
    }

    #[test]
    fn clear_mask_rejects_cfg_and_cfg_attr_arms() {
        let cfg_test_arm = format!(
            "{}
pub(crate) const fn ec_write_clear_mask(addr: u16) -> u8 {{ match addr {{ #[cfg(test)] 0x07C5 => 0x10, 0x07B9 => 0x80, _ => 0x00 }} }}
",
            sample_consts()
        );
        let errs = validate_kernel_validation_content(&cfg_test_arm, KernelSafetyBounds::default());
        assert!(
            errs.iter().any(|e| e.contains("#[cfg]")),
            "expected cfg arm rejection, got: {errs:?}"
        );
        assert!(
            errs.iter()
                .any(|e| e.contains("missing required `0x07C5 => 0x10`")),
            "expected 0x07C5 arm not to be counted, got: {errs:?}"
        );

        let cfg_any_arm = format!(
            "{}
pub(crate) const fn ec_write_clear_mask(addr: u16) -> u8 {{ match addr {{ #[cfg(any())] 0x07C5 => 0x10, #[cfg_attr(all(), allow(dead_code))] 0x07B9 => 0x80, _ => 0x00 }} }}
",
            sample_consts()
        );
        let errs2 = validate_kernel_validation_content(&cfg_any_arm, KernelSafetyBounds::default());
        assert!(errs2.iter().any(|e| e.contains("#[cfg]")), "{errs2:?}");
        assert!(
            errs2
                .iter()
                .any(|e| e.contains("missing required `0x07B9 => 0x80`")),
            "{errs2:?}"
        );
    }

    #[test]
    fn local_validation_consts_diverging_from_validation_gen_are_rejected() {
        let gen_src = format!(
            "{}
pub(crate) const fn ec_write_clear_mask_gen(addr: u16) -> u8 {{ match addr {{ 0x07B9 => 0x80, 0x07C5 => 0x10, _ => 0x00 }} }}
",
            sample_consts()
        );
        let (_, gen_vals) = validate_kernel_validation_source(
            VALIDATION_GEN_REL_PATH,
            "ec_write_clear_mask_gen",
            &gen_src,
            KernelSafetyBounds::default(),
            None,
        );
        let diverged_val_src = sample_consts().replace(
            "pub(crate) const UWCC_FAN_DUTY_MAX_RAW: u8 = 200;",
            "pub(crate) const UWCC_FAN_DUTY_MAX_RAW: u8 = 180;",
        ) + "
pub(crate) const fn ec_write_clear_mask(addr: u16) -> u8 { super::validation_gen::ec_write_clear_mask_gen(addr) }
";

        let (errs, _) = validate_kernel_validation_source(
            KERNEL_VALIDATION_REL_PATH,
            "ec_write_clear_mask",
            &diverged_val_src,
            KernelSafetyBounds::default(),
            Some(&gen_vals),
        );
        assert!(
            errs.iter()
                .any(|e| e.contains("UWCC_FAN_DUTY_MAX_RAW") && e.contains("diverges")),
            "expected divergence violation, got: {errs:?}"
        );
    }

    #[test]
    fn contract_bounds_visitor_fails_closed_on_non_literal_and_filters_cfg_test() {
        let tmp = TempDir::new().unwrap();
        let gen_src = format!(
            "{}
pub(crate) const fn ec_write_clear_mask_gen(addr: u16) -> u8 {{ match addr {{ 0x07B9 => 0x80, 0x07C5 => 0x10, _ => 0x00 }} }}
",
            sample_consts()
        );
        let val_src = format!(
            "{}
pub(crate) const fn ec_write_clear_mask(addr: u16) -> u8 {{ super::validation_gen::ec_write_clear_mask_gen(addr) }}
",
            sample_consts()
        );
        fs::create_dir_all(tmp.path().join("kernel/uwcc-rs/src")).unwrap();
        fs::write(tmp.path().join(VALIDATION_GEN_REL_PATH), &gen_src).unwrap();
        fs::write(tmp.path().join(KERNEL_VALIDATION_REL_PATH), &val_src).unwrap();
        fs::create_dir_all(tmp.path().join(SAFETY_CONTRACT_SRC_REL_PATH)).unwrap();

        // Non-literal MAX_PWUP_LEVEL must fail closed, while #[cfg(test)] non-literal is ignored.
        let contract_bad = r#"
            pub const MAX_PWUP_LEVEL: u64 = compute_pwup();
            pub struct Limits { pub deadman_min_ms: u32, pub deadman_max_ms: u32 }
            pub fn limits() -> Limits { Limits { deadman_min_ms: 5_000, deadman_max_ms: 30_000 } }
        "#;
        fs::write(
            tmp.path().join(SAFETY_CONTRACT_SRC_REL_PATH).join("lib.rs"),
            contract_bad,
        )
        .unwrap();
        let rep_bad = check_kernel_validation_bounds(tmp.path());
        assert!(!rep_bad.passed, "{rep_bad:?}");
        assert!(
            rep_bad
                .violations
                .iter()
                .any(|v| v.contains("MAX_PWUP_LEVEL")),
            "{rep_bad:?}"
        );

        let contract_ok = r#"
            pub struct Limits { pub deadman_min_ms: u32, pub deadman_max_ms: u32 }
            pub fn limits() -> Limits {
                #[cfg(test)]
                {
                    const MAX_PWUP_LEVEL: u64 = compute_pwup();
                    let _ = Limits { deadman_min_ms: foo(), deadman_max_ms: bar() };
                }
                Limits { deadman_min_ms: 5_000, deadman_max_ms: 30_000 }
            }
        "#;
        fs::write(
            tmp.path().join(SAFETY_CONTRACT_SRC_REL_PATH).join("lib.rs"),
            contract_ok,
        )
        .unwrap();
        let rep_ok = check_kernel_validation_bounds(tmp.path());
        assert!(rep_ok.passed, "{rep_ok:?}");
    }

    #[test]
    fn r3_01_top_level_cfg_foreign_use_and_macros_are_rejected_and_real_files_pass() {
        let bad_src = format!(
            r#"
use evil_crate::UWCC_SMRW_MAX_LEN;
#[cfg(unix)]
use super::validation_gen::EC_READ_ADDR_MIN;
#[cfg_attr(all(), allow(dead_code))]
pub(crate) const EXTRA_CONST: u32 = 1;
#[cfg(unix)]
pub(crate) const fn extra_fn() -> u8 {{ 0 }}
define_hidden_consts!();
{}
pub(crate) const fn ec_write_clear_mask(addr: u16) -> u8 {{ match addr {{ 0x07B9 => 0x80, 0x07C5 => 0x10, _ => 0x00 }} }}
"#,
            sample_consts()
        );
        let errs = validate_kernel_validation_content(&bad_src, KernelSafetyBounds::default());
        assert!(
            errs.iter()
                .all(|e| !e.contains("failed parsing") && !e.contains("failed to parse")),
            "{errs:?}"
        );
        assert!(
            errs.iter()
                .any(|e| e.contains("foreign `use evil_crate::UWCC_SMRW_MAX_LEN`")),
            "expected foreign use violation: {errs:?}"
        );
        assert!(
            errs.iter()
                .any(|e| e.contains("top-level `use` must not use `#[cfg]`")),
            "expected cfg use violation: {errs:?}"
        );
        assert!(
            errs.iter()
                .any(|e| e.contains("top-level `const EXTRA_CONST` must not use `#[cfg]`")),
            "expected cfg_attr const violation: {errs:?}"
        );
        assert!(
            errs.iter()
                .any(|e| e.contains("top-level `fn extra_fn` must not use `#[cfg]`")),
            "expected cfg fn violation: {errs:?}"
        );
        assert!(
            errs.iter()
                .any(|e| e.contains("top-level macro invocation `define_hidden_consts!`")),
            "expected top-level macro violation: {errs:?}"
        );

        // Verify real repository kernel validation files pass cleanly.
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap();
        let rep = check_kernel_validation_bounds(repo_root);
        assert_eq!(rep.rule, "KERNEL_VALIDATION_SAFETY_BOUNDS");
        assert!(
            rep.passed,
            "real repo failed KERNEL_VALIDATION_SAFETY_BOUNDS: {rep:?}"
        );
    }

    #[test]
    fn r3_02_contract_bounds_visitor_recurses_into_const_impl_const_and_trait_const() {
        let code = r#"
            pub struct SafetyLimits { pub deadman_min_ms: u32, pub deadman_max_ms: u32 }
            pub const STRICT_LIMITS: SafetyLimits = SafetyLimits {
                deadman_min_ms: 6_000,
                deadman_max_ms: 25_000,
            };
            pub struct Holder;
            impl Holder {
                pub const IMPL_LIMITS: SafetyLimits = SafetyLimits {
                    deadman_min_ms: 7_000,
                    deadman_max_ms: 20_000,
                };
            }
            pub trait LimitsTrait {
                const TRAIT_LIMITS: SafetyLimits = SafetyLimits {
                    deadman_min_ms: 8_000,
                    deadman_max_ms: 18_000,
                };
            }
        "#;
        let file = syn::parse_file(code).expect("valid rust");
        let mut v = ContractBoundsVisitor::new("tools/ucc-safety-contract/src/lib.rs");
        v.visit_file(&file);
        assert!(v.unresolved.is_empty(), "{:?}", v.unresolved);
        assert_eq!(v.deadman_min_fields, vec![6_000, 7_000, 8_000]);
        assert_eq!(v.deadman_max_fields, vec![25_000, 20_000, 18_000]);
    }

    #[test]
    fn r3_01_and_r3_02_raw_idents_in_contract_bounds_and_clear_mask_fn() {
        let raw_contract = r#"
            pub struct SafetyLimits { pub deadman_min_ms: u32, pub deadman_max_ms: u32 }
            pub const LIMITS: SafetyLimits = SafetyLimits {
                r#deadman_min_ms: 6_000,
                r#deadman_max_ms: 25_000,
            };
        "#;
        let file = syn::parse_file(raw_contract).unwrap();
        let mut v = ContractBoundsVisitor::new("tools/ucc-safety-contract/src/lib.rs");
        v.visit_file(&file);
        assert!(v.unresolved.is_empty(), "{:?}", v.unresolved);
        assert_eq!(v.deadman_min_fields, vec![6_000]);
        assert_eq!(v.deadman_max_fields, vec![25_000]);

        let raw_contract_bad = r#"
            pub struct SafetyLimits { pub deadman_min_ms: u32 }
            pub fn f() -> SafetyLimits { SafetyLimits { r#deadman_min_ms: dynamic() } }
        "#;
        let file_bad = syn::parse_file(raw_contract_bad).unwrap();
        let mut v_bad = ContractBoundsVisitor::new("tools/ucc-safety-contract/src/lib.rs");
        v_bad.visit_file(&file_bad);
        assert_eq!(v_bad.unresolved.len(), 1, "{:?}", v_bad.unresolved);

        let raw_delegate = format!(
            "{}\npub(crate) const fn ec_write_clear_mask(r#addr: u16) -> u8 {{ super::r#validation_gen::r#ec_write_clear_mask_gen(r#addr) }}\n",
            sample_consts()
        );
        let errs = validate_kernel_validation_content(&raw_delegate, KernelSafetyBounds::default());
        assert!(
            errs.is_empty(),
            "raw ident delegation should pass: {errs:?}"
        );

        let raw_match = format!(
            "{}\npub(crate) const fn ec_write_clear_mask(r#addr: u16) -> u8 {{ match r#addr {{ 0x07C5 => 0x10, 0x07B9 => 0x80, _ => 0x00 }} }}\n",
            sample_consts()
        );
        let errs2 = validate_kernel_validation_content(&raw_match, KernelSafetyBounds::default());
        assert!(errs2.is_empty(), "raw ident match should pass: {errs2:?}");
    }

    #[test]
    fn r10_04_contract_bounds_visitor_skips_cfg_test_fields_and_variants() {
        let code = r#"
            pub struct SafetyLimits { pub deadman_min_ms: u32, pub deadman_max_ms: u32 }
            pub struct S {
                #[cfg(test)]
                pub test_field: [u8; {
                    const MIN_DEADMAN_MS: u64 = 999_999;
                    let _ = SafetyLimits { deadman_min_ms: dynamic(), deadman_max_ms: 1 };
                    1
                }],
                pub prod_field: [u8; {
                    const MIN_DEADMAN_MS: u64 = 5_000;
                    1
                }],
            }
            pub enum E {
                #[cfg(test)]
                TestVariant = {
                    const MAX_DEADMAN_MS: u64 = 1;
                    0
                },
                ProdVariant = {
                    const MAX_DEADMAN_MS: u64 = 30_000;
                    1
                },
            }
        "#;
        let file = syn::parse_file(code).unwrap();
        let mut v = ContractBoundsVisitor::new("tools/ucc-safety-contract/src/lib.rs");
        v.visit_file(&file);
        assert!(
            v.unresolved.is_empty(),
            "#[cfg(test)] field/variant must not produce unresolved errors: {:?}",
            v.unresolved
        );
        assert!(
            v.deadman_min_fields.is_empty() && v.deadman_max_fields.is_empty(),
            "#[cfg(test)] field struct literal must be skipped: min={:?} max={:?}",
            v.deadman_min_fields,
            v.deadman_max_fields
        );
        assert_eq!(
            v.consts,
            vec![
                ("MIN_DEADMAN_MS".to_string(), 5_000),
                ("MAX_DEADMAN_MS".to_string(), 30_000),
            ],
            "expected only production field/variant bound constants"
        );
    }

    #[test]
    fn r10_01_kernel_validation_bounds_skips_out_of_line_cfg_test_modules() {
        let tmp = TempDir::new().unwrap();
        let val_dir = tmp.path().join("kernel/uwcc-rs/src");
        let sc_dir = tmp.path().join("tools/ucc-safety-contract/src");
        fs::create_dir_all(&val_dir).unwrap();
        fs::create_dir_all(&sc_dir).unwrap();

        let gen_src = format!(
            "{}
pub(crate) const fn ec_write_clear_mask_gen(addr: u16) -> u8 {{ match addr {{ 0x07B9 => 0x80, 0x07C5 => 0x10, _ => 0x00 }} }}
",
            sample_consts()
        );
        let val_src = format!(
            "{}
pub(crate) const fn ec_write_clear_mask(addr: u16) -> u8 {{ super::validation_gen::ec_write_clear_mask_gen(addr) }}
",
            sample_consts()
        );
        fs::write(val_dir.join("validation_gen.rs"), &gen_src).unwrap();
        fs::write(val_dir.join("validation.rs"), &val_src).unwrap();

        // Out-of-line #[cfg(test)] mod tests must NOT bypass missing production bounds.
        fs::write(sc_dir.join("lib.rs"), "#[cfg(test)]\nmod tests;\n").unwrap();
        fs::write(
            sc_dir.join("tests.rs"),
            "pub const MIN_DEADMAN_MS: u64 = 1000;\npub const MAX_DEADMAN_MS: u64 = 30_000;\n",
        )
        .unwrap();
        let rep_missing = check_kernel_validation_bounds(tmp.path());
        assert!(
            !rep_missing.passed,
            "out-of-line #[cfg(test)] mod tests must not satisfy missing production bounds: {rep_missing:?}"
        );
        assert!(
            rep_missing
                .violations
                .iter()
                .any(|m| m.contains("missing `deadman_min_ms`/`MIN_DEADMAN_MS`")),
            "expected missing MIN_DEADMAN_MS violation, got: {rep_missing:?}"
        );
        assert!(
            rep_missing
                .violations
                .iter()
                .any(|m| m.contains("missing `deadman_max_ms`/`MAX_DEADMAN_MS`")),
            "expected missing MAX_DEADMAN_MS violation, got: {rep_missing:?}"
        );

        // With valid production bounds, out-of-line #[cfg(test)] mod tests must NOT cause false positives.
        fs::write(
            sc_dir.join("lib.rs"),
            "#[cfg(test)]\nmod tests;\npub const MIN_DEADMAN_MS: u64 = 5_000;\npub const MAX_DEADMAN_MS: u64 = 30_000;\n",
        )
        .unwrap();
        fs::write(
            sc_dir.join("tests.rs"),
            "pub const MIN_DEADMAN_MS: u64 = 1000;\npub const MAX_DEADMAN_MS: u64 = 1;\n",
        )
        .unwrap();
        let rep_ok = check_kernel_validation_bounds(tmp.path());
        assert!(
            rep_ok.passed && rep_ok.error.is_none(),
            "out-of-line #[cfg(test)] mod tests must not cause false positives: {rep_ok:?}"
        );
    }

    #[test]
    fn r10_03_validation_hygiene_visitor_skips_cfg_test_items() {
        let test_only = r#"
            #[cfg(test)]
            fn test_helper() {
                include!("fixture.rs");
            }
        "#;
        let file = syn::parse_file(test_only).unwrap();
        let mut violations = Vec::new();
        ValidationHygieneVisitor {
            rel: KERNEL_VALIDATION_REL_PATH,
            violations: &mut violations,
        }
        .visit_file(&file);
        assert!(
            violations.is_empty(),
            "#[cfg(test)] fn with include! must be skipped by ValidationHygieneVisitor: {violations:?}"
        );

        let prod_code = r#"
            fn prod_helper() {
                include!("fixture.rs");
            }
        "#;
        let prod_file = syn::parse_file(prod_code).unwrap();
        let mut prod_violations = Vec::new();
        ValidationHygieneVisitor {
            rel: KERNEL_VALIDATION_REL_PATH,
            violations: &mut prod_violations,
        }
        .visit_file(&prod_file);
        assert!(
            prod_violations
                .iter()
                .any(|m| m.contains("forbidden `include!` macro")),
            "production include! must still be flagged by ValidationHygieneVisitor: {prod_violations:?}"
        );
    }

    #[test]
    fn r3_01_file_level_cfg_and_cfg_attr_are_rejected_while_allow_passes() {
        let valid_clear_mask = "pub(crate) const fn ec_write_clear_mask(addr: u16) -> u8 { match addr { 0x07B9 => 0x80, 0x07C5 => 0x10, _ => 0x00 } }";

        let cfg_test_src = format!(
            "#![cfg(test)]\n{}\n{valid_clear_mask}\nfn helper() {{ include!(\"evil.rs\"); }}\n",
            sample_consts()
        );
        let errs_cfg_test =
            validate_kernel_validation_content(&cfg_test_src, KernelSafetyBounds::default());
        assert!(
            errs_cfg_test.iter().any(|e| {
                e.contains("file-level `#![cfg]` or `#![cfg_attr]` attributes are forbidden")
            }),
            "expected file-level #![cfg(test)] rejection, got: {errs_cfg_test:?}"
        );

        let cfg_any_src = format!("#![cfg(any())]\n{}\n{valid_clear_mask}\n", sample_consts());
        let errs_cfg_any =
            validate_kernel_validation_content(&cfg_any_src, KernelSafetyBounds::default());
        assert!(
            errs_cfg_any.iter().any(|e| {
                e.contains("file-level `#![cfg]` or `#![cfg_attr]` attributes are forbidden")
            }),
            "expected file-level #![cfg(any())] rejection, got: {errs_cfg_any:?}"
        );

        let cfg_attr_src = format!(
            "#![cfg_attr(all(), cfg(any()))]\n{}\n{valid_clear_mask}\n",
            sample_consts()
        );
        let errs_cfg_attr =
            validate_kernel_validation_content(&cfg_attr_src, KernelSafetyBounds::default());
        assert!(
            errs_cfg_attr.iter().any(|e| {
                e.contains("file-level `#![cfg]` or `#![cfg_attr]` attributes are forbidden")
            }),
            "expected file-level #![cfg_attr(...)] rejection, got: {errs_cfg_attr:?}"
        );

        let allow_src = format!(
            "#![allow(dead_code)]\n{}\n{valid_clear_mask}\n",
            sample_consts()
        );
        let errs_allow =
            validate_kernel_validation_content(&allow_src, KernelSafetyBounds::default());
        assert!(
            errs_allow.is_empty(),
            "expected #![allow(dead_code)] to pass without violations, got: {errs_allow:?}"
        );
    }

    #[test]
    fn r17_r3_01_left_shift_expressions_fail_closed_in_eval_u64_lit() {
        let shl_clear_mask_src = format!(
            "{}
pub(crate) const fn ec_write_clear_mask(addr: u16) -> u8 {{
    match addr {{
        0x07C5 => (0x80 << 1) / 16,
        0x07B9 => (0x80 << 1) / 2,
        _ => 0x00,
    }}
}}
",
            sample_consts()
        );
        let (mask_errs, _) = validate_kernel_validation_source(
            KERNEL_VALIDATION_REL_PATH,
            "ec_write_clear_mask",
            &shl_clear_mask_src,
            KernelSafetyBounds::default(),
            None,
        );
        assert!(
            mask_errs
                .iter()
                .any(|e| e.contains("invalid or duplicate `0x07C5` mapping")),
            "expected `(0x80 << 1) / 16` in 0x07C5 arm to be rejected, got: {mask_errs:?}"
        );
        assert!(
            mask_errs
                .iter()
                .any(|e| e.contains("invalid or duplicate `0x07B9` mapping")),
            "expected `(0x80 << 1) / 2` in 0x07B9 arm to be rejected, got: {mask_errs:?}"
        );

        let shl_consts_src = sample_consts()
            .replace(
                "pub(crate) const EC_READ_ADDR_MIN: u16 = 0x0400;",
                "pub(crate) const EC_READ_ADDR_MIN: u16 = (0x8000 << 1) / 64;",
            )
            .replace(
                "pub(crate) const UWCC_DEADMAN_MIN_MS: u32 = 5000;",
                "pub(crate) const UWCC_DEADMAN_MIN_MS: u32 = (0x8000_0000 << 1) / 858_993;",
            )
            + "
pub(crate) const fn ec_write_clear_mask(addr: u16) -> u8 { match addr { 0x07B9 => 0x80, 0x07C5 => 0x10, _ => 0x00 } }
";
        let (const_errs, _) = validate_kernel_validation_source(
            KERNEL_VALIDATION_REL_PATH,
            "ec_write_clear_mask",
            &shl_consts_src,
            KernelSafetyBounds::default(),
            None,
        );
        assert!(
            const_errs
                .iter()
                .any(|e| e.contains("non-literal safety constant `EC_READ_ADDR_MIN`")),
            "expected `(0x8000 << 1) / 64` in EC_READ_ADDR_MIN to be rejected, got: {const_errs:?}"
        );
        assert!(
            const_errs
                .iter()
                .any(|e| e.contains("non-literal safety constant `UWCC_DEADMAN_MIN_MS`")),
            "expected `(0x8000_0000 << 1) / 858_993` in UWCC_DEADMAN_MIN_MS to be rejected, got: {const_errs:?}"
        );
    }
}
