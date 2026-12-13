// SPDX-License-Identifier: GPL-3.0-or-later

//! `syn`-based Rust AST helpers for `#[cfg(test)]` filtering, source
//! preprocessing, and `NO_HARDCODED_O_NOFOLLOW_OCTAL`.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::fs;
use std::path::{Component, Path, PathBuf};

use syn::visit::{self, Visit};
use syn::{Attribute, Expr, Item, LitInt};

use super::{check_path_no_symlinks, collect_all_rs_files, NoHardcodedONofollowReport};

/// Returns the identifier string with any leading raw-identifier prefix (`r#`) stripped.
pub(crate) fn unraw_ident(ident: &syn::Ident) -> String {
    let s = ident.to_string();
    s.strip_prefix("r#").map(str::to_owned).unwrap_or(s)
}

/// Returns `true` if `tokens[idx]` (`>`) is the second character of a `->` or `=>` arrow.
pub(super) fn is_arrow_gt(tokens: &[proc_macro2::TokenTree], idx: usize) -> bool {
    idx > 0
        && matches!(
            tokens.get(idx - 1),
            Some(proc_macro2::TokenTree::Punct(prev))
                if prev.spacing() == proc_macro2::Spacing::Joint
                    && matches!(prev.as_char(), '-' | '=')
        )
}

/// A `cfg(...)` / `cfg_attr(...)` predicate, supporting Rust 1.88+ boolean
/// literals (`true` / `false`) in addition to standard `syn::Meta` predicates.
pub(crate) enum CfgPred {
    Bool(bool),
    Meta(Box<syn::Meta>),
}

impl syn::parse::Parse for CfgPred {
    fn parse(input: syn::parse::ParseStream<'_>) -> syn::Result<Self> {
        if input.peek(syn::LitBool) {
            let lit: syn::LitBool = input.parse()?;
            Ok(Self::Bool(lit.value()))
        } else {
            Ok(Self::Meta(Box::new(input.parse()?)))
        }
    }
}

/// Parsed arguments of `#[cfg_attr(<pred>, <attr1>, ...)]`.
pub(crate) struct CfgAttrArgs {
    pub pred: CfgPred,
    pub attrs: syn::punctuated::Punctuated<syn::Meta, syn::Token![,]>,
}

impl syn::parse::Parse for CfgAttrArgs {
    fn parse(input: syn::parse::ParseStream<'_>) -> syn::Result<Self> {
        let pred: CfgPred = input.parse()?;
        let attrs = if input.peek(syn::Token![,]) {
            let _comma: syn::Token![,] = input.parse()?;
            syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated(input)?
        } else {
            syn::punctuated::Punctuated::new()
        };
        Ok(Self { pred, attrs })
    }
}

pub(crate) fn cfg_pred_is_test(pred: &CfgPred) -> bool {
    match pred {
        CfgPred::Bool(_) => false,
        CfgPred::Meta(m) => meta_is_cfg_test(m),
    }
}

pub(crate) fn meta_has_path_override(meta: &syn::Meta) -> bool {
    if path_is_unraw_ident(meta.path(), "path") {
        true
    } else if path_is_unraw_ident(meta.path(), "cfg_attr") {
        match meta {
            syn::Meta::List(list) => list
                .parse_args::<CfgAttrArgs>()
                .map(|args| args.attrs.iter().any(meta_has_path_override))
                .unwrap_or(true),
            _ => false,
        }
    } else {
        false
    }
}

/// Returns `true` if `attr` is `#[path = "..."]`, `#[r#path = "..."]`, or an
/// arbitrarily nested `#[cfg_attr(..., path = "...")]` / `#[r#cfg_attr(..., r#path = "...")]`.
pub(crate) fn attr_has_path_override(attr: &Attribute) -> bool {
    meta_has_path_override(&attr.meta)
}

pub(crate) fn path_is_unraw_ident(path: &syn::Path, expected: &str) -> bool {
    path.leading_colon.is_none()
        && path.segments.len() == 1
        && matches!(path.segments[0].arguments, syn::PathArguments::None)
        && unraw_ident(&path.segments[0].ident) == expected
}

/// Returns `true` if the attribute body (inside `#[...]` / `#![...]`) is a
/// `cfg(test)` or `cfg(all(..., test, ...))` attribute.
#[cfg(test)]
fn is_cfg_test_attribute(attr_body: &str) -> bool {
    match syn::parse_str::<syn::Meta>(attr_body.trim()) {
        Ok(syn::Meta::List(list)) if path_is_unraw_ident(&list.path, "cfg") => {
            syn::parse2::<CfgPred>(list.tokens)
                .map(|p| cfg_pred_is_test(&p))
                .unwrap_or(false)
        }
        _ => false,
    }
}

pub(crate) fn meta_is_cfg_test(meta: &syn::Meta) -> bool {
    match meta {
        syn::Meta::Path(p) => path_is_unraw_ident(p, "test"),
        syn::Meta::List(list) if path_is_unraw_ident(&list.path, "all") => list
            .parse_args_with(
                syn::punctuated::Punctuated::<CfgPred, syn::Token![,]>::parse_terminated,
            )
            .map(|preds| preds.iter().any(cfg_pred_is_test))
            .unwrap_or(false),
        syn::Meta::List(list) if path_is_unraw_ident(&list.path, "any") => list
            .parse_args_with(
                syn::punctuated::Punctuated::<CfgPred, syn::Token![,]>::parse_terminated,
            )
            .map(|preds| {
                !preds.is_empty()
                    && preds
                        .iter()
                        .all(|p| matches!(p, CfgPred::Bool(false)) || cfg_pred_is_test(p))
                    && preds.iter().any(cfg_pred_is_test)
            })
            .unwrap_or(false),
        _ => false,
    }
}

/// Returns `true` if any attribute in `attrs` is `#[cfg(test)]` or `#[cfg(all(..., test))]`.
pub(crate) fn has_cfg_test_attr(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        path_is_unraw_ident(attr.path(), "cfg")
            && matches!(
                &attr.meta,
                syn::Meta::List(list)
                    if syn::parse2::<CfgPred>(list.tokens.clone())
                        .map(|p| cfg_pred_is_test(&p))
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
) -> Result<String, String> {
    let line_starts = compute_line_starts(source);
    let mut skip_ranges = Vec::new();
    if strip_cfg_test {
        let file = syn::parse_file(source)
            .map_err(|e| format!("failed parsing Rust AST with syn: {e}"))?;
        let mut collector = CfgTestSpanCollector {
            src: source,
            ls: &line_starts,
            ranges: Vec::new(),
        };
        collector.visit_file(&file);
        skip_ranges = collector.ranges;
    }
    strip_rust_comments_and_strings(source, &line_starts, &skip_ranges, strip_strings)
}

pub(crate) fn compute_line_starts(src: &str) -> Vec<usize> {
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

pub(crate) fn token_stream_byte_range(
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
        if expr_is_cfg_test(expr) {
            self.record_node(quote::ToTokens::to_token_stream(expr));
            return;
        }
        visit::visit_expr(self, expr);
    }
}

pub(crate) fn item_attrs(item: &Item) -> &[Attribute] {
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

pub(crate) fn impl_item_attrs(item: &syn::ImplItem) -> &[Attribute] {
    match item {
        syn::ImplItem::Const(i) => &i.attrs,
        syn::ImplItem::Fn(i) => &i.attrs,
        syn::ImplItem::Type(i) => &i.attrs,
        syn::ImplItem::Macro(i) => &i.attrs,
        _ => &[],
    }
}

pub(crate) fn trait_item_attrs(item: &syn::TraitItem) -> &[Attribute] {
    match item {
        syn::TraitItem::Const(i) => &i.attrs,
        syn::TraitItem::Fn(i) => &i.attrs,
        syn::TraitItem::Type(i) => &i.attrs,
        syn::TraitItem::Macro(i) => &i.attrs,
        _ => &[],
    }
}

pub(crate) fn expr_attrs(expr: &Expr) -> &[Attribute] {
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

/// Returns `true` if `expr` has a `#[cfg(test)]` attribute, accounting for `syn` 2.x
/// attaching statement-level attributes on `#[cfg(test)] v = ...;` to `Expr::Assign.left`
/// (and compound assignment `Expr::Binary.left`).
pub(crate) fn expr_is_cfg_test(expr: &Expr) -> bool {
    has_cfg_test_attr(expr_attrs(expr))
        || match expr {
            Expr::Assign(a) => expr_is_cfg_test(&a.left),
            Expr::Binary(b) => expr_is_cfg_test(&b.left),
            Expr::Cast(c) => expr_is_cfg_test(&c.expr),
            Expr::Range(r) => r.start.as_deref().is_some_and(expr_is_cfg_test),
            _ => false,
        }
}

pub(crate) fn stmt_is_cfg_test(stmt: &syn::Stmt) -> bool {
    match stmt {
        syn::Stmt::Local(l) => has_cfg_test_attr(&l.attrs),
        syn::Stmt::Item(i) => has_cfg_test_attr(item_attrs(i)),
        syn::Stmt::Expr(e, _) => expr_is_cfg_test(e),
        syn::Stmt::Macro(m) => has_cfg_test_attr(&m.attrs),
    }
}

fn strip_rust_comments_and_strings(
    src: &str,
    line_starts: &[usize],
    skip_ranges: &[(usize, usize)],
    strip_strings: bool,
) -> Result<String, String> {
    let ts = src
        .parse::<proc_macro2::TokenStream>()
        .map_err(|e| format!("failed lexing Rust token stream: {e}"))?;
    let mut out: Vec<u8> = src
        .bytes()
        .map(|b| if b == b'\n' { b'\n' } else { b' ' })
        .collect();
    copy_token_spans(src, line_starts, skip_ranges, ts, strip_strings, &mut out);
    String::from_utf8(out).map_err(|e| format!("preprocessed Rust source is not valid UTF-8: {e}"))
}

pub(crate) fn span_bytes(src: &str, ls: &[usize], sp: proc_macro2::Span) -> Option<(usize, usize)> {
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

fn collect_workspace_member_src_rs_files(
    dir: &Path,
    skip_member_dir: Option<&str>,
    out: &mut Vec<PathBuf>,
) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("read_dir {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("dir entry: {e}"))?;
        let p = entry.path();
        match fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(format!("symlink is forbidden: {}", p.display()));
            }
            Ok(m) if m.is_dir() => {
                if skip_member_dir.is_some_and(|skip| entry.file_name() == skip) {
                    continue;
                }
                collect_all_rs_files(&p.join("src"), None, out)?;
            }
            Ok(_) => {}
            Err(e) => return Err(format!("symlink_metadata {}: {e}", p.display())),
        }
    }
    Ok(())
}

pub(crate) fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir) => {}
                _ => out.push(comp.as_os_str()),
            },
            other => out.push(other.as_os_str()),
        }
    }
    out
}

