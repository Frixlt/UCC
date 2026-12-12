// SPDX-License-Identifier: GPL-3.0-or-later

//! `syn`-based Rust AST helpers for `#[cfg(test)]` filtering, source
//! preprocessing, and `NO_HARDCODED_O_NOFOLLOW_OCTAL`.

use std::fs;
use std::path::Path;

use syn::visit::{self, Visit};
use syn::{Attribute, Expr, Item, LitInt};

use super::{check_path_no_symlinks, collect_all_rs_files, NoHardcodedONofollowReport};

/// Returns `true` if the attribute body (inside `#[...]` / `#![...]`) is a
/// `cfg(test)` or `cfg(all(..., test, ...))` attribute.
pub(crate) fn is_cfg_test_attribute(attr_body: &str) -> bool {
    match syn::parse_str::<syn::Meta>(attr_body.trim()) {
        Ok(syn::Meta::List(list)) if list.path.is_ident("cfg") => {
            syn::parse2::<syn::Meta>(list.tokens)
                .map(|m| meta_is_cfg_test(&m))
                .unwrap_or(false)
        }
        _ => false,
    }
}

fn meta_is_cfg_test(meta: &syn::Meta) -> bool {
    match meta {
        syn::Meta::Path(p) => p.is_ident("test"),
        syn::Meta::List(list) if list.path.is_ident("all") => list
            .parse_args_with(
                syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
            )
            .map(|items| items.iter().any(meta_is_cfg_test))
            .unwrap_or(false),
        _ => false,
    }
}

/// Returns `true` if any attribute in `attrs` is `#[cfg(test)]` or `#[cfg(all(..., test))]`.
pub(crate) fn has_cfg_test_attr(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && matches!(
                &attr.meta,
                syn::Meta::List(list)
                    if syn::parse2::<syn::Meta>(list.tokens.clone())
                        .map(|m| meta_is_cfg_test(&m))
                        .unwrap_or(false)
            )
    })
}

/// Preprocesses Rust source by stripping comments, optionally blanking string
/// literal bodies (`strip_strings`), and optionally removing `#[cfg(test)]`
/// spans (`strip_cfg_test`) using `syn::parse_file` and `proc_macro2::TokenStream`.
pub(crate) fn preprocess_rust_source(
    source: &str,
    strip_cfg_test: bool,
    strip_strings: bool,
) -> String {
    let line_starts = compute_line_starts(source);
    let mut skip_ranges = Vec::new();
    if strip_cfg_test {
        if let Ok(file) = syn::parse_file(source) {
            let mut collector = CfgTestSpanCollector {
                src: source,
                ls: &line_starts,
                ranges: Vec::new(),
            };
            collector.visit_file(&file);
            skip_ranges = collector.ranges;
        }
    }
    strip_rust_comments_and_strings(source, &line_starts, &skip_ranges, strip_strings)
}

fn compute_line_starts(src: &str) -> Vec<usize> {
    std::iter::once(0)
        .chain(
            src.bytes()
                .enumerate()
                .filter_map(|(i, b)| (b == b'\n').then_some(i + 1)),
        )
        .collect()
}

struct CfgTestSpanCollector<'a> {
    src: &'a str,
    ls: &'a [usize],
    ranges: Vec<(usize, usize)>,
}

fn token_stream_byte_range(
    src: &str,
    ls: &[usize],
    ts: proc_macro2::TokenStream,
) -> Option<(usize, usize)> {
    fn walk(src: &str, ls: &[usize], ts: proc_macro2::TokenStream, lo: &mut usize, hi: &mut usize) {
        fn bump(src: &str, ls: &[usize], sp: proc_macro2::Span, lo: &mut usize, hi: &mut usize) {
            if let Some((s, e)) = span_bytes(src, ls, sp) {
                *lo = (*lo).min(s);
                *hi = (*hi).max(e);
            }
        }
        for tt in ts {
            bump(src, ls, tt.span(), lo, hi);
            if let proc_macro2::TokenTree::Group(g) = tt {
                bump(src, ls, g.span_open(), lo, hi);
                bump(src, ls, g.span_close(), lo, hi);
                walk(src, ls, g.stream(), lo, hi);
            }
        }
    }
    let (mut lo, mut hi) = (usize::MAX, 0usize);
    walk(src, ls, ts, &mut lo, &mut hi);
    (lo < hi && hi <= src.len()).then_some((lo, hi))
}

impl CfgTestSpanCollector<'_> {
    fn record_node(&mut self, ts: proc_macro2::TokenStream) {
        self.ranges
            .extend(token_stream_byte_range(self.src, self.ls, ts));
    }
}

