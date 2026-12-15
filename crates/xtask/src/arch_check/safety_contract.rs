// SPDX-License-Identifier: GPL-3.0-or-later
//! `syn` + `toml_edit` isolation and citation checks for `tools/ucc-safety-contract`.
use super::rust_ast::{parse_prod_rs_files, path_segs, skip_cfg_test_visits, unraw_ident};
use super::{
    collect_rs_files_sorted, gate_json, to_repo_rel, FORBIDDEN_SAFETY_CONTRACT_DEPS,
    SAFETY_CONTRACT_MANIFEST_REL_PATH as MAN, SAFETY_CONTRACT_SRC_REL_PATH,
};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{Expr, ExprStruct, Lit, Member};
use toml_edit::{DocumentMut, Item as TomlItem, TableLike};
const ALLOWED_DEPS: &[&str] = &["serde", "serde_json", "thiserror"];
#[rustfmt::skip]
const DEP_SECTIONS: &[&str] = &["dependencies", "dev-dependencies", "dev_dependencies", "build-dependencies", "build_dependencies"];
const REDIRECT_KEYS: &[&str] = &["path", "git", "package", "registry", "registry-index"];
const FORBIDDEN_MACROS: &[&str] = &["include", "include_str", "include_bytes"];
pub fn collect_contract_rs_files(src_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let nested = src_dir.join(SAFETY_CONTRACT_SRC_REL_PATH);
    let dir = if nested.is_dir() { &nested } else { src_dir };
    let files = collect_rs_files_sorted(dir)?;
    (!files.is_empty())
        .then_some(files)
        .ok_or_else(|| format!("No .rs files in {}", dir.display()))
}
fn has_redirect(item: &TomlItem) -> bool {
    item.as_table_like()
        .is_some_and(|t| REDIRECT_KEYS.iter().any(|k| t.contains_key(k)))
}
fn check_deps(tbl: &dyn TableLike, pfx: &str, out: &mut Vec<String>) {
    for sec in DEP_SECTIONS {
        let deps = tbl.get(sec).and_then(TomlItem::as_table_like);
        for (name, item) in deps.into_iter().flat_map(|d| d.iter()) {
            if !ALLOWED_DEPS.contains(&name.trim()) {
                out.push(format!("{MAN}: forbidden dep `{name}` in `{pfx}{sec}`"));
            }
            if has_redirect(item) {
                out.push(format!("{MAN}: redirect forbidden for `{name}`"));
            }
        }
    }
}
pub fn check_safety_contract_manifest_content(content: &str) -> Vec<String> {
    let Ok(doc) = content.parse::<DocumentMut>() else {
        return vec![format!("{MAN}: TOML parse error")];
    };
    let (root, mut out) = (doc.as_table(), Vec::new());
    for bad in ["patch", "replace", "workspace"] {
        if root.contains_key(bad) {
            out.push(format!("{MAN}: forbidden `{bad}` section"));
        }
    }
    for ps in ["package", "project"] {
        if let Some(pkg) = root.get(ps).and_then(TomlItem::as_table_like) {
            if pkg.get("build").is_some_and(|b| b.as_bool() != Some(false)) {
                out.push(format!("{MAN}: `{ps}.build` forbidden"));
            }
            if pkg.contains_key("workspace") {
                out.push(format!("{MAN}: `{ps}.workspace` forbidden"));
            }
        }
    }
    for k in ["lib", "bin", "test", "example", "bench"] {
        let bad = root.get(k).is_some_and(|it| {
            it.as_table_like().is_some_and(|t| t.contains_key("path"))
                || it
                    .as_array_of_tables()
                    .is_some_and(|a| a.iter().any(|t| t.contains_key("path")))
                || it.as_array().is_some_and(|a| {
                    a.iter()
                        .any(|v| v.as_inline_table().is_some_and(|t| t.contains_key("path")))
                })
        });
        if bad {
            out.push(format!("{MAN}: target `path` in `{k}`"));
        }
    }
    check_deps(root, "", &mut out);
    let tgts = root.get("target").and_then(TomlItem::as_table_like);
    for (cfg, it) in tgts.into_iter().flat_map(|t| t.iter()) {
        if let Some(ct) = it.as_table_like() {
            check_deps(ct, &format!("target.{cfg}."), &mut out);
        }
    }
    out
}
fn parse_contract_files(
    root: &Path,
    v: &mut Vec<String>,
) -> Result<Vec<(String, syn::File)>, String> {
    let rs_files = collect_rs_files_sorted(&root.join(SAFETY_CONTRACT_SRC_REL_PATH))?;
    let mut parsed = Vec::new();
    for (p, res) in parse_prod_rs_files(&rs_files) {
        let rel = to_repo_rel(root, &p);
        match res {
            Ok((_, f)) => parsed.push((rel, f)),
            Err((true, e)) => return Err(format!("Read {rel}: {e}")),
            Err((false, _)) => v.push(format!("{rel}: AST parse error")),
        }
    }
    Ok(parsed)
}
struct IsolationV<'a>(&'a str, &'a mut Vec<String>);
#[rustfmt::skip]
impl<'ast> Visit<'ast> for IsolationV<'_> {
    skip_cfg_test_visits!();
    fn visit_ident(&mut self, id: &'ast syn::Ident) {
        let raw = id.to_string();
        let s = unraw_ident(&raw);
        if s == "FirmwareDisassembly" || FORBIDDEN_SAFETY_CONTRACT_DEPS.iter().any(|f| s.eq_ignore_ascii_case(f)) {
            self.1.push(format!("{}:{}: forbidden `{s}`", self.0, id.span().start().line));
        }
    }
    fn visit_item_use(&mut self, u: &'ast syn::ItemUse) {
        fn has_std_fs(t: &syn::UseTree, after_std: bool) -> bool {
            match t {
                syn::UseTree::Path(p) => { let r = p.ident.to_string(); let s = unraw_ident(&r); (after_std && s == "fs") || has_std_fs(&p.tree, s == "std") }
                syn::UseTree::Name(n) => after_std && unraw_ident(&n.ident.to_string()) == "fs",
                syn::UseTree::Rename(r) => after_std && unraw_ident(&r.ident.to_string()) == "fs",
                syn::UseTree::Group(g) => g.items.iter().any(|x| has_std_fs(x, after_std)),
                syn::UseTree::Glob(_) => false,
            }
        }
        if has_std_fs(&u.tree, false) { self.1.push(format!("{}:{}: forbidden `std::fs`", self.0, u.span().start().line)); }
        visit::visit_item_use(self, u);
    }
    fn visit_path(&mut self, p: &'ast syn::Path) {
        if path_segs(p).windows(2).any(|w| w == ["std", "fs"]) { self.1.push(format!("{}:{}: forbidden `std::fs`", self.0, p.span().start().line)); }
        visit::visit_path(self, p);
    }
    fn visit_item_mod(&mut self, m: &'ast syn::ItemMod) {
        if m.attrs.iter().any(Self::attr_is_path) { self.1.push(format!("{}:{}: forbidden `#[path]`", self.0, m.span().start().line)); }
        visit::visit_item_mod(self, m);
    }
    fn visit_macro(&mut self, m: &'ast syn::Macro) {
        if let Some(last) = m.path.segments.last() {
            let n = last.ident.to_string();
            if FORBIDDEN_MACROS.contains(&unraw_ident(&n)) {
                let ln = last.ident.span().start().line;
                self.1.push(format!("{}:{ln}: forbidden `{n}!`", self.0));
            }
        }
        visit::visit_macro(self, m);
        self.walk_tokens(m.tokens.clone());
    }
}
#[rustfmt::skip]
impl IsolationV<'_> {
    fn tokens_have_path_attr(ts: proc_macro2::TokenStream) -> bool {
        use proc_macro2::TokenTree as T;
        let toks: Vec<_> = ts.into_iter().collect();
        match toks.first() {
            Some(T::Ident(id)) if unraw_ident(&id.to_string()) == "path" => true,
            Some(T::Ident(id)) if unraw_ident(&id.to_string()) == "cfg_attr" => toks.iter().any(|t| matches!(t, T::Group(g) if Self::cfg_attr_has_path(g.stream()))),
            _ => false,
        }
    }
    fn cfg_attr_has_path(ts: proc_macro2::TokenStream) -> bool {
        use proc_macro2::TokenTree as T;
        ts.into_iter().any(|t| match t { T::Ident(id) => unraw_ident(&id.to_string()) == "path", T::Group(g) => Self::cfg_attr_has_path(g.stream()), _ => false })
    }
    fn attr_is_path(a: &syn::Attribute) -> bool {
        a.path().is_ident("path") || (a.path().is_ident("cfg_attr") && matches!(&a.meta, syn::Meta::List(l) if Self::cfg_attr_has_path(l.tokens.clone())))
    }
    fn walk_tokens(&mut self, ts: proc_macro2::TokenStream) {
        use proc_macro2::{Delimiter, TokenTree as T};
        let toks: Vec<_> = ts.into_iter().collect();
        for (i, tt) in toks.iter().enumerate() {
            match tt {
                T::Punct(p) if p.as_char() == '#' => { if let Some(T::Group(g)) = toks.get(i + 1) { if g.delimiter() == Delimiter::Bracket && Self::tokens_have_path_attr(g.stream()) { self.1.push(format!("{}:{}: forbidden `#[path]`", self.0, p.span().start().line)); } } }
                T::Group(g) => self.walk_tokens(g.stream()),
                T::Ident(id) => {
                    self.visit_ident(id);
                    let (raw, ln) = (id.to_string(), id.span().start().line);
                    let s = unraw_ident(&raw);
                    if FORBIDDEN_MACROS.contains(&s) && matches!(toks.get(i + 1), Some(T::Punct(p)) if p.as_char() == '!') {
                        self.1.push(format!("{}:{ln}: forbidden `{raw}!`", self.0));
                    }
                    if s == "std" && matches!((toks.get(i + 1), toks.get(i + 2), toks.get(i + 3)),
                        (Some(T::Punct(a)), Some(T::Punct(b)), Some(T::Ident(n))) if a.as_char() == ':' && b.as_char() == ':' && unraw_ident(&n.to_string()) == "fs") {
                        self.1.push(format!("{}:{ln}: forbidden `std::fs`", self.0));
                    }
                }
                _ => {}
            }
        }
    }
}
pub fn check_safety_contract_isolation(repo_root: &Path) -> Value {
    const R: &str = "SAFETY_CONTRACT_EPISTEMIC_ISOLATION";
    let Ok(manifest) = crate::read_regular_to_string_nofollow(&repo_root.join(MAN)) else {
        return gate_json(R, None, json!([]), Some("Read manifest failed".into()));
    };
    let mut violations = check_safety_contract_manifest_content(&manifest);
    if repo_root
        .join("tools/ucc-safety-contract/build.rs")
        .exists()
    {
        violations.push("tools/ucc-safety-contract/build.rs is forbidden".into());
    }
    match crate::load_toml(&repo_root.join("tools/Cargo.toml")) {
        Err(e) => violations.push(format!("tools/Cargo.toml: {e}")),
        Ok(doc) => {
            let root = doc.as_table();
            for bad in ["patch", "replace"] {
                if root.contains_key(bad) {
                    violations.push(format!("tools/Cargo.toml: forbidden `{bad}` section"));
                }
            }
            let deps = root
                .get("workspace")
                .and_then(TomlItem::as_table_like)
                .and_then(|w| w.get("dependencies"))
                .and_then(TomlItem::as_table_like);
            for (name, it) in deps.into_iter().flat_map(|d| d.iter()) {
                if ALLOWED_DEPS.contains(&name.trim()) && has_redirect(it) {
                    violations.push(format!("tools/Cargo.toml: dep `{name}` redirect forbidden"));
                }
            }
        }
    }
    let files = match parse_contract_files(repo_root, &mut violations) {
        Ok(f) => f,
        Err(e) => return gate_json(R, None, json!([]), Some(e)),
    };
    for (rel, file) in &files {
        IsolationV(rel, &mut violations).visit_file(file);
    }
    gate_json(R, None, json!(violations), None)
}
struct CitationV<'a>(&'a str, usize, &'a mut Vec<String>);
impl<'ast> Visit<'ast> for CitationV<'_> {
    skip_cfg_test_visits!();
    fn visit_expr_struct(&mut self, es: &'ast ExprStruct) {
        let last = es.path.segments.last();
        if last.is_some_and(|s| unraw_ident(&s.ident.to_string()) == "SafetyInvariant") {
            self.1 += 1;
            let cit = es.fields.iter().find(|f| {
                matches!(&f.member, Member::Named(id) if unraw_ident(&id.to_string()) == "citation")
            });
            let ok = cit.is_some_and(|f| {
                matches!(&f.expr, Expr::Lit(el) if matches!(&el.lit, Lit::Str(s) if !s.value().trim().is_empty()))
            });
            if !ok {
                let ln = es.span().start().line;
                self.2.push(format!(
                    "{}:{ln}: SafetyInvariant requires literal `citation`",
                    self.0
                ));
            }
        }
        visit::visit_expr_struct(self, es);
    }
}
pub fn check_safety_contract_citations(repo_root: &Path) -> Value {
    const R: &str = "SAFETY_CONTRACT_CITATIONS";
    let mut violations = Vec::new();
    let files = match parse_contract_files(repo_root, &mut violations) {
        Ok(f) => f,
        Err(e) => return gate_json(R, None, json!([]), Some(e)),
    };
    let mut total = 0usize;
    for (rel, file) in &files {
        let mut v = CitationV(rel, 0, &mut violations);
        v.visit_file(file);
        total += v.1;
    }
    if total == 0 && violations.is_empty() {
        violations.push("No SafetyInvariant literals found".into());
    }
    gate_json(R, None, json!(violations), None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_allows_serde_and_rejects_forbidden_dep() {
        assert!(check_safety_contract_manifest_content(
            "[package]\nname = \"x\"\n[dependencies]\nserde = \"1\"\n"
        )
        .is_empty());
        assert!(!check_safety_contract_manifest_content(
            "[package]\nname = \"x\"\n[dependencies]\nucc-hardware = { path = \"../h\" }\n"
        )
        .is_empty());
    }
}
