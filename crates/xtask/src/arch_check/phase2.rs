// SPDX-License-Identifier: GPL-3.0-or-later
//! Phase 2 kernel validation gates (`VALIDATION_GEN_ZERO_DIFF` and `KERNEL_VALIDATION_SAFETY_BOUNDS`).
use super::rust_ast::{collect_cfg_test_only_files, has_cfg_test_attr, unraw_ident};
use super::{
    collect_contract_rs_files, gate_json, KERNEL_VALIDATION_REL_PATH as KV_PATH,
    SAFETY_CONTRACT_SRC_REL_PATH, SPEC_GEN_MANIFEST_REL_PATH, VALIDATION_GEN_REL_PATH as VG_PATH,
};
use serde_json::{json, Value};
use std::{collections::BTreeMap, fs, path::Path};
use syn::visit::{self, Visit};
use syn::{Expr, ExprStruct, Item, ItemConst, Lit};
pub fn check_validation_gen_zero_diff(repo_root: &Path) -> Value {
    const R: &str = "VALIDATION_GEN_ZERO_DIFF";
    let root = fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    for rel in [
        SPEC_GEN_MANIFEST_REL_PATH,
        VG_PATH,
        "tools/Cargo.toml",
        "tools/Cargo.lock",
    ] {
        if !fs::symlink_metadata(root.join(rel)).is_ok_and(|m| m.is_file()) {
            return gate_json(R, None, json!([]), Some(format!("Missing {rel}")));
        }
    }
    let Ok(td) = crate::resolve_cargo_target_dir(&root) else {
        return gate_json(R, None, json!([]), Some("target_dir".into()));
    };
    let mut cmd = std::process::Command::new(crate::cargo_bin());
    cmd.args(["run", "--quiet", "--locked", "--offline", "--target-dir"])
        .arg(&td)
        .arg("--manifest-path")
        .arg(root.join("tools/Cargo.toml"))
        .args(["-p", "ucc-spec-gen", "--", "--check", "--repo-root"])
        .arg(&root)
        .current_dir(&root);
    match cmd.output() {
        Ok(o) if o.status.success() => gate_json(R, None, json!([]), None),
        Ok(o) => gate_json(
            R,
            None,
            json!([String::from_utf8_lossy(&o.stderr).trim()]),
            None,
        ),
        Err(e) => gate_json(R, None, json!([]), Some(format!("spawn ucc-spec-gen: {e}"))),
    }
}
pub fn check_kernel_validation_bounds(repo_root: &Path) -> Value {
    const R: &str = "KERNEL_VALIDATION_SAFETY_BOUNDS";
    match run_bounds(repo_root) {
        Ok(v) => gate_json(R, None, json!(v), None),
        Err(e) => gate_json(R, None, json!([]), Some(e)),
    }
}
type Bounds = [u64; 6];
const DEFAULT_BOUNDS: Bounds = [7, 2400, 800, 200, 5_000, 30_000];
fn run_bounds(root: &Path) -> Result<Vec<String>, String> {
    let rd = |p: &Path| crate::read_regular_to_string_nofollow(p).map_err(|e| e.to_string());
    let (src, gen) = (rd(&root.join(KV_PATH))?, rd(&root.join(VG_PATH))?);
    let files = collect_contract_rs_files(&root.join(SAFETY_CONTRACT_SRC_REL_PATH))?;
    let tests = collect_cfg_test_only_files(root, &files);
    let mut cv = ContractV(DEFAULT_BOUNDS, 0);
    for p in files.iter().filter(|p| !tests.contains(*p)) {
        cv.visit_file(&syn::parse_file(&rd(p)?).map_err(|e| e.to_string())?);
    }
    let (mut v, gmap) = validate_src(VG_PATH, "ec_write_clear_mask_gen", &gen, cv.0, None);
    if cv.1 != 3 {
        v.push("missing safety-contract deadman bounds".into());
    }
    v.extend(validate_src(KV_PATH, "ec_write_clear_mask", &src, cv.0, Some(&gmap)).0);
    Ok(v)
}
fn u64_lit(e: &Expr) -> Option<u64> {
    match e {
        Expr::Lit(l) => match &l.lit {
            Lit::Int(i) => i.base10_parse().ok(),
            _ => None,
        },
        Expr::Paren(p) => u64_lit(&p.expr),
        Expr::Group(g) => u64_lit(&g.expr),
        _ => None,
    }
}
struct ContractV(Bounds, u8);
impl<'ast> Visit<'ast> for ContractV {
    fn visit_item(&mut self, i: &'ast Item) {
        if !super::rust_ast::item_is_cfg_test(i) {
            visit::visit_item(self, i);
        }
    }
    fn visit_item_const(&mut self, c: &'ast ItemConst) {
        let Some(v) = u64_lit(&c.expr) else { return };
        match unraw_ident(&c.ident.to_string()) {
            "MAX_PWUP_LEVEL" => self.0[0] = self.0[0].min(v),
            "MAX_PWBT_EIGHTH_WATTS" => self.0[1] = self.0[1].min(v),
            "MAX_PWDB_EIGHTH_WATTS" => self.0[2] = self.0[2].min(v),
            "MAX_FAN_DUTY_RAW" => self.0[3] = self.0[3].min(v),
            "MIN_DEADMAN_MS" => (self.0[4], self.1) = (self.0[4].max(v), self.1 | 1),
            "MAX_DEADMAN_MS" => (self.0[5], self.1) = (self.0[5].min(v), self.1 | 2),
            _ => {}
        }
    }
    fn visit_expr_struct(&mut self, es: &'ast ExprStruct) {
        for f in es.fields.iter().filter(|f| !has_cfg_test_attr(&f.attrs)) {
            if let (syn::Member::Named(id), Some(v)) = (&f.member, u64_lit(&f.expr)) {
                match unraw_ident(&id.to_string()) {
                    "deadman_min_ms" => (self.0[4], self.1) = (self.0[4].max(v), self.1 | 1),
                    "deadman_max_ms" => (self.0[5], self.1) = (self.0[5].min(v), self.1 | 2),
                    _ => {}
                }
            }
        }
        visit::visit_expr_struct(self, es);
    }
}
fn validate_src(
    rel: &str,
    clear_fn: &str,
    content: &str,
    b: Bounds,
    gen: Option<&BTreeMap<String, u64>>,
) -> (Vec<String>, BTreeMap<String, u64>) {
    let (mut v, mut ex) = (vec![], BTreeMap::new());
    let Ok(file) = syn::parse_file(content) else {
        return (vec![format!("{rel}: parse failed")], ex);
    };
    let (mut cs, mut has_clear, mut has_ssot) = (BTreeMap::new(), false, false);
    for item in file
        .items
        .iter()
        .filter(|i| !super::rust_ast::item_is_cfg_test(i))
    {
        match item {
            Item::Const(c) => {
                cs.insert(
                    unraw_ident(&c.ident.to_string()).to_string(),
                    u64_lit(&c.expr),
                );
            }
            Item::Fn(f) if unraw_ident(&f.sig.ident.to_string()) == clear_fn => {
                has_clear = true;
                let body = quote::quote!(#f).to_string();
                let ssot = rel == KV_PATH && body.contains("ec_write_clear_mask_gen");
                let has_c5 =
                    body.contains("0x07C5") || body.contains("0x07c5") || body.contains("1989");
                if !ssot && !has_c5 {
                    v.push(format!(
                        "{rel}: `{clear_fn}` missing 0x07C5 clear-mask guard"
                    ));
                }
            }
            Item::Use(u) if quote::quote!(#u).to_string().contains("validation_gen") => {
                has_ssot = true;
            }
            _ => {}
        }
    }
    #[rustfmt::skip]
    let specs = [
        ("UWCC_SMRW_MAX_LEN", 1, 64), ("UWCC_SMRW_TABLE_LIMIT", 1, 0x0100),
        ("UWCC_PWUP_MAX_LEVEL", 1, b[0]), ("UWCC_PWBT_MAX_WATTS", 1, b[1]),
        ("UWCC_PWDB_MAX_WATTS", 1, b[2]), ("UWCC_FAN_DUTY_MAX_RAW", 1, b[3]),
        ("UWCC_DEADMAN_MIN_MS", b[4], b[5]), ("UWCC_DEADMAN_MAX_MS", b[4], b[5]),
        ("UWCC_DEADMAN_MAX_GEN_JUMP", 1, 1_000_000),
        ("EC_READ_ADDR_MIN", 0x0400, 0x18FF), ("EC_READ_ADDR_MAX", 0x0400, 0x18FF),
    ];
    for (n, lo, hi) in specs {
        let gval = gen.and_then(|g| g.get(n)).copied();
        match cs.get(n) {
            Some(&Some(val)) => {
                ex.insert(n.into(), val);
                if val < lo || val > hi || gval.is_some_and(|gv| val != gv) {
                    v.push(format!("{rel}: `{n}` = {val} out of bounds [{lo}..={hi}]"));
                }
            }
            Some(None) => v.push(format!("{rel}: `{n}` must be a plain integer literal")),
            None if rel == KV_PATH && has_ssot && gval.is_some() => {}
            None => v.push(format!("{rel}: missing `{n}`")),
        }
    }
    let bad = |a, b| ex.get(a).zip(ex.get(b)).is_some_and(|(x, y)| x > y);
    if bad("UWCC_DEADMAN_MIN_MS", "UWCC_DEADMAN_MAX_MS")
        || bad("EC_READ_ADDR_MIN", "EC_READ_ADDR_MAX")
    {
        v.push(format!("{rel}: min > max bound"));
    }
    if !has_clear {
        v.push(format!("{rel}: missing `{clear_fn}`"));
    }
    (v, ex)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_reject_out_of_range_const() {
        let src = include_str!("../../../../kernel/uwcc-rs/src/validation_gen.rs");
        assert!(validate_src(
            VG_PATH,
            "ec_write_clear_mask_gen",
            src,
            DEFAULT_BOUNDS,
            None
        )
        .0
        .is_empty());
        let bad = src.replace(
            "UWCC_PWUP_MAX_LEVEL: u32 = 7",
            "UWCC_PWUP_MAX_LEVEL: u32 = 99",
        );
        assert!(!validate_src(
            VG_PATH,
            "ec_write_clear_mask_gen",
            &bad,
            DEFAULT_BOUNDS,
            None
        )
        .0
        .is_empty());
    }
}
