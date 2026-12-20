// SPDX-License-Identifier: GPL-3.0-or-later
//! Phase 3 CI gates (`phase3-check`), wiring verification (`wiring-check`), and tools checks.
use crate::arch_check::{
    self as ac, check_no_sim_deps_in_prod_lock, has_cfg_test_attr, load_workspace_inventory,
    parse_prod_rs_files, path_segs, preprocess_rust_source, run_semantic_clippy_check, unraw_ident,
    FORBIDDEN_SIM_CRATES,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use toml_edit::{Item as TItem, TableLike, Value as TVal};
pub const FORBIDDEN_PROD_LOCK_PACKAGES: &[&str] = FORBIDDEN_SIM_CRATES;
pub const REQUIREMENTS_TRACEABILITY_REL_PATH: &str =
    "docs/architecture/REQUIREMENTS_TRACEABILITY.toml";
fn gate(rule: &str, n: usize, violations: Vec<String>) -> Value {
    json!({ "rule": rule, "passed": violations.is_empty(), "items_checked": n, "violations": violations })
}
fn prod_rs(root: &Path, sub: &str) -> (Vec<ac::rust_ast::ParsedRs>, Vec<String>) {
    match ac::collect_rs_files_sorted(&root.join(sub)) {
        Ok(f) => (parse_prod_rs_files(&f), vec![]),
        Err(e) => (vec![], vec![e]),
    }
}
#[rustfmt::skip]
fn count_non_test_loc_parsed(clean: &str, file: &syn::File) -> usize {
    let skip: Vec<_> = file.items.iter().filter(|i| ac::item_is_cfg_test(i))
        .map(|i| i.span().start().line..=i.span().end().line).collect();
    clean.lines().enumerate().filter(|(i, l)| {
        let t = l.trim();
        !t.is_empty() && !t.starts_with("//") && !skip.iter().any(|r| r.contains(&(i + 1)))
    }).count()
}
pub fn count_non_test_loc(source: &str) -> Result<usize, String> {
    let clean = preprocess_rust_source(source);
    syn::parse_file(&clean)
        .map(|f| count_non_test_loc_parsed(&clean, &f))
        .map_err(|e| format!("AST parse error: {e}"))
}
#[rustfmt::skip]
fn check_uccd_facade_struct_parsed(rel_path: &str, file: &syn::File) -> Option<Vec<String>> {
    let (mut found, mut v) = (false, Vec::new());
    for item in &file.items {
        let syn::Item::Struct(s) = item else { continue };
        if has_cfg_test_attr(&s.attrs) || unraw_ident(&s.ident.to_string()) != "UccdFacade" { continue; }
        found = true;
        let fs: Vec<_> = s.fields.iter().filter(|f| !has_cfg_test_attr(&f.attrs)).collect();
        if fs.len() > 12 { v.push(format!("{rel_path}: UccdFacade has {} fields (max 12)", fs.len())); }
        for f in fs {
            let fty = &f.ty; let ty = quote::quote!(#fty).to_string();
            if ty.contains("Mutex") || ty.contains("RwLock") { v.push(format!("{rel_path}: UccdFacade contains direct lock field")); }
        }
    }
    found.then_some(v)
}
pub fn check_uccd_facade_struct(rel_path: &str, source: &str) -> Option<Vec<String>> {
    syn::parse_file(&preprocess_rust_source(source)).map_or_else(
        |_| Some(vec![format!("{rel_path}: AST parse error")]),
        |f| check_uccd_facade_struct_parsed(rel_path, &f),
    )
}
struct WiringV(bool, [usize; 4]);
impl<'ast> Visit<'ast> for WiringV {
    crate::arch_check::rust_ast::skip_cfg_test_visits!();
    fn visit_path(&mut self, p: &'ast syn::Path) {
        let s = path_segs(p);
        self.1[0] += usize::from(s.windows(2).any(|w| w == ["ProfileTxEngine", "execute"]));
        self.1[1] +=
            usize::from(s.len() >= 2 && s[..s.len() - 1].iter().any(|x| x == "controllers"));
        self.1[2] += usize::from(
            s.windows(2)
                .any(|w| w == ["HardwareArbiter", "execute_sync"]),
        );
        let win = |x: &String| {
            matches!(
                x.as_str(),
                "NamedPipeServer" | "run_windows_service" | "run_windows_service_with_readiness"
            )
        };
        self.1[3] += usize::from(self.0 && s.iter().any(win));
        visit::visit_path(self, p);
    }
    fn visit_expr_method_call(&mut self, c: &'ast syn::ExprMethodCall) {
        let ms = c.method.to_string();
        let m = unraw_ident(&ms);
        if matches!(m, "execute" | "execute_sync") {
            let recv = &c.receiver;
            let rx = quote::quote!(#recv).to_string();
            self.1[0] += usize::from(m == "execute" && rx.contains("tx_engine"));
            self.1[2] += usize::from(m == "execute_sync" && rx.contains("arbiter"));
        }
        visit::visit_expr_method_call(self, c);
    }
}
fn scan_traceability(root: &Path) -> Result<(usize, usize, usize, usize, Vec<String>), String> {
    let doc = crate::load_toml(&root.join(REQUIREMENTS_TRACEABILITY_REL_PATH))?;
    let (mut total, mut verified, mut open, mut other) = (0, 0, 0, 0);
    let (mut v, mut seen) = (Vec::new(), BTreeSet::new());
    let arr = |t: &dyn TableLike, k: &str| {
        let ok = |e: &TVal| e.as_str().is_some_and(|s| !s.trim().is_empty());
        t.get(k)
            .and_then(|i| i.as_array())
            .is_some_and(|a| !a.is_empty() && a.iter().all(ok))
    };
    let aot = doc.get("requirement").and_then(|i| i.as_array_of_tables());
    for (i, t) in aot.into_iter().flatten().enumerate() {
        if t.get("release").and_then(|x| x.as_str()) != Some("1.2.0") {
            continue;
        }
        total += 1;
        match t.get("status").and_then(|x| x.as_str()) {
            Some("verified") => verified += 1,
            Some("open") => open += 1,
            _ => other += 1,
        }
        let id = t
            .get("id")
            .and_then(|x| x.as_str())
            .filter(|s| !s.trim().is_empty());
        if !id.is_some_and(|s| s.trim() == s && seen.insert(s.to_string())) {
            v.push(format!("req #{i}: bad/dup `id`"));
        }
        let comp = t
            .get("component")
            .and_then(|x| x.as_str())
            .is_some_and(|s| !s.trim().is_empty());
        if !comp || !arr(t, "acceptance_tests") || !arr(t, "evidence") {
            v.push(format!("req #{i}: missing fields"));
        }
    }
    if total < 47 {
        v.push(format!("expected >= 47 v1.2.0 requirements, found {total}"));
    }
    Ok((total, verified, open, other, v))
}
pub fn run_wiring_check(repo_root: &Path) -> Value {
    let (files, mut blockers) = prod_rs(repo_root, "crates/uccd/src");
    let (mut counts, mut callers): ([usize; 4], [BTreeSet<String>; 4]) = Default::default();
    for (p, res) in &files {
        let rel = ac::to_repo_rel(repo_root, p);
        let Ok((_, ast)) = res else {
            blockers.push(format!("{rel}: read/parse"));
            continue;
        };
        let mut w = WiringV(rel == "crates/uccd/src/main.rs", [0; 4]);
        w.visit_file(ast);
        for i in 0..4 {
            if w.1[i] > 0 {
                (counts[i], _) = (counts[i] + w.1[i], callers[i].insert(rel.clone()));
            }
        }
    }
    #[rustfmt::skip]
    let meta = [
        ("ProfileTxEngine::execute", "crates/uccd/src/**"), ("controllers::*", "crates/uccd/src/**"),
        ("HardwareArbiter::execute_sync", "crates/uccd/src/**"), ("NamedPipeServer / run_windows_service", "crates/uccd/src/main.rs"),
    ];
    let mut targets = Vec::new();
    for i in 0..4 {
        if counts[i] == 0 {
            blockers.push(format!("{} has 0 production callers", meta[i].0));
        }
        let cf: Vec<_> = callers[i].iter().collect();
        targets.push(json!({ "symbol": meta[i].0, "scope": meta[i].1, "production_callers": counts[i], "caller_files": cf, "wired": counts[i] > 0 }));
    }
    let (total, verified, open, other) = match scan_traceability(repo_root) {
        Ok((t, v, o, ot, tv)) => {
            if t == 0 || o + ot > 0 {
                blockers.push(format!("{REQUIREMENTS_TRACEABILITY_REL_PATH} release 1.2.0 has {}/{t} unverified requirements ({v} verified)", o + ot));
            }
            blockers.extend(tv);
            (t, v, o, ot)
        }
        Err(e) => {
            blockers.push(e);
            (0, 0, 0, 0)
        }
    };
    let passed = blockers.is_empty();
    let status = if passed {
        "WIRED"
    } else {
        "INTEGRATION_BLOCKED"
    };
    json!({
        "status": status, "passed": passed, "targets": targets,
        "traceability_v1_2_0": { "release": "1.2.0", "total": total, "verified": verified, "open": open, "other": other },
        "blockers": blockers,
    })
}
pub fn load_tools_workspace_inventory(root: &Path) -> Result<Value, String> {
    load_workspace_inventory(&root.join("tools/Cargo.toml"))
}
pub fn run_tools_semantic_clippy_check(root: &Path, inv: &Value, td: &Path) -> Result<(), String> {
    let (m, d) = (root.join("tools/Cargo.toml"), root.join("tools"));
    run_semantic_clippy_check(&m, &d, inv, &["--workspace", "--all-targets"], td)
}
pub fn run_phase3_check(repo_root: &Path) -> Value {
    let lock = check_no_sim_deps_in_prod_lock(repo_root);
    #[rustfmt::skip]
    let mut lv: Vec<String> = lock["violations"].as_array().into_iter().flatten()
        .map(|x| format!("{}@{}", x["crate_name"].as_str().unwrap_or(""), x["version"].as_str().unwrap_or(""))).collect();
    lv.extend(lock["error"].as_str().map(str::to_string));
    let n1 = lock["packages_scanned"].as_u64().unwrap_or(0) as usize;
    let g1 = gate("PROD_LOCK_NO_SIM_OR_UI_DEPS", n1, lv);
    let (dc_files, mut v2) = prod_rs(repo_root, "crates/ucc-daemon-core/src");
    for (p, res) in &dc_files {
        let rel = ac::to_repo_rel(repo_root, p);
        match res {
            Ok((c, f)) if count_non_test_loc_parsed(c, f) > 800 => v2.push(format!(
                "{rel}: {} non-test LOC > 800",
                count_non_test_loc_parsed(c, f)
            )),
            Err((true, e)) => v2.push(format!("{rel}: {e}")),
            Err((false, e)) => v2.push(format!("{rel}: AST parse error: {e}")),
            _ => {}
        }
    }
    let g2 = gate("DAEMON_CORE_FILE_LOC_LIMIT", dc_files.len(), v2);
    let (u_files, mut v3) = prod_rs(repo_root, "crates/uccd/src");
    let mut n3 = 0;
    for (p, res) in &u_files {
        let rel = ac::to_repo_rel(repo_root, p);
        match res {
            Ok((_, f)) => {
                if let Some(fv) = check_uccd_facade_struct_parsed(&rel, f) {
                    (n3, _) = (n3 + 1, v3.extend(fv));
                }
            }
            Err((true, e)) => v3.push(format!("{rel}: {e}")),
            Err((false, _)) => (n3, _) = (n3 + 1, v3.push(format!("{rel}: AST parse error"))),
        }
    }
    if n3 == 0 {
        v3.push("UccdFacade struct not found".into());
    }
    let g3 = gate("UCCD_FACADE_COMPLEXITY", n3, v3);
    let g4 = check_tools_hygiene(repo_root);
    let g5 = match scan_traceability(repo_root) {
        Ok((n, _, _, _, v)) => gate("REQUIREMENTS_TRACEABILITY_PRESENT", n, v),
        Err(e) => gate("REQUIREMENTS_TRACEABILITY_PRESENT", 0, vec![e]),
    };
    let passed = [&g1, &g2, &g3, &g4, &g5]
        .iter()
        .all(|g| g["passed"] == true);
    json!({
        "passed": passed, "prod_lock_no_sim_or_ui_deps": g1, "daemon_core_file_loc_limit": g2,
        "uccd_facade_complexity": g3, "tools_workspace_hygiene": g4, "requirements_traceability_present": g5,
    })
}
#[rustfmt::skip]
fn has_forbid_unsafe(attrs: &[syn::Attribute]) -> bool {
    let parse = syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated;
    attrs.iter().any(|a| matches!(&a.meta, syn::Meta::List(l) if l.path.is_ident("forbid")
        && l.parse_args_with(parse).is_ok_and(|p| p.iter().any(|m| matches!(m, syn::Meta::Path(x) if x.is_ident("unsafe_code"))))))
}
fn check_tools_hygiene(repo_root: &Path) -> Value {
    let tools = repo_root.join("tools");
    let (files, mut v) = match ac::collect_rs_files_sorted(&tools) {
        Ok(f) => (f, vec![]),
        Err(e) => (vec![], vec![e]),
    };
    #[rustfmt::skip]
    let cargo_ok = crate::load_toml(&tools.join("Cargo.toml")).is_ok_and(|d| {
        let c = d.get("workspace").and_then(|i| i.get("lints")).and_then(|l| l.get("clippy"));
        let it = c.and_then(|c| c.get("disallowed_types").or_else(|| c.get("disallowed-types")));
        matches!(it.and_then(|x| x.as_str().or_else(|| x.get("level")?.as_str())), Some("deny" | "forbid"))
    });
    if !cargo_ok {
        v.push("tools/Cargo.toml: missing disallowed_types".into());
    }
    #[rustfmt::skip]
    let clippy_ok = crate::load_toml(&tools.join("clippy.toml")).is_ok_and(|d| {
        let mut s = BTreeSet::new();
        match d.get("disallowed-types") {
            Some(TItem::ArrayOfTables(a)) => s.extend(a.iter().filter_map(|t| t.get("path")?.as_str().map(str::to_string))),
            Some(TItem::Value(TVal::Array(a))) => s.extend(a.iter().filter_map(|x| x.as_str().or_else(|| x.as_inline_table()?.get("path")?.as_str()).map(str::to_string))),
            _ => {}
        }
        s.contains("std::collections::HashMap") && s.contains("std::collections::HashSet")
    });
    if !clippy_ok {
        v.push("tools/clippy.toml: must disallow HashMap/HashSet".into());
    }
    match crate::resolve_workspace_member_dirs(&tools) {
        Err(e) => v.push(e),
        Ok(dirs) => {
            for mdir in dirs {
                let ok = crate::load_toml(&mdir.join("Cargo.toml"))
                    .ok()
                    .and_then(|d| d.get("lints")?.get("workspace")?.as_bool());
                if ok != Some(true) {
                    let r = ac::to_repo_rel(repo_root, &mdir);
                    v.push(format!("{r}/Cargo.toml: missing lints.workspace = true"));
                }
            }
        }
    }
    for f in &files {
        let rel = ac::to_repo_rel(repo_root, f);
        match crate::read_regular_to_string_nofollow(f) {
            Err(_) => v.push(format!("{rel}: read")),
            Ok(c) => {
                let normalized = c.strip_prefix('\u{feff}').unwrap_or(&c);
                let mut lines = normalized.lines();
                let first_code_line = match lines.next() {
                    Some(l) if l.starts_with("#!") => lines.next(),
                    other => other,
                };
                if first_code_line != Some("// SPDX-License-Identifier: GPL-3.0-or-later") {
                    v.push(format!("{rel}: missing SPDX"));
                }
                let nm = f.file_name().and_then(|n| n.to_str());
                let is_root = matches!(nm, Some("lib.rs" | "main.rs"))
                    || rel
                        .rsplit_once("/src/bin/")
                        .is_some_and(|(_, t)| !t.contains('/'));
                match syn::parse_file(&preprocess_rust_source(&c)) {
                    Err(_) => v.push(format!("{rel}: parse failed")),
                    Ok(ast) if is_root && !has_forbid_unsafe(&ast.attrs) => {
                        v.push(format!("{rel}: missing #![forbid(unsafe_code)]"));
                    }
                    Ok(_) => {}
                }
            }
        }
    }
    gate("TOOLS_WORKSPACE_HYGIENE", files.len(), v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_test_loc_and_facade_checks_work() {
        let src = "fn a() {}\n#[cfg(test)]\nmod tests { fn b() {} }\n";
        assert_eq!(count_non_test_loc(src).unwrap(), 1);
        assert!(
            check_uccd_facade_struct("f.rs", "pub struct UccdFacade { a: u8 }")
                .unwrap()
                .is_empty()
        );
        assert!(!check_uccd_facade_struct(
            "f.rs",
            "pub struct UccdFacade { a: std::sync::Mutex<u8> }"
        )
        .unwrap()
        .is_empty());
    }
}