struct ExtractedPathAttrs {
    paths: Vec<(String, bool)>,
    has_unconditional_path: bool,
}

fn collect_meta_path_attrs(
    meta: &syn::Meta,
    conditional: bool,
    in_cfg_test: bool,
    out: &mut ExtractedPathAttrs,
) {
    if path_is_unraw_ident(meta.path(), "path") {
        if let syn::Meta::NameValue(nv) = meta {
            if let Expr::Lit(el) = &nv.value {
                if let syn::Lit::Str(ls) = &el.lit {
                    out.paths.push((ls.value(), in_cfg_test));
                    if !conditional {
                        out.has_unconditional_path = true;
                    }
                }
            }
        }
    } else if path_is_unraw_ident(meta.path(), "cfg_attr") {
        if let syn::Meta::List(list) = meta {
            if let Ok(args) = list.parse_args::<CfgAttrArgs>() {
                let pred_is_test = cfg_pred_is_test(&args.pred);
                for nested in &args.attrs {
                    collect_meta_path_attrs(nested, true, in_cfg_test || pred_is_test, out);
                }
            }
        }
    }
}

fn extract_path_attrs(attrs: &[Attribute]) -> ExtractedPathAttrs {
    let mut out = ExtractedPathAttrs {
        paths: Vec::new(),
        has_unconditional_path: false,
    };
    for attr in attrs {
        collect_meta_path_attrs(&attr.meta, false, false, &mut out);
    }
    out
}

fn resolve_external_mod_candidates(
    parent_path: &Path,
    parent_is_dir_root: bool,
    mod_stack: &[(String, bool)],
    mod_name: &str,
    path_attr: Option<&str>,
) -> Vec<PathBuf> {
    let parent_dir = parent_path.parent().unwrap_or_else(|| Path::new(""));
    let file_name = parent_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let is_dir_root = matches!(file_name, "lib.rs" | "main.rs" | "mod.rs") || parent_is_dir_root;
    let outermost_is_path = mod_stack.first().is_some_and(|(_, is_path)| *is_path);

    let mut base =
        if is_dir_root || outermost_is_path || (path_attr.is_some() && mod_stack.is_empty()) {
            parent_dir.to_path_buf()
        } else {
            parent_path
                .file_stem()
                .map(|s| parent_dir.join(s))
                .unwrap_or_else(|| parent_dir.to_path_buf())
        };
    for (seg, _) in mod_stack {
        base.push(seg);
    }

    if let Some(rel) = path_attr {
        return vec![normalize_lexical_path(&base.join(rel))];
    }

    vec![
        normalize_lexical_path(&base.join(format!("{mod_name}.rs"))),
        normalize_lexical_path(&base.join(mod_name).join("mod.rs")),
    ]
}

fn is_named_dir_root(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|s| s.to_str()).unwrap_or(""),
        "lib.rs" | "main.rs" | "mod.rs"
    )
}

struct ExternalModCollector<'a> {
    parent_path: &'a Path,
    parent_is_dir_root: bool,
    in_cfg_test: bool,
    mod_stack: Vec<(String, bool)>,
    test_targets: Vec<(PathBuf, bool)>,
    prod_targets: Vec<(PathBuf, bool)>,
}

impl<'ast> Visit<'ast> for ExternalModCollector<'_> {
    fn visit_file(&mut self, file: &'ast syn::File) {
        let prev = self.in_cfg_test;
        if has_cfg_test_attr(&file.attrs) {
            self.in_cfg_test = true;
        }
        visit::visit_file(self, file);
        self.in_cfg_test = prev;
    }

    fn visit_item(&mut self, item: &'ast Item) {
        let prev = self.in_cfg_test;
        if has_cfg_test_attr(item_attrs(item)) {
            self.in_cfg_test = true;
        }
        visit::visit_item(self, item);
        self.in_cfg_test = prev;
    }

    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        let prev = self.in_cfg_test;
        if has_cfg_test_attr(&item.attrs) {
            self.in_cfg_test = true;
        }
        let mod_in_cfg_test = self.in_cfg_test;
        let mod_name = unraw_ident(&item.ident);
        let path_attrs = extract_path_attrs(&item.attrs);
        if item.content.is_none() {
            if !path_attrs.has_unconditional_path {
                let default_candidates = resolve_external_mod_candidates(
                    self.parent_path,
                    self.parent_is_dir_root,
                    &self.mod_stack,
                    &mod_name,
                    None,
                )
                .into_iter()
                .map(|p| {
                    let dir_root = is_named_dir_root(&p);
                    (p, dir_root)
                });
                if mod_in_cfg_test {
                    self.test_targets.extend(default_candidates);
                } else {
                    self.prod_targets.extend(default_candidates);
                }
            }
            for (path_attr, path_is_test) in &path_attrs.paths {
                // In `rustc`, any external module loaded via `#[path = "..."]`
                // (or `#[cfg_attr(..., path = "...")]`) gets `mod-rs`
                // (directory-root) status.
                let candidates = resolve_external_mod_candidates(
                    self.parent_path,
                    self.parent_is_dir_root,
                    &self.mod_stack,
                    &mod_name,
                    Some(path_attr.as_str()),
                )
                .into_iter()
                .map(|p| (p, true));
                if *path_is_test || mod_in_cfg_test {
                    self.test_targets.extend(candidates);
                } else {
                    self.prod_targets.extend(candidates);
                }
            }
        } else {
            if !path_attrs.has_unconditional_path {
                self.mod_stack.push((mod_name, false));
                visit::visit_item_mod(self, item);
                self.mod_stack.pop();
            }
            for (dir, dir_is_test) in path_attrs.paths {
                self.in_cfg_test = mod_in_cfg_test || dir_is_test;
                self.mod_stack.push((dir, true));
                visit::visit_item_mod(self, item);
                self.mod_stack.pop();
            }
        }
        self.in_cfg_test = prev;
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        let prev = self.in_cfg_test;
        if has_cfg_test_attr(impl_item_attrs(item)) {
            self.in_cfg_test = true;
        }
        visit::visit_impl_item(self, item);
        self.in_cfg_test = prev;
    }

    fn visit_trait_item(&mut self, item: &'ast syn::TraitItem) {
        let prev = self.in_cfg_test;
        if has_cfg_test_attr(trait_item_attrs(item)) {
            self.in_cfg_test = true;
        }
        visit::visit_trait_item(self, item);
        self.in_cfg_test = prev;
    }

    fn visit_stmt(&mut self, stmt: &'ast syn::Stmt) {
        let prev = self.in_cfg_test;
        if stmt_is_cfg_test(stmt) {
            self.in_cfg_test = true;
        }
        visit::visit_stmt(self, stmt);
        self.in_cfg_test = prev;
    }

    fn visit_arm(&mut self, arm: &'ast syn::Arm) {
        let prev = self.in_cfg_test;
        if has_cfg_test_attr(&arm.attrs) {
            self.in_cfg_test = true;
        }
        visit::visit_arm(self, arm);
        self.in_cfg_test = prev;
    }

    fn visit_field(&mut self, field: &'ast syn::Field) {
        let prev = self.in_cfg_test;
        if has_cfg_test_attr(&field.attrs) {
            self.in_cfg_test = true;
        }
        visit::visit_field(self, field);
        self.in_cfg_test = prev;
    }

    fn visit_variant(&mut self, variant: &'ast syn::Variant) {
        let prev = self.in_cfg_test;
        if has_cfg_test_attr(&variant.attrs) {
            self.in_cfg_test = true;
        }
        visit::visit_variant(self, variant);
        self.in_cfg_test = prev;
    }

    fn visit_field_value(&mut self, fv: &'ast syn::FieldValue) {
        let prev = self.in_cfg_test;
        if has_cfg_test_attr(&fv.attrs) {
            self.in_cfg_test = true;
        }
        visit::visit_field_value(self, fv);
        self.in_cfg_test = prev;
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        let prev = self.in_cfg_test;
        if expr_is_cfg_test(expr) {
            self.in_cfg_test = true;
        }
        visit::visit_expr(self, expr);
        self.in_cfg_test = prev;
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        let is_include = path_is_unraw_ident(&mac.path, "include")
            || (mac.path.segments.len() == 2
                && matches!(
                    unraw_ident(&mac.path.segments[0].ident).as_str(),
                    "core" | "std"
                )
                && unraw_ident(&mac.path.segments[1].ident) == "include");
        if is_include {
            let parsed_lit = syn::parse::Parser::parse2(
                |input: syn::parse::ParseStream<'_>| {
                    let lit: syn::LitStr = input.parse()?;
                    let _comma: Option<syn::Token![,]> = input.parse()?;
                    Ok(lit)
                },
                mac.tokens.clone(),
            );
            if let Ok(lit) = parsed_lit {
                let parent_dir = self.parent_path.parent().unwrap_or_else(|| Path::new(""));
                let target = normalize_lexical_path(&parent_dir.join(lit.value()));
                let target_dir_root = self.parent_is_dir_root || is_named_dir_root(&target);
                if self.in_cfg_test {
                    self.test_targets.push((target, target_dir_root));
                } else {
                    self.prod_targets.push((target, target_dir_root));
                }
            }
        }
        visit::visit_macro(self, mac);
    }
}

