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
    let mut lines: Vec<String> = source.lines().map(ToOwned::to_owned).collect();
    if strip_cfg_test {
        if let Ok(file) = syn::parse_file(source) {
            let mut collector = CfgTestLineCollector::default();
            collector.visit_file(&file);
            let total = lines.len();
            for (start, end) in collector.ranges {
                for line_no in start..=end.min(total) {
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
    fn walk(ts: proc_macro2::TokenStream, lo: &mut usize, hi: &mut usize) {
        fn bump(sp: proc_macro2::Span, lo: &mut usize, hi: &mut usize) {
            let (s, e) = (sp.start().line, sp.end().line);
            if s > 0 {
                *lo = (*lo).min(s);
            }
            *hi = (*hi).max(e);
        }
        for tt in ts {
            bump(tt.span(), lo, hi);
            if let proc_macro2::TokenTree::Group(g) = tt {
                bump(g.span_open(), lo, hi);
                bump(g.span_close(), lo, hi);
                walk(g.stream(), lo, hi);
            }
        }
    }
    let (mut lo, mut hi) = (usize::MAX, 0usize);
    walk(ts, &mut lo, &mut hi);
    (lo <= hi && hi > 0).then_some((lo, hi))
}

impl<'ast> Visit<'ast> for CfgTestLineCollector {
    fn visit_file(&mut self, file: &'ast syn::File) {
        if has_cfg_test_attr(&file.attrs) {
            self.ranges.push((1, usize::MAX));
            return;
        }
        visit::visit_file(self, file);
    }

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

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        if has_cfg_test_attr(impl_item_attrs(item)) {
            self.ranges
                .extend(token_stream_line_range(quote::ToTokens::to_token_stream(
                    item,
                )));
            return;
        }
        visit::visit_impl_item(self, item);
    }

    fn visit_trait_item(&mut self, item: &'ast syn::TraitItem) {
        if has_cfg_test_attr(trait_item_attrs(item)) {
            self.ranges
                .extend(token_stream_line_range(quote::ToTokens::to_token_stream(
                    item,
                )));
            return;
        }
        visit::visit_trait_item(self, item);
    }

    fn visit_field(&mut self, field: &'ast syn::Field) {
        if has_cfg_test_attr(&field.attrs) {
            self.ranges
                .extend(token_stream_line_range(quote::ToTokens::to_token_stream(
                    field,
                )));
            return;
        }
        visit::visit_field(self, field);
    }

    fn visit_stmt(&mut self, stmt: &'ast syn::Stmt) {
        if stmt_is_cfg_test(stmt) {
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

pub(super) fn stmt_is_cfg_test(stmt: &syn::Stmt) -> bool {
    match stmt {
        syn::Stmt::Local(l) => has_cfg_test_attr(&l.attrs),
        syn::Stmt::Item(i) => has_cfg_test_attr(item_attrs(i)),
        syn::Stmt::Expr(e, _) => has_cfg_test_attr(expr_attrs(e)),
        syn::Stmt::Macro(m) => has_cfg_test_attr(&m.attrs),
    }
}

fn strip_rust_comments_and_strings(src: &str, strip_strings: bool) -> String {
    let Ok(ts) = src.parse::<proc_macro2::TokenStream>() else {
        return src.to_string();
    };
    let line_starts: Vec<usize> = std::iter::once(0)
        .chain(
            src.bytes()
                .enumerate()
                .filter_map(|(i, b)| (b == b'\n').then_some(i + 1)),
        )
        .collect();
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
    fn visit_stmt(&mut self, stmt: &'ast syn::Stmt) {
        if !stmt_is_cfg_test(stmt) {
            visit::visit_stmt(self, stmt);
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
