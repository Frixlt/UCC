// SPDX-License-Identifier: GPL-3.0-or-later

//! `syn`-based `CLOCK_HYGIENE` analyzer for production crates.

use std::collections::BTreeSet;
use std::path::Path;

use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{
    Expr, ExprCall, ExprMethodCall, FnArg, Item, ItemFn, ItemType, ItemUse, Local, Pat,
    Path as SynPath, Type, UseTree,
};

use super::rust_ast::{
    has_cfg_test_attr, impl_item_attrs, item_attrs, stmt_is_cfg_test, trait_item_attrs,
};
use super::{
    check_path_no_symlinks, collect_all_rs_files, ClockHygieneReport, ClockViolation,
    CLOCK_BOUNDARY_ADAPTER_REL, CLOCK_HYGIENE_ALLOW_MARKER, CLOCK_HYGIENE_TARGETS,
};

/// Scans production crates in [`CLOCK_HYGIENE_TARGETS`] for direct `Instant::now()`,
/// `.elapsed()`, or non-entrypoint `RealClock` calls using `syn`.
pub fn check_clock_hygiene(repo_root: &Path) -> ClockHygieneReport {
    const RULE: &str = "CLOCK_HYGIENE";
    let mut rs_files = Vec::new();
    for target in CLOCK_HYGIENE_TARGETS {
        match check_path_no_symlinks(repo_root, target) {
            Ok(Some(m)) if m.is_dir() => {
                if let Err(e) = collect_all_rs_files(&repo_root.join(target), None, &mut rs_files) {
                    return clock_err(0, e);
                }
            }
            Ok(_) => {}
            Err(e) => return clock_err(0, e),
        }
    }
    rs_files.sort();
    if rs_files.is_empty() {
        return clock_err(0, "No production .rs files found in CLOCK_HYGIENE_TARGETS");
    }

    let (mut files_scanned, mut violations) = (0usize, Vec::new());
    for path in &rs_files {
        let rel = path
            .strip_prefix(repo_root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let content = match crate::read_regular_to_string_nofollow(path) {
            Ok(c) => c,
            Err(e) => return clock_err(files_scanned, format!("Failed reading {rel}: {e}")),
        };
        files_scanned += 1;
        let Ok(file) = syn::parse_file(&content) else {
            violations.push(ClockViolation {
                file: rel,
                line: 1,
                snippet: "failed parsing Rust AST".into(),
            });
            continue;
        };
        let source_lines: Vec<&str> = content.lines().collect();
        let is_adapter = rel == CLOCK_BOUNDARY_ADAPTER_REL;
        let is_entrypoint = matches!(
            rel.as_str(),
            "crates/uccd/src/main.rs"
                | "crates/uccd/src/orchestrator.rs"
                | "crates/uccd/src/bin/ucc-sleep.rs"
        );
        let mut visitor = ClockHygieneVisitor::new(&rel, &source_lines, is_adapter, is_entrypoint);
        visitor.collect_file_aliases(&file);
        visitor.visit_file(&file);
        violations.extend(visitor.violations);
    }
    ClockHygieneReport {
        rule: RULE,
        passed: violations.is_empty(),
        files_scanned,
        violations,
        error: None,
    }
}

struct ClockHygieneVisitor<'a> {
    rel: &'a str,
    lines: &'a [&'a str],
    is_adapter: bool,
    is_entrypoint: bool,
    instant_names: BTreeSet<String>,
    real_clock_names: BTreeSet<String>,
    local_clock_scopes: Vec<BTreeSet<String>>,
    violations: Vec<ClockViolation>,
    recorded_lines: BTreeSet<usize>,
}

