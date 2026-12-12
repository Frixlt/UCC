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
    expr_is_cfg_test, has_cfg_test_attr, impl_item_attrs, item_attrs, stmt_is_cfg_test,
    trait_item_attrs, unraw_ident,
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
            Ok(_) => {
                return clock_err(
                    0,
                    format!("Missing or non-directory CLOCK_HYGIENE target: {target}"),
                );
            }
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
    is_adapter_file: bool,
    in_adapter_impl: bool,
    in_clock_trait: bool,
    is_entrypoint: bool,
    instant_names: BTreeSet<String>,
    real_clock_names: BTreeSet<String>,
    const_clock_names: BTreeSet<String>,
    local_clock_scopes: Vec<BTreeSet<String>>,
    violations: Vec<ClockViolation>,
    recorded_lines: BTreeSet<usize>,
}

impl<'a> ClockHygieneVisitor<'a> {
    fn new(rel: &'a str, lines: &'a [&'a str], is_adapter_file: bool, is_entrypoint: bool) -> Self {
        let mut instant_names = BTreeSet::new();
        instant_names.insert("Instant".to_string());
        let mut real_clock_names = BTreeSet::new();
        real_clock_names.insert("RealClock".to_string());
        Self {
            rel,
            lines,
            is_adapter_file,
            in_adapter_impl: false,
            in_clock_trait: false,
            is_entrypoint,
            instant_names,
            real_clock_names,
            const_clock_names: BTreeSet::new(),
            local_clock_scopes: Vec::new(),
            violations: Vec::new(),
            recorded_lines: BTreeSet::new(),
        }
    }

    fn collect_scope_items_aliases(&mut self, items: &[Item]) {
        loop {
            let before = self.instant_names.len()
                + self.real_clock_names.len()
                + self.const_clock_names.len();
            for item in items {
                if has_cfg_test_attr(item_attrs(item)) {
                    continue;
                }
                match item {
                    Item::Use(u) => self.collect_use_aliases(&u.tree),
                    Item::Type(t) => self.collect_type_alias(t),
                    Item::Const(c) => self.collect_const_clock(&c.ident, &c.ty, &c.expr),
                    Item::Static(s) => self.collect_const_clock(&s.ident, &s.ty, &s.expr),
                    _ => {}
                }
            }
            if self.instant_names.len() + self.real_clock_names.len() + self.const_clock_names.len()
                == before
            {
                break;
            }
        }
    }

    fn collect_const_clock(&mut self, ident: &syn::Ident, ty: &Type, expr: &Expr) {
        if self.type_is_real_clock(ty) || self.expr_is_real_clock(expr) {
            self.const_clock_names.insert(unraw_ident(ident));
        }
    }

    fn collect_file_aliases(&mut self, file: &syn::File) {
        self.collect_scope_items_aliases(&file.items);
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
                let target = unraw_ident(&r.ident);
                let alias = unraw_ident(&r.rename);
                if self.instant_names.contains(&target) {
                    self.instant_names.insert(alias);
                } else if self.real_clock_names.contains(&target) {
                    self.real_clock_names.insert(alias);
                }
            }
            UseTree::Name(_) | UseTree::Glob(_) => {}
        }
    }

    fn collect_type_alias(&mut self, ty_item: &ItemType) {
        if self.type_is_instant(&ty_item.ty) {
            self.instant_names.insert(unraw_ident(&ty_item.ident));
        } else if self.type_is_real_clock(&ty_item.ty) {
            self.real_clock_names.insert(unraw_ident(&ty_item.ident));
        }
    }

    fn type_in_set(ty: &Type, names: &BTreeSet<String>) -> bool {
        match ty {
            Type::Path(tp) => tp.path.segments.last().is_some_and(|seg| {
                let ident = unraw_ident(&seg.ident);
                if names.contains(&ident) {
                    return true;
                }
                if matches!(ident.as_str(), "Arc" | "Box" | "Rc" | "Option" | "Result") {
                    if let syn::PathArguments::AngleBracketed(ab) = &seg.arguments {
                        return ab.args.iter().any(|arg| match arg {
                            syn::GenericArgument::Type(inner) => Self::type_in_set(inner, names),
                            _ => false,
                        });
                    }
                }
                false
            }),
            Type::Reference(r) => Self::type_in_set(&r.elem, names),
            Type::Ptr(p) => Self::type_in_set(&p.elem, names),
            Type::Tuple(t) => t.elems.iter().any(|e| Self::type_in_set(e, names)),
            Type::Array(a) => Self::type_in_set(&a.elem, names),
            Type::Slice(s) => Self::type_in_set(&s.elem, names),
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
        path.segments
            .iter()
            .map(|s| unraw_ident(&s.ident))
            .collect()
    }

    fn is_instant_fn(name: &str) -> bool {
        matches!(name, "now" | "elapsed")
    }

    fn is_real_clock_fn(&self, name: &str) -> bool {
        if self.in_clock_trait && matches!(name, "awake_now_ns" | "boot_time_ns") {
            return false;
        }
        matches!(
            name,
            "now" | "awake_now" | "awake_now_ns" | "boot_time_ns" | "elapsed_since" | "system_time"
        ) || (name == "monotonic_now" && !self.rel.starts_with("crates/ucc-hardware/src/"))
    }

    fn path_is_instant_now(&self, path: &SynPath) -> bool {
        let s = Self::path_segs(path);
        s.len() >= 2
            && Self::is_instant_fn(&s[s.len() - 1])
            && self.instant_names.contains(&s[s.len() - 2])
    }

    fn is_local_real_clock(&self, name: &str) -> bool {
        self.local_clock_scopes
            .last()
            .is_some_and(|sc| sc.contains(name))
    }

    fn expr_is_real_clock(&self, expr: &Expr) -> bool {
        match unwrap_parens(expr) {
            Expr::Path(ep) => {
                let s = Self::path_segs(&ep.path);
                s.last().is_some_and(|last| {
                    self.real_clock_names.contains(last)
                        || self.const_clock_names.contains(last)
                        || (s.len() == 1 && self.is_local_real_clock(last))
                })
            }
            Expr::Struct(es) => es
                .path
                .segments
                .last()
                .is_some_and(|s| self.real_clock_names.contains(&unraw_ident(&s.ident))),
            Expr::Reference(er) => self.expr_is_real_clock(&er.expr),
            Expr::Cast(ec) => self.expr_is_real_clock(&ec.expr),
            Expr::Unary(eu) if matches!(eu.op, syn::UnOp::Deref(_)) => {
                self.expr_is_real_clock(&eu.expr)
            }
            Expr::MethodCall(mc) => {
                let m = unraw_ident(&mc.method);
                mc.args.is_empty()
                    && matches!(
                        m.as_str(),
                        "clone" | "to_owned" | "as_ref" | "borrow" | "deref"
                    )
                    && self.expr_is_real_clock(&mc.receiver)
            }
            Expr::Call(ec) => match unwrap_parens(&ec.func) {
                Expr::Path(fp) => {
                    let s = Self::path_segs(&fp.path);
                    let qself_is_rc_ctor = fp.qself.as_ref().is_some_and(|q| {
                        self.type_is_real_clock(&q.ty)
                            && s.last().is_some_and(|last| {
                                matches!(last.as_str(), "default" | "new" | "clone")
                            })
                    });
                    if qself_is_rc_ctor
                        || (s.len() >= 2
                            && self.real_clock_names.contains(&s[s.len() - 2])
                            && matches!(s[s.len() - 1].as_str(), "default" | "new"))
                    {
                        true
                    } else if s.last().is_some_and(|l| l == "clone") && ec.args.len() == 1 {
                        ec.args.first().is_some_and(|a| self.expr_is_real_clock(a))
                    } else if s.len() >= 2
                        && matches!(s[s.len() - 2].as_str(), "Arc" | "Box" | "Rc")
                        && s[s.len() - 1] == "new"
                        && ec.args.len() == 1
                    {
                        ec.args.first().is_some_and(|a| self.expr_is_real_clock(a))
                    } else {
                        false
                    }
                }
                _ => false,
            },
            _ => false,
        }
    }

    fn bind_pat_names(pat: &Pat, scope: &mut BTreeSet<String>) {
        match pat {
            Pat::Ident(pi) => {
                scope.insert(unraw_ident(&pi.ident));
            }
            Pat::Type(pt) => Self::bind_pat_names(&pt.pat, scope),
            Pat::Reference(pr) => Self::bind_pat_names(&pr.pat, scope),
            _ => {}
        }
    }

    fn remove_pat_names(pat: &Pat, scope: &mut BTreeSet<String>) {
        match pat {
            Pat::Ident(pi) => {
                scope.remove(&unraw_ident(&pi.ident));
            }
            Pat::Type(pt) => Self::remove_pat_names(&pt.pat, scope),
            Pat::Reference(pr) => Self::remove_pat_names(&pr.pat, scope),
            _ => {}
        }
    }

    fn is_allowed_adapter_line(&self, line: usize) -> bool {
        self.in_adapter_impl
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

    fn scan_macro_tokens(&mut self, ts: proc_macro2::TokenStream) {
        let tokens: Vec<proc_macro2::TokenTree> = ts.into_iter().collect();
        for tt in &tokens {
            if let proc_macro2::TokenTree::Group(g) = tt {
                self.scan_macro_tokens(g.stream());
            }
        }
        for i in 0..tokens.len() {
            match &tokens[i] {
                proc_macro2::TokenTree::Ident(id) => {
                    let a = unraw_ident(id);
                    let line = id.span().start().line;
                    let is_path_sep = matches!(
                        tokens.get(i + 1),
                        Some(proc_macro2::TokenTree::Punct(p)) if p.as_char() == ':'
                    ) && matches!(
                        tokens.get(i + 2),
                        Some(proc_macro2::TokenTree::Punct(p)) if p.as_char() == ':'
                    );
                    if is_path_sep {
                        if let Some(proc_macro2::TokenTree::Ident(next)) = tokens.get(i + 3) {
                            let b = unraw_ident(next);
                            if (self.instant_names.contains(&a) && Self::is_instant_fn(&b))
                                || (!self.is_entrypoint
                                    && self.real_clock_names.contains(&a)
                                    && self.is_real_clock_fn(&b))
                            {
                                self.record_violation(line);
                            }
                        }
                    } else if matches!(
                        tokens.get(i + 1),
                        Some(proc_macro2::TokenTree::Punct(p)) if p.as_char() == '.'
                    ) {
                        if let Some(proc_macro2::TokenTree::Ident(next)) = tokens.get(i + 2) {
                            let b = unraw_ident(next);
                            if !self.is_entrypoint
                                && (self.real_clock_names.contains(&a)
                                    || self.const_clock_names.contains(&a)
                                    || self.is_local_real_clock(&a))
                                && matches!(
                                    b.as_str(),
                                    "now"
                                        | "elapsed"
                                        | "elapsed_since"
                                        | "awake_now"
                                        | "boot_time_ns"
                                        | "system_time"
                                )
                            {
                                self.record_violation(next.span().start().line);
                            }
                        }
                    }
                }
                proc_macro2::TokenTree::Punct(p) if p.as_char() == '.' => {
                    if let Some(proc_macro2::TokenTree::Ident(method)) = tokens.get(i + 1) {
                        if unraw_ident(method) == "elapsed"
                            && matches!(
                                tokens.get(i + 2),
                                Some(proc_macro2::TokenTree::Group(g))
                                    if g.delimiter() == proc_macro2::Delimiter::Parenthesis
                                        && g.stream().is_empty()
                            )
                        {
                            self.record_violation(method.span().start().line);
                        }
                    }
                }
                _ => {}
            }
        }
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
        s.len() >= 2
            && self.real_clock_names.contains(&s[s.len() - 2])
            && self.is_real_clock_fn(&s[s.len() - 1])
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
    fn visit_arm(&mut self, arm: &'ast syn::Arm) {
        if !has_cfg_test_attr(&arm.attrs) {
            visit::visit_arm(self, arm);
        }
    }
    fn visit_field_value(&mut self, fv: &'ast syn::FieldValue) {
        if !has_cfg_test_attr(&fv.attrs) {
            visit::visit_field_value(self, fv);
        }
    }
    fn visit_expr(&mut self, expr: &'ast Expr) {
        if !expr_is_cfg_test(expr) {
            visit::visit_expr(self, expr);
        }
    }
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if has_cfg_test_attr(&item.attrs) {
            return;
        }
        let saved_instant = self.instant_names.clone();
        let saved_real_clock = self.real_clock_names.clone();
        let saved_const_clock = self.const_clock_names.clone();
        if let Some((_, inner)) = &item.content {
            self.collect_scope_items_aliases(inner);
        }
        visit::visit_item_mod(self, item);
        self.instant_names = saved_instant;
        self.real_clock_names = saved_real_clock;
        self.const_clock_names = saved_const_clock;
    }
    fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
        if has_cfg_test_attr(&item.attrs) {
            return;
        }
        let prev = self.in_adapter_impl;
        if self.is_adapter_file && impl_is_real_clock_adapter(item) {
            self.in_adapter_impl = true;
        }
        visit::visit_item_impl(self, item);
        self.in_adapter_impl = prev;
    }
    fn visit_item_trait(&mut self, item: &'ast syn::ItemTrait) {
        if has_cfg_test_attr(&item.attrs) {
            return;
        }
        let prev = self.in_clock_trait;
        if self.is_adapter_file && unraw_ident(&item.ident) == "Clock" {
            self.in_clock_trait = true;
        }
        visit::visit_item_trait(self, item);
        self.in_clock_trait = prev;
    }
    fn visit_block(&mut self, block: &'ast syn::Block) {
        let inherited = self.local_clock_scopes.last().cloned().unwrap_or_default();
        self.local_clock_scopes.push(inherited);
        let saved_instant = self.instant_names.clone();
        let saved_real_clock = self.real_clock_names.clone();
        let saved_const_clock = self.const_clock_names.clone();
        loop {
            let before = self.instant_names.len()
                + self.real_clock_names.len()
                + self.const_clock_names.len();
            for stmt in &block.stmts {
                if stmt_is_cfg_test(stmt) {
                    continue;
                }
                if let syn::Stmt::Item(item) = stmt {
                    match item {
                        Item::Use(u) => self.collect_use_aliases(&u.tree),
                        Item::Type(t) => self.collect_type_alias(t),
                        Item::Const(c) => self.collect_const_clock(&c.ident, &c.ty, &c.expr),
                        Item::Static(s) => self.collect_const_clock(&s.ident, &s.ty, &s.expr),
                        _ => {}
                    }
                }
            }
            if self.instant_names.len() + self.real_clock_names.len() + self.const_clock_names.len()
                == before
            {
                break;
            }
        }
        visit::visit_block(self, block);
        self.instant_names = saved_instant;
        self.real_clock_names = saved_real_clock;
        self.const_clock_names = saved_const_clock;
        self.local_clock_scopes.pop();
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
        let mut scope = self.local_clock_scopes.last().cloned().unwrap_or_default();
        for pat in &cl.inputs {
            match pat {
                Pat::Type(pt) if self.type_is_real_clock(&pt.ty) => {
                    Self::bind_pat_names(&pt.pat, &mut scope);
                }
                other => Self::remove_pat_names(other, &mut scope),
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
        visit::visit_local(self, local);
        if let Some(scope) = self.local_clock_scopes.last_mut() {
            if is_clock_init || is_clock_ty {
                Self::bind_pat_names(&local.pat, scope);
            } else {
                Self::remove_pat_names(&local.pat, scope);
            }
        }
    }
    fn visit_expr_path(&mut self, ep: &'ast syn::ExprPath) {
        if has_cfg_test_attr(&ep.attrs) {
            return;
        }
        let last = ep
            .path
            .segments
            .last()
            .map(|s| unraw_ident(&s.ident))
            .unwrap_or_default();
        let is_rc_fn = self.is_real_clock_fn(&last);
        let s = Self::path_segs(&ep.path);
        let bad_rc_static = !self.is_entrypoint
            && s.len() >= 2
            && self.real_clock_names.contains(&s[s.len() - 2])
            && is_rc_fn;
        let bad_qself = ep.qself.as_ref().is_some_and(|q| {
            (Self::is_instant_fn(&last) && self.type_is_instant(&q.ty))
                || (!self.is_entrypoint && is_rc_fn && self.type_is_real_clock(&q.ty))
        });
        if self.path_is_instant_now(&ep.path) || bad_rc_static || bad_qself {
            self.record_violation(ep.span().start().line);
        }
        visit::visit_expr_path(self, ep);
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
                .map(|s| unraw_ident(&s.ident))
                .unwrap_or_default();
            let is_inst = Self::is_instant_fn(&last);
            let is_rc_fn = self.is_real_clock_fn(&last);
            let bad_qself = fp.qself.as_ref().is_some_and(|q| {
                (is_inst && self.type_is_instant(&q.ty))
                    || (!self.is_entrypoint && is_rc_fn && self.type_is_real_clock(&q.ty))
            });
            let bad_arg = !self.is_entrypoint
                && is_rc_fn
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
        let method = unraw_ident(&call.method);
        let is_elapsed = call.args.is_empty() && method == "elapsed";
        let is_rc_method = !self.is_entrypoint
            && self.expr_is_real_clock(&call.receiver)
            && ((call.args.is_empty()
                && matches!(
                    method.as_str(),
                    "now" | "elapsed" | "awake_now" | "boot_time_ns" | "system_time"
                ))
                || (call.args.len() == 1 && method == "elapsed_since"));
        if is_elapsed || is_rc_method {
            self.record_violation(call.method.span().start().line);
        }
        visit::visit_expr_method_call(self, call);
    }
    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.scan_macro_tokens(mac.tokens.clone());
        visit::visit_macro(self, mac);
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

fn impl_is_real_clock_adapter(item: &syn::ItemImpl) -> bool {
    let self_is_real_clock = matches!(
        &*item.self_ty,
        Type::Path(tp)
            if tp.qself.is_none()
                && tp
                    .path
                    .segments
                    .last()
                    .is_some_and(|s| unraw_ident(&s.ident) == "RealClock")
    );
    if !self_is_real_clock {
        return false;
    }
    match &item.trait_ {
        None => true,
        Some((_, trait_path, _)) => trait_path
            .segments
            .last()
            .is_some_and(|s| unraw_ident(&s.ident) == "Clock"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan_snippet(rel: &str, code: &str) -> Vec<ClockViolation> {
        let file = syn::parse_file(code).expect("valid rust snippet");
        let lines: Vec<&str> = code.lines().collect();
        let is_adapter = rel == CLOCK_BOUNDARY_ADAPTER_REL;
        let mut v = ClockHygieneVisitor::new(rel, &lines, is_adapter, false);
        v.collect_file_aliases(&file);
        v.visit_file(&file);
        v.violations
    }

    #[test]
    fn adapter_exemption_is_scoped_to_real_clock_impls() {
        let ok_code = r#"
            pub trait Clock {
                fn awake_now(&self) -> u64 { RealClock::awake_now_ns() }
                fn boot_time_ns(&self) -> u64 { RealClock::boot_time_ns() }
            }
            pub struct RealClock;
            impl RealClock {
                pub fn monotonic_now() -> Instant { Instant::now() }
            }
            impl Clock for RealClock {
                fn now(&self) -> Instant { Instant::now() }
            }
        "#;
        assert!(scan_snippet(CLOCK_BOUNDARY_ADAPTER_REL, ok_code).is_empty());

        let bad_code = r#"
            pub struct Other;
            impl Other {
                pub fn bad() { let _ = Instant::now(); }
            }
        "#;
        let v = scan_snippet(CLOCK_BOUNDARY_ADAPTER_REL, bad_code);
        assert_eq!(v.len(), 1, "{v:?}");
    }

    #[test]
    fn aliases_do_not_leak_between_sibling_mods_or_blocks_and_block_fixpoint_works() {
        let no_leak_mods = r#"
            mod a {
                type MyClk = RealClock;
            }
            mod b {
                struct MyClk;
                impl MyClk { fn now() {} }
                fn f() { MyClk::now(); }
            }
        "#;
        assert!(scan_snippet("crates/ucc-core/src/lib.rs", no_leak_mods).is_empty());

        let no_leak_blocks = r#"
            fn f() {
                {
                    type MyInst = Instant;
                    let _ = 1;
                }
                {
                    struct MyInst;
                    impl MyInst { fn now() {} }
                    MyInst::now();
                }
            }
        "#;
        assert!(scan_snippet("crates/ucc-core/src/lib.rs", no_leak_blocks).is_empty());

        let out_of_order_block = r#"
            fn f() {
                let _ = AliasB::now();
                type AliasB = AliasA;
                type AliasA = Instant;
            }
        "#;
        let v = scan_snippet("crates/ucc-core/src/lib.rs", out_of_order_block);
        assert_eq!(v.len(), 1, "{v:?}");
    }

    #[test]
    fn field_value_cfg_test_is_filtered_and_wrapped_real_clock_detected() {
        let cfg_field = r#"
            struct S { t: u32 }
            fn f() -> S {
                S {
                    #[cfg(test)]
                    t: Instant::now().as_secs(),
                }
            }
        "#;
        assert!(scan_snippet("crates/ucc-core/src/lib.rs", cfg_field).is_empty());

        let wrapped = r#"
            fn f(c: Arc<RealClock>) {
                let _ = c.now();
            }
        "#;
        let v = scan_snippet("crates/ucc-core/src/lib.rs", wrapped);
        assert_eq!(v.len(), 1, "{v:?}");
    }

    #[test]
    fn r2_03_and_r2_06_raw_idents_fn_values_const_static_casts_default_and_clone() {
        let code = r#"
            const CLK: RealClock = RealClock;
            static SCLK: r#RealClock = r#RealClock;

            fn bypasses() {
                let _ = r#Instant::r#now();
                let _f = RealClock::now;
                let _g = <RealClock as Clock>::now;
                let _ = CLK.now();
                let _ = SCLK.r#now();
                let _ = (&RealClock as &dyn Clock).now();
                let _ = <RealClock as Default>::default().now();
                let _ = RealClock.clone().now();
            }
        "#;
        let v = scan_snippet("crates/ucc-core/src/lib.rs", code);
        assert!(
            v.iter()
                .all(|m| !m.snippet.contains("failed parsing")
                    && !m.snippet.contains("failed to parse")),
            "{v:?}"
        );
        assert_eq!(
            v.len(),
            8,
            "expected all 8 bypass lines to be flagged, got: {v:?}"
        );
    }
}
