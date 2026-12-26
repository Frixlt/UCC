// SPDX-License-Identifier: GPL-3.0-or-later
//! `syn`-based `CLOCK_HYGIENE` gate for production crates.
use super::rust_ast::{parse_prod_rs_files, skip_cfg_test_visits, unraw_ident, ParsedRs};
use super::{
    collect_rs_files_sorted, gate_json, to_repo_rel, CLOCK_BOUNDARY_ADAPTER_REL,
    CLOCK_HYGIENE_ALLOW_MARKER, CLOCK_HYGIENE_TARGETS,
};
use serde_json::{json, Value};
use std::{collections::BTreeSet, path::Path};
use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{ExprMethodCall, ExprPath, Item, ItemImpl, UseTree};
pub fn check_clock_hygiene(repo_root: &Path) -> Value {
    check_clock_hygiene_with(repo_root, None)
}
// Checks target directory presence before AST walk.
#[allow(clippy::disallowed_methods)]
pub(crate) fn check_clock_hygiene_with(repo_root: &Path, cached: Option<&[ParsedRs]>) -> Value {
    let g = |n, v, e| gate_json("CLOCK_HYGIENE", Some(("files_scanned", n)), v, e);
    let (mut n, mut violations) = (0usize, Vec::new());
    for target in CLOCK_HYGIENE_TARGETS {
        let dir = repo_root.join(target);
        if !dir.is_dir() {
            return g(n, json!([]), Some(format!("Missing `{target}`")));
        }
        let regular =
            |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| !m.file_type().is_symlink());
        let owned;
        let entries: Vec<&ParsedRs> =
            match cached.filter(|_| regular(&dir) && dir.parent().is_none_or(regular)) {
                Some(all) => all.iter().filter(|(p, _)| p.starts_with(&dir)).collect(),
                None => {
                    let Ok(rs_files) = collect_rs_files_sorted(&dir) else {
                        return g(n, json!([]), Some(format!("Scan `{target}` failed")));
                    };
                    owned = parse_prod_rs_files(&rs_files);
                    owned.iter().collect()
                }
            };
        for (p, res) in entries {
            let rel = to_repo_rel(repo_root, p);
            let (clean, file) = match res {
                Ok(pair) => pair,
                Err((true, _)) => return g(n, json!([]), Some(format!("Read {rel}"))),
                Err((false, _)) => return g(n + 1, json!([]), Some(format!("{rel}: parse error"))),
            };
            n += 1;
            let lines: Vec<&str> = clean.lines().collect();
            #[rustfmt::skip]
            let mut v = ClockVisitor {
                rel: &rel, lines: &lines, is_adapter: rel == CLOCK_BOUNDARY_ADAPTER_REL,
                in_real_clock: false, instants: BTreeSet::from(["Instant".into()]),
                seen: BTreeSet::new(), violations: &mut violations,
            };
            v.precollect(&file.items);
            v.visit_file(file);
        }
    }
    g(n, Value::Array(violations), None)
}
#[rustfmt::skip]
struct ClockVisitor<'a> { rel: &'a str, lines: &'a [&'a str], is_adapter: bool, in_real_clock: bool, instants: BTreeSet<String>, seen: BTreeSet<usize>, violations: &'a mut Vec<Value> }
const CLOCK_HYGIENE_MARKER_FILES: &[&str] = &[
    CLOCK_BOUNDARY_ADAPTER_REL,
    "crates/ucc-core/src/clock.rs",
    "crates/ucc-dbus/src/clock.rs",
];
#[rustfmt::skip]
impl ClockVisitor<'_> {
    fn record(&mut self, line: usize) {
        if self.is_adapter && self.in_real_clock { return; }
        let cur = self.lines.get(line.saturating_sub(1)).copied().unwrap_or("");
        let prev = line.checked_sub(2).and_then(|i| self.lines.get(i)).copied().unwrap_or("");
        if CLOCK_HYGIENE_MARKER_FILES.contains(&self.rel)
            && (cur.contains(CLOCK_HYGIENE_ALLOW_MARKER) || prev.contains(CLOCK_HYGIENE_ALLOW_MARKER))
        {
            return;
        }
        if self.seen.insert(line) { self.violations.push(json!({ "file": self.rel, "line": line, "snippet": cur.trim() })); }
    }
    #[rustfmt::skip]
    fn collect_use(&mut self, t: &UseTree) {
        match t {
            UseTree::Path(p) => self.collect_use(&p.tree),
            UseTree::Group(g) => g.items.iter().for_each(|i| self.collect_use(i)),
            UseTree::Rename(r) => {
                let (os, as_) = (r.ident.to_string(), r.rename.to_string());
                if self.instants.contains(unraw_ident(&os)) { self.instants.insert(unraw_ident(&as_).into()); }
            }
            _ => {}
        }
    }
    fn collect_type(&mut self, t: &syn::ItemType) { if matches!(&*t.ty, syn::Type::Path(tp) if tp.path.segments.last().is_some_and(|x| self.instants.contains(unraw_ident(&x.ident.to_string())))) { self.instants.insert(unraw_ident(&t.ident.to_string()).into()); } }
    #[rustfmt::skip]
    fn precollect(&mut self, items: &[Item]) {
        for i in items {
            if super::rust_ast::item_is_cfg_test(i) { continue; }
            match i {
                Item::Use(u) => self.collect_use(&u.tree),
                Item::Type(t) => self.collect_type(t),
                Item::Mod(m) => if let Some((_, inner)) = &m.content { self.precollect(inner); },
                _ => {}
            }
        }
    }
    #[rustfmt::skip]
    fn walk_tokens(&mut self, ts: proc_macro2::TokenStream) {
        use proc_macro2::{Delimiter, TokenTree as T};
        let toks: Vec<_> = ts.into_iter().collect();
        for (i, tt) in toks.iter().enumerate() {
            match tt {
                T::Group(g) => self.walk_tokens(g.stream()),
                T::Ident(id) => {
                    let s = unraw_ident(&id.to_string()).to_string();
                    if self.instants.contains(&s) && matches!((toks.get(i + 1), toks.get(i + 2), toks.get(i + 3)),
                        (Some(T::Punct(a)), Some(T::Punct(b)), Some(T::Ident(n))) if a.as_char() == ':' && b.as_char() == ':' && unraw_ident(&n.to_string()) == "now") {
                        self.record(id.span().start().line);
                    }
                    if s == "elapsed" && i > 0 && matches!(toks.get(i - 1), Some(T::Punct(p)) if p.as_char() == '.') && matches!(toks.get(i + 1), Some(T::Group(g)) if g.delimiter() == Delimiter::Parenthesis && g.stream().is_empty()) {
                        self.record(id.span().start().line);
                    }
                }
                _ => {}
            }
        }
    }
}
#[rustfmt::skip]
impl<'ast> Visit<'ast> for ClockVisitor<'_> {
    skip_cfg_test_visits!(no_item);
    fn visit_item(&mut self, i: &'ast Item) {
        if super::rust_ast::item_is_cfg_test(i) { return; }
        match i { Item::Use(u) => self.collect_use(&u.tree), Item::Type(t) => self.collect_type(t), _ => {} }
        visit::visit_item(self, i);
    }
    fn visit_item_impl(&mut self, imp: &'ast ItemImpl) {
        let is_rc = matches!(&*imp.self_ty, syn::Type::Path(tp) if tp.path.segments.last().is_some_and(|s| s.ident == "RealClock"));
        let next = self.in_real_clock || is_rc; let prev = std::mem::replace(&mut self.in_real_clock, next);
        visit::visit_item_impl(self, imp);
        self.in_real_clock = prev;
    }
    fn visit_expr_path(&mut self, ep: &'ast ExprPath) {
        let s = &ep.path.segments;
        let last_now = s.last().is_some_and(|x| unraw_ident(&x.ident.to_string()) == "now");
        let direct = s.len() >= 2 && last_now && self.instants.contains(unraw_ident(&s[s.len() - 2].ident.to_string()));
        let qself = last_now && matches!(&ep.qself, Some(q) if matches!(&*q.ty, syn::Type::Path(tp) if tp.path.segments.last().is_some_and(|x| self.instants.contains(unraw_ident(&x.ident.to_string())))));
        if direct || qself { self.record(ep.path.span().start().line); }
        visit::visit_expr_path(self, ep);
    }
    fn visit_expr_method_call(&mut self, mc: &'ast ExprMethodCall) {
        if unraw_ident(&mc.method.to_string()) == "elapsed" && mc.args.is_empty() { self.record(mc.method.span().start().line); }
        visit::visit_expr_method_call(self, mc);
    }
    fn visit_macro(&mut self, m: &'ast syn::Macro) { visit::visit_macro(self, m); self.walk_tokens(m.tokens.clone()); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn clock_hygiene_flags_instant_now_and_skips_cfg_test() {
        let tmp = TempDir::new().unwrap();
        for t in CLOCK_HYGIENE_TARGETS {
            fs::create_dir_all(tmp.path().join(t)).unwrap();
        }
        fs::write(
            tmp.path().join("crates/ucc-core/src/lib.rs"),
            "pub fn f() { let _ = std::time::Instant::now(); }\n#[cfg(test)]\nmod t { fn g() { let _ = std::time::Instant::now(); } }\n",
        )
        .unwrap();
        let rep = check_clock_hygiene(tmp.path());
        assert!(rep["passed"] == false && rep["violations"].as_array().unwrap().len() == 1);
    }
}