impl<'a> ClockHygieneVisitor<'a> {
    fn new(rel: &'a str, lines: &'a [&'a str], is_adapter: bool, is_entrypoint: bool) -> Self {
        let mut instant_names = BTreeSet::new();
        instant_names.insert("Instant".to_string());
        let mut real_clock_names = BTreeSet::new();
        real_clock_names.insert("RealClock".to_string());
        Self {
            rel,
            lines,
            is_adapter,
            is_entrypoint,
            instant_names,
            real_clock_names,
            local_clock_scopes: Vec::new(),
            violations: Vec::new(),
            recorded_lines: BTreeSet::new(),
        }
    }

    fn collect_items_aliases(&mut self, items: &[Item]) {
        for item in items {
            if has_cfg_test_attr(item_attrs(item)) {
                continue;
            }
            match item {
                Item::Use(u) => self.collect_use_aliases(&u.tree),
                Item::Type(t) => self.collect_type_alias(t),
                Item::Mod(m) => {
                    if let Some((_, inner)) = &m.content {
                        self.collect_items_aliases(inner);
                    }
                }
                _ => {}
            }
        }
    }

    fn collect_file_aliases(&mut self, file: &syn::File) {
        loop {
            let before = self.instant_names.len() + self.real_clock_names.len();
            self.collect_items_aliases(&file.items);
            if self.instant_names.len() + self.real_clock_names.len() == before {
                break;
            }
        }
    }

    fn collect_use_aliases(&mut self, tree: &UseTree) {
        match tree {
            UseTree::Path(p) => self.collect_use_aliases(&p.tree),
            UseTree::Group(g) => {
                for item in &g.items {
                    self.collect_use_aliases(item);
                }
            }
            UseTree::Rename(r) => {
                let target = r.ident.to_string();
                let alias = r.rename.to_string();
                if target == "Instant" {
                    self.instant_names.insert(alias);
                } else if target == "RealClock" {
                    self.real_clock_names.insert(alias);
                }
            }
            UseTree::Name(_) | UseTree::Glob(_) => {}
        }
    }

    fn collect_type_alias(&mut self, ty_item: &ItemType) {
        if self.type_is_instant(&ty_item.ty) {
            self.instant_names.insert(ty_item.ident.to_string());
        } else if self.type_is_real_clock(&ty_item.ty) {
            self.real_clock_names.insert(ty_item.ident.to_string());
        }
    }

    fn type_in_set(ty: &Type, names: &BTreeSet<String>) -> bool {
        match ty {
            Type::Path(tp) => tp
                .path
                .segments
                .last()
                .is_some_and(|s| names.contains(&s.ident.to_string())),
            Type::Reference(r) => Self::type_in_set(&r.elem, names),
            Type::Paren(p) => Self::type_in_set(&p.elem, names),
            Type::Group(g) => Self::type_in_set(&g.elem, names),
            _ => false,
        }
    }

    fn type_is_instant(&self, ty: &Type) -> bool {
        Self::type_in_set(ty, &self.instant_names)
    }

    fn type_is_real_clock(&self, ty: &Type) -> bool {
        Self::type_in_set(ty, &self.real_clock_names)
    }

    fn path_segs(path: &SynPath) -> Vec<String> {
        path.segments.iter().map(|s| s.ident.to_string()).collect()
    }

    fn path_is_instant_now(&self, path: &SynPath) -> bool {
        let s = Self::path_segs(path);
        s.len() >= 2 && s[s.len() - 1] == "now" && self.instant_names.contains(&s[s.len() - 2])
    }

    fn expr_is_real_clock(&self, expr: &Expr) -> bool {
        match unwrap_parens(expr) {
            Expr::Path(ep) => {
                let s = Self::path_segs(&ep.path);
                s.last().is_some_and(|last| {
                    self.real_clock_names.contains(last)
                        || (s.len() == 1
                            && self.local_clock_scopes.iter().any(|sc| sc.contains(last)))
                })
            }
            Expr::Struct(es) => es
                .path
                .segments
                .last()
                .is_some_and(|s| self.real_clock_names.contains(&s.ident.to_string())),
            Expr::Reference(er) => self.expr_is_real_clock(&er.expr),
            Expr::Call(ec) => matches!(unwrap_parens(&ec.func), Expr::Path(fp) if {
                let s = Self::path_segs(&fp.path);
                s.len() >= 2
                    && self.real_clock_names.contains(&s[s.len() - 2])
                    && matches!(s[s.len() - 1].as_str(), "default" | "new")
            }),
            _ => false,
        }
    }

    fn bind_pat_names(pat: &Pat, scope: &mut BTreeSet<String>) {
        match pat {
            Pat::Ident(pi) => {
                scope.insert(pi.ident.to_string());
            }
            Pat::Type(pt) => Self::bind_pat_names(&pt.pat, scope),
            Pat::Reference(pr) => Self::bind_pat_names(&pr.pat, scope),
            _ => {}
        }
    }

    fn is_allowed_adapter_line(&self, line: usize) -> bool {
        self.is_adapter
            || (line > 0
                && [line - 1, line.saturating_sub(2)].into_iter().any(|i| {
                    self.lines
                        .get(i)
                        .is_some_and(|l| l.contains(CLOCK_HYGIENE_ALLOW_MARKER))
                }))
    }

    fn record_violation(&mut self, line: usize) {
        if self.is_allowed_adapter_line(line) || !self.recorded_lines.insert(line) {
            return;
        }
        let snippet = self
            .lines
            .get(line.saturating_sub(1))
            .map(|l| l.trim().to_string())
            .unwrap_or_default();
        self.violations.push(ClockViolation {
            file: self.rel.to_string(),
            line,
            snippet,
        });
    }
}

fn unwrap_parens(mut expr: &Expr) -> &Expr {
    loop {
        match expr {
            Expr::Paren(p) => expr = &p.expr,
            Expr::Group(g) => expr = &g.expr,
            _ => return expr,
        }
    }
}

impl ClockHygieneVisitor<'_> {
    fn push_sig_scope(&mut self, inputs: &syn::punctuated::Punctuated<FnArg, syn::Token![,]>) {
        let mut scope = BTreeSet::new();
        for input in inputs {
            if let FnArg::Typed(pt) = input {
                if self.type_is_real_clock(&pt.ty) {
                    Self::bind_pat_names(&pt.pat, &mut scope);
                }
            }
        }
        self.local_clock_scopes.push(scope);
    }