fn meta_has_prod_no_main(meta: &syn::Meta) -> bool {
    if path_is_unraw_ident(meta.path(), "no_main") {
        true
    } else if path_is_unraw_ident(meta.path(), "cfg_attr") {
        if let syn::Meta::List(list) = meta {
            if let Ok(args) = list.parse_args::<CfgAttrArgs>() {
                return !cfg_pred_is_test(&args.pred)
                    && args.attrs.iter().any(meta_has_prod_no_main);
            }
        }
        false
    } else {
        false
    }
}

fn file_has_prod_main_or_no_main(file: &syn::File) -> bool {
    if file.attrs.iter().any(|a| meta_has_prod_no_main(&a.meta)) {
        return true;
    }
    file.items.iter().any(|item| match item {
        Item::Fn(f) if !has_cfg_test_attr(&f.attrs) => unraw_ident(&f.sig.ident) == "main",
        _ => false,
    })
}

fn is_crate_target_root(path: &Path, file: &syn::File) -> bool {
    let comps: Vec<&std::ffi::OsStr> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s),
            _ => None,
        })
        .collect();
    let n = comps.len();
    if n >= 2 && comps[n - 2] == "src" && (comps[n - 1] == "lib.rs" || comps[n - 1] == "main.rs") {
        return true;
    }
    if n >= 4 && comps[n - 4] == "src" && comps[n - 3] == "bin" && comps[n - 1] == "main.rs" {
        return true;
    }
    if n >= 3
        && comps[n - 3] == "src"
        && comps[n - 2] == "bin"
        && comps[n - 1].to_str().is_some_and(|s| s.ends_with(".rs"))
    {
        return file_has_prod_main_or_no_main(file);
    }
    false
}

struct CollectedModEdges {
    prod_targets: Vec<(PathBuf, bool)>,
    test_targets: Vec<(PathBuf, bool)>,
}

fn collect_mod_edges_cached<'c>(
    parsed_map: &BTreeMap<PathBuf, &syn::File>,
    cache: &'c mut BTreeMap<(PathBuf, bool), CollectedModEdges>,
    node: &(PathBuf, bool),
) -> Option<&'c CollectedModEdges> {
    let &file = parsed_map.get(&node.0)?;
    let edges = cache.entry(node.clone()).or_insert_with(|| {
        let mut collector = ExternalModCollector {
            parent_path: &node.0,
            parent_is_dir_root: node.1,
            in_cfg_test: false,
            mod_stack: Vec::new(),
            test_targets: Vec::new(),
            prod_targets: Vec::new(),
        };
        collector.visit_file(file);
        CollectedModEdges {
            prod_targets: collector.prod_targets,
            test_targets: collector.test_targets,
        }
    });
    Some(edges)
}

fn compute_cfg_test_only_set<'a>(
    parsed_files: impl IntoIterator<Item = (&'a PathBuf, &'a syn::File)>,
) -> HashSet<PathBuf> {
    let parsed_map: BTreeMap<PathBuf, &'a syn::File> = parsed_files
        .into_iter()
        .map(|(norm, file)| (norm.clone(), file))
        .collect();
    let mut inner_cfg_test_files: BTreeSet<PathBuf> = BTreeSet::new();
    let mut crate_roots: BTreeSet<PathBuf> = BTreeSet::new();

    for (norm, &file) in &parsed_map {
        if has_cfg_test_attr(&file.attrs) {
            inner_cfg_test_files.insert(norm.clone());
        } else if is_crate_target_root(norm, file) {
            crate_roots.insert(norm.clone());
        }
    }

    let mut edge_cache: BTreeMap<(PathBuf, bool), CollectedModEdges> = BTreeMap::new();
    let mut prod_visited: BTreeSet<(PathBuf, bool)> = BTreeSet::new();
    let mut prod_reachable_files: BTreeSet<PathBuf> = BTreeSet::new();
    let mut prod_queue: VecDeque<(PathBuf, bool)> = VecDeque::new();
    let mut test_visited: BTreeSet<(PathBuf, bool)> = BTreeSet::new();
    let mut test_reachable_files: BTreeSet<PathBuf> = BTreeSet::new();
    let mut test_queue: VecDeque<(PathBuf, bool)> = VecDeque::new();

    // Seed production reachability from all crate target root files that do
    // not have an inner `#![cfg(test)]`.
    for root in &crate_roots {
        let node = (root.clone(), true);
        if prod_visited.insert(node.clone()) {
            prod_queue.push_back(node);
        }
    }

    while let Some(node) = prod_queue.pop_front() {
        prod_reachable_files.insert(node.0.clone());
        if let Some(edges) = collect_mod_edges_cached(&parsed_map, &mut edge_cache, &node) {
            for target in &edges.prod_targets {
                if !parsed_map.contains_key(&target.0) {
                    continue;
                }
                if inner_cfg_test_files.contains(&target.0) {
                    if test_visited.insert(target.clone()) {
                        test_queue.push_back(target.clone());
                    }
                } else if prod_visited.insert(target.clone()) {
                    prod_queue.push_back(target.clone());
                }
            }
            for target in &edges.test_targets {
                if parsed_map.contains_key(&target.0) && test_visited.insert(target.clone()) {
                    test_queue.push_back(target.clone());
                }
            }
        }
    }

    // Seed `#[cfg(test)]` reachability from inner `#![cfg(test)]` files as well
    // as all test edges discovered during production traversal.
    for path in &inner_cfg_test_files {
        let dir_root = is_named_dir_root(path) || is_crate_target_root(path, parsed_map[path]);
        let node = (path.clone(), dir_root);
        if test_visited.insert(node.clone()) {
            test_queue.push_back(node);
        }
    }

    while let Some(node) = test_queue.pop_front() {
        test_reachable_files.insert(node.0.clone());
        if let Some(edges) = collect_mod_edges_cached(&parsed_map, &mut edge_cache, &node) {
            for target in edges.prod_targets.iter().chain(edges.test_targets.iter()) {
                if parsed_map.contains_key(&target.0) && test_visited.insert(target.clone()) {
                    test_queue.push_back(target.clone());
                }
            }
        }
    }

    // Handle any remaining files not reachable from a standard crate root
    // (e.g., custom `[lib] path = "..."` targets or partial file lists).
    let unvisited: Vec<PathBuf> = parsed_map
        .keys()
        .filter(|p| {
            !prod_reachable_files.contains(*p)
                && !test_reachable_files.contains(*p)
                && !inner_cfg_test_files.contains(*p)
        })
        .cloned()
        .collect();
    if !unvisited.is_empty() {
        // Probe which `unvisited` files are transitively reachable via `#[cfg(test)]`
        // edges from other `unvisited` files (ignoring direct self-edges). Keep this
        // probe separate from `test_reachable_files` so pure cycles with no external
        // production entry are not falsely marked `cfg_test_only`.
        let mut probe_visited: BTreeSet<(PathBuf, bool)> = BTreeSet::new();
        let mut probe_reachable: BTreeSet<PathBuf> = BTreeSet::new();
        let mut probe_queue: VecDeque<(PathBuf, bool)> = VecDeque::new();
        for p in &unvisited {
            let node = (p.clone(), is_named_dir_root(p));
            if let Some(edges) = collect_mod_edges_cached(&parsed_map, &mut edge_cache, &node) {
                for target in &edges.test_targets {
                    if target.0 != *p
                        && parsed_map.contains_key(&target.0)
                        && probe_visited.insert(target.clone())
                    {
                        probe_queue.push_back(target.clone());
                    }
                }
            }
        }
        while let Some(node) = probe_queue.pop_front() {
            probe_reachable.insert(node.0.clone());
            if let Some(edges) = collect_mod_edges_cached(&parsed_map, &mut edge_cache, &node) {
                for target in edges.prod_targets.iter().chain(edges.test_targets.iter()) {
                    if parsed_map.contains_key(&target.0) && probe_visited.insert(target.clone()) {
                        probe_queue.push_back(target.clone());
                    }
                }
            }
        }

        for p in &unvisited {
            if file_has_prod_main_or_no_main(parsed_map[p]) || !probe_reachable.contains(p) {
                let node = (p.clone(), is_named_dir_root(p));
                if prod_visited.insert(node.clone()) {
                    prod_queue.push_back(node);
                }
            }
        }

        // Run prod + test BFS from seeded roots; if any `unvisited` files remain
        // completely uncovered (e.g., a pure cycle of length >= 2 with no external
        // entry), fail closed by seeding them into `prod_queue` and re-running.
        for pass in 0..2 {
            if pass == 1 {
                let mut seeded_cycle = false;
                for p in &unvisited {
                    if !prod_reachable_files.contains(p) && !test_reachable_files.contains(p) {
                        let node = (p.clone(), is_named_dir_root(p));
                        if prod_visited.insert(node.clone()) {
                            prod_queue.push_back(node);
                            seeded_cycle = true;
                        }
                    }
                }
                if !seeded_cycle {
                    break;
                }
            }
            while let Some(node) = prod_queue.pop_front() {
                prod_reachable_files.insert(node.0.clone());
                if let Some(edges) = collect_mod_edges_cached(&parsed_map, &mut edge_cache, &node) {
                    for target in &edges.prod_targets {
                        if !parsed_map.contains_key(&target.0) {
                            continue;
                        }
                        if inner_cfg_test_files.contains(&target.0) {
                            if test_visited.insert(target.clone()) {
                                test_queue.push_back(target.clone());
                            }
                        } else if prod_visited.insert(target.clone()) {
                            prod_queue.push_back(target.clone());
                        }
                    }
                    for target in &edges.test_targets {
                        if parsed_map.contains_key(&target.0) && test_visited.insert(target.clone())
                        {
                            test_queue.push_back(target.clone());
                        }
                    }
                }
            }
            while let Some(node) = test_queue.pop_front() {
                test_reachable_files.insert(node.0.clone());
                if let Some(edges) = collect_mod_edges_cached(&parsed_map, &mut edge_cache, &node) {
                    for target in edges.prod_targets.iter().chain(edges.test_targets.iter()) {
                        if parsed_map.contains_key(&target.0) && test_visited.insert(target.clone())
                        {
                            test_queue.push_back(target.clone());
                        }
                    }
                }
            }
        }
    }

    test_reachable_files
        .into_iter()
        .filter(|p| inner_cfg_test_files.contains(p) || !prod_reachable_files.contains(p))
        .collect()
}

