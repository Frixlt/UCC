// SPDX-License-Identifier: GPL-3.0-or-later

//! `syn`-based `CLOCK_HYGIENE` analyzer for production crates.

use std::collections::BTreeSet;
use std::path::Path;

use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{
    Expr, ExprCall, ExprMethodCall, FnArg, Item, ItemConst, ItemFn, ItemStatic, ItemType, ItemUse,
    Local, Pat, Path as SynPath, Type, UseTree,
};

use super::rust_ast::{
    collect_cfg_test_only_files, expr_is_cfg_test, has_cfg_test_attr, impl_item_attrs, item_attrs,
    normalize_lexical_path, stmt_is_cfg_test, trait_item_attrs, unraw_ident,
};
use super::{
    check_path_no_symlinks, collect_all_rs_files, ClockHygieneReport, ClockViolation,
    CLOCK_BOUNDARY_ADAPTER_REL, CLOCK_HYGIENE_ALLOW_MARKER, CLOCK_HYGIENE_TARGETS,
};

const REAL_CLOCK_METHODS: &[&str] = &[
    "now",
    "awake_now",
    "awake_now_ns",
    "boot_time_ns",
    "boot_id",
    "elapsed_since",
    "system_time",
];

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
    let cfg_test_only = match collect_cfg_test_only_files(&rs_files) {
        Ok(set) => set,
        Err(e) => return clock_err(0, e),
    };

    let (mut files_scanned, mut violations) = (0usize, Vec::new());
    for path in &rs_files {
        if cfg_test_only.contains(&normalize_lexical_path(path)) {
            continue;
        }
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
                | "crates/uccd/src/backend.rs"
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
    self_is_instant: bool,
    self_is_real_clock: bool,
    instant_names: BTreeSet<String>,
    instant_assoc_types: BTreeSet<(String, String)>,
    real_clock_names: BTreeSet<String>,
    real_clock_assoc_types: BTreeSet<(String, String)>,
    const_clock_names: BTreeSet<String>,
    local_clock_scopes: Vec<BTreeSet<String>>,
    local_decl_scopes: Vec<(BTreeSet<String>, bool)>,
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
            self_is_instant: false,
            self_is_real_clock: false,
            instant_names,
            instant_assoc_types: BTreeSet::new(),
            real_clock_names,
            real_clock_assoc_types: BTreeSet::new(),
            const_clock_names: BTreeSet::new(),
            local_clock_scopes: Vec::new(),
            local_decl_scopes: Vec::new(),
            violations: Vec::new(),
            recorded_lines: BTreeSet::new(),
        }
    }

    fn collect_impl_assoc_types(&mut self, item: &syn::ItemImpl) {
        let self_qual = type_head_ident(&item.self_ty);
        let self_is_blanket_or_non_path = self_qual.as_ref().is_none_or(|q| {
            item.generics
                .type_params()
                .any(|tp| unraw_ident(&tp.ident) == *q)
        });
        let trait_qual = if self_is_blanket_or_non_path {
            item.trait_
                .as_ref()
                .and_then(|(_, path, _)| path.segments.last())
                .map(|s| unraw_ident(&s.ident))
        } else {
            None
        };
        let self_is_inst = self.type_is_instant(&item.self_ty);
        let self_is_rc = self.type_is_real_clock(&item.self_ty);
        for ii in &item.items {
            if has_cfg_test_attr(impl_item_attrs(ii)) {
                continue;
            }
            if let syn::ImplItem::Type(t) = ii {
                let assoc = unraw_ident(&t.ident);
                if Self::type_in_set(
                    &t.ty,
                    &self.instant_names,
                    &self.instant_assoc_types,
                    self_is_inst,
                ) {
                    if let Some(q) = &self_qual {
                        self.instant_assoc_types.insert((q.clone(), assoc.clone()));
                    }
                    if let Some(q) = &trait_qual {
                        self.instant_assoc_types.insert((q.clone(), assoc));
                    }
                } else if Self::type_in_set(
                    &t.ty,
                    &self.real_clock_names,
                    &self.real_clock_assoc_types,
                    self_is_rc,
                ) {
                    if let Some(q) = &self_qual {
                        self.real_clock_assoc_types
                            .insert((q.clone(), assoc.clone()));
                    }
                    if let Some(q) = &trait_qual {
                        self.real_clock_assoc_types.insert((q.clone(), assoc));
                    }
                }
            }
        }
    }

    fn collect_scope_items_aliases(&mut self, items: &[Item]) {
        loop {
            let before = self.instant_names.len()
                + self.instant_assoc_types.len()
                + self.real_clock_names.len()
                + self.real_clock_assoc_types.len()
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
                    Item::Impl(imp) => self.collect_impl_assoc_types(imp),
                    _ => {}
                }
            }
            if self.instant_names.len()
                + self.instant_assoc_types.len()
                + self.real_clock_names.len()
                + self.real_clock_assoc_types.len()
                + self.const_clock_names.len()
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
                } else if self.const_clock_names.contains(&target) {
                    self.const_clock_names.insert(alias);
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

    fn name_is_instant(&self, name: &str) -> bool {
        self.instant_names.contains(name) || (self.self_is_instant && name == "Self")
    }

    fn name_is_real_clock(&self, name: &str) -> bool {
        self.real_clock_names.contains(name) || (self.self_is_real_clock && name == "Self")
    }

    fn type_in_set(
        ty: &Type,
        names: &BTreeSet<String>,
        assoc_types: &BTreeSet<(String, String)>,
        self_matches: bool,
    ) -> bool {
        match ty {
            Type::Path(tp) => {
                tp.qself
                    .as_ref()
                    .is_some_and(|q| Self::type_in_set(&q.ty, names, assoc_types, self_matches))
                    || qself_or_path_matches_assoc(tp.qself.as_ref(), &tp.path, assoc_types)
                    || tp.path.segments.last().is_some_and(|seg| {
                        let ident = unraw_ident(&seg.ident);
                        if names.contains(&ident) || (self_matches && ident == "Self") {
                            return true;
                        }
                        if matches!(ident.as_str(), "Arc" | "Box" | "Rc" | "Option" | "Result") {
                            if let syn::PathArguments::AngleBracketed(ab) = &seg.arguments {
                                return ab.args.iter().any(|arg| match arg {
                                    syn::GenericArgument::Type(inner) => {
                                        Self::type_in_set(inner, names, assoc_types, self_matches)
                                    }
                                    _ => false,
                                });
                            }
                        }
                        false
                    })
            }
            Type::Reference(r) => Self::type_in_set(&r.elem, names, assoc_types, self_matches),
            Type::Ptr(p) => Self::type_in_set(&p.elem, names, assoc_types, self_matches),
            Type::Tuple(t) => t
                .elems
                .iter()
                .any(|e| Self::type_in_set(e, names, assoc_types, self_matches)),
            Type::Array(a) => Self::type_in_set(&a.elem, names, assoc_types, self_matches),
            Type::Slice(s) => Self::type_in_set(&s.elem, names, assoc_types, self_matches),
            Type::Paren(p) => Self::type_in_set(&p.elem, names, assoc_types, self_matches),
            Type::Group(g) => Self::type_in_set(&g.elem, names, assoc_types, self_matches),
            _ => false,
        }
    }

    fn type_is_instant(&self, ty: &Type) -> bool {
        Self::type_in_set(
            ty,
            &self.instant_names,
            &self.instant_assoc_types,
            self.self_is_instant,
        )
    }

    fn type_is_real_clock(&self, ty: &Type) -> bool {
        Self::type_in_set(
            ty,
            &self.real_clock_names,
            &self.real_clock_assoc_types,
            self.self_is_real_clock,
        )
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
        if self.in_clock_trait && matches!(name, "awake_now_ns" | "boot_time_ns" | "boot_id") {
            return false;
        }
        REAL_CLOCK_METHODS.contains(&name)
            || (name == "monotonic_now" && !self.rel.starts_with("crates/ucc-hardware/src/"))
    }

    fn path_is_instant_now(&self, path: &SynPath) -> bool {
        let s = Self::path_segs(path);
        s.len() >= 2
            && Self::is_instant_fn(&s[s.len() - 1])
            && (self.name_is_instant(&s[s.len() - 2])
                || (s.len() >= 3
                    && self
                        .instant_assoc_types
                        .contains(&(s[s.len() - 3].clone(), s[s.len() - 2].clone()))))
    }

    fn is_local_real_clock(&self, name: &str) -> bool {
        self.local_clock_scopes
            .last()
            .is_some_and(|sc| sc.contains(name))
    }

    fn block_is_real_clock(&self, block: &syn::Block) -> bool {
        block.stmts.last().is_some_and(
            |stmt| matches!(stmt, syn::Stmt::Expr(e, None) if self.expr_is_real_clock(e)),
        )
    }

    fn expr_is_real_clock(&self, expr: &Expr) -> bool {
        match unwrap_parens(expr) {
            Expr::Path(ep) => {
                qself_or_path_matches_assoc(
                    ep.qself.as_ref(),
                    &ep.path,
                    &self.real_clock_assoc_types,
                ) || {
                    let s = Self::path_segs(&ep.path);
                    s.last().is_some_and(|last| {
                        self.name_is_real_clock(last)
                            || self.const_clock_names.contains(last)
                            || (s.len() == 1 && self.is_local_real_clock(last))
                    })
                }
            }
            Expr::Struct(es) => {
                es.qself
                    .as_ref()
                    .is_some_and(|q| self.type_is_real_clock(&q.ty))
                    || qself_or_path_matches_assoc(
                        es.qself.as_ref(),
                        &es.path,
                        &self.real_clock_assoc_types,
                    )
                    || es
                        .path
                        .segments
                        .last()
                        .is_some_and(|s| self.name_is_real_clock(&unraw_ident(&s.ident)))
            }
            Expr::Reference(er) => self.expr_is_real_clock(&er.expr),
            Expr::Cast(ec) => self.expr_is_real_clock(&ec.expr),
            Expr::Block(eb) => self.block_is_real_clock(&eb.block),
            Expr::Unsafe(eu) => self.block_is_real_clock(&eu.block),
            Expr::Try(et) => self.expr_is_real_clock(&et.expr),
            Expr::If(ei) => {
                self.block_is_real_clock(&ei.then_branch)
                    || ei
                        .else_branch
                        .as_ref()
                        .is_some_and(|(_, e)| self.expr_is_real_clock(e))
            }
            Expr::Match(em) => em
                .arms
                .iter()
                .any(|arm| !has_cfg_test_attr(&arm.attrs) && self.expr_is_real_clock(&arm.body)),
            Expr::Unary(eu) if matches!(eu.op, syn::UnOp::Deref(_)) => {
                self.expr_is_real_clock(&eu.expr)
            }
            Expr::MethodCall(mc) => {
                let m = unraw_ident(&mc.method);
                let is_passthrough = (mc.args.is_empty()
                    && matches!(
                        m.as_str(),
                        "clone"
                            | "to_owned"
                            | "as_ref"
                            | "as_deref"
                            | "borrow"
                            | "deref"
                            | "unwrap"
                    ))
                    || (mc.args.len() == 1 && m == "expect");
                is_passthrough && self.expr_is_real_clock(&mc.receiver)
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
                            && (self.name_is_real_clock(&s[s.len() - 2])
                                || qself_or_path_parent_matches_assoc(
                                    fp.qself.as_ref(),
                                    &fp.path,
                                    &self.real_clock_assoc_types,
                                ))
                            && matches!(s[s.len() - 1].as_str(), "default" | "new"))
                    {
                        true
                    } else if s
                        .last()
                        .is_some_and(|l| matches!(l.as_str(), "clone" | "Some" | "Ok"))
                        && ec.args.len() == 1
                    {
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
                if let Some((_, sub)) = &pi.subpat {
                    Self::bind_pat_names(sub, scope);
                }
            }
            Pat::Type(pt) => Self::bind_pat_names(&pt.pat, scope),
            Pat::Reference(pr) => Self::bind_pat_names(&pr.pat, scope),
            Pat::Paren(pp) => Self::bind_pat_names(&pp.pat, scope),
            Pat::Tuple(pt) => {
                for elem in &pt.elems {
                    Self::bind_pat_names(elem, scope);
                }
            }
            Pat::Slice(ps) => {
                for elem in &ps.elems {
                    Self::bind_pat_names(elem, scope);
                }
            }
            Pat::TupleStruct(pts) => {
                for elem in &pts.elems {
                    Self::bind_pat_names(elem, scope);
                }
            }
            Pat::Struct(ps) => {
                for field in &ps.fields {
                    Self::bind_pat_names(&field.pat, scope);
                }
            }
            Pat::Or(po) => {
                for case in &po.cases {
                    Self::bind_pat_names(case, scope);
                }
            }
            _ => {}
        }
    }

    fn remove_pat_names(pat: &Pat, scope: &mut BTreeSet<String>) {
        match pat {
            Pat::Ident(pi) => {
                scope.remove(&unraw_ident(&pi.ident));
                if let Some((_, sub)) = &pi.subpat {
                    Self::remove_pat_names(sub, scope);
                }
            }
            Pat::Type(pt) => Self::remove_pat_names(&pt.pat, scope),
            Pat::Reference(pr) => Self::remove_pat_names(&pr.pat, scope),
            Pat::Paren(pp) => Self::remove_pat_names(&pp.pat, scope),
            Pat::Tuple(pt) => {
                for elem in &pt.elems {
                    Self::remove_pat_names(elem, scope);
                }
            }
            Pat::Slice(ps) => {
                for elem in &ps.elems {
                    Self::remove_pat_names(elem, scope);
                }
            }
            Pat::TupleStruct(pts) => {
                for elem in &pts.elems {
                    Self::remove_pat_names(elem, scope);
                }
            }
            Pat::Struct(ps) => {
                for field in &ps.fields {
                    Self::remove_pat_names(&field.pat, scope);
                }
            }
            Pat::Or(po) => {
                for case in &po.cases {
                    Self::remove_pat_names(case, scope);
                }
            }
            _ => {}
        }
    }

    fn bind_typed_pat(&self, pat: &Pat, ty: &Type, scope: &mut BTreeSet<String>) {
        let ty = unwrap_type_parens(ty);
        match (pat, ty) {
            (Pat::Paren(pp), _) => self.bind_typed_pat(&pp.pat, ty, scope),
            (Pat::Type(pt), _) => self.bind_typed_pat(&pt.pat, &pt.ty, scope),
            (Pat::Ident(pi), _) => {
                if self.type_is_real_clock(ty) {
                    scope.insert(unraw_ident(&pi.ident));
                }
                if let Some((_, sub)) = &pi.subpat {
                    self.bind_typed_pat(sub, ty, scope);
                }
            }
            (Pat::Reference(pr), Type::Reference(tr)) => {
                self.bind_typed_pat(&pr.pat, &tr.elem, scope);
            }
            (Pat::Reference(pr), _) => self.bind_typed_pat(&pr.pat, ty, scope),
            (Pat::Tuple(pt), Type::Tuple(tt)) => {
                for (elem_pat, elem_ty) in pt.elems.iter().zip(tt.elems.iter()) {
                    self.bind_typed_pat(elem_pat, elem_ty, scope);
                }
            }
            (Pat::Slice(ps), Type::Array(ta)) => {
                for elem_pat in &ps.elems {
                    self.bind_typed_pat(elem_pat, &ta.elem, scope);
                }
            }
            (Pat::Slice(ps), Type::Slice(ts)) => {
                for elem_pat in &ps.elems {
                    self.bind_typed_pat(elem_pat, &ts.elem, scope);
                }
            }
            (Pat::Struct(ps), _) => {
                if self.type_is_real_clock(ty) {
                    for field in &ps.fields {
                        Self::bind_pat_names(&field.pat, scope);
                    }
                }
            }
            _ => {
                if self.type_is_real_clock(ty) {
                    Self::bind_pat_names(pat, scope);
                }
            }
        }
    }

    fn bind_expr_pat(&self, pat: &Pat, expr: &Expr, scope: &mut BTreeSet<String>) {
        let expr = unwrap_parens(expr);
        match (pat, expr) {
            (Pat::Paren(pp), _) => self.bind_expr_pat(&pp.pat, expr, scope),
            (Pat::Type(pt), _) => self.bind_expr_pat(&pt.pat, expr, scope),
            (Pat::Ident(pi), _) => {
                if self.expr_is_real_clock(expr) {
                    scope.insert(unraw_ident(&pi.ident));
                }
                if let Some((_, sub)) = &pi.subpat {
                    self.bind_expr_pat(sub, expr, scope);
                }
            }
            (Pat::Reference(pr), Expr::Reference(er)) => {
                self.bind_expr_pat(&pr.pat, &er.expr, scope);
            }
            (Pat::Reference(pr), _) => self.bind_expr_pat(&pr.pat, expr, scope),
            (Pat::Tuple(pt), Expr::Tuple(et)) => {
                for (elem_pat, elem_expr) in pt.elems.iter().zip(et.elems.iter()) {
                    self.bind_expr_pat(elem_pat, elem_expr, scope);
                }
            }
            (Pat::TupleStruct(pts), Expr::Call(ec)) => {
                for (elem_pat, elem_expr) in pts.elems.iter().zip(ec.args.iter()) {
                    self.bind_expr_pat(elem_pat, elem_expr, scope);
                }
            }
            (Pat::Struct(ps), Expr::Struct(es)) => {
                for field_pat in &ps.fields {
                    if let Some(fv) = es.fields.iter().find(|fv| {
                        !has_cfg_test_attr(&fv.attrs)
                            && members_equal(&field_pat.member, &fv.member)
                    }) {
                        self.bind_expr_pat(&field_pat.pat, &fv.expr, scope);
                    }
                }
            }
            (Pat::Or(po), _) => {
                for case in &po.cases {
                    self.bind_expr_pat(case, expr, scope);
                }
            }
            (Pat::Slice(ps), Expr::Array(ea)) => {
                for (elem_pat, elem_expr) in ps.elems.iter().zip(ea.elems.iter()) {
                    self.bind_expr_pat(elem_pat, elem_expr, scope);
                }
            }
            (Pat::Slice(ps), Expr::Repeat(er)) => {
                if self.expr_is_real_clock(&er.expr) {
                    for elem_pat in &ps.elems {
                        Self::bind_pat_names(elem_pat, scope);
                    }
                }
            }
            _ => {
                if self.expr_is_real_clock(expr) {
                    Self::bind_pat_names(pat, scope);
                }
            }
        }
    }

    fn bind_cond_lets(&self, cond: &Expr, scope: &mut BTreeSet<String>) {
        match unwrap_parens(cond) {
            Expr::Let(el) => {
                Self::remove_pat_names(&el.pat, scope);
                self.bind_expr_pat(&el.pat, &el.expr, scope);
            }
            Expr::Binary(eb) if matches!(eb.op, syn::BinOp::And(_)) => {
                self.bind_cond_lets(&eb.left, scope);
                self.bind_cond_lets(&eb.right, scope);
            }
            _ => {}
        }
    }

    fn collect_cond_let_names(cond: &Expr, decls: &mut BTreeSet<String>) {
        match unwrap_parens(cond) {
            Expr::Let(el) => Self::bind_pat_names(&el.pat, decls),
            Expr::Binary(eb) if matches!(eb.op, syn::BinOp::And(_)) => {
                Self::collect_cond_let_names(&eb.left, decls);
                Self::collect_cond_let_names(&eb.right, decls);
            }
            _ => {}
        }
    }

    fn bind_for_iter_pat(&self, pat: &Pat, iter_expr: &Expr, scope: &mut BTreeSet<String>) {
        match unwrap_parens(iter_expr) {
            Expr::Array(ea) => {
                for elem in &ea.elems {
                    self.bind_expr_pat(pat, elem, scope);
                }
            }
            Expr::Repeat(er) => {
                self.bind_expr_pat(pat, &er.expr, scope);
            }
            Expr::Reference(er) => {
                self.bind_for_iter_pat(pat, &er.expr, scope);
            }
            Expr::MethodCall(mc)
                if mc.args.is_empty()
                    && matches!(
                        unraw_ident(&mc.method).as_str(),
                        "iter" | "into_iter" | "iter_mut"
                    ) =>
            {
                self.bind_for_iter_pat(pat, &mc.receiver, scope);
            }
            other => {
                if self.expr_is_real_clock(other) {
                    Self::bind_pat_names(pat, scope);
                }
            }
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
        if let Ok(expr) = syn::parse2::<Expr>(ts.clone()) {
            self.visit_expr(&expr);
            return;
        }
        if let Ok(exprs) = syn::parse::Parser::parse2(
            syn::punctuated::Punctuated::<Expr, syn::Token![,]>::parse_terminated,
            ts.clone(),
        ) {
            for expr in &exprs {
                self.visit_expr(expr);
            }
            return;
        }
        if let Ok(stmts) = syn::parse::Parser::parse2(syn::Block::parse_within, ts.clone()) {
            let block = syn::Block {
                brace_token: syn::token::Brace::default(),
                stmts,
            };
            self.visit_block(&block);
            return;
        }
        if let Ok(file) = syn::parse2::<syn::File>(ts.clone()) {
            let saved_instant = self.instant_names.clone();
            let saved_instant_assoc = self.instant_assoc_types.clone();
            let saved_real_clock = self.real_clock_names.clone();
            let saved_real_clock_assoc = self.real_clock_assoc_types.clone();
            let saved_const_clock = self.const_clock_names.clone();
            if !has_cfg_test_attr(&file.attrs) {
                self.collect_file_aliases(&file);
                self.visit_file(&file);
            }
            self.instant_names = saved_instant;
            self.instant_assoc_types = saved_instant_assoc;
            self.real_clock_names = saved_real_clock;
            self.real_clock_assoc_types = saved_real_clock_assoc;
            self.const_clock_names = saved_const_clock;
            return;
        }

        let tokens: Vec<proc_macro2::TokenTree> = ts.into_iter().collect();
        let saved_instant = self.instant_names.clone();
        let saved_real_clock = self.real_clock_names.clone();
        let saved_const_clock = self.const_clock_names.clone();

        let mut i = 0usize;
        while i < tokens.len() {
            if let Some(next_i) = self.try_parse_macro_item(&tokens, i) {
                i = next_i;
                continue;
            }
            if let Some(delim_len) = macro_delim_len(&tokens, i) {
                i += delim_len;
                continue;
            }
            let start = i;
            let mut angle_depth = 0usize;
            let mut skipped_delim_in_angles = false;
            while i < tokens.len() {
                if matches!(
                    &tokens[i],
                    proc_macro2::TokenTree::Punct(p) if p.as_char() == ';'
                ) {
                    break;
                }
                let is_delim = macro_delim_len(&tokens, i).is_some()
                    || (i != start && is_macro_item_start(&tokens, i));
                if angle_depth == 0 && is_delim {
                    break;
                }
                if angle_depth > 0 && is_delim {
                    skipped_delim_in_angles = true;
                }
                if has_matching_angle_gt(&tokens, i) {
                    angle_depth += 1;
                } else if is_angle_gt(&tokens, i) {
                    angle_depth = angle_depth.saturating_sub(1);
                }
                i += 1;
            }
            let slice = &tokens[start..i];
            let slice_ts: proc_macro2::TokenStream = slice.iter().cloned().collect();
            let mut parsed = false;
            if let Ok(expr) = syn::parse2::<Expr>(slice_ts) {
                self.visit_expr(&expr);
                parsed = true;
            } else if let Some(colon_pos) = find_top_level_single_colon(slice) {
                let rhs_ts: proc_macro2::TokenStream =
                    slice[colon_pos + 1..].iter().cloned().collect();
                if let Ok(rhs_expr) = syn::parse2::<Expr>(rhs_ts) {
                    let lhs = &slice[..colon_pos];
                    if !lhs.is_empty() {
                        let lhs_ts: proc_macro2::TokenStream = lhs.iter().cloned().collect();
                        if let Ok(lhs_expr) = syn::parse2::<Expr>(lhs_ts) {
                            self.visit_expr(&lhs_expr);
                        } else {
                            self.scan_macro_tokens_fallback(lhs);
                        }
                    }
                    self.visit_expr(&rhs_expr);
                    parsed = true;
                }
            }
            if !parsed {
                if skipped_delim_in_angles {
                    self.scan_macro_slice_flat_exprs(slice);
                }
                self.scan_macro_tokens_fallback(slice);
            }
        }

        self.instant_names = saved_instant;
        self.real_clock_names = saved_real_clock;
        self.const_clock_names = saved_const_clock;
    }

    fn scan_macro_slice_flat_exprs(&mut self, slice: &[proc_macro2::TokenTree]) {
        let mut j = 0usize;
        while j < slice.len() {
            if let Some(delim_len) = macro_delim_len(slice, j) {
                j += delim_len;
                continue;
            }
            let sub_start = j;
            while j < slice.len() {
                if macro_delim_len(slice, j).is_some()
                    || (j != sub_start && is_macro_item_start(slice, j))
                {
                    break;
                }
                j += 1;
            }
            let sub_slice = &slice[sub_start..j];
            let sub_ts: proc_macro2::TokenStream = sub_slice.iter().cloned().collect();
            if let Ok(expr) = syn::parse2::<Expr>(sub_ts) {
                self.visit_expr(&expr);
            } else if let Some(colon_pos) = find_top_level_single_colon(sub_slice) {
                let rhs_ts: proc_macro2::TokenStream =
                    sub_slice[colon_pos + 1..].iter().cloned().collect();
                if let Ok(rhs_expr) = syn::parse2::<Expr>(rhs_ts) {
                    let lhs = &sub_slice[..colon_pos];
                    if !lhs.is_empty() {
                        let lhs_ts: proc_macro2::TokenStream = lhs.iter().cloned().collect();
                        if let Ok(lhs_expr) = syn::parse2::<Expr>(lhs_ts) {
                            self.visit_expr(&lhs_expr);
                        }
                    }
                    self.visit_expr(&rhs_expr);
                }
            }
        }
    }

    fn try_parse_macro_item(
        &mut self,
        tokens: &[proc_macro2::TokenTree],
        i: usize,
    ) -> Option<usize> {
        let mut kw_idx = i;
        if let Some(proc_macro2::TokenTree::Ident(id)) = tokens.get(kw_idx) {
            if unraw_ident(id) == "pub" {
                kw_idx += 1;
                if matches!(
                    tokens.get(kw_idx),
                    Some(proc_macro2::TokenTree::Group(g))
                        if g.delimiter() == proc_macro2::Delimiter::Parenthesis
                ) {
                    kw_idx += 1;
                }
            }
        }
        let proc_macro2::TokenTree::Ident(kw) = tokens.get(kw_idx)? else {
            return None;
        };
        let kw_str = unraw_ident(kw);
        if !matches!(kw_str.as_str(), "use" | "type" | "const" | "static") {
            return None;
        }
        let semi_rel = tokens[kw_idx..]
            .iter()
            .position(|t| matches!(t, proc_macro2::TokenTree::Punct(p) if p.as_char() == ';'))?;
        let end = kw_idx + semi_rel;
        let slice_ts: proc_macro2::TokenStream = tokens[i..=end].iter().cloned().collect();
        match kw_str.as_str() {
            "use" => {
                let item = syn::parse2::<ItemUse>(slice_ts).ok()?;
                if !has_cfg_test_attr(&item.attrs) {
                    self.collect_use_aliases(&item.tree);
                    self.visit_item_use(&item);
                }
            }
            "type" => {
                let item = syn::parse2::<ItemType>(slice_ts).ok()?;
                if !has_cfg_test_attr(&item.attrs) {
                    self.collect_type_alias(&item);
                    self.visit_item_type(&item);
                }
            }
            "const" => {
                let item = syn::parse2::<ItemConst>(slice_ts).ok()?;
                if !has_cfg_test_attr(&item.attrs) {
                    self.collect_const_clock(&item.ident, &item.ty, &item.expr);
                    self.visit_item_const(&item);
                }
            }
            "static" => {
                let item = syn::parse2::<ItemStatic>(slice_ts).ok()?;
                if !has_cfg_test_attr(&item.attrs) {
                    self.collect_const_clock(&item.ident, &item.ty, &item.expr);
                    self.visit_item_static(&item);
                }
            }
            _ => return None,
        }
        Some(end + 1)
    }

    fn collect_angle_group_idents(
        &self,
        ts: proc_macro2::TokenStream,
        has_instant: &mut bool,
        has_real_clock: &mut bool,
        inner_idents: &mut Vec<String>,
    ) {
        for tt in ts {
            match tt {
                proc_macro2::TokenTree::Ident(inner) => {
                    let name = unraw_ident(&inner);
                    if self.name_is_instant(&name) {
                        *has_instant = true;
                    }
                    if self.name_is_real_clock(&name) {
                        *has_real_clock = true;
                    }
                    inner_idents.push(name);
                }
                proc_macro2::TokenTree::Group(g) => {
                    self.collect_angle_group_idents(
                        g.stream(),
                        has_instant,
                        has_real_clock,
                        inner_idents,
                    );
                }
                _ => {}
            }
        }
    }

    fn scan_macro_tokens_fallback(&mut self, tokens: &[proc_macro2::TokenTree]) {
        for tt in tokens {
            if let proc_macro2::TokenTree::Group(g) = tt {
                self.scan_macro_tokens(g.stream());
            }
        }
        for i in 0..tokens.len() {
            match &tokens[i] {
                proc_macro2::TokenTree::Ident(id) => {
                    let a = unraw_ident(id);
                    let line = id.span().start().line;
                    if is_path_sep_at(tokens, i + 1) {
                        if let Some(proc_macro2::TokenTree::Ident(next)) = tokens.get(i + 3) {
                            let b = unraw_ident(next);
                            let prev_qual = if i >= 3 && is_path_sep_at(tokens, i - 2) {
                                if let proc_macro2::TokenTree::Ident(qual) = &tokens[i - 3] {
                                    Some(unraw_ident(qual))
                                } else {
                                    None
                                }
                            } else {
                                None
                            };
                            let is_instant = self.name_is_instant(&a)
                                || prev_qual.as_ref().is_some_and(|q| {
                                    self.instant_assoc_types.contains(&(q.clone(), a.clone()))
                                });
                            let is_real_clock = self.name_is_real_clock(&a)
                                || prev_qual.as_ref().is_some_and(|q| {
                                    self.real_clock_assoc_types
                                        .contains(&(q.clone(), a.clone()))
                                });
                            if (is_instant && Self::is_instant_fn(&b))
                                || (!self.is_entrypoint
                                    && is_real_clock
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
                                && (self.name_is_real_clock(&a)
                                    || self.const_clock_names.contains(&a)
                                    || self.is_local_real_clock(&a))
                                && (b == "elapsed" || REAL_CLOCK_METHODS.contains(&b.as_str()))
                            {
                                self.record_violation(next.span().start().line);
                            }
                        }
                    }
                }
                proc_macro2::TokenTree::Punct(p)
                    if p.as_char() == '>' && !super::rust_ast::is_arrow_gt(tokens, i) =>
                {
                    if is_path_sep_at(tokens, i + 1) {
                        if let Some(proc_macro2::TokenTree::Ident(next)) = tokens.get(i + 3) {
                            let b = unraw_ident(next);
                            let mut depth = 1usize;
                            let mut has_instant = false;
                            let mut has_real_clock = false;
                            let mut inner_idents = Vec::new();
                            for (prev_idx, prev) in tokens[..i].iter().enumerate().rev() {
                                match prev {
                                    proc_macro2::TokenTree::Punct(q)
                                        if q.as_char() == '>'
                                            && !super::rust_ast::is_arrow_gt(tokens, prev_idx) =>
                                    {
                                        depth += 1;
                                    }
                                    proc_macro2::TokenTree::Punct(q) if q.as_char() == '<' => {
                                        depth -= 1;
                                        if depth == 0 {
                                            break;
                                        }
                                    }
                                    proc_macro2::TokenTree::Ident(inner) => {
                                        let name = unraw_ident(inner);
                                        if self.name_is_instant(&name) {
                                            has_instant = true;
                                        }
                                        if self.name_is_real_clock(&name) {
                                            has_real_clock = true;
                                        }
                                        inner_idents.push(name);
                                    }
                                    proc_macro2::TokenTree::Group(g) => {
                                        self.collect_angle_group_idents(
                                            g.stream(),
                                            &mut has_instant,
                                            &mut has_real_clock,
                                            &mut inner_idents,
                                        );
                                    }
                                    _ => {}
                                }
                            }
                            if depth == 0 {
                                for (idx_a, assoc) in inner_idents.iter().enumerate() {
                                    for qual in &inner_idents[idx_a + 1..] {
                                        if self
                                            .instant_assoc_types
                                            .contains(&(qual.clone(), assoc.clone()))
                                        {
                                            has_instant = true;
                                        }
                                        if self
                                            .real_clock_assoc_types
                                            .contains(&(qual.clone(), assoc.clone()))
                                        {
                                            has_real_clock = true;
                                        }
                                    }
                                }
                                if (has_instant && Self::is_instant_fn(&b))
                                    || (!self.is_entrypoint
                                        && has_real_clock
                                        && self.is_real_clock_fn(&b))
                                {
                                    self.record_violation(next.span().start().line);
                                }
                                if is_path_sep_at(tokens, i + 4) {
                                    if let Some(proc_macro2::TokenTree::Ident(fn_ident)) =
                                        tokens.get(i + 6)
                                    {
                                        let fn_name = unraw_ident(fn_ident);
                                        let assoc_is_instant = inner_idents.iter().any(|q| {
                                            self.instant_assoc_types
                                                .contains(&(q.clone(), b.clone()))
                                        });
                                        let assoc_is_real_clock = inner_idents.iter().any(|q| {
                                            self.real_clock_assoc_types
                                                .contains(&(q.clone(), b.clone()))
                                        });
                                        if (assoc_is_instant && Self::is_instant_fn(&fn_name))
                                            || (!self.is_entrypoint
                                                && assoc_is_real_clock
                                                && self.is_real_clock_fn(&fn_name))
                                        {
                                            self.record_violation(fn_ident.span().start().line);
                                        }
                                    }
                                }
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

fn is_macro_item_start(tokens: &[proc_macro2::TokenTree], i: usize) -> bool {
    let mut kw_idx = i;
    if let Some(proc_macro2::TokenTree::Ident(id)) = tokens.get(kw_idx) {
        if unraw_ident(id) == "pub" {
            kw_idx += 1;
            if matches!(
                tokens.get(kw_idx),
                Some(proc_macro2::TokenTree::Group(g))
                    if g.delimiter() == proc_macro2::Delimiter::Parenthesis
            ) {
                kw_idx += 1;
            }
        }
    }
    let Some(proc_macro2::TokenTree::Ident(kw)) = tokens.get(kw_idx) else {
        return false;
    };
    matches!(
        unraw_ident(kw).as_str(),
        "use" | "type" | "const" | "static"
    ) && tokens[kw_idx..]
        .iter()
        .any(|t| matches!(t, proc_macro2::TokenTree::Punct(p) if p.as_char() == ';'))
}

fn type_head_ident(ty: &Type) -> Option<String> {
    match ty {
        Type::Path(tp) => tp.path.segments.last().map(|s| unraw_ident(&s.ident)),
        Type::Paren(p) => type_head_ident(&p.elem),
        Type::Group(g) => type_head_ident(&g.elem),
        Type::Reference(r) => type_head_ident(&r.elem),
        _ => None,
    }
}

fn qself_or_path_matches_assoc(
    qself: Option<&syn::QSelf>,
    path: &SynPath,
    assoc_types: &BTreeSet<(String, String)>,
) -> bool {
    let Some(last_seg) = path.segments.last() else {
        return false;
    };
    let assoc = unraw_ident(&last_seg.ident);
    if let Some(q) = qself {
        if let Some(self_qual) = type_head_ident(&q.ty) {
            if assoc_types.contains(&(self_qual, assoc.clone())) {
                return true;
            }
        }
        if q.position > 0 {
            if let Some(trait_seg) = path.segments.iter().nth(q.position - 1) {
                let trait_qual = unraw_ident(&trait_seg.ident);
                if assoc_types.contains(&(trait_qual, assoc)) {
                    return true;
                }
            }
        }
        false
    } else if path.segments.len() >= 2 {
        let qual = unraw_ident(&path.segments[path.segments.len() - 2].ident);
        assoc_types.contains(&(qual, assoc))
    } else {
        false
    }
}

fn qself_or_path_parent_matches_assoc(
    qself: Option<&syn::QSelf>,
    path: &SynPath,
    assoc_types: &BTreeSet<(String, String)>,
) -> bool {
    if path.segments.len() < 2 {
        return false;
    }
    let parent_idx = path.segments.len() - 2;
    let assoc = unraw_ident(&path.segments[parent_idx].ident);
    if let Some(q) = qself {
        if parent_idx < q.position {
            return false;
        }
        if let Some(self_qual) = type_head_ident(&q.ty) {
            if assoc_types.contains(&(self_qual, assoc.clone())) {
                return true;
            }
        }
        if q.position > 0 {
            if let Some(trait_seg) = path.segments.iter().nth(q.position - 1) {
                let trait_qual = unraw_ident(&trait_seg.ident);
                if assoc_types.contains(&(trait_qual, assoc)) {
                    return true;
                }
            }
        }
        false
    } else if path.segments.len() >= 3 {
        let qual = unraw_ident(&path.segments[path.segments.len() - 3].ident);
        assoc_types.contains(&(qual, assoc))
    } else {
        false
    }
}

fn find_top_level_single_colon(tokens: &[proc_macro2::TokenTree]) -> Option<usize> {
    tokens.iter().enumerate().position(|(idx, tt)| {
        let proc_macro2::TokenTree::Punct(p) = tt else {
            return false;
        };
        if p.as_char() != ':' {
            return false;
        }
        let prev_is_joint_colon = idx > 0
            && matches!(
                &tokens[idx - 1],
                proc_macro2::TokenTree::Punct(prev)
                    if prev.as_char() == ':' && prev.spacing() == proc_macro2::Spacing::Joint
            );
        let next_is_joint_colon = p.spacing() == proc_macro2::Spacing::Joint
            && matches!(
                tokens.get(idx + 1),
                Some(proc_macro2::TokenTree::Punct(next)) if next.as_char() == ':'
            );
        !prev_is_joint_colon && !next_is_joint_colon
    })
}

fn is_path_sep_at(tokens: &[proc_macro2::TokenTree], idx: usize) -> bool {
    matches!(
        tokens.get(idx),
        Some(proc_macro2::TokenTree::Punct(p)) if p.as_char() == ':'
    ) && matches!(
        tokens.get(idx + 1),
        Some(proc_macro2::TokenTree::Punct(p)) if p.as_char() == ':'
    )
}

fn is_angle_lt(tokens: &[proc_macro2::TokenTree], idx: usize) -> bool {
    matches!(
        tokens.get(idx),
        Some(proc_macro2::TokenTree::Punct(p))
            if p.as_char() == '<'
                && !(p.spacing() == proc_macro2::Spacing::Joint
                    && matches!(
                        tokens.get(idx + 1),
                        Some(proc_macro2::TokenTree::Punct(q)) if q.as_char() == '='
                    ))
    )
}

fn is_angle_gt(tokens: &[proc_macro2::TokenTree], idx: usize) -> bool {
    matches!(
        tokens.get(idx),
        Some(proc_macro2::TokenTree::Punct(p))
            if p.as_char() == '>'
                && !super::rust_ast::is_arrow_gt(tokens, idx)
                && !(p.spacing() == proc_macro2::Spacing::Joint
                    && matches!(
                        tokens.get(idx + 1),
                        Some(proc_macro2::TokenTree::Punct(n)) if n.as_char() == '='
                    ))
    )
}

fn has_matching_angle_gt(tokens: &[proc_macro2::TokenTree], lt_idx: usize) -> bool {
    if !is_angle_lt(tokens, lt_idx) {
        return false;
    }
    let mut depth = 1usize;
    for (j, tt) in tokens.iter().enumerate().skip(lt_idx + 1) {
        match tt {
            proc_macro2::TokenTree::Punct(p) if p.as_char() == ';' => return false,
            _ if is_angle_lt(tokens, j) => depth += 1,
            _ if is_angle_gt(tokens, j) => {
                depth -= 1;
                if depth == 0 {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn is_prefix_sigil_pos(tokens: &[proc_macro2::TokenTree], i: usize) -> bool {
    i == 0
        || matches!(
            &tokens[i - 1],
            proc_macro2::TokenTree::Punct(prev)
                if matches!(prev.as_char(), ',' | ';' | '=' | '>' | ':')
        )
}

fn macro_delim_len(tokens: &[proc_macro2::TokenTree], i: usize) -> Option<usize> {
    match &tokens[i] {
        proc_macro2::TokenTree::Punct(p) => match p.as_char() {
            ',' | ';' => Some(1),
            '?' => is_prefix_sigil_pos(tokens, i).then_some(1),
            '%' => (is_prefix_sigil_pos(tokens, i)
                && !(p.spacing() == proc_macro2::Spacing::Joint
                    && matches!(
                        tokens.get(i + 1),
                        Some(proc_macro2::TokenTree::Punct(q)) if q.as_char() == '='
                    )))
            .then_some(1),
            '=' => {
                if p.spacing() == proc_macro2::Spacing::Joint
                    && matches!(
                        tokens.get(i + 1),
                        Some(proc_macro2::TokenTree::Punct(q)) if q.as_char() == '>'
                    )
                {
                    Some(2)
                } else if (p.spacing() == proc_macro2::Spacing::Joint
                    && matches!(
                        tokens.get(i + 1),
                        Some(proc_macro2::TokenTree::Punct(q)) if q.as_char() == '='
                    ))
                    || (i > 0
                        && matches!(
                            &tokens[i - 1],
                            proc_macro2::TokenTree::Punct(prev)
                                if prev.spacing() == proc_macro2::Spacing::Joint
                                    && matches!(
                                        prev.as_char(),
                                        '=' | '!' | '<' | '>' | '+' | '-' | '*' | '/' | '%' | '&' | '|' | '^' | '.'
                                    )
                        ))
                {
                    None
                } else {
                    Some(1)
                }
            }
            _ => None,
        },
        _ => None,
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

fn unwrap_type_parens(mut ty: &Type) -> &Type {
    loop {
        match ty {
            Type::Paren(p) => ty = &p.elem,
            Type::Group(g) => ty = &g.elem,
            _ => return ty,
        }
    }
}

fn members_equal(a: &syn::Member, b: &syn::Member) -> bool {
    match (a, b) {
        (syn::Member::Named(ia), syn::Member::Named(ib)) => unraw_ident(ia) == unraw_ident(ib),
        (syn::Member::Unnamed(ia), syn::Member::Unnamed(ib)) => ia.index == ib.index,
        _ => false,
    }
}

impl ClockHygieneVisitor<'_> {
    fn push_scope(
        &mut self,
        clock_scope: BTreeSet<String>,
        decl_names: BTreeSet<String>,
        is_fn_boundary: bool,
    ) {
        self.local_clock_scopes.push(clock_scope);
        self.local_decl_scopes.push((decl_names, is_fn_boundary));
    }

    fn pop_scope(&mut self) {
        self.local_clock_scopes.pop();
        self.local_decl_scopes.pop();
    }

    fn push_sig_scope(&mut self, inputs: &syn::punctuated::Punctuated<FnArg, syn::Token![,]>) {
        let mut scope = BTreeSet::new();
        let mut decls = BTreeSet::new();
        for input in inputs {
            match input {
                FnArg::Receiver(r) => {
                    decls.insert("self".to_string());
                    if self.self_is_real_clock || self.type_is_real_clock(&r.ty) {
                        scope.insert("self".to_string());
                    }
                }
                FnArg::Typed(pt) => {
                    Self::bind_pat_names(&pt.pat, &mut decls);
                    self.bind_typed_pat(&pt.pat, &pt.ty, &mut scope);
                }
            }
        }
        self.push_scope(scope, decls, true);
    }

    fn path_is_real_clock_now(&self, path: &SynPath) -> bool {
        let s = Self::path_segs(path);
        s.len() >= 2
            && self.is_real_clock_fn(&s[s.len() - 1])
            && (self.name_is_real_clock(&s[s.len() - 2])
                || (s.len() >= 3
                    && self
                        .real_clock_assoc_types
                        .contains(&(s[s.len() - 3].clone(), s[s.len() - 2].clone()))))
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
        let saved_instant_assoc = self.instant_assoc_types.clone();
        let saved_real_clock = self.real_clock_names.clone();
        let saved_real_clock_assoc = self.real_clock_assoc_types.clone();
        let saved_const_clock = self.const_clock_names.clone();
        if let Some((_, inner)) = &item.content {
            self.collect_scope_items_aliases(inner);
        }
        visit::visit_item_mod(self, item);
        self.instant_names = saved_instant;
        self.instant_assoc_types = saved_instant_assoc;
        self.real_clock_names = saved_real_clock;
        self.real_clock_assoc_types = saved_real_clock_assoc;
        self.const_clock_names = saved_const_clock;
    }
    fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
        if has_cfg_test_attr(&item.attrs) {
            return;
        }
        let prev = self.in_adapter_impl;
        let prev_self_instant = self.self_is_instant;
        let prev_self_real_clock = self.self_is_real_clock;
        let saved_instant = self.instant_names.clone();
        let saved_real_clock = self.real_clock_names.clone();
        let saved_const_clock = self.const_clock_names.clone();
        if self.is_adapter_file && impl_is_real_clock_adapter(item) {
            self.in_adapter_impl = true;
        }
        let next_self_instant = self.type_is_instant(&item.self_ty);
        let next_self_real_clock = self.type_is_real_clock(&item.self_ty);
        self.self_is_instant = next_self_instant;
        self.self_is_real_clock = next_self_real_clock;
        loop {
            let before = self.instant_names.len()
                + self.real_clock_names.len()
                + self.const_clock_names.len();
            for ii in &item.items {
                if has_cfg_test_attr(impl_item_attrs(ii)) {
                    continue;
                }
                match ii {
                    syn::ImplItem::Const(c) => {
                        self.collect_const_clock(&c.ident, &c.ty, &c.expr);
                    }
                    syn::ImplItem::Type(t) => {
                        if self.type_is_instant(&t.ty) {
                            self.instant_names.insert(unraw_ident(&t.ident));
                        } else if self.type_is_real_clock(&t.ty) {
                            self.real_clock_names.insert(unraw_ident(&t.ident));
                        }
                    }
                    _ => {}
                }
            }
            if self.instant_names.len() + self.real_clock_names.len() + self.const_clock_names.len()
                == before
            {
                break;
            }
        }
        visit::visit_item_impl(self, item);
        self.instant_names = saved_instant;
        self.real_clock_names = saved_real_clock;
        self.const_clock_names = saved_const_clock;
        self.self_is_instant = prev_self_instant;
        self.self_is_real_clock = prev_self_real_clock;
        self.in_adapter_impl = prev;
    }
    fn visit_item_trait(&mut self, item: &'ast syn::ItemTrait) {
        if has_cfg_test_attr(&item.attrs) {
            return;
        }
        let prev = self.in_clock_trait;
        let saved_const_clock = self.const_clock_names.clone();
        if self.is_adapter_file && unraw_ident(&item.ident) == "Clock" {
            self.in_clock_trait = true;
        }
        loop {
            let before = self.const_clock_names.len();
            for ti in &item.items {
                if has_cfg_test_attr(trait_item_attrs(ti)) {
                    continue;
                }
                if let syn::TraitItem::Const(c) = ti {
                    if self.type_is_real_clock(&c.ty)
                        || c.default
                            .as_ref()
                            .is_some_and(|(_, expr)| self.expr_is_real_clock(expr))
                    {
                        self.const_clock_names.insert(unraw_ident(&c.ident));
                    }
                }
            }
            if self.const_clock_names.len() == before {
                break;
            }
        }
        visit::visit_item_trait(self, item);
        self.const_clock_names = saved_const_clock;
        self.in_clock_trait = prev;
    }
    fn visit_block(&mut self, block: &'ast syn::Block) {
        let inherited = self.local_clock_scopes.last().cloned().unwrap_or_default();
        self.push_scope(inherited, BTreeSet::new(), false);
        let saved_instant = self.instant_names.clone();
        let saved_instant_assoc = self.instant_assoc_types.clone();
        let saved_real_clock = self.real_clock_names.clone();
        let saved_real_clock_assoc = self.real_clock_assoc_types.clone();
        let saved_const_clock = self.const_clock_names.clone();
        loop {
            let before = self.instant_names.len()
                + self.instant_assoc_types.len()
                + self.real_clock_names.len()
                + self.real_clock_assoc_types.len()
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
                        Item::Impl(imp) => self.collect_impl_assoc_types(imp),
                        _ => {}
                    }
                }
            }
            if self.instant_names.len()
                + self.instant_assoc_types.len()
                + self.real_clock_names.len()
                + self.real_clock_assoc_types.len()
                + self.const_clock_names.len()
                == before
            {
                break;
            }
        }
        visit::visit_block(self, block);
        self.instant_names = saved_instant;
        self.instant_assoc_types = saved_instant_assoc;
        self.real_clock_names = saved_real_clock;
        self.real_clock_assoc_types = saved_real_clock_assoc;
        self.const_clock_names = saved_const_clock;
        self.pop_scope();
    }
    fn visit_item_use(&mut self, item: &'ast ItemUse) {
        if !has_cfg_test_attr(&item.attrs) {
            self.collect_use_aliases(&item.tree);
        }
    }
    fn visit_item_type(&mut self, item: &'ast ItemType) {
        if !has_cfg_test_attr(&item.attrs) {
            self.collect_type_alias(item);
            visit::visit_item_type(self, item);
        }
    }
    fn visit_item_fn(&mut self, item: &'ast ItemFn) {
        if has_cfg_test_attr(&item.attrs) {
            return;
        }
        self.push_sig_scope(&item.sig.inputs);
        visit::visit_item_fn(self, item);
        self.pop_scope();
    }
    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        if has_cfg_test_attr(&item.attrs) {
            return;
        }
        self.push_sig_scope(&item.sig.inputs);
        visit::visit_impl_item_fn(self, item);
        self.pop_scope();
    }
    fn visit_trait_item_fn(&mut self, item: &'ast syn::TraitItemFn) {
        if has_cfg_test_attr(&item.attrs) {
            return;
        }
        self.push_sig_scope(&item.sig.inputs);
        visit::visit_trait_item_fn(self, item);
        self.pop_scope();
    }
    fn visit_expr_closure(&mut self, cl: &'ast syn::ExprClosure) {
        if has_cfg_test_attr(&cl.attrs) {
            return;
        }
        let mut scope = self.local_clock_scopes.last().cloned().unwrap_or_default();
        let mut decls = BTreeSet::new();
        for pat in &cl.inputs {
            Self::bind_pat_names(pat, &mut decls);
            match pat {
                Pat::Type(pt) => {
                    Self::remove_pat_names(&pt.pat, &mut scope);
                    self.bind_typed_pat(&pt.pat, &pt.ty, &mut scope);
                }
                other => Self::remove_pat_names(other, &mut scope),
            }
        }
        self.push_scope(scope, decls, false);
        visit::visit_expr_closure(self, cl);
        self.pop_scope();
    }
    fn visit_local(&mut self, local: &'ast Local) {
        if has_cfg_test_attr(&local.attrs) {
            return;
        }
        visit::visit_local(self, local);
        let mut new_binds = BTreeSet::new();
        if let Pat::Type(pt) = &local.pat {
            self.bind_typed_pat(&pt.pat, &pt.ty, &mut new_binds);
        }
        if let Some(init) = &local.init {
            self.bind_expr_pat(&local.pat, &init.expr, &mut new_binds);
        }
        if let Some((decls, _)) = self.local_decl_scopes.last_mut() {
            Self::bind_pat_names(&local.pat, decls);
        }
        if let Some(scope) = self.local_clock_scopes.last_mut() {
            Self::remove_pat_names(&local.pat, scope);
            scope.extend(new_binds);
        }
    }
    fn visit_expr_assign(&mut self, assign: &'ast syn::ExprAssign) {
        if has_cfg_test_attr(&assign.attrs) || expr_is_cfg_test(&assign.left) {
            return;
        }
        visit::visit_expr_assign(self, assign);
        if self.expr_is_real_clock(&assign.right) {
            if let Expr::Path(ep) = unwrap_parens(&assign.left) {
                if ep.qself.is_none()
                    && ep.path.leading_colon.is_none()
                    && ep.path.segments.len() == 1
                {
                    let name = unraw_ident(&ep.path.segments[0].ident);
                    for idx in (0..self.local_clock_scopes.len()).rev() {
                        self.local_clock_scopes[idx].insert(name.clone());
                        let (decls, is_fn_boundary) = &self.local_decl_scopes[idx];
                        if decls.contains(&name) || *is_fn_boundary {
                            break;
                        }
                    }
                }
            }
        }
    }
    fn visit_expr_match(&mut self, em: &'ast syn::ExprMatch) {
        if has_cfg_test_attr(&em.attrs) {
            return;
        }
        self.visit_expr(&em.expr);
        for arm in &em.arms {
            if has_cfg_test_attr(&arm.attrs) {
                continue;
            }
            let mut scope = self.local_clock_scopes.last().cloned().unwrap_or_default();
            let mut decls = BTreeSet::new();
            Self::bind_pat_names(&arm.pat, &mut decls);
            Self::remove_pat_names(&arm.pat, &mut scope);
            self.bind_expr_pat(&arm.pat, &em.expr, &mut scope);
            self.push_scope(scope, decls, false);
            self.visit_pat(&arm.pat);
            if let Some((_, guard)) = &arm.guard {
                self.visit_expr(guard);
            }
            self.visit_expr(&arm.body);
            self.pop_scope();
        }
    }
    fn visit_expr_if(&mut self, ei: &'ast syn::ExprIf) {
        if has_cfg_test_attr(&ei.attrs) {
            return;
        }
        self.visit_expr(&ei.cond);
        let mut scope = self.local_clock_scopes.last().cloned().unwrap_or_default();
        let mut decls = BTreeSet::new();
        Self::collect_cond_let_names(&ei.cond, &mut decls);
        self.bind_cond_lets(&ei.cond, &mut scope);
        self.push_scope(scope, decls, false);
        self.visit_block(&ei.then_branch);
        self.pop_scope();
        if let Some((_, else_expr)) = &ei.else_branch {
            self.visit_expr(else_expr);
        }
    }
    fn visit_expr_while(&mut self, ew: &'ast syn::ExprWhile) {
        if has_cfg_test_attr(&ew.attrs) {
            return;
        }
        self.visit_expr(&ew.cond);
        let mut scope = self.local_clock_scopes.last().cloned().unwrap_or_default();
        let mut decls = BTreeSet::new();
        Self::collect_cond_let_names(&ew.cond, &mut decls);
        self.bind_cond_lets(&ew.cond, &mut scope);
        self.push_scope(scope, decls, false);
        self.visit_block(&ew.body);
        self.pop_scope();
    }
    fn visit_expr_for_loop(&mut self, ef: &'ast syn::ExprForLoop) {
        if has_cfg_test_attr(&ef.attrs) {
            return;
        }
        self.visit_expr(&ef.expr);
        let mut scope = self.local_clock_scopes.last().cloned().unwrap_or_default();
        let mut decls = BTreeSet::new();
        Self::bind_pat_names(&ef.pat, &mut decls);
        Self::remove_pat_names(&ef.pat, &mut scope);
        self.bind_for_iter_pat(&ef.pat, &ef.expr, &mut scope);
        self.push_scope(scope, decls, false);
        self.visit_pat(&ef.pat);
        self.visit_block(&ef.body);
        self.pop_scope();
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
        let bad_rc_static = !self.is_entrypoint && self.path_is_real_clock_now(&ep.path);
        let bad_qself = ep.qself.as_ref().is_some_and(|q| {
            (Self::is_instant_fn(&last) && self.type_is_instant(&q.ty))
                || (!self.is_entrypoint && is_rc_fn && self.type_is_real_clock(&q.ty))
        });
        let bad_assoc = (Self::is_instant_fn(&last)
            && qself_or_path_parent_matches_assoc(
                ep.qself.as_ref(),
                &ep.path,
                &self.instant_assoc_types,
            ))
            || (!self.is_entrypoint
                && is_rc_fn
                && qself_or_path_parent_matches_assoc(
                    ep.qself.as_ref(),
                    &ep.path,
                    &self.real_clock_assoc_types,
                ));
        if self.path_is_instant_now(&ep.path) || bad_rc_static || bad_qself || bad_assoc {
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
            let bad_assoc = (is_inst
                && qself_or_path_parent_matches_assoc(
                    fp.qself.as_ref(),
                    &fp.path,
                    &self.instant_assoc_types,
                ))
                || (!self.is_entrypoint
                    && is_rc_fn
                    && qself_or_path_parent_matches_assoc(
                        fp.qself.as_ref(),
                        &fp.path,
                        &self.real_clock_assoc_types,
                    ));
            let bad_arg = !self.is_entrypoint
                && is_rc_fn
                && call
                    .args
                    .first()
                    .is_some_and(|a| self.expr_is_real_clock(a));
            let bad_rc_path = !self.is_entrypoint && self.path_is_real_clock_now(&fp.path);
            if self.path_is_instant_now(&fp.path)
                || bad_qself
                || bad_assoc
                || bad_arg
                || bad_rc_path
            {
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
                && (method == "elapsed"
                    || (method != "elapsed_since"
                        && REAL_CLOCK_METHODS.contains(&method.as_str()))))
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

    #[test]
    fn r2_04_boot_id_is_checked_across_paths_methods_and_macros_and_allowed_in_clock_trait() {
        let trait_ok = r#"
            pub trait Clock {
                fn boot_id(&self) -> u64 { RealClock::boot_id() }
            }
        "#;
        assert!(scan_snippet(CLOCK_BOUNDARY_ADAPTER_REL, trait_ok).is_empty());

        let bad = r#"
            fn f(c: RealClock) {
                let _ = RealClock::boot_id();
                let _ = c.boot_id();
                let _ = dbg!(RealClock::boot_id());
                let _ = dbg!(c.boot_id());
            }
        "#;
        let v = scan_snippet("crates/ucc-core/src/lib.rs", bad);
        assert_eq!(v.len(), 4, "expected all 4 boot_id calls flagged: {v:?}");
    }

    #[test]
    fn r2_05_and_r2_07_impl_trait_consts_blocks_tuple_slice_pats_and_cfg_test_fields() {
        let code = r#"
            struct Fake;
            impl Fake { fn now(&self) {} }

            struct S {
                #[cfg(test)]
                f: [u8; { let _ = Instant::now(); 1 }],
            }
            enum E {
                #[cfg(test)]
                V = { let _ = Instant::now(); 1 },
            }

            struct BadImpl;
            impl BadImpl {
                const CLK: RealClock = RealClock;
                fn run() {
                    let _ = Self::CLK.now();
                }
            }
            struct CleanImpl;
            impl CleanImpl {
                const CLK: Fake = Fake;
                fn run() {
                    let _ = Self::CLK.now();
                }
            }

            trait BadTrait {
                const TCLK: RealClock = RealClock;
                fn run() {
                    let _ = Self::TCLK.now();
                }
            }

            fn pats_and_blocks(
                (p_clk, p_fake): (RealClock, Fake),
                [s_clk]: [RealClock; 1],
            ) {
                let _ = p_clk.now();
                let _ = p_fake.now();
                let _ = s_clk.now();
                let _ = { let _ = 1; RealClock }.now();
                let (c_paren) = RealClock;
                let _ = c_paren.now();
                let (t_clk, t_fake): (RealClock, Fake) = (RealClock, Fake);
                let _ = t_clk.now();
                let _ = t_fake.now();
                // Shadow t_clk with Fake; must no longer be flagged.
                let (t_clk, _): (Fake, Fake) = (Fake, Fake);
                let _ = t_clk.now();
            }
        "#;
        let v = scan_snippet("crates/ucc-core/src/lib.rs", code);
        assert_eq!(
            v.len(),
            7,
            "expected exactly 7 violations (BadImpl::CLK, BadTrait::TCLK, p_clk, s_clk, block, c_paren, t_clk), got: {v:?}"
        );
    }

    #[test]
    fn f1_r2_03_macro_ast_parse_and_ufcs_fallback_detect_without_duplicates() {
        let code = r#"
            fn f() {
                let _ = dbg!(<Instant>::now());
                let _ = dbg!(<RealClock as Clock>::now(&RealClock));
                let _ = dbg!(Clock::now(&RealClock));
                let _ = dbg!(RealClock::default().now());
                let _ = dbg!((RealClock).now());
                let _ = custom_mac!(foo => <Instant>::now());
                let _ = custom_mac!(bar => <RealClock as Clock>::now(&RealClock));
            }
        "#;
        let v = scan_snippet("crates/ucc-core/src/lib.rs", code);
        assert_eq!(
            v.len(),
            7,
            "expected exactly 7 violations (5 dbg! + 2 fallback macro lines) with no duplicates, got: {v:?}"
        );
    }

    #[test]
    fn f1_r2_04_subpat_if_match_while_for_bindings_and_item_type_const_expr() {
        let code = r#"
            struct Fake;
            impl Fake { fn now(&self) {} }

            type BadArr = [u8; { let _ = Instant::now(); 1 }];

            fn f(flag: bool, n: i32) {
                // @ subpat binding and shadowing
                let a @ b = RealClock;
                let _ = a.now();
                let _ = b.now();
                let a @ b = Fake;
                let _ = a.now();
                let _ = b.now();

                // Expr::If and Expr::Match in expr_is_real_clock
                let c_if = if flag { RealClock } else { Fake };
                let _ = c_if.now();
                let c_match = match n {
                    0 => RealClock,
                    _ => Fake,
                };
                let _ = c_match.now();

                // visit_expr_match pattern binding + shadowing
                match RealClock {
                    c => {
                        let _ = c.now();
                    }
                }
                match Fake {
                    c_if => {
                        let _ = c_if.now();
                    }
                }

                // visit_expr_if / visit_expr_while pattern binding
                if let Some(c) = Some(RealClock) {
                    let _ = c.now();
                }
                while let Some(c) = Some(RealClock) {
                    let _ = c.now();
                }

                // visit_expr_for_loop pattern binding
                for c in [RealClock] {
                    let _ = c.now();
                }
                for c in [Fake] {
                    let _ = c.now();
                }
            }
        "#;
        let v = scan_snippet("crates/ucc-core/src/lib.rs", code);
        assert_eq!(
            v.len(),
            9,
            "expected exactly 9 violations (BadArr, a, b, c_if, c_match, match c, if let c, while let c, for c), got: {v:?}"
        );
    }

    #[test]
    fn r2_01_impl_self_instant_and_real_clock_receiver_and_static_calls() {
        let code = r#"
            trait LocalTrait {
                fn sample_instant(&self);
                fn sample_clock(&self);
                fn sample_boot();
                fn sample_arc(self: Arc<Self>);
            }

            impl LocalTrait for Instant {
                fn sample_instant(&self) {
                    let _ = Self::now();
                }
                fn sample_clock(&self) {}
                fn sample_boot() {}
                fn sample_arc(self: Arc<Self>) {}
            }

            impl LocalTrait for RealClock {
                fn sample_instant(&self) {}
                fn sample_clock(&self) {
                    let _ = self.now();
                }
                fn sample_boot() {
                    let _ = Self::boot_id();
                }
                fn sample_arc(self: Arc<Self>) {
                    let _ = self.now();
                }
            }

            struct Clean;
            impl Clean {
                fn now(&self) {}
                fn boot_id() {}
                fn ok(&self) {
                    let _ = self.now();
                    let _ = Self::boot_id();
                }
            }
        "#;
        let v = scan_snippet("crates/ucc-core/src/lib.rs", code);
        assert_eq!(
            v.len(),
            4,
            "expected exactly 4 violations (Instant Self::now, RealClock self.now, Self::boot_id, Arc<Self> self.now), got: {v:?}"
        );
    }

    #[test]
    fn r2_05_impl_assoc_type_and_const_use_alias_detected_without_leaking() {
        let code = r#"
            const CLK: RealClock = RealClock;
            use self::CLK as C;

            trait Provider {
                type Inst;
                type Clk;
                fn run();
            }

            struct Wrapper;
            impl Provider for Wrapper {
                type Inst = Instant;
                type Clk = RealClock;
                fn run() {
                    let _ = Self::Inst::now();
                    let _ = Self::Clk::boot_id();
                }
            }

            struct Inst;
            impl Inst { fn now() {} }
            struct Clk;
            impl Clk { fn boot_id() {} }

            fn after_impl() {
                let _ = Inst::now();
                let _ = Clk::boot_id();
                let _ = C.now();
            }
        "#;
        let v = scan_snippet("crates/ucc-core/src/lib.rs", code);
        assert_eq!(
            v.len(),
            3,
            "expected exactly 3 violations (Self::Inst::now, Self::Clk::boot_id, C.now), got: {v:?}"
        );
    }

    #[test]
    fn r2_06_deferred_assign_and_struct_pat_binding_and_shadowing() {
        let code = r#"
            struct Fake;
            impl Fake { fn now(&self) {} }
            struct Holder<A, B> { clk: A, other: B }

            fn f() {
                let c;
                c = RealClock;
                let _ = c.now();

                let Holder { clk, other } = Holder { clk: RealClock, other: Fake };
                let _ = clk.now();
                let _ = other.now();

                // Shadow clk via Pat::Struct with Fake; must not be flagged.
                let Holder { clk, .. } = Holder { clk: Fake, other: Fake };
                let _ = clk.now();
            }
        "#;
        let v = scan_snippet("crates/ucc-core/src/lib.rs", code);
        assert_eq!(
            v.len(),
            2,
            "expected exactly 2 violations (deferred assign c.now, Pat::Struct clk.now), got: {v:?}"
        );
    }

    #[test]
    fn r2_01_macro_block_and_file_ast_parsing_detects_bypasses() {
        let code = r#"
            fn f() {
                my_mac! { let c = RealClock; let _ = c.now(); }
                my_mac! { type I = Instant; let _ = I::now(); }
                my_mac! { Clock::now(&RealClock); }
                my_mac! { (RealClock).now(); }
            }
        "#;
        let v = scan_snippet("crates/ucc-core/src/lib.rs", code);
        assert_eq!(
            v.len(),
            4,
            "expected exactly 4 violations from macro block AST parsing, got: {v:?}"
        );
    }

    #[test]
    fn r2_02_branch_assign_propagates_to_decl_scope_without_shadowing_leak() {
        let branch_code = r#"
            fn f(flag: bool) {
                let c;
                if flag {
                    c = RealClock;
                } else {
                    c = RealClock;
                }
                let _ = c.now();
            }
        "#;
        let v = scan_snippet("crates/ucc-core/src/lib.rs", branch_code);
        assert_eq!(
            v.len(),
            1,
            "expected branch-assigned RealClock c.now() to be flagged, got: {v:?}"
        );

        let shadow_code = r#"
            struct Fake;
            impl Fake { fn now(&self) {} }
            fn f(other: Fake) {
                let c = other;
                {
                    let c;
                    c = RealClock;
                }
                let _ = c.now();
            }
        "#;
        let v2 = scan_snippet("crates/ucc-core/src/lib.rs", shadow_code);
        assert!(
            v2.is_empty(),
            "shadowed inner block assignment must not leak to outer binding, got: {v2:?}"
        );
    }

    #[test]
    fn r2_03_expr_is_real_clock_handles_unsafe_try_unwrap_expect_as_deref() {
        let code = r#"
            fn f() -> Option<()> {
                let _ = unsafe { RealClock }.now();
                let _ = Some(RealClock).unwrap().now();
                let _ = Some(RealClock)?.now();
                let _ = Some(RealClock).expect("x").now();
                Some(())
            }
        "#;
        let v = scan_snippet("crates/ucc-core/src/lib.rs", code);
        assert_eq!(
            v.len(),
            4,
            "expected exactly 4 violations (unsafe, unwrap, ?, expect), got: {v:?}"
        );
    }

    #[test]
    fn r10_03_clock_hygiene_skips_out_of_line_cfg_test_modules() {
        let tmp = tempfile::TempDir::new().unwrap();
        for target in CLOCK_HYGIENE_TARGETS {
            let dir = tmp.path().join(target);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("lib.rs"), "pub fn ok() {}\n").unwrap();
        }
        let core_src = tmp.path().join("crates/ucc-core/src");
        std::fs::write(
            core_src.join("lib.rs"),
            "#[cfg(test)]\nmod helper_tests;\npub fn ok() {}\n",
        )
        .unwrap();
        std::fs::write(
            core_src.join("helper_tests.rs"),
            "pub fn helper() { let _ = std::time::Instant::now(); }\n",
        )
        .unwrap();

        let rep = check_clock_hygiene(tmp.path());
        assert!(
            rep.passed && rep.error.is_none(),
            "out-of-line #[cfg(test)] mod helper_tests must not trigger clock_hygiene violations: {rep:?}"
        );

        // If the same file is also declared in production, it must be scanned and flagged.
        std::fs::write(
            core_src.join("lib.rs"),
            "mod helper_tests;\npub fn ok() {}\n",
        )
        .unwrap();
        let rep_prod = check_clock_hygiene(tmp.path());
        assert!(
            !rep_prod.passed && rep_prod.violations.len() == 1,
            "production mod helper_tests must be scanned and flagged: {rep_prod:?}"
        );
    }

    #[test]
    fn r2_02_macro_fallback_parses_items_and_delimited_exprs() {
        let code = r#"
            fn f() {
                tracing::info!(ts = ?RealClock::default().now(), "msg");
                tracing::info!(ts = ?Clock::now(&RealClock), "msg");
                tracing::info!(ts = ?(RealClock).now(), "msg");
                custom_mac!(foo => type I = Instant; I::now());
                custom_mac!(foo => use std::time::Instant as I; I::now());
            }
        "#;
        let v = scan_snippet("crates/ucc-core/src/lib.rs", code);
        assert_eq!(
            v.len(),
            5,
            "expected exactly 5 violations across all R2-02 macro counterexamples, got: {v:?}"
        );
    }

    #[test]
    fn r2_03_type_in_set_checks_qself_for_instant_alias() {
        let code = r#"
            trait Id { type This; }
            impl Id for std::time::Instant { type This = Self; }
            fn f() {
                let _ = <<Instant as Id>::This>::now();
            }
        "#;
        let v = scan_snippet("crates/ucc-core/src/lib.rs", code);
        assert_eq!(
            v.len(),
            1,
            "expected <<Instant as Id>::This>::now() to be flagged, got: {v:?}"
        );
    }

    #[test]
    fn r2_01_macro_try_operator_after_tracing_sigil_is_not_split() {
        let code = r#"
            fn f() -> Option<()> {
                tracing::info!(ts = ?Some(RealClock)?.now(), "msg");
                tracing::info!(val = %Some(RealClock)?.awake_now_ns(), "msg");
                Some(())
            }
        "#;
        let v = scan_snippet("crates/ucc-core/src/lib.rs", code);
        assert_eq!(
            v.len(),
            2,
            "expected both tracing::info! calls with postfix `?` on RealClock to be flagged, got: {v:?}"
        );
    }

    #[test]
    fn r12_r2_02_macro_inclusive_range_operator_is_not_split() {
        let code = r#"
            fn f() {
                tracing::info!(a = ?|c: RealClock| 0..=c.awake_now(), "msg");
            }
        "#;
        let v = scan_snippet("crates/ucc-core/src/lib.rs", code);
        assert_eq!(
            v.len(),
            1,
            "expected closure with `..=` and c.awake_now() inside tracing::info! to be flagged, got: {v:?}"
        );
    }

    #[test]
    fn r12_r2_03_macro_key_colon_expr_parses_rhs_via_ast() {
        let code = r#"
            fn f() {
                let _ = serde_json::json!({ "t": Clock::awake_now(&RealClock) });
            }
        "#;
        let v = scan_snippet("crates/ucc-core/src/lib.rs", code);
        assert_eq!(
            v.len(),
            1,
            "expected Clock::awake_now(&RealClock) inside serde_json::json! key: value pair to be flagged via AST, got: {v:?}"
        );
    }

    #[test]
    fn r13_r2_01_macro_key_colon_joint_punct_parses_rhs() {
        let code = r#"
            fn f() {
                let _ = serde_json::json!({ "t":&Clock::awake_now(&RealClock) });
                let _ = serde_json::json!({ "u":|c: RealClock| c.awake_now() });
            }
        "#;
        let v = scan_snippet("crates/ucc-core/src/lib.rs", code);
        assert_eq!(
            v.len(),
            2,
            "expected both `:&` and `:|` key:value pairs in serde_json::json! to be flagged, got: {v:?}"
        );
    }

    #[test]
    fn r13_r2_02_expr_is_real_clock_checks_struct_qself() {
        let code = r#"
            trait Id { type This; }
            impl Id for RealClock { type This = Self; }
            fn f() {
                let _ = <RealClock as Id>::This {}.now();
                let _ = Clock::awake_now(&<RealClock as Id>::This {});
            }
        "#;
        let v = scan_snippet("crates/ucc-core/src/lib.rs", code);
        assert_eq!(
            v.len(),
            2,
            "expected both <RealClock as Id>::This {{}} calls to be flagged, got: {v:?}"
        );
    }

    #[test]
    fn r13_r2_04_qualified_associated_types_tracked_outside_impl() {
        let bad_code = r#"
            struct Helper;
            trait Maker {
                type Inst;
                type Clk;
            }
            impl Maker for Helper {
                type Inst = std::time::Instant;
                type Clk = RealClock;
            }
            type I = <Helper as Maker>::Inst;
            fn f() {
                let _ = I::now();
                let _ = <<Helper as Maker>::Inst>::now();
                let _ = <Helper as Maker>::Clk {}.now();
            }
        "#;
        let v = scan_snippet("crates/ucc-core/src/lib.rs", bad_code);
        assert_eq!(
            v.len(),
            3,
            "expected all 3 qualified associated type bypasses to be flagged, got: {v:?}"
        );

        let ok_code = r#"
            struct Helper;
            trait Maker { type Inst; }
            impl Maker for Helper { type Inst = std::time::Instant; }
            struct Inst;
            impl Inst {
                fn now() -> u64 { 0 }
            }
            fn ok() -> u64 {
                Inst::now()
            }
        "#;
        let v_ok = scan_snippet("crates/ucc-core/src/lib.rs", ok_code);
        assert!(
            v_ok.is_empty(),
            "unqualified Inst::now() must not be falsely flagged by Maker::Inst, got: {v_ok:?}"
        );
    }

    #[test]
    fn r14_r2_01_qself_assoc_ctor_and_trait_alias_calls_flagged() {
        let code = r#"
            struct Helper;
            trait Maker {
                type Inst;
                type Clk;
            }
            impl Maker for Helper {
                type Inst = std::time::Instant;
                type Clk = RealClock;
            }
            use self::Maker as M;
            fn f() {
                let _ = <Helper as Maker>::Clk::default().now();
                let _ = <Helper as M>::Inst::now();
                let _ = <Helper as M>::Clk::now();
            }
        "#;
        let v = scan_snippet("crates/ucc-core/src/lib.rs", code);
        assert_eq!(
            v.len(),
            3,
            "expected <Helper as Maker>::Clk::default().now(), <Helper as M>::Inst::now(), and <Helper as M>::Clk::now() to all be flagged, got: {v:?}"
        );
    }

    #[test]
    fn r14_r2_03_concrete_impl_assoc_type_does_not_taint_unrelated_impl() {
        let ok_code = r#"
            struct RealHolder(RealClock);
            impl std::ops::Deref for RealHolder {
                type Target = RealClock;
                fn deref(&self) -> &Self::Target { &self.0 }
            }
            struct FakeClock;
            impl FakeClock {
                fn now(&self) -> u64 { 0 }
            }
            struct FakeHolder(FakeClock);
            impl std::ops::Deref for FakeHolder {
                type Target = FakeClock;
                fn deref(&self) -> &Self::Target { &self.0 }
            }
            fn ok(c: &<FakeHolder as std::ops::Deref>::Target) -> u64 {
                c.now()
            }
        "#;
        let v = scan_snippet("crates/ucc-core/src/lib.rs", ok_code);
        assert!(
            v.is_empty(),
            "unrelated <FakeHolder as std::ops::Deref>::Target calling .now() must produce 0 violations, got: {v:?}"
        );
    }

    #[test]
    fn r14_r2_04_macro_key_colon_before_leading_double_colon_path() {
        let code = r#"
            fn f() {
                let _ = serde_json::json!({ "t": ::ucc_hardware::Clock::awake_now(&RealClock) });
            }
        "#;
        let v = scan_snippet("crates/ucc-core/src/lib.rs", code);
        assert_eq!(
            v.len(),
            1,
            "expected `: ::ucc_hardware::Clock::awake_now(&RealClock)` in serde_json::json! to be flagged, got: {v:?}"
        );
    }

    #[test]
    fn r15_r2_01_macro_fallback_ignores_arrow_gt_in_angle_balancing() {
        let code = r#"
            fn f() {
                custom_macro!(@tag <std::time::Instant as Tr<fn() -> ()>>::now());
            }
        "#;
        let v = scan_snippet("crates/ucc-core/src/lib.rs", code);
        assert_eq!(
            v.len(),
            1,
            "expected `<std::time::Instant as Tr<fn() -> ()>>::now()` inside fallback macro to be flagged, got: {v:?}"
        );

        let fat_arrow_src = "@tag <std::time::Instant as Tr<a => b>>::now()";
        let fat_arrow_tokens: Vec<proc_macro2::TokenTree> = fat_arrow_src
            .parse::<proc_macro2::TokenStream>()
            .expect("valid token stream")
            .into_iter()
            .collect();
        let fat_arrow_lines = [fat_arrow_src];
        let mut visitor =
            ClockHygieneVisitor::new("crates/ucc-core/src/lib.rs", &fat_arrow_lines, false, false);
        visitor.scan_macro_tokens_fallback(&fat_arrow_tokens);
        assert_eq!(
            visitor.violations.len(),
            1,
            "expected `=>` inside `<...>::now()` in fallback scanner to be flagged, got: {:?}",
            visitor.violations
        );
    }

    #[test]
    fn r16_r2_01_macro_balanced_angle_brackets_preserve_commas_and_equals() {
        let comma_code = r#"
            fn f(x: u32) {
                tracing::info!(?x, ts = <std::time::Instant as Tr<u8, u16>>::now());
            }
        "#;
        let v_comma = scan_snippet("crates/ucc-core/src/lib.rs", comma_code);
        assert_eq!(
            v_comma.len(),
            1,
            "expected `<std::time::Instant as Tr<u8, u16>>::now()` in tracing::info! to produce 1 violation, got: {v_comma:?}"
        );

        let eq_code = r#"
            fn f(x: u32) {
                tracing::info!(?x, ts = <std::time::Instant as Tr<Item = ()>>::now());
            }
        "#;
        let v_eq = scan_snippet("crates/ucc-core/src/lib.rs", eq_code);
        assert_eq!(
            v_eq.len(),
            1,
            "expected `<std::time::Instant as Tr<Item = ()>>::now()` in tracing::info! to produce 1 violation, got: {v_eq:?}"
        );

        let cmp_code = r#"
            fn f(a: u32, b: u32) {
                custom_macro!(a < b, (RealClock).now());
            }
        "#;
        let v_cmp = scan_snippet("crates/ucc-core/src/lib.rs", cmp_code);
        assert_eq!(
            v_cmp.len(),
            1,
            "expected unmatched `<` in `a < b, (RealClock).now()` not to merge args and to flag RealClock, got: {v_cmp:?}"
        );
    }

    #[test]
    fn r16_r2_02_macro_fallback_handles_grouped_qself_and_assoc_types() {
        let grouped_code = r#"
            fn f() {
                custom_macro!(@tag <(std::time::Instant)>::now());
            }
        "#;
        let v_grouped = scan_snippet("crates/ucc-core/src/lib.rs", grouped_code);
        assert_eq!(
            v_grouped.len(),
            1,
            "expected `<(std::time::Instant)>::now()` in fallback macro to produce 1 violation, got: {v_grouped:?}"
        );

        let assoc_code = r#"
            struct Holder;
            trait HasClock {
                type Inst;
                type Clk;
            }
            impl HasClock for Holder {
                type Inst = std::time::Instant;
                type Clk = RealClock;
            }
            fn f() {
                custom_macro!(@tag Holder::Inst::now());
                custom_macro!(@tag <Holder as HasClock>::Inst::now());
                custom_macro!(@tag Holder::Clk::now());
                custom_macro!(@tag <Holder as HasClock>::Clk::now());
            }
        "#;
        let v_assoc = scan_snippet("crates/ucc-core/src/lib.rs", assoc_code);
        assert_eq!(
            v_assoc.len(),
            4,
            "expected all 4 associated-type calls in fallback macros to be flagged, got: {v_assoc:?}"
        );

        let ok_code = r#"
            struct Holder;
            trait HasClock {
                type Inst;
            }
            impl HasClock for Holder {
                type Inst = std::time::Instant;
            }
            struct Inst;
            impl Inst {
                fn now() -> u64 { 0 }
            }
            fn ok() {
                custom_macro!(@tag Inst::now());
            }
        "#;
        let v_ok = scan_snippet("crates/ucc-core/src/lib.rs", ok_code);
        assert!(
            v_ok.is_empty(),
            "unqualified Inst::now() in fallback macro must not be flagged by Holder::Inst, got: {v_ok:?}"
        );
    }

    #[test]
    fn r17_r2_01_macro_comparison_operators_do_not_swallow_clock_args() {
        let tracing_code = r#"
            fn f(a: u32, b: u32, c: u32, d: u32) {
                tracing::info!(?a, lt = a < b, ts = (RealClock).now(), gt = c > d);
            }
        "#;
        let v_tracing = scan_snippet("crates/ucc-core/src/lib.rs", tracing_code);
        assert_eq!(
            v_tracing.len(),
            1,
            "expected `(RealClock).now()` between `<` and `>` args in tracing::info! to produce 1 violation, got: {v_tracing:?}"
        );

        let ge_code = r#"
            fn f(a: u32, b: u32, c: u32, d: u32) {
                custom_macro!(a < b, RealClock::default().now(), c >= d);
            }
        "#;
        let v_ge = scan_snippet("crates/ucc-core/src/lib.rs", ge_code);
        assert_eq!(
            v_ge.len(),
            1,
            "expected `RealClock::default().now()` between `<` and `>=` args in custom_macro! to produce 1 violation, got: {v_ge:?}"
        );
    }

    #[test]
    fn r17_r2_02_macro_fallback_nested_qself_assoc_types_flagged() {
        let inst_code = r#"
            struct Holder;
            trait HasClock {
                type Inst;
                type Clk;
            }
            impl HasClock for Holder {
                type Inst = std::time::Instant;
                type Clk = RealClock;
            }
            fn f() {
                custom_macro!(@tag <<Holder as HasClock>::Inst>::now());
            }
        "#;
        let v_inst = scan_snippet("crates/ucc-core/src/lib.rs", inst_code);
        assert_eq!(
            v_inst.len(),
            1,
            "expected `<<Holder as HasClock>::Inst>::now()` in fallback macro to produce 1 violation, got: {v_inst:?}"
        );

        let clk_code = r#"
            struct Holder;
            trait HasClock {
                type Inst;
                type Clk;
            }
            impl HasClock for Holder {
                type Inst = std::time::Instant;
                type Clk = RealClock;
            }
            fn f() {
                custom_macro!(@tag <<Holder as HasClock>::Clk>::now());
            }
        "#;
        let v_clk = scan_snippet("crates/ucc-core/src/lib.rs", clk_code);
        assert_eq!(
            v_clk.len(),
            1,
            "expected `<<Holder as HasClock>::Clk>::now()` in fallback macro to produce 1 violation, got: {v_clk:?}"
        );
    }
}