    fn path_is_real_clock_now(&self, path: &SynPath) -> bool {
        let s = Self::path_segs(path);
        if s.len() < 2 || !self.real_clock_names.contains(&s[s.len() - 2]) {
            return false;
        }
        let last = s[s.len() - 1].as_str();
        last == "now"
            || (last == "monotonic_now" && !self.rel.starts_with("crates/ucc-hardware/src/"))
    }
}

impl<'ast> Visit<'ast> for ClockHygieneVisitor<'_> {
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
    fn visit_stmt(&mut self, stmt: &'ast syn::Stmt) {
        if !stmt_is_cfg_test(stmt) {
            visit::visit_stmt(self, stmt);
        }
    }
    fn visit_item_use(&mut self, item: &'ast ItemUse) {
        if !has_cfg_test_attr(&item.attrs) {
            self.collect_use_aliases(&item.tree);
        }
    }
    fn visit_item_type(&mut self, item: &'ast ItemType) {
        if !has_cfg_test_attr(&item.attrs) {
            self.collect_type_alias(item);
        }
    }
    fn visit_item_fn(&mut self, item: &'ast ItemFn) {
        if has_cfg_test_attr(&item.attrs) {
            return;
        }
        self.push_sig_scope(&item.sig.inputs);
        visit::visit_item_fn(self, item);
        self.local_clock_scopes.pop();
    }
    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        if has_cfg_test_attr(&item.attrs) {
            return;
        }
        self.push_sig_scope(&item.sig.inputs);
        visit::visit_impl_item_fn(self, item);
        self.local_clock_scopes.pop();
    }
    fn visit_trait_item_fn(&mut self, item: &'ast syn::TraitItemFn) {
        if has_cfg_test_attr(&item.attrs) {
            return;
        }
        self.push_sig_scope(&item.sig.inputs);
        visit::visit_trait_item_fn(self, item);
        self.local_clock_scopes.pop();
    }
    fn visit_expr_closure(&mut self, cl: &'ast syn::ExprClosure) {
        if has_cfg_test_attr(&cl.attrs) {
            return;
        }
        let mut scope = BTreeSet::new();
        for pat in &cl.inputs {
            if let Pat::Type(pt) = pat {
                if self.type_is_real_clock(&pt.ty) {
                    Self::bind_pat_names(&pt.pat, &mut scope);
                }
            }
        }
        self.local_clock_scopes.push(scope);
        visit::visit_expr_closure(self, cl);
        self.local_clock_scopes.pop();
    }
    fn visit_local(&mut self, local: &'ast Local) {
        if has_cfg_test_attr(&local.attrs) {
            return;
        }
        let is_clock_init = local
            .init
            .as_ref()
            .is_some_and(|i| self.expr_is_real_clock(&i.expr));
        let is_clock_ty = matches!(&local.pat, Pat::Type(pt) if self.type_is_real_clock(&pt.ty));
        if is_clock_init || is_clock_ty {
            if let Some(scope) = self.local_clock_scopes.last_mut() {
                Self::bind_pat_names(&local.pat, scope);
            }
        }
        visit::visit_local(self, local);
    }
    fn visit_expr_call(&mut self, call: &'ast ExprCall) {
        if has_cfg_test_attr(&call.attrs) {
            return;
        }
        if let Expr::Path(fp) = unwrap_parens(&call.func) {
            let last = fp
                .path
                .segments
                .last()
                .map(|s| s.ident.to_string())
                .unwrap_or_default();
            let is_now = last == "now";
            let is_mono =
                last == "monotonic_now" && !self.rel.starts_with("crates/ucc-hardware/src/");
            let bad_qself = fp.qself.as_ref().is_some_and(|q| {
                (is_now && self.type_is_instant(&q.ty))
                    || (!self.is_entrypoint
                        && (is_now || is_mono)
                        && self.type_is_real_clock(&q.ty))
            });
            let bad_arg = !self.is_entrypoint
                && is_now
                && call
                    .args
                    .first()
                    .is_some_and(|a| self.expr_is_real_clock(a));
            let bad_rc_path = !self.is_entrypoint && self.path_is_real_clock_now(&fp.path);
            if self.path_is_instant_now(&fp.path) || bad_qself || bad_arg || bad_rc_path {
                self.record_violation(call.span().start().line);
            }
        }
        visit::visit_expr_call(self, call);
    }
    fn visit_expr_method_call(&mut self, call: &'ast ExprMethodCall) {
        if has_cfg_test_attr(&call.attrs) {
            return;
        }
        let method = call.method.to_string();
        if call.args.is_empty()
            && (method == "elapsed"
                || (!self.is_entrypoint
                    && method == "now"
                    && self.expr_is_real_clock(&call.receiver)))
        {
            self.record_violation(call.method.span().start().line);
        }
        visit::visit_expr_method_call(self, call);
    }
}

fn clock_err(files_scanned: usize, err: impl Into<String>) -> ClockHygieneReport {
    ClockHygieneReport {
        rule: "CLOCK_HYGIENE",
        passed: false,
        files_scanned,
        violations: Vec::new(),
        error: Some(err.into()),
    }
}