/// Returns the set of normalized file paths in `rs_files` that are compiled only
/// under `#[cfg(test)]` (either via inner `#![cfg(test)]` or because they are
/// exclusively reachable from `#[cfg(test)]` module declarations and not
/// reachable from any production root).
pub(crate) fn collect_cfg_test_only_files(
    rs_files: &[PathBuf],
) -> Result<HashSet<PathBuf>, String> {
    let mut parsed: Vec<(PathBuf, syn::File)> = Vec::with_capacity(rs_files.len());
    for path in rs_files {
        let content = crate::read_regular_to_string_nofollow(path)
            .map_err(|e| format!("Failed reading {}: {e}", path.display()))?;
        let file = syn::parse_file(&content).map_err(|e| {
            format!(
                "Failed parsing Rust AST with syn in {}: {e}",
                path.display()
            )
        })?;
        parsed.push((normalize_lexical_path(path), file));
    }
    Ok(compute_cfg_test_only_set(
        parsed.iter().map(|(p, f)| (p, f)),
    ))
}

/// Scans production Rust sources under `crates/*/src` and `tools/*/src` (ignoring
/// `tools/target` and external `#[cfg(test)]` modules) for hardcoded x86_64 octal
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
    let mut rs_files = Vec::new();
    if let Err(e) = collect_workspace_member_src_rs_files(&crates_dir, None, &mut rs_files) {
        return octal_err(0, e);
    }
    match check_path_no_symlinks(repo_root, "tools") {
        Ok(Some(m)) if m.is_dir() => {
            if let Err(e) = collect_workspace_member_src_rs_files(
                &repo_root.join("tools"),
                Some("target"),
                &mut rs_files,
            ) {
                return octal_err(0, e);
            }
        }
        Ok(_) => {}
        Err(e) => return octal_err(0, e),
    }
    rs_files.sort();
    rs_files.dedup();
    if rs_files.is_empty() {
        return octal_err(0, "No production .rs files found under crates/*/src");
    }

    let (mut files_scanned, mut violations) = (0usize, Vec::new());
    let mut parsed_files: Vec<(PathBuf, String, syn::File)> = Vec::with_capacity(rs_files.len());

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
        let file = match syn::parse_file(&content) {
            Ok(f) => f,
            Err(e) => {
                violations.push(format!("{rel}: failed parsing Rust AST with syn: {e}"));
                continue;
            }
        };
        let norm = normalize_lexical_path(path);
        parsed_files.push((norm, rel, file));
    }

    let cfg_test_only =
        compute_cfg_test_only_set(parsed_files.iter().map(|(norm, _, file)| (norm, file)));

    for (norm, rel, file) in &parsed_files {
        if cfg_test_only.contains(norm) {
            continue;
        }
        OctalNofollowVisitor {
            rel,
            violations: &mut violations,
        }
        .visit_file(file);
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
        if !expr_is_cfg_test(expr) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn meta_is_cfg_test_handles_nested_any_and_all() {
        assert!(is_cfg_test_attribute("cfg(test)"));
        assert!(is_cfg_test_attribute("cfg(all(unix, test))"));
        assert!(is_cfg_test_attribute(
            "cfg(any(all(unix, test), all(windows, test)))"
        ));
        assert!(!is_cfg_test_attribute("cfg(any())"));
        assert!(!is_cfg_test_attribute("cfg(any(unix, test))"));
        assert!(!is_cfg_test_attribute("cfg(not(test))"));
    }

    #[test]
    fn preprocess_rust_source_fails_closed_on_parse_or_lex_error() {
        let ok = preprocess_rust_source("fn ok() { let _ = \"hi\"; }", true, true);
        assert!(ok.is_ok(), "{ok:?}");

        let bad_syn = preprocess_rust_source("fn broken( {", true, false);
        assert!(bad_syn.is_err(), "expected syn parse error");

        let bad_lex = preprocess_rust_source("let s = \"unterminated", false, true);
        assert!(bad_lex.is_err(), "expected token stream lex error");
    }

    #[test]
    fn octal_check_skips_external_cfg_test_modules_and_scans_tools_src() {
        let tmp = TempDir::new().unwrap();
        let crate_src = tmp.path().join("crates/demo/src");
        fs::create_dir_all(&crate_src).unwrap();
        fs::write(
            crate_src.join("lib.rs"),
            "#[cfg(test)]\nmod tests;\n#[cfg(test)]\n#[path = \"custom_tests.rs\"]\nmod custom;\npub fn ok() -> i32 { 1 }\n",
        )
        .unwrap();
        fs::write(
            crate_src.join("tests.rs"),
            "pub fn t() -> i32 { 0o400000 }\n",
        )
        .unwrap();
        fs::write(
            crate_src.join("custom_tests.rs"),
            "pub fn t2() -> i32 { 0o400_000 }\n",
        )
        .unwrap();

        // tools/target must be ignored
        let tools_target = tmp.path().join("tools/target/src");
        fs::create_dir_all(&tools_target).unwrap();
        fs::write(
            tools_target.join("ignored.rs"),
            "pub fn ignored() -> i32 { 0o400000 }\n",
        )
        .unwrap();

        let rep_ok = check_no_hardcoded_o_nofollow_octal(tmp.path());
        assert!(rep_ok.passed, "{rep_ok:?}");

        // tools/*/src must be scanned
        let tool_src = tmp.path().join("tools/my-tool/src");
        fs::create_dir_all(&tool_src).unwrap();
        fs::write(
            tool_src.join("lib.rs"),
            "pub fn bad_tool() -> i32 { 0o400000 }\n",
        )
        .unwrap();

        let rep_bad = check_no_hardcoded_o_nofollow_octal(tmp.path());
        assert!(!rep_bad.passed);
        assert!(
            rep_bad
                .violations
                .iter()
                .any(|v| v.contains("tools/my-tool/src/lib.rs")),
            "{rep_bad:?}"
        );
    }

    #[test]
    fn r1_01_prod_referenced_is_transitive_across_shared_prod_and_test_modules() {
        let tmp = TempDir::new().unwrap();
        let crate_src = tmp.path().join("crates/demo/src");
        fs::create_dir_all(crate_src.join("shared")).unwrap();
        fs::create_dir_all(crate_src.join("only_tests")).unwrap();

        // lib.rs references shared.rs in BOTH production and #[cfg(test)],
        // and references only_tests.rs exclusively in #[cfg(test)].
        fs::write(
            crate_src.join("lib.rs"),
            r#"mod shared;
#[cfg(test)]
#[path = "shared.rs"]
mod shared_test;
#[cfg(test)]
mod only_tests;
"#,
        )
        .unwrap();
        fs::write(
            crate_src.join("shared.rs"),
            "mod leaf;
",
        )
        .unwrap();
        fs::write(
            crate_src.join("shared/leaf.rs"),
            "pub fn bad_leaf() -> i32 { 0o400000 }
",
        )
        .unwrap();
        fs::write(
            crate_src.join("only_tests.rs"),
            "mod leaf;
",
        )
        .unwrap();
        fs::write(
            crate_src.join("only_tests/leaf.rs"),
            "pub fn test_only_leaf() -> i32 { 0o400000 }
",
        )
        .unwrap();

        let rep = check_no_hardcoded_o_nofollow_octal(tmp.path());
        assert_eq!(rep.rule, "NO_HARDCODED_O_NOFOLLOW_OCTAL");
        assert!(!rep.passed, "{rep:?}");
        assert!(
            rep.violations
                .iter()
                .all(|v| !v.contains("failed parsing") && !v.contains("failed to parse")),
            "{rep:?}"
        );
        assert!(
            rep.violations
                .iter()
                .any(|v| v.contains("crates/demo/src/shared/leaf.rs") && v.contains("0o400000")),
            "expected 2-hop prod leaf violation, got: {rep:?}"
        );
        assert!(
            rep.violations
                .iter()
                .all(|v| !v.contains("only_tests/leaf.rs")),
            "test-only 2-hop leaf must remain excluded: {rep:?}"
        );
    }

    #[test]
    fn r1_02_expr_is_cfg_test_handles_cast_and_range() {
        let code = r#"
            fn f() {
                #[cfg(test)]
                0o400000 as i32;
                #[cfg(test)]
                0o400000..0o400001;
            }
        "#;
        let file = syn::parse_file(code).expect("valid rust");
        let mut violations = Vec::new();
        OctalNofollowVisitor {
            rel: "crates/demo/src/lib.rs",
            violations: &mut violations,
        }
        .visit_file(&file);
        assert!(violations.is_empty(), "{violations:?}");
    }

    #[test]
    fn rc001_unraw_ident_and_attr_has_path_override() {
        let file = syn::parse_file(
            r#"
            #[path = "a.rs"]
            mod a;
            #[r#path = "b.rs"]
            mod b;
            #[cfg_attr(all(), path = "c.rs")]
            mod c;
            #[r#cfg_attr(all(), r#cfg_attr(unix, allow(dead_code), r#path = "d.rs"))]
            mod d;
            #[cfg_attr(all(), allow(dead_code))]
            mod e;
            "#,
        )
        .expect("valid rust");
        let results: Vec<(String, bool)> = file
            .items
            .iter()
            .filter_map(|it| match it {
                Item::Mod(m) => Some((
                    unraw_ident(&m.ident),
                    m.attrs.iter().any(attr_has_path_override),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            results,
            vec![
                ("a".into(), true),
                ("b".into(), true),
                ("c".into(), true),
                ("d".into(), true),
                ("e".into(), false),
            ]
        );
        let raw: syn::Ident = syn::parse_str("r#FirmwareDisassembly").unwrap();
        assert_eq!(unraw_ident(&raw), "FirmwareDisassembly");
    }

    #[test]
    fn r1_01_crate_target_roots_cannot_be_masked_by_cfg_test_path_refs() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("crates/demo/src");
        fs::create_dir_all(src.join("bin/subtool")).unwrap();

        // lib.rs references main.rs, itself, and bin targets inside #[cfg(test)].
        fs::write(
            src.join("lib.rs"),
            r#"
#[cfg(test)]
#[path = "main.rs"]
mod main_tests;
#[cfg(test)]
#[path = "lib.rs"]
mod self_tests;
#[cfg(test)]
#[path = "bin/cli.rs"]
mod cli_tests;
#[cfg(test)]
#[path = "bin/subtool/main.rs"]
mod subtool_tests;
pub fn bad_lib() -> i32 { 0o400000 }
"#,
        )
        .unwrap();
        fs::write(src.join("main.rs"), "mod main_sub;\nfn main() {}\n").unwrap();
        fs::write(
            src.join("main_sub.rs"),
            "pub fn bad_main_sub() -> i32 { 0o400000 }\n",
        )
        .unwrap();
        fs::write(src.join("bin/cli.rs"), "fn main() { let _ = 0o400000; }\n").unwrap();
        fs::write(
            src.join("bin/subtool/main.rs"),
            "fn main() { let _ = 0o400_000; }\n",
        )
        .unwrap();
        // A crate root with its own inner #![cfg(test)] MUST still be excluded.
        fs::write(
            src.join("bin/test_only_bin.rs"),
            "#![cfg(test)]\nfn main() { let _ = 0o400000; }\n",
        )
        .unwrap();

        let rep = check_no_hardcoded_o_nofollow_octal(tmp.path());
        assert!(!rep.passed, "{rep:?}");
        for expected in [
            "crates/demo/src/lib.rs",
            "crates/demo/src/main_sub.rs",
            "crates/demo/src/bin/cli.rs",
            "crates/demo/src/bin/subtool/main.rs",
        ] {
            assert!(
                rep.violations.iter().any(|v| v.contains(expected)),
                "expected violation in {expected}, got: {rep:?}"
            );
        }
        assert!(
            rep.violations
                .iter()
                .all(|v| !v.contains("test_only_bin.rs")),
            "inner #![cfg(test)] bin must stay excluded: {rep:?}"
        );
    }

    #[test]
    fn r1_02_external_mod_collector_handles_raw_idents_cfg_attr_paths_and_inline_path_dir() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("crates/demo/src");
        fs::create_dir_all(src.join("shared_dir")).unwrap();

        fs::write(
            src.join("lib.rs"),
            r#"
#[cfg(test)]
#[r#cfg_attr(unix, r#path = "test_unix.rs")]
#[cfg_attr(windows, path = "test_win.rs")]
mod r#os_tests;

#[path = "shared_dir"]
mod r#inline_prod {
    mod r#leaf;
}

#[cfg(test)]
#[path = "shared_dir/leaf.rs"]
mod leaf_test_ref;
"#,
        )
        .unwrap();
        fs::write(src.join("test_unix.rs"), "pub fn u() -> i32 { 0o400000 }\n").unwrap();
        fs::write(src.join("test_win.rs"), "pub fn w() -> i32 { 0o400000 }\n").unwrap();
        fs::write(
            src.join("shared_dir/leaf.rs"),
            "pub fn bad_leaf() -> i32 { 0o400000 }\n",
        )
        .unwrap();

        let rep = check_no_hardcoded_o_nofollow_octal(tmp.path());
        assert!(!rep.passed, "{rep:?}");
        assert!(
            rep.violations
                .iter()
                .any(|v| v.contains("shared_dir/leaf.rs")),
            "inline #[path = \"shared_dir\"] prod leaf must be scanned: {rep:?}"
        );
        assert!(
            rep.violations
                .iter()
                .all(|v| !v.contains("test_unix.rs") && !v.contains("test_win.rs")),
            "cfg_attr test targets must be excluded: {rep:?}"
        );

        let all_files = vec![
            src.join("lib.rs"),
            src.join("test_unix.rs"),
            src.join("test_win.rs"),
            src.join("shared_dir/leaf.rs"),
        ];
        let excluded = collect_cfg_test_only_files(&all_files).unwrap();
        assert!(excluded.contains(&normalize_lexical_path(&src.join("test_unix.rs"))));
        assert!(excluded.contains(&normalize_lexical_path(&src.join("test_win.rs"))));
        assert!(!excluded.contains(&normalize_lexical_path(&src.join("shared_dir/leaf.rs"))));
        assert!(!excluded.contains(&normalize_lexical_path(&src.join("lib.rs"))));
    }

    #[test]
    fn r1_03_external_mod_collector_tracks_cfg_test_in_impl_trait_arm_and_expr() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("crates/demo/src");
        fs::create_dir_all(&src).unwrap();

        fs::write(
            src.join("lib.rs"),
            r#"
struct S;
impl S {
    #[cfg(test)]
    fn f() {
        #[path = "from_impl.rs"]
        mod m1;
    }
}
trait T {
    #[cfg(test)]
    fn g() {
        #[path = "from_trait.rs"]
        mod m2;
    }
}
fn h(x: i32) {
    match x {
        #[cfg(test)]
        1 => {
            #[path = "from_arm.rs"]
            mod m3;
        }
        _ => {}
    }
    let _ = (
        #[cfg(test)]
        {
            #[path = "from_expr.rs"]
            mod m4;
            0
        }
    );
}
"#,
        )
        .unwrap();
        for f in [
            "from_impl.rs",
            "from_trait.rs",
            "from_arm.rs",
            "from_expr.rs",
        ] {
            fs::write(src.join(f), "pub fn t() -> i32 { 0o400000 }\n").unwrap();
        }

        let rep = check_no_hardcoded_o_nofollow_octal(tmp.path());
        assert!(
            rep.passed,
            "external mods inside cfg(test) impl/trait/arm/expr must be excluded: {rep:?}"
        );
    }

    #[test]
    fn r1_04_and_r1_05_preprocess_octal_variants_and_fail_closed_cfg_attr() {
        // UTF-8, line preservation, comments, strings, cfg(test)
        let src = "fn alpha() {\n    // café comment\n    let s = \"héllo\\nworld\";\n    #[cfg(test)]\n    let _t = 0o400000;\n    /* multi\n       line */\n    let r = r#\"raw\"#;\n    let x = 42;\n}\n";
        let cleaned = preprocess_rust_source(src, true, true).unwrap();
        assert_eq!(cleaned.lines().count(), src.lines().count());
        assert!(!cleaned.contains("café"));
        assert!(!cleaned.contains("héllo"));
        assert!(!cleaned.contains("0o400000"));
        assert!(!cleaned.contains("multi"));
        assert!(!cleaned.contains("raw"));
        assert!(cleaned.contains("let x = 42;"));

        let keep_strings = preprocess_rust_source(src, false, false).unwrap();
        assert!(keep_strings.contains("héllo"));
        assert!(keep_strings.contains("0o400000"));
        assert!(!keep_strings.contains("café"));

        // OctalNofollowVisitor: leading zeros, suffixes, macros, non-matching radices
        let octal_src = r#"
            fn f() {
                let _a = 0o00400_000i32;
                let _b = 0o400000usize;
                let _c = vec![0o0400_000_u32];
                let _ok1 = 131072;
                let _ok2 = 0x20000;
                let _ok3 = 0o400001;
            }
        "#;
        let file = syn::parse_file(octal_src).unwrap();
        let mut violations = Vec::new();
        OctalNofollowVisitor {
            rel: "crates/demo/src/lib.rs",
            violations: &mut violations,
        }
        .visit_file(&file);
        assert_eq!(violations.len(), 3, "{violations:?}");

        // R1-05: malformed cfg_attr fails closed in attr_has_path_override
        let malformed_attr: syn::File = syn::parse_file("#[cfg_attr(bad == ==)] mod m;").unwrap();
        if let Item::Mod(m) = &malformed_attr.items[0] {
            assert!(attr_has_path_override(&m.attrs[0]));
        } else {
            panic!("expected mod item");
        }
    }

    #[test]
    fn f1_r1_01_conditional_cfg_attr_path_keeps_default_candidates_for_external_and_inline_mods() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("crates/demo/src");
        fs::create_dir_all(src.join("inline_cond")).unwrap();
        fs::create_dir_all(src.join("inline_win")).unwrap();

        fs::write(
            src.join("lib.rs"),
            r#"
#[cfg_attr(windows, path = "p_win.rs")]
mod p;
#[cfg(test)]
#[path = "p.rs"]
mod p_test;

#[cfg(test)]
#[cfg_attr(windows, path = "t_win.rs")]
mod t;

#[cfg_attr(windows, path = "inline_win")]
mod inline_cond {
    mod leaf;
}
#[cfg(test)]
#[path = "inline_cond/leaf.rs"]
mod inline_leaf_test;
"#,
        )
        .unwrap();
        fs::write(src.join("p.rs"), "pub fn bad_p() -> i32 { 0o400000 }\n").unwrap();
        fs::write(
            src.join("p_win.rs"),
            "pub fn bad_p_win() -> i32 { 0o400000 }\n",
        )
        .unwrap();
        fs::write(src.join("t.rs"), "pub fn ok_t() -> i32 { 0o400000 }\n").unwrap();
        fs::write(
            src.join("t_win.rs"),
            "pub fn ok_t_win() -> i32 { 0o400000 }\n",
        )
        .unwrap();
        fs::write(
            src.join("inline_cond/leaf.rs"),
            "pub fn bad_inline_default() -> i32 { 0o400000 }\n",
        )
        .unwrap();
        fs::write(
            src.join("inline_win/leaf.rs"),
            "pub fn bad_inline_win() -> i32 { 0o400000 }\n",
        )
        .unwrap();

        let all_files = vec![
            src.join("lib.rs"),
            src.join("p.rs"),
            src.join("p_win.rs"),
            src.join("t.rs"),
            src.join("t_win.rs"),
            src.join("inline_cond/leaf.rs"),
            src.join("inline_win/leaf.rs"),
        ];
        let excluded = collect_cfg_test_only_files(&all_files).unwrap();
        assert!(!excluded.contains(&normalize_lexical_path(&src.join("p.rs"))));
        assert!(!excluded.contains(&normalize_lexical_path(&src.join("p_win.rs"))));
        assert!(!excluded.contains(&normalize_lexical_path(&src.join("inline_cond/leaf.rs"))));
        assert!(!excluded.contains(&normalize_lexical_path(&src.join("inline_win/leaf.rs"))));
        assert!(excluded.contains(&normalize_lexical_path(&src.join("t.rs"))));
        assert!(excluded.contains(&normalize_lexical_path(&src.join("t_win.rs"))));

        let rep = check_no_hardcoded_o_nofollow_octal(tmp.path());
        assert!(!rep.passed, "{rep:?}");
        for expected in [
            "crates/demo/src/p.rs",
            "crates/demo/src/p_win.rs",
            "crates/demo/src/inline_cond/leaf.rs",
            "crates/demo/src/inline_win/leaf.rs",
        ] {
            assert!(
                rep.violations.iter().any(|v| v.contains(expected)),
                "expected violation in {expected}, got: {rep:?}"
            );
        }
        for skipped in ["crates/demo/src/t.rs", "crates/demo/src/t_win.rs"] {
            assert!(
                rep.violations.iter().all(|v| !v.contains(skipped)),
                "expected {skipped} to be excluded, got: {rep:?}"
            );
        }
    }

    #[test]
    fn f1_r1_02_normalize_lexical_path_preserves_leading_parent_dirs_and_clamps_root() {
        assert_eq!(
            normalize_lexical_path(Path::new("../a.rs")),
            PathBuf::from("../a.rs")
        );
        assert_eq!(
            normalize_lexical_path(Path::new("a/../../b.rs")),
            PathBuf::from("../b.rs")
        );
        assert_eq!(
            normalize_lexical_path(Path::new("/a/../../b")),
            PathBuf::from("/b")
        );
        assert_eq!(normalize_lexical_path(Path::new("/..")), PathBuf::from("/"));
        assert_eq!(
            normalize_lexical_path(Path::new("../../a/./b")),
            PathBuf::from("../../a/b")
        );
    }

    #[test]
    fn f1_r1_03_bin_non_root_helper_resolves_submodule_in_helper_dir() {
        // Test-only chain: lib.rs (#[cfg(test)] mod bin) -> src/bin/mod.rs -> src/bin/helper.rs (no fn main) -> src/bin/helper/sub.rs
        let tmp_test = TempDir::new().unwrap();
        let src_t = tmp_test.path().join("crates/demo/src");
        fs::create_dir_all(src_t.join("bin/helper")).unwrap();
        fs::write(src_t.join("lib.rs"), "#[cfg(test)]\nmod bin;\n").unwrap();
        fs::write(src_t.join("bin/mod.rs"), "mod helper;\n").unwrap();
        fs::write(src_t.join("bin/helper.rs"), "mod sub;\n").unwrap();
        fs::write(
            src_t.join("bin/helper/sub.rs"),
            "pub fn t() -> i32 { 0o400000 }\n",
        )
        .unwrap();

        let excluded = collect_cfg_test_only_files(&[
            src_t.join("lib.rs"),
            src_t.join("bin/mod.rs"),
            src_t.join("bin/helper.rs"),
            src_t.join("bin/helper/sub.rs"),
        ])
        .unwrap();
        assert!(excluded.contains(&normalize_lexical_path(&src_t.join("bin/mod.rs"))));
        assert!(excluded.contains(&normalize_lexical_path(&src_t.join("bin/helper.rs"))));
        assert!(excluded.contains(&normalize_lexical_path(&src_t.join("bin/helper/sub.rs"))));
        let rep_t = check_no_hardcoded_o_nofollow_octal(tmp_test.path());
        assert!(rep_t.passed, "{rep_t:?}");

        // Prod chain: lib.rs (mod bin; + #[cfg(test)] #[path = "bin/helper/sub.rs"] mod sub_t;) -> must NOT mask sub.rs
        let tmp_prod = TempDir::new().unwrap();
        let src_p = tmp_prod.path().join("crates/demo/src");
        fs::create_dir_all(src_p.join("bin/helper")).unwrap();
        fs::write(
            src_p.join("lib.rs"),
            "mod bin;\n#[cfg(test)]\n#[path = \"bin/helper/sub.rs\"]\nmod sub_t;\n",
        )
        .unwrap();
        fs::write(src_p.join("bin/mod.rs"), "mod helper;\n").unwrap();
        fs::write(src_p.join("bin/helper.rs"), "mod sub;\n").unwrap();
        fs::write(
            src_p.join("bin/helper/sub.rs"),
            "pub fn bad() -> i32 { 0o400000 }\n",
        )
        .unwrap();

        let rep_p = check_no_hardcoded_o_nofollow_octal(tmp_prod.path());
        assert!(!rep_p.passed, "{rep_p:?}");
        assert!(
            rep_p
                .violations
                .iter()
                .any(|v| v.contains("crates/demo/src/bin/helper/sub.rs")),
            "expected prod violation in src/bin/helper/sub.rs, got: {rep_p:?}"
        );
    }

    #[test]
    fn f1_r1_04_unraw_cfg_test_and_syn_error_detail_preserved() {
        assert!(is_cfg_test_attribute("r#cfg(r#test)"));
        assert!(is_cfg_test_attribute("r#cfg(r#all(unix, r#test))"));
        assert!(is_cfg_test_attribute("cfg(r#any(r#test))"));

        let file = syn::parse_file(
            r#"
            #[r#cfg(r#test)]
            fn t() { let _ = 0o400000; }
            #[r#cfg(r#all(unix, r#test))]
            fn t2() { let _ = 0o400000; }
            "#,
        )
        .unwrap();
        let mut violations = Vec::new();
        OctalNofollowVisitor {
            rel: "crates/demo/src/lib.rs",
            violations: &mut violations,
        }
        .visit_file(&file);
        assert!(violations.is_empty(), "{violations:?}");

        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("crates/demo/src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("lib.rs"), "fn broken( {\n").unwrap();
        let rep = check_no_hardcoded_o_nofollow_octal(tmp.path());
        assert!(!rep.passed);
        assert!(
            rep.violations
                .iter()
                .any(|v| v.contains("failed parsing Rust AST with syn:") && v.len() > 50),
            "expected syn error details in violation, got: {rep:?}"
        );
    }

    #[test]
    fn r1_01_qualified_tool_path_and_no_main_attrs_are_not_misclassified() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("crates/demo/src");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("lib.rs"),
            r#"
#[tool::path = "other.rs"]
mod prod_mod;

#[cfg(test)]
#[path = "prod_mod.rs"]
mod t;
"#,
        )
        .unwrap();
        fs::write(
            src.join("prod_mod.rs"),
            "pub fn bad() -> i32 { 0o400000 }\n",
        )
        .unwrap();
        fs::write(src.join("other.rs"), "pub fn unused() {}\n").unwrap();

        let excluded = collect_cfg_test_only_files(&[
            src.join("lib.rs"),
            src.join("prod_mod.rs"),
            src.join("other.rs"),
        ])
        .unwrap();
        assert!(
            !excluded.contains(&normalize_lexical_path(&src.join("prod_mod.rs"))),
            "prod_mod.rs must remain in prod set, got excluded: {excluded:?}"
        );

        let parsed = syn::parse_file(
            r#"
#![tool::no_main]
#[tool::path = "other.rs"]
mod prod_mod;
"#,
        )
        .unwrap();
        assert!(!file_has_prod_main_or_no_main(&parsed));
        if let Item::Mod(m) = &parsed.items[0] {
            assert!(!attr_has_path_override(&m.attrs[0]));
        } else {
            panic!("expected Item::Mod");
        }
    }

    #[test]
    fn r1_02_cfg_attr_test_path_marks_external_and_inline_targets_as_test_only() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("crates/demo/src");
        fs::create_dir_all(src.join("m")).unwrap();
        fs::create_dir_all(src.join("test_dir")).unwrap();

        fs::write(
            src.join("lib.rs"),
            r#"
#[cfg_attr(test, path = "mock_backend.rs")]
mod backend;

#[cfg_attr(all(unix, test), path = "test_dir")]
mod m {
    mod leaf;
}
"#,
        )
        .unwrap();
        fs::write(
            src.join("backend.rs"),
            "pub fn prod() -> i32 { 0o400000 }\n",
        )
        .unwrap();
        fs::write(
            src.join("mock_backend.rs"),
            "pub fn mock() -> i32 { 0o400000 }\n",
        )
        .unwrap();
        fs::write(
            src.join("m/leaf.rs"),
            "pub fn prod_leaf() -> i32 { 0o400000 }\n",
        )
        .unwrap();
        fs::write(
            src.join("test_dir/leaf.rs"),
            "pub fn test_leaf() -> i32 { 0o400000 }\n",
        )
        .unwrap();

        let excluded = collect_cfg_test_only_files(&[
            src.join("lib.rs"),
            src.join("backend.rs"),
            src.join("mock_backend.rs"),
            src.join("m/leaf.rs"),
            src.join("test_dir/leaf.rs"),
        ])
        .unwrap();
        assert!(excluded.contains(&normalize_lexical_path(&src.join("mock_backend.rs"))));
        assert!(excluded.contains(&normalize_lexical_path(&src.join("test_dir/leaf.rs"))));
        assert!(!excluded.contains(&normalize_lexical_path(&src.join("backend.rs"))));
        assert!(!excluded.contains(&normalize_lexical_path(&src.join("m/leaf.rs"))));
    }

    #[test]
    fn r1_03_include_macro_tracks_prod_and_cfg_test_targets() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("crates/demo/src");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("lib.rs"),
            r#"
