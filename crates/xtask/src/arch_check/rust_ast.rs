// SPDX-License-Identifier: GPL-3.0-or-later

//! `syn`-based Rust AST analyzers for `CLOCK_HYGIENE`, `NO_HARDCODED_O_NOFOLLOW_OCTAL`,
//! and `#[cfg(test)]` filtering.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{
    Attribute, Expr, ExprCall, ExprMethodCall, FnArg, Item, ItemFn, ItemType, ItemUse, LitInt,
    Local, Pat, Path as SynPath, Type, UseTree,
};

use super::{
    check_path_no_symlinks, collect_all_rs_files, ClockHygieneReport, ClockViolation,
    NoHardcodedONofollowReport, CLOCK_BOUNDARY_ADAPTER_REL, CLOCK_HYGIENE_ALLOW_MARKER,
    CLOCK_HYGIENE_TARGETS,
};

/// Returns `true` if the `cfg(...)` predicate expression marks test-only code
/// (`test` or `all(..., test, ...)` — excluding `not(test)` and `any(...)`).
pub(crate) fn is_cfg_test_attribute(attr_body: &str) -> bool {
    let trimmed = attr_body.trim();
    if trimmed == "test" {
        return true;
    }
    match syn::parse_str::<syn::Meta>(trimmed) {
        Ok(syn::Meta::List(list)) if list.path.is_ident("cfg") => {
            syn::parse2::<syn::Meta>(list.tokens)
                .map(|m| meta_is_cfg_test(&m))
                .unwrap_or(false)
        }
        Ok(m) => meta_is_cfg_test(&m),
        Err(_) => false,
    }
}

fn meta_is_cfg_test(meta: &syn::Meta) -> bool {
    match meta {
        syn::Meta::Path(p) => p.is_ident("test"),
        syn::Meta::List(list) if list.path.is_ident("all") => {
            let mut found = false;
            let _ = list.parse_nested_meta(|nested| {
                if nested.path.is_ident("test") {
                    found = true;
                } else if nested.path.is_ident("all") {
                    let _ = nested.parse_nested_meta(|m| {
                        if m.path.is_ident("test") {
                            found = true;
                        }
                        Ok(())
                    });
                }
                Ok(())
            });
            found
        }
        _ => false,
    }
}

/// Returns `true` if any attribute in `attrs` is `#[cfg(test)]` or `#[cfg(all(..., test))]`.
pub(crate) fn has_cfg_test_attr(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && matches!(&attr.meta, syn::Meta::List(list) if is_cfg_test_attribute(&list.tokens.to_string()))
    })
}

/// Preprocesses Rust source by stripping comments, optionally blanking string literal
/// bodies (`strip_strings`), and optionally removing `#[cfg(test)]` spans (`strip_cfg_test`)
/// using `syn::parse_file`.
pub(crate) fn preprocess_rust_source(
    source: &str,
    strip_cfg_test: bool,
    strip_strings: bool,
) -> String {
    let mut lines: Vec<String> = source.lines().map(ToOwned::to_owned).collect();
    if strip_cfg_test {
        if let Ok(file) = syn::parse_file(source) {
            let mut collector = CfgTestLineCollector::default();
            collector.visit_file(&file);
            for (start, end) in collector.ranges {
                for line_no in start..=end {
                    if let Some(slot) = lines.get_mut(line_no.saturating_sub(1)) {
                        slot.clear();
                    }
                }
            }
        }
    }
    let joined = lines.join("\n");
    strip_rust_comments_and_strings(&joined, strip_strings)
}

#[derive(Default)]
struct CfgTestLineCollector {
    ranges: Vec<(usize, usize)>,
}

fn token_stream_line_range(ts: proc_macro2::TokenStream) -> Option<(usize, usize)> {
    let (mut min_l, mut max_l) = (usize::MAX, 0usize);
    fn bump(sp: proc_macro2::Span, min_l: &mut usize, max_l: &mut usize) {
        let (s, e) = (sp.start().line, sp.end().line);
        if s > 0 {
            *min_l = (*min_l).min(s);
        }
        *max_l = (*max_l).max(e);
    }
    fn walk(ts: proc_macro2::TokenStream, min_l: &mut usize, max_l: &mut usize) {
        for tt in ts {
            bump(tt.span(), min_l, max_l);
            if let proc_macro2::TokenTree::Group(g) = tt {
                bump(g.span_open(), min_l, max_l);
                bump(g.span_close(), min_l, max_l);
                walk(g.stream(), min_l, max_l);
            }
        }
    }
    walk(ts, &mut min_l, &mut max_l);
    (min_l <= max_l && max_l > 0).then_some((min_l, max_l))
}