impl<'ast> Visit<'ast> for CfgTestSpanCollector<'_> {
    fn visit_file(&mut self, file: &'ast syn::File) {
        if has_cfg_test_attr(&file.attrs) {
            self.ranges.push((0, self.src.len()));
            return;
        }
        visit::visit_file(self, file);
    }

    fn visit_item(&mut self, item: &'ast Item) {
        if has_cfg_test_attr(item_attrs(item)) {
            self.record_node(quote::ToTokens::to_token_stream(item));
            return;
        }
        visit::visit_item(self, item);
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        if has_cfg_test_attr(impl_item_attrs(item)) {
            self.record_node(quote::ToTokens::to_token_stream(item));
            return;
        }
        visit::visit_impl_item(self, item);
    }

    fn visit_trait_item(&mut self, item: &'ast syn::TraitItem) {
        if has_cfg_test_attr(trait_item_attrs(item)) {
            self.record_node(quote::ToTokens::to_token_stream(item));
            return;
        }
        visit::visit_trait_item(self, item);
    }

    fn visit_field(&mut self, field: &'ast syn::Field) {
        if has_cfg_test_attr(&field.attrs) {
            self.record_node(quote::ToTokens::to_token_stream(field));
            return;
        }
        visit::visit_field(self, field);
    }

    fn visit_stmt(&mut self, stmt: &'ast syn::Stmt) {
        if stmt_is_cfg_test(stmt) {
            self.record_node(quote::ToTokens::to_token_stream(stmt));
            return;
        }
        visit::visit_stmt(self, stmt);
    }

    fn visit_arm(&mut self, arm: &'ast syn::Arm) {
        if has_cfg_test_attr(&arm.attrs) {
            self.record_node(quote::ToTokens::to_token_stream(arm));
            return;
        }
        visit::visit_arm(self, arm);
    }

    fn visit_variant(&mut self, variant: &'ast syn::Variant) {
        if has_cfg_test_attr(&variant.attrs) {
            self.record_node(quote::ToTokens::to_token_stream(variant));
            return;
        }
        visit::visit_variant(self, variant);
    }

    fn visit_field_value(&mut self, fv: &'ast syn::FieldValue) {
        if has_cfg_test_attr(&fv.attrs) {
            self.record_node(quote::ToTokens::to_token_stream(fv));
            return;
        }
        visit::visit_field_value(self, fv);
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        if has_cfg_test_attr(expr_attrs(expr)) {
            self.record_node(quote::ToTokens::to_token_stream(expr));
            return;
        }
        visit::visit_expr(self, expr);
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

pub(super) fn impl_item_attrs(item: &syn::ImplItem) -> &[Attribute] {
    match item {
        syn::ImplItem::Const(i) => &i.attrs,
        syn::ImplItem::Fn(i) => &i.attrs,
        syn::ImplItem::Type(i) => &i.attrs,
        syn::ImplItem::Macro(i) => &i.attrs,
        _ => &[],
    }
}

pub(super) fn trait_item_attrs(item: &syn::TraitItem) -> &[Attribute] {
    match item {
        syn::TraitItem::Const(i) => &i.attrs,
        syn::TraitItem::Fn(i) => &i.attrs,
        syn::TraitItem::Type(i) => &i.attrs,
        syn::TraitItem::Macro(i) => &i.attrs,
        _ => &[],
    }
}

pub(super) fn expr_attrs(expr: &Expr) -> &[Attribute] {
    match expr {
        Expr::Array(e) => &e.attrs,
        Expr::Assign(e) => &e.attrs,
        Expr::Async(e) => &e.attrs,
        Expr::Await(e) => &e.attrs,
        Expr::Binary(e) => &e.attrs,
        Expr::Block(e) => &e.attrs,
        Expr::Break(e) => &e.attrs,
        Expr::Call(e) => &e.attrs,
        Expr::Cast(e) => &e.attrs,
        Expr::Closure(e) => &e.attrs,
        Expr::Const(e) => &e.attrs,
        Expr::Continue(e) => &e.attrs,
        Expr::Field(e) => &e.attrs,
        Expr::ForLoop(e) => &e.attrs,
        Expr::Group(e) => &e.attrs,
        Expr::If(e) => &e.attrs,
        Expr::Index(e) => &e.attrs,
        Expr::Infer(e) => &e.attrs,
        Expr::Let(e) => &e.attrs,
        Expr::Lit(e) => &e.attrs,
        Expr::Loop(e) => &e.attrs,
        Expr::Macro(e) => &e.attrs,
        Expr::Match(e) => &e.attrs,
        Expr::MethodCall(e) => &e.attrs,
        Expr::Paren(e) => &e.attrs,
        Expr::Path(e) => &e.attrs,
        Expr::Range(e) => &e.attrs,
        Expr::RawAddr(e) => &e.attrs,
        Expr::Reference(e) => &e.attrs,
        Expr::Repeat(e) => &e.attrs,
        Expr::Return(e) => &e.attrs,
        Expr::Struct(e) => &e.attrs,
        Expr::Try(e) => &e.attrs,
        Expr::TryBlock(e) => &e.attrs,
        Expr::Tuple(e) => &e.attrs,
        Expr::Unary(e) => &e.attrs,
        Expr::Unsafe(e) => &e.attrs,
        Expr::While(e) => &e.attrs,
        Expr::Yield(e) => &e.attrs,
        _ => &[],
    }
}

pub(super) fn stmt_is_cfg_test(stmt: &syn::Stmt) -> bool {
    match stmt {
        syn::Stmt::Local(l) => has_cfg_test_attr(&l.attrs),
        syn::Stmt::Item(i) => has_cfg_test_attr(item_attrs(i)),
        syn::Stmt::Expr(e, _) => has_cfg_test_attr(expr_attrs(e)),
        syn::Stmt::Macro(m) => has_cfg_test_attr(&m.attrs),
    }
}

fn strip_rust_comments_and_strings(
    src: &str,
    line_starts: &[usize],
    skip_ranges: &[(usize, usize)],
    strip_strings: bool,
) -> String {
    let Ok(ts) = src.parse::<proc_macro2::TokenStream>() else {
        return src.to_string();
    };
    let mut out: Vec<u8> = src
        .bytes()
        .map(|b| if b == b'\n' { b'\n' } else { b' ' })
        .collect();
    copy_token_spans(src, line_starts, skip_ranges, ts, strip_strings, &mut out);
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

fn is_comment_span(src: &str, s: usize) -> bool {
    src[s..].starts_with("//") || src[s..].starts_with("/*")
}

fn span_in_skip_ranges(s: usize, e: usize, skip_ranges: &[(usize, usize)]) -> bool {
    skip_ranges.iter().any(|&(rs, re)| s >= rs && e <= re)
}

fn copy_span(
    src: &str,
    ls: &[usize],
    skip_ranges: &[(usize, usize)],
    sp: proc_macro2::Span,
    out: &mut [u8],
) {
    if let Some((s, e)) = span_bytes(src, ls, sp) {
        if !is_comment_span(src, s) && !span_in_skip_ranges(s, e, skip_ranges) {
            out[s..e].copy_from_slice(&src.as_bytes()[s..e]);
        }
    }
}

fn copy_token_spans(
    src: &str,
    ls: &[usize],
    skip_ranges: &[(usize, usize)],
    ts: proc_macro2::TokenStream,
    strip_str: bool,
    out: &mut [u8],
) {
    for tt in ts {
        match tt {
            proc_macro2::TokenTree::Group(g) => {
                if let Some((gs, ge)) = span_bytes(src, ls, g.span()) {
                    if is_comment_span(src, gs) || span_in_skip_ranges(gs, ge, skip_ranges) {
                        continue;
                    }
                }
                copy_span(src, ls, skip_ranges, g.span_open(), out);
                copy_token_spans(src, ls, skip_ranges, g.stream(), strip_str, out);
                copy_span(src, ls, skip_ranges, g.span_close(), out);
            }
            proc_macro2::TokenTree::Literal(lit) => {
                if let Some((s, e)) = span_bytes(src, ls, lit.span()) {
                    if is_comment_span(src, s) || span_in_skip_ranges(s, e, skip_ranges) {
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
            proc_macro2::TokenTree::Ident(id) => copy_span(src, ls, skip_ranges, id.span(), out),
            proc_macro2::TokenTree::Punct(p) => copy_span(src, ls, skip_ranges, p.span(), out),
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
        match fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_symlink() => {
                return octal_err(0, format!("symlink is forbidden: {}", p.display()));
            }
            Ok(m) if m.is_dir() => {
                if let Err(e) = collect_all_rs_files(&p.join("src"), None, &mut rs_files) {
                    return octal_err(0, e);
                }
            }
            Ok(_) => {}
            Err(e) => return octal_err(0, format!("symlink_metadata {}: {e}", p.display())),
        }
    }
    rs_files.sort();
    if rs_files.is_empty() {
        return octal_err(0, "No production .rs files found under crates/*/src");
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

impl OctalNofollowVisitor<'_> {
    fn check_lit_int(&mut self, lit: &LitInt) {
        let raw = lit.to_string();
        if raw.starts_with("0o") && lit.base10_digits() == "131072" {
            self.violations.push(format!(
                "{}:{}: hardcoded x86_64 O_NOFOLLOW octal literal `{raw}` (use `libc::O_NOFOLLOW`)",
                self.rel,
                lit.span().start().line
            ));
        }
    }

    fn scan_tokens(&mut self, ts: proc_macro2::TokenStream) {
        for tt in ts {
            match tt {
                proc_macro2::TokenTree::Group(g) => self.scan_tokens(g.stream()),
                proc_macro2::TokenTree::Literal(lit) => {
                    if let Ok(li) =
                        syn::parse2::<LitInt>(proc_macro2::TokenTree::Literal(lit).into())
                    {
                        self.check_lit_int(&li);
                    }
                }
                _ => {}
            }
        }
    }
}

impl<'ast> Visit<'ast> for OctalNofollowVisitor<'_> {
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
    fn visit_field(&mut self, field: &'ast syn::Field) {
        if !has_cfg_test_attr(&field.attrs) {
            visit::visit_field(self, field);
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
        if !has_cfg_test_attr(expr_attrs(expr)) {
            visit::visit_expr(self, expr);
        }
    }
    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.scan_tokens(mac.tokens.clone());
    }
    fn visit_lit_int(&mut self, lit: &'ast LitInt) {
        self.check_lit_int(lit);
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