include!("prod_inc.rs");

#[cfg(test)]
#[path = "prod_inc.rs"]
mod shadow_prod;

#[cfg(test)]
include!("test_only_inc.rs");
"#,
        )
        .unwrap();
        fs::write(
            src.join("prod_inc.rs"),
            "pub fn prod_inc() -> i32 { 0o400000 }\n",
        )
        .unwrap();
        fs::write(
            src.join("test_only_inc.rs"),
            "pub fn test_inc() -> i32 { 0o400000 }\n",
        )
        .unwrap();

        let excluded = collect_cfg_test_only_files(&[
            src.join("lib.rs"),
            src.join("prod_inc.rs"),
            src.join("test_only_inc.rs"),
        ])
        .unwrap();
        assert!(
            !excluded.contains(&normalize_lexical_path(&src.join("prod_inc.rs"))),
            "prod include! target must not be masked by #[cfg(test)] mod: {excluded:?}"
        );
        assert!(
            excluded.contains(&normalize_lexical_path(&src.join("test_only_inc.rs"))),
            "#[cfg(test)] include! target must be excluded: {excluded:?}"
        );
    }

    #[test]
    fn r1_01_cfg_attr_no_main_recognizes_prod_and_rejects_cfg_test() {
        let prod = syn::parse_file(
            r#"
#![cfg_attr(not(test), no_main)]
"#,
        )
        .unwrap();
        assert!(
            file_has_prod_main_or_no_main(&prod),
            "#![cfg_attr(not(test), no_main)] must count as a production no_main entry point"
        );

        let nested_prod = syn::parse_file(
            r#"
#![cfg_attr(not(test), cfg_attr(unix, no_main))]
"#,
        )
        .unwrap();
        assert!(
            file_has_prod_main_or_no_main(&nested_prod),
            "nested prod cfg_attr(..., no_main) must count as a production no_main entry point"
        );

        let test_only = syn::parse_file(
            r#"
#![cfg_attr(test, no_main)]
"#,
        )
        .unwrap();
        assert!(
            !file_has_prod_main_or_no_main(&test_only),
            "#![cfg_attr(test, no_main)] must not count as a production entry point"
        );

        let nested_test_only = syn::parse_file(
            r#"
#![cfg_attr(not(test), cfg_attr(all(unix, test), no_main))]
"#,
        )
        .unwrap();
        assert!(
            !file_has_prod_main_or_no_main(&nested_test_only),
            "nested cfg_attr with test predicate must not count as a production entry point"
        );
    }

    #[test]
    fn r10_04_external_mod_collector_guards_cfg_test_fields_and_variants() {
        let tmp = tempfile::TempDir::new().unwrap();
        let src = tmp.path().join("crates/demo/src");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("lib.rs"),
            r#"
pub struct S {
    #[cfg(test)]
    pub test_field: [u8; { include!("test_field_inc.rs"); 1 }],
    pub prod_field: [u8; { include!("prod_field_inc.rs"); 1 }],
}

pub enum E {
    #[cfg(test)]
    TestVariant = { include!("test_variant_inc.rs"); 1 },
    ProdVariant = 0,
}
"#,
        )
        .unwrap();
        fs::write(src.join("test_field_inc.rs"), "pub const A: usize = 1;\n").unwrap();
        fs::write(src.join("prod_field_inc.rs"), "pub const B: usize = 1;\n").unwrap();
        fs::write(src.join("test_variant_inc.rs"), "pub const C: isize = 1;\n").unwrap();

        let excluded = collect_cfg_test_only_files(&[
            src.join("lib.rs"),
            src.join("test_field_inc.rs"),
            src.join("prod_field_inc.rs"),
            src.join("test_variant_inc.rs"),
        ])
        .unwrap();
        assert!(
            excluded.contains(&normalize_lexical_path(&src.join("test_field_inc.rs"))),
            "#[cfg(test)] struct field include! target must be excluded: {excluded:?}"
        );
        assert!(
            excluded.contains(&normalize_lexical_path(&src.join("test_variant_inc.rs"))),
            "#[cfg(test)] enum variant include! target must be excluded: {excluded:?}"
        );
        assert!(
            !excluded.contains(&normalize_lexical_path(&src.join("prod_field_inc.rs"))),
            "production struct field include! target must not be excluded: {excluded:?}"
        );
    }

    #[test]
    fn r1_01_path_loaded_module_resolves_children_relative_to_parent_dir_in_prod() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("crates/demo/src");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("lib.rs"),
            r#"
