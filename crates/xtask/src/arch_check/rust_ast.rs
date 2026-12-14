// SPDX-License-Identifier: GPL-3.0-or-later
//! `syn`-based Rust AST helpers for `#[cfg(test)]` filtering and `NO_HARDCODED_O_NOFOLLOW_OCTAL`.
use super::{collect_rs_files_sorted, gate_json, to_repo_rel};
use proc_macro2::{TokenStream, TokenTree};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::{fs, mem};
use syn::punctuated::Punctuated;
use syn::visit::{self, Visit};
use syn::{Attribute, Expr, ImplItem, Item, Lit, LitInt, Meta, Stmt, Token, TraitItem};
pub(crate) fn unraw_ident(s: &str) -> &str {
    s.strip_prefix("r#").unwrap_or(s)
}
pub(crate) fn path_segs(p: &syn::Path) -> Vec<String> {
    p.segments
        .iter()
        .map(|s| unraw_ident(&s.ident.to_string()).into())
        .collect()
}
pub(crate) fn preprocess_rust_source(raw: &str) -> String {
    let s = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    if s.starts_with("#!") && !s.starts_with("#![") {
        s.split_once('\n').map_or("", |(_, r)| r).into()
    } else {
        s.into()
    }
}
fn is_ident(p: &syn::Path, name: &str) -> bool {
    p.leading_colon.is_none()
        && p.segments.len() == 1
        && unraw_ident(&p.segments[0].ident.to_string()) == name
}
fn meta_is_test(meta: &Meta) -> bool {
    let list =
        |l: &syn::MetaList| l.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated);
    match meta {
        Meta::Path(p) => is_ident(p, "test"),
        Meta::List(l) if is_ident(&l.path, "all") => {
            list(l).is_ok_and(|p| p.iter().any(meta_is_test))
        }
        Meta::List(l) if is_ident(&l.path, "any") => {
            list(l).is_ok_and(|p| !p.is_empty() && p.iter().all(meta_is_test))
        }
        _ => false,
    }
}
pub(crate) fn has_cfg_test_attr(attrs: &[Attribute]) -> bool {
    let is_cfg = |m: &Meta| {
        matches!(m, Meta::List(l) if is_ident(&l.path, "cfg")
            && syn::parse2::<Meta>(l.tokens.clone()).is_ok_and(|x| meta_is_test(&x)))
    };
    attrs.iter().any(|a| {
        is_cfg(&a.meta)
            || matches!(&a.meta, Meta::List(l) if is_ident(&l.path, "cfg_attr")
                && l.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                    .is_ok_and(|p| p.iter().skip(1).any(is_cfg)))
    })
}
#[rustfmt::skip]
pub(crate) fn item_is_cfg_test(i: &Item) -> bool {
    has_cfg_test_attr(match i {
        Item::Const(x) => &x.attrs, Item::Enum(x) => &x.attrs, Item::ExternCrate(x) => &x.attrs,
        Item::Fn(x) => &x.attrs, Item::ForeignMod(x) => &x.attrs, Item::Impl(x) => &x.attrs,
        Item::Macro(x) => &x.attrs, Item::Mod(x) => &x.attrs, Item::Static(x) => &x.attrs,
        Item::Struct(x) => &x.attrs, Item::Trait(x) => &x.attrs, Item::TraitAlias(x) => &x.attrs,
        Item::Type(x) => &x.attrs, Item::Union(x) => &x.attrs, Item::Use(x) => &x.attrs, _ => &[],
    })
}
#[rustfmt::skip]
pub(crate) fn impl_item_is_cfg_test(i: &ImplItem) -> bool {
    has_cfg_test_attr(match i { ImplItem::Const(x) => &x.attrs, ImplItem::Fn(x) => &x.attrs, ImplItem::Type(x) => &x.attrs, ImplItem::Macro(x) => &x.attrs, _ => &[] })
}
#[rustfmt::skip]
pub(crate) fn trait_item_is_cfg_test(i: &TraitItem) -> bool {
    has_cfg_test_attr(match i { TraitItem::Const(x) => &x.attrs, TraitItem::Fn(x) => &x.attrs, TraitItem::Type(x) => &x.attrs, TraitItem::Macro(x) => &x.attrs, _ => &[] })
}
#[rustfmt::skip]
pub(crate) fn stmt_is_cfg_test(s: &Stmt) -> bool {
    match s { Stmt::Local(l) => has_cfg_test_attr(&l.attrs), Stmt::Item(i) => item_is_cfg_test(i), Stmt::Macro(m) => has_cfg_test_attr(&m.attrs), Stmt::Expr(_, _) => false }
}
#[rustfmt::skip]
macro_rules! skip_cfg_test_visits {
    (no_item) => {
        fn visit_impl_item(&mut self, i: &'ast syn::ImplItem) { if !super::rust_ast::impl_item_is_cfg_test(i) { syn::visit::visit_impl_item(self, i); } }
        fn visit_trait_item(&mut self, i: &'ast syn::TraitItem) { if !super::rust_ast::trait_item_is_cfg_test(i) { syn::visit::visit_trait_item(self, i); } }
        fn visit_arm(&mut self, a: &'ast syn::Arm) { if !super::rust_ast::has_cfg_test_attr(&a.attrs) { syn::visit::visit_arm(self, a); } }
        fn visit_stmt(&mut self, s: &'ast syn::Stmt) { if !super::rust_ast::stmt_is_cfg_test(s) { syn::visit::visit_stmt(self, s); } }
    };
    () => {
        fn visit_item(&mut self, i: &'ast syn::Item) { if !super::rust_ast::item_is_cfg_test(i) { syn::visit::visit_item(self, i); } }
        skip_cfg_test_visits!(no_item);
    };
}
pub(crate) use skip_cfg_test_visits;
struct ModV<'a>(
    &'a Path,
    bool,
    &'a mut BTreeSet<PathBuf>,
    &'a mut BTreeSet<PathBuf>,
);
impl<'ast> Visit<'ast> for ModV<'_> {
    fn visit_item_mod(&mut self, m: &'ast syn::ItemMod) {
        let next = self.1 || has_cfg_test_attr(&m.attrs);
        if m.content.is_some() {
            let prev = mem::replace(&mut self.1, next);
            visit::visit_item_mod(self, m);
            self.1 = prev;
            return;
        }
        let parent = self.0.parent().unwrap_or(Path::new(""));
        let name = unraw_ident(&m.ident.to_string()).to_string();
        let pattr = m.attrs.iter().find_map(|a| match &a.meta {
            Meta::NameValue(nv) if is_ident(&nv.path, "path") => match &nv.value {
                Expr::Lit(el) => match &el.lit {
                    Lit::Str(s) => Some(s.value()),
                    _ => None,
                },
                _ => None,
            },
            _ => None,
        });
        let stem = self.0.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let base = if matches!(stem, "lib" | "main" | "mod" | "build") {
            parent.to_path_buf()
        } else {
            parent.join(stem)
        };
        let dst = if next { &mut *self.2 } else { &mut *self.3 };
        let cands = match pattr {
            Some(r) => vec![parent.join(r)],
            None => vec![
                base.join(format!("{name}.rs")),
                base.join(&name).join("mod.rs"),
            ],
        };
        dst.extend(cands.into_iter().filter(|c| c.is_file()));
    }
}
pub(crate) fn collect_cfg_test_only_files(_root: &Path, rs_files: &[PathBuf]) -> BTreeSet<PathBuf> {
    let (mut edges, mut test_only) = (Vec::new(), BTreeSet::new());
    for p in rs_files {
        let raw = fs::read_to_string(p).ok();
        let Some(file) = raw.and_then(|r| syn::parse_file(&preprocess_rust_source(&r)).ok()) else {
            continue;
        };
        if has_cfg_test_attr(&file.attrs) {
            test_only.insert(p.clone());
            continue;
        }
        let (mut t, mut pr) = (BTreeSet::new(), BTreeSet::new());
        ModV(p, false, &mut t, &mut pr).visit_file(&file);
        edges.push((p.clone(), t, pr));
    }
    loop {
        let (mut t_all, mut p_all) = (test_only.clone(), BTreeSet::new());
        for (src, t, pr) in &edges {
            if test_only.contains(src) {
                t_all.extend(t.iter().chain(pr.iter()).cloned());
            } else {
                t_all.extend(t.iter().cloned());
                p_all.extend(pr.iter().cloned());
            }
        }
        let next: BTreeSet<_> = t_all.difference(&p_all).cloned().collect();
        if next == test_only {
            return next;
        }
        test_only = next;
    }
}
struct OctalV<'a>(&'a str, &'a mut Vec<String>);
impl OctalV<'_> {
    fn check(&mut self, s: &str, line: usize) {
        let oct = matches!(s.as_bytes().get(..2), Some(b"0o" | b"0O"));
        let hex =
            self.0.starts_with("crates/") && matches!(s.as_bytes().get(..2), Some(b"0x" | b"0X"));
        let val = (oct || hex).then(|| {
            syn::parse_str::<LitInt>(s)
                .ok()?
                .base10_parse::<u128>()
                .ok()
        });
        if val.flatten() == Some(131_072) {
            self.1
                .push(format!("{}:{line}: hardcoded O_NOFOLLOW `{s}`", self.0));
        }
    }
    fn walk(&mut self, ts: TokenStream) {
        for tt in ts {
            match tt {
                TokenTree::Group(g) => self.walk(g.stream()),
                TokenTree::Literal(l) => self.check(&l.to_string(), l.span().start().line),
                _ => {}
            }
        }
    }
}
impl<'ast> Visit<'ast> for OctalV<'_> {
    skip_cfg_test_visits!();
    fn visit_lit_int(&mut self, lit: &'ast LitInt) {
        self.check(&lit.to_string(), lit.span().start().line);
    }
    fn visit_macro(&mut self, m: &'ast syn::Macro) {
        self.walk(m.tokens.clone());
    }
}
pub fn check_no_hardcoded_o_nofollow_octal(repo_root: &Path) -> Value {
    const R: &str = "NO_HARDCODED_O_NOFOLLOW_OCTAL";
    let err = |n, m| gate_json(R, Some(("files_scanned", n)), json!([]), Some(m));
    let mut rs_files = Vec::new();
    for (dir, req) in [("crates", true), ("kernel", false), ("tools", false)] {
        let p = repo_root.join(dir);
        if !p.exists() && !req {
            continue;
        }
        match collect_rs_files_sorted(&p) {
            Ok(f) => rs_files.extend(f),
            Err(e) => return err(0, e),
        }
    }
    let test_only = collect_cfg_test_only_files(repo_root, &rs_files);
    let (mut n, mut violations) = (0, Vec::new());
    for p in rs_files.iter().filter(|p| !test_only.contains(*p)) {
        let rel = to_repo_rel(repo_root, p);
        let Ok(raw) = fs::read_to_string(p) else {
            return err(n, format!("Read {rel}"));
        };
        n += 1;
        let Ok(file) = syn::parse_file(&preprocess_rust_source(&raw)) else {
            return err(n, format!("{rel}: AST parse error"));
        };
        OctalV(&rel, &mut violations).visit_file(&file);
    }
    gate_json(R, Some(("files_scanned", n)), json!(violations), None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn octal_gate_flags_prod_and_skips_cfg_test() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("crates/demo/src");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("lib.rs"),
            "const X: i32 = 0o400_000;\n#[cfg(test)]\nmod t { const Y: i32 = 0o400000; }\n",
        )
        .unwrap();
        let rep = check_no_hardcoded_o_nofollow_octal(tmp.path());
        assert!(rep["passed"] == false && rep["violations"].as_array().unwrap().len() == 1);
    }
}