impl<'ast> Visit<'ast> for CfgTestLineCollector {
    fn visit_item(&mut self, item: &'ast Item) {
        if has_cfg_test_attr(item_attrs(item)) {
            self.ranges
                .extend(token_stream_line_range(quote::ToTokens::to_token_stream(
                    item,
                )));
            return;
        }
        visit::visit_item(self, item);
    }

    fn visit_stmt(&mut self, stmt: &'ast syn::Stmt) {
        let is_test = match stmt {
            syn::Stmt::Local(l) => has_cfg_test_attr(&l.attrs),
            syn::Stmt::Item(i) => has_cfg_test_attr(item_attrs(i)),
            syn::Stmt::Expr(e, _) => has_cfg_test_attr(expr_attrs(e)),
            syn::Stmt::Macro(m) => has_cfg_test_attr(&m.attrs),
        };
        if is_test {
            self.ranges
                .extend(token_stream_line_range(quote::ToTokens::to_token_stream(
                    stmt,
                )));
            return;
        }
        visit::visit_stmt(self, stmt);
    }
}

pub(super) fn item_attrs(item: &Item) -> &[Attribute] {
    match item {
        Item::Const(i) => &i.attrs,
        Item::Enum(i) => &i.attrs,
        Item::ExternCrate(i) => &i.attrs,
        Item::Fn(i) => &i.attrs,
        Item::ForeignMod(i) => &i.attrs,
        Item::Impl(i) => &i.attrs,
        Item::Macro(i) => &i.attrs,
        Item::Mod(i) => &i.attrs,
        Item::Static(i) => &i.attrs,
        Item::Struct(i) => &i.attrs,
        Item::Trait(i) => &i.attrs,
        Item::TraitAlias(i) => &i.attrs,
        Item::Type(i) => &i.attrs,
        Item::Union(i) => &i.attrs,
        Item::Use(i) => &i.attrs,
        _ => &[],
    }
}

fn expr_attrs(expr: &Expr) -> &[Attribute] {
    match expr {
        Expr::Block(e) => &e.attrs,
        Expr::Call(e) => &e.attrs,
        Expr::Closure(e) => &e.attrs,
        Expr::ForLoop(e) => &e.attrs,
        Expr::If(e) => &e.attrs,
        Expr::Loop(e) => &e.attrs,
        Expr::Macro(e) => &e.attrs,
        Expr::Match(e) => &e.attrs,
        Expr::MethodCall(e) => &e.attrs,
        Expr::Return(e) => &e.attrs,
        Expr::Unsafe(e) => &e.attrs,
        Expr::While(e) => &e.attrs,
        _ => &[],
    }
}

fn strip_rust_comments_and_strings(src: &str, strip_strings: bool) -> String {
    let Ok(ts) = src.parse::<proc_macro2::TokenStream>() else {
        return src.to_string();
    };
    let mut line_starts = vec![0usize];
    for (idx, b) in src.bytes().enumerate() {
        if b == b'\n' {
            line_starts.push(idx + 1);
        }
    }
    let mut out: Vec<u8> = src
        .bytes()
        .map(|b| if b == b'\n' { b'\n' } else { b' ' })
        .collect();
    copy_token_spans(src, &line_starts, ts, strip_strings, &mut out);
    String::from_utf8(out).unwrap_or_else(|_| src.to_string())
}

fn span_bytes(src: &str, ls: &[usize], sp: proc_macro2::Span) -> Option<(usize, usize)> {
    let to_byte = |lc: proc_macro2::LineColumn| -> Option<usize> {
        let base = *ls.get(lc.line.checked_sub(1)?)?;
        let end = ls.get(lc.line).copied().unwrap_or(src.len());
        src[base..end]
            .char_indices()
            .nth(lc.column)
            .map(|(o, _)| base + o)
            .or(Some(end))
    };
    let (s, e) = (to_byte(sp.start())?, to_byte(sp.end())?);
    (s < e && e <= src.len()).then_some((s, e))
}

fn is_comment_span(src: &str, ls: &[usize], sp: proc_macro2::Span, s: usize) -> bool {
    let line_base = ls
        .get(sp.start().line.saturating_sub(1))
        .copied()
        .unwrap_or(0);
    src[s..].starts_with("//")
        || src[s..].starts_with("/*")
        || src[line_base..s].trim_start().starts_with("//")
}

fn copy_span(src: &str, ls: &[usize], sp: proc_macro2::Span, out: &mut [u8]) {
    if let Some((s, e)) = span_bytes(src, ls, sp) {
        if !is_comment_span(src, ls, sp, s) {
            out[s..e].copy_from_slice(&src.as_bytes()[s..e]);
        }
    }
}