#[path = "prod_entry.rs"]
mod entry;

#[cfg(test)]
#[path = "sub.rs"]
mod shadow_sub;
"#,
        )
        .unwrap();
        fs::write(src.join("prod_entry.rs"), "pub mod sub;\n").unwrap();
        fs::write(src.join("sub.rs"), "pub fn sub_fn() -> i32 { 1 }\n").unwrap();

        let excluded = collect_cfg_test_only_files(&[
            src.join("lib.rs"),
            src.join("prod_entry.rs"),
            src.join("sub.rs"),
        ])
        .unwrap();
        assert!(
            !excluded.contains(&normalize_lexical_path(&src.join("sub.rs"))),
            "sub.rs loaded from #[path]-loaded prod_entry.rs must not be cfg_test_only: {excluded:?}"
        );
    }

    #[test]
    fn r1_01_path_loaded_module_resolves_children_relative_to_parent_dir_in_cfg_test() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("crates/demo/src");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("lib.rs"),
            r#"
#[cfg(test)]
#[path = "test_entry.rs"]
mod test_entry;
"#,
        )
        .unwrap();
        fs::write(src.join("test_entry.rs"), "mod test_helper;\n").unwrap();
        fs::write(src.join("test_helper.rs"), "pub fn helper() -> i32 { 1 }\n").unwrap();

        let excluded = collect_cfg_test_only_files(&[
            src.join("lib.rs"),
            src.join("test_entry.rs"),
            src.join("test_helper.rs"),
        ])
        .unwrap();
        assert!(
            excluded.contains(&normalize_lexical_path(&src.join("test_helper.rs"))),
            "test_helper.rs loaded from #[cfg(test)] #[path]-loaded test_entry.rs must be cfg_test_only: {excluded:?}"
        );
    }

    #[test]
    fn r12_r1_01_mixed_prod_mod_and_cfg_test_path_do_not_conflate_dir_root_edges() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("crates/demo/src");
        fs::create_dir_all(src.join("shared")).unwrap();
        fs::write(
            src.join("lib.rs"),
            r#"
mod shared;

#[cfg(test)]
#[path = "shared.rs"]
mod test_shared;
"#,
        )
        .unwrap();
        fs::write(
            src.join("shared.rs"),
            "pub mod sub;
",
        )
        .unwrap();
        fs::write(
            src.join("shared/sub.rs"),
            "pub fn prod_sub() -> i32 { 0o400000 }
",
        )
        .unwrap();
        fs::write(
            src.join("sub.rs"),
            "pub fn test_only_sub() -> i32 { 0o400000 }
",
        )
        .unwrap();

        let excluded = collect_cfg_test_only_files(&[
            src.join("lib.rs"),
            src.join("shared.rs"),
            src.join("shared/sub.rs"),
            src.join("sub.rs"),
        ])
        .unwrap();
        assert!(
            !excluded.contains(&normalize_lexical_path(&src.join("shared.rs"))),
            "shared.rs is loaded in prod and must not be cfg_test_only: {excluded:?}"
        );
        assert!(
            !excluded.contains(&normalize_lexical_path(&src.join("shared/sub.rs"))),
            "shared/sub.rs is loaded via non-dir-root prod mod shared and must not be cfg_test_only: {excluded:?}"
        );
        assert!(
            excluded.contains(&normalize_lexical_path(&src.join("sub.rs"))),
            "sub.rs is reachable only via #[cfg(test)] #[path = \"shared.rs\"] dir-root edge and must be cfg_test_only: {excluded:?}"
        );
    }

    #[test]
    fn r12_r1_01_path_only_prod_module_has_no_phantom_non_dir_root_edge() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("crates/demo/src");
        fs::create_dir_all(src.join("entry")).unwrap();
        fs::write(
            src.join("lib.rs"),
            r#"
#[path = "entry.rs"]
mod entry;

#[cfg(test)]
#[path = "entry/sub.rs"]
mod test_only_sub;
"#,
        )
        .unwrap();
        fs::write(
            src.join("entry.rs"),
            "pub mod sub;
",
        )
        .unwrap();
        fs::write(
            src.join("sub.rs"),
            "pub fn prod_sub() -> i32 { 1 }
",
        )
        .unwrap();
        fs::write(
            src.join("entry/sub.rs"),
            "pub fn test_sub() -> i32 { 0o400000 }
",
        )
        .unwrap();

        let excluded = collect_cfg_test_only_files(&[
            src.join("lib.rs"),
            src.join("entry.rs"),
            src.join("sub.rs"),
            src.join("entry/sub.rs"),
        ])
        .unwrap();
        assert!(
            !excluded.contains(&normalize_lexical_path(&src.join("entry.rs"))),
            "entry.rs is loaded in prod and must not be cfg_test_only: {excluded:?}"
        );
        assert!(
            !excluded.contains(&normalize_lexical_path(&src.join("sub.rs"))),
            "sub.rs is loaded from #[path]-loaded entry.rs and must not be cfg_test_only: {excluded:?}"
        );
        assert!(
            excluded.contains(&normalize_lexical_path(&src.join("entry/sub.rs"))),
            "entry/sub.rs must not gain a phantom non-dir-root prod edge from #[path]-only entry.rs: {excluded:?}"
        );
    }

    #[test]
    fn r13_r10_01_cfg_pred_bool_literals_in_cfg_and_cfg_attr() {
        // `#[cfg(all(true, test))]` and `#[cfg(any(false, test))]` are cfg(test).
        assert!(is_cfg_test_attribute("cfg(all(true, test))"));
        assert!(is_cfg_test_attribute("cfg(any(false, test))"));
        assert!(!is_cfg_test_attribute("cfg(any(true, test))"));
        assert!(!is_cfg_test_attribute("cfg(any(false, false))"));
        assert!(!is_cfg_test_attribute("cfg(true)"));

        // `#[cfg_attr(true, path = "shared.rs")]` vs `#[cfg_attr(true, doc = "x")]`.
        let path_meta: syn::Meta = syn::parse_str(r#"cfg_attr(true, path = "shared.rs")"#).unwrap();
        assert!(meta_has_path_override(&path_meta));

        let doc_meta: syn::Meta = syn::parse_str(r#"cfg_attr(true, doc = "x")"#).unwrap();
        assert!(
            !meta_has_path_override(&doc_meta),
            "cfg_attr(true, doc = \"x\") must not be falsely flagged as path override"
        );

        // `#![cfg_attr(true, no_main)]` is a production no_main; `#![cfg_attr(test, no_main)]` is not.
        let prod_no_main = syn::parse_file("#![cfg_attr(true, no_main)]\n").unwrap();
        assert!(file_has_prod_main_or_no_main(&prod_no_main));
        let test_no_main = syn::parse_file("#![cfg_attr(test, no_main)]\n").unwrap();
        assert!(!file_has_prod_main_or_no_main(&test_no_main));

        // `#[cfg_attr(true, path = "shared.rs")]` marks `shared.rs` as prod-reachable.
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("crates/demo/src");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("lib.rs"),
            r#"
#[cfg_attr(true, path = "shared.rs")]
mod shared_mod;

#[cfg(test)]
#[path = "shared.rs"]
mod test_shadow;
"#,
        )
        .unwrap();
        fs::write(src.join("shared.rs"), "pub fn prod() -> i32 { 0o400000 }\n").unwrap();

        let excluded =
            collect_cfg_test_only_files(&[src.join("lib.rs"), src.join("shared.rs")]).unwrap();
        assert!(
            !excluded.contains(&normalize_lexical_path(&src.join("shared.rs"))),
            "shared.rs loaded via #[cfg_attr(true, path = \"shared.rs\")] must not be cfg_test_only: {excluded:?}"
        );
    }

    #[test]
    fn r13_r1_01_unvisited_self_ref_and_cycle_do_not_bypass_prod() {
        // 1-file self-reference in `unvisited` (custom `[lib]` path).
        let tmp1 = TempDir::new().unwrap();
        let src1 = tmp1.path().join("crates/demo/src");
        fs::create_dir_all(&src1).unwrap();
        fs::write(
            src1.join("custom_lib.rs"),
            r#"
#[cfg(test)]
#[path = "custom_lib.rs"]
mod self_ref;
pub fn prod() -> i32 { 0o400000 }
"#,
        )
        .unwrap();
        let excluded1 = collect_cfg_test_only_files(&[src1.join("custom_lib.rs")]).unwrap();
        assert!(
            !excluded1.contains(&normalize_lexical_path(&src1.join("custom_lib.rs"))),
            "1-file self-ref in unvisited must not be marked cfg_test_only: {excluded1:?}"
        );

        // 2-file cycle in `unvisited`: custom_lib.rs --test--> t.rs --prod--> custom_lib.rs.
        let tmp2 = TempDir::new().unwrap();
        let src2 = tmp2.path().join("crates/demo/src");
        fs::create_dir_all(&src2).unwrap();
        fs::write(
            src2.join("custom_lib.rs"),
            r#"
#[cfg(test)]
#[path = "t.rs"]
mod t;
pub fn prod() -> i32 { 0o400000 }
"#,
        )
        .unwrap();
        fs::write(
            src2.join("t.rs"),
            r#"
#[path = "custom_lib.rs"]
mod back;
"#,
        )
        .unwrap();
        let excluded2 =
            collect_cfg_test_only_files(&[src2.join("custom_lib.rs"), src2.join("t.rs")]).unwrap();
        assert!(
            !excluded2.contains(&normalize_lexical_path(&src2.join("custom_lib.rs"))),
            "2-file cycle in unvisited must not mark custom_lib.rs cfg_test_only: {excluded2:?}"
        );

        // Genuine `#[cfg(test)] mod t;` in `unvisited` still marks `t.rs` as cfg_test_only.
        let tmp3 = TempDir::new().unwrap();
        let src3 = tmp3.path().join("crates/demo/src");
        fs::create_dir_all(&src3).unwrap();
        fs::write(
            src3.join("custom_lib.rs"),
            r#"
#[cfg(test)]
#[path = "t.rs"]
mod t;
pub fn prod() -> i32 { 1 }
"#,
        )
        .unwrap();
        fs::write(
            src3.join("t.rs"),
            "pub fn only_test() -> i32 { 0o400000 }\n",
        )
        .unwrap();
        let excluded3 =
            collect_cfg_test_only_files(&[src3.join("custom_lib.rs"), src3.join("t.rs")]).unwrap();
        assert!(
            !excluded3.contains(&normalize_lexical_path(&src3.join("custom_lib.rs"))),
            "custom_lib.rs must remain prod: {excluded3:?}"
        );
        assert!(
            excluded3.contains(&normalize_lexical_path(&src3.join("t.rs"))),
            "genuine #[cfg(test)] t.rs must remain cfg_test_only: {excluded3:?}"
        );
    }

    #[test]
    fn r13_r1_02_include_macro_with_trailing_comma_tracks_prod_target() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("crates/demo/src");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("lib.rs"),
            r#"
include!("prod_inc.rs",);

#[cfg(test)]
#[path = "prod_inc.rs"]
mod shadow;
"#,
        )
        .unwrap();
        fs::write(
            src.join("prod_inc.rs"),
            "pub fn prod() -> i32 { 0o400000 }\n",
        )
        .unwrap();

        let excluded =
            collect_cfg_test_only_files(&[src.join("lib.rs"), src.join("prod_inc.rs")]).unwrap();
        assert!(
            !excluded.contains(&normalize_lexical_path(&src.join("prod_inc.rs"))),
            "prod_inc.rs loaded via include!(\"prod_inc.rs\",) must not be cfg_test_only: {excluded:?}"
        );
    }
}