fn copy_token_spans(
    src: &str,
    ls: &[usize],
    ts: proc_macro2::TokenStream,
    strip_str: bool,
    out: &mut [u8],
) {
    for tt in ts {
        match tt {
            proc_macro2::TokenTree::Group(g) => {
                copy_span(src, ls, g.span_open(), out);
                copy_token_spans(src, ls, g.stream(), strip_str, out);
                copy_span(src, ls, g.span_close(), out);
            }
            proc_macro2::TokenTree::Literal(lit) => {
                if let Some((s, e)) = span_bytes(src, ls, lit.span()) {
                    if is_comment_span(src, ls, lit.span(), s) {
                        continue;
                    }
                    let slice = &src[s..e];
                    let is_str = [
                        "\"", "r\"", "r#", "b\"", "br\"", "br#", "c\"", "cr\"", "cr#",
                    ]
                    .iter()
                    .any(|p| slice.starts_with(p));
                    if strip_str && is_str {
                        out[s] = b'"';
                        if e > s + 1 {
                            out[e - 1] = b'"';
                        }
                    } else {
                        out[s..e].copy_from_slice(slice.as_bytes());
                    }
                }
            }
            proc_macro2::TokenTree::Ident(id) => copy_span(src, ls, id.span(), out),
            proc_macro2::TokenTree::Punct(p) => copy_span(src, ls, p.span(), out),
        }
    }
}

/// Scans production Rust sources under `crates/*/src` for hardcoded x86_64 octal
/// `O_NOFOLLOW` literals (`0o400000`, `0o400_000`, etc.) using `syn`.
pub fn check_no_hardcoded_o_nofollow_octal(repo_root: &Path) -> NoHardcodedONofollowReport {
    const RULE: &str = "NO_HARDCODED_O_NOFOLLOW_OCTAL";
    let crates_dir = repo_root.join("crates");
    match check_path_no_symlinks(repo_root, "crates") {
        Ok(Some(m)) if m.is_dir() => {}
        Ok(_) => {
            return octal_err(
                0,
                format!("Missing crates directory: {}", crates_dir.display()),
            )
        }
        Err(e) => return octal_err(0, e),
    }
    let entries = match fs::read_dir(&crates_dir) {
        Ok(e) => e,
        Err(e) => return octal_err(0, format!("read_dir {}: {e}", crates_dir.display())),
    };
    let mut rs_files = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => return octal_err(0, format!("dir entry: {e}")),
        };
        let p = entry.path();
        if fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir()) {
            if let Err(e) = collect_all_rs_files(&p.join("src"), None, &mut rs_files) {
                return octal_err(0, e);
            }
        }
    }
    rs_files.sort();
    let mut files_scanned = 0usize;
    let mut violations = Vec::new();
    for path in &rs_files {
        let rel = path
            .strip_prefix(repo_root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let content = match crate::read_regular_to_string_nofollow(path) {
            Ok(c) => c,
            Err(e) => return octal_err(files_scanned, format!("Failed reading {rel}: {e}")),
        };
        files_scanned += 1;
        let Ok(file) = syn::parse_file(&content) else {
            violations.push(format!("{rel}: failed parsing Rust AST with syn"));
            continue;
        };
        OctalNofollowVisitor {
            rel: &rel,
            violations: &mut violations,
        }
        .visit_file(&file);
    }
    NoHardcodedONofollowReport {
        rule: RULE,
        passed: violations.is_empty(),
        files_scanned,
        violations,
        error: None,
    }
}

struct OctalNofollowVisitor<'a> {
    rel: &'a str,
    violations: &'a mut Vec<String>,
}

impl<'ast> Visit<'ast> for OctalNofollowVisitor<'_> {
    fn visit_item(&mut self, item: &'ast Item) {
        if has_cfg_test_attr(item_attrs(item)) {
            return;
        }
        visit::visit_item(self, item);
    }

    fn visit_lit_int(&mut self, lit: &'ast LitInt) {
        let repr = lit.base10_digits();
        let raw = lit.to_string();
        if raw.starts_with("0o") && repr == "131072" {
            self.violations.push(format!(
                "{}:{}: hardcoded x86_64 O_NOFOLLOW octal literal `{raw}` (use `libc::O_NOFOLLOW`)",
                self.rel,
                lit.span().start().line
            ));
        }
    }
}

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

    fn collect_file_aliases(&mut self, file: &syn::File) {
        for item in &file.items {
            if has_cfg_test_attr(item_attrs(item)) {
                continue;
            }
            match item {
                Item::Use(u) => self.collect_use_aliases(&u.tree),
                Item::Type(t) => self.collect_type_alias(t),
                _ => {}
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

    fn path_is_instant_now(&self, path: &SynPath) -> bool {
        let segs: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
        segs.len() >= 2
            && segs.last().map(String::as_str) == Some("now")
            && self.instant_names.contains(&segs[segs.len() - 2])
    }

    fn expr_is_real_clock(&self, expr: &Expr) -> bool {
        match unwrap_parens(expr) {
            Expr::Path(ep) => {
                let segs: Vec<String> = ep
                    .path
                    .segments
                    .iter()
                    .map(|s| s.ident.to_string())
                    .collect();
                if let Some(last) = segs.last() {
                    if self.real_clock_names.contains(last) {
                        return true;
                    }
                    if segs.len() == 1
                        && self
                            .local_clock_scopes
                            .iter()
                            .rev()
                            .any(|s| s.contains(last))
                    {
                        return true;
                    }
                }
                false
            }
            Expr::Struct(es) => es
                .path
                .segments
                .last()
                .is_some_and(|s| self.real_clock_names.contains(&s.ident.to_string())),
            Expr::Reference(er) => self.expr_is_real_clock(&er.expr),
            Expr::Call(ec) => {
                if let Expr::Path(fp) = unwrap_parens(&ec.func) {
                    let segs: Vec<String> = fp
                        .path
                        .segments
                        .iter()
                        .map(|s| s.ident.to_string())
                        .collect();
                    segs.len() >= 2
                        && self.real_clock_names.contains(&segs[segs.len() - 2])
                        && matches!(segs.last().map(String::as_str), Some("default" | "new"))
                } else {
                    false
                }
            }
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
        if self.is_adapter {
            return true;
        }
        if line == 0 {
            return false;
        }
        let idx = line - 1;
        let on_line = self
            .lines
            .get(idx)
            .is_some_and(|l| l.contains(CLOCK_HYGIENE_ALLOW_MARKER));
        let on_prev = idx > 0
            && self
                .lines
                .get(idx - 1)
                .is_some_and(|l| l.contains(CLOCK_HYGIENE_ALLOW_MARKER));
        on_line || on_prev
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

impl<'ast> Visit<'ast> for ClockHygieneVisitor<'_> {
    fn visit_item(&mut self, item: &'ast Item) {
        if has_cfg_test_attr(item_attrs(item)) {
            return;
        }
        visit::visit_item(self, item);
    }

    fn visit_item_use(&mut self, item: &'ast ItemUse) {
        if has_cfg_test_attr(&item.attrs) {
            return;
        }
        self.collect_use_aliases(&item.tree);
    }

    fn visit_item_type(&mut self, item: &'ast ItemType) {
        if has_cfg_test_attr(&item.attrs) {
            return;
        }
        self.collect_type_alias(item);
    }

    fn visit_item_fn(&mut self, item: &'ast ItemFn) {
        if has_cfg_test_attr(&item.attrs) {
            return;
        }
        let mut scope = BTreeSet::new();
        for input in &item.sig.inputs {
            if let FnArg::Typed(pt) = input {
                if self.type_is_real_clock(&pt.ty) {
                    Self::bind_pat_names(&pt.pat, &mut scope);
                }
            }
        }
        self.local_clock_scopes.push(scope);
        visit::visit_item_fn(self, item);
        self.local_clock_scopes.pop();
    }

    fn visit_local(&mut self, local: &'ast Local) {
        if has_cfg_test_attr(&local.attrs) {
            return;
        }
        let is_clock_init = local
            .init
            .as_ref()
            .is_some_and(|init| self.expr_is_real_clock(&init.expr));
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
            let is_now = fp.path.segments.last().is_some_and(|s| s.ident == "now");
            let bad_qself = fp.qself.as_ref().is_some_and(|q| {
                is_now
                    && (self.type_is_instant(&q.ty)
                        || (!self.is_entrypoint && self.type_is_real_clock(&q.ty)))
            });
            let bad_arg = !self.is_entrypoint
                && is_now
                && call
                    .args
                    .first()
                    .is_some_and(|a| self.expr_is_real_clock(a));
            if self.path_is_instant_now(&fp.path) || bad_qself || bad_arg {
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
            self.record_violation(call.span().start().line);
        }
        visit::visit_expr_method_call(self, call);
    }
}

fn octal_err(files_scanned: usize, err: impl Into<String>) -> NoHardcodedONofollowReport {
    NoHardcodedONofollowReport {
        rule: "NO_HARDCODED_O_NOFOLLOW_OCTAL",
        passed: false,
        files_scanned,
        violations: Vec::new(),
        error: Some(err.into()),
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
