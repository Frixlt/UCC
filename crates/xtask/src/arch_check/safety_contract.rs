// SPDX-License-Identifier: GPL-3.0-or-later

//! `syn`-based epistemic isolation (`SAFETY_CONTRACT_EPISTEMIC_ISOLATION`) and
//! datasheet citation (`SAFETY_CONTRACT_CITATIONS`) checks for `tools/ucc-safety-contract`.

use std::collections::BTreeSet;
use std::path::Path;

use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{Attribute, Expr, ExprStruct, Item, ItemType, ItemUse, Lit, UseTree};

use toml_edit::{Document, Item as TomlItem, TableLike, Value as TomlValue};

use super::rust_ast::{
    attr_has_path_override, cfg_pred_is_test, collect_cfg_test_only_files, expr_is_cfg_test,
    has_cfg_test_attr, impl_item_attrs, item_attrs, meta_has_path_override, normalize_lexical_path,
    path_is_unraw_ident, stmt_is_cfg_test, trait_item_attrs, unraw_ident, CfgAttrArgs,
};
use super::{
    check_path_no_symlinks, collect_all_rs_files, Phase2GateReport, FORBIDDEN_SAFETY_CONTRACT_DEPS,
    SAFETY_CONTRACT_MANIFEST_REL_PATH, SAFETY_CONTRACT_SRC_REL_PATH,
};

const ALLOWED_SAFETY_CONTRACT_DEPS: &[&str] = &["serde", "serde_json", "thiserror"];

pub(super) fn collect_contract_rs_files(
    repo_root: &Path,
) -> Result<Vec<std::path::PathBuf>, String> {
    let src_dir = repo_root.join(SAFETY_CONTRACT_SRC_REL_PATH);
    match check_path_no_symlinks(repo_root, SAFETY_CONTRACT_SRC_REL_PATH)? {
        Some(m) if m.is_dir() => {}
        _ => return Err(format!("Missing {SAFETY_CONTRACT_SRC_REL_PATH}")),
    }
    let mut rs_files = Vec::new();
    collect_all_rs_files(&src_dir, None, &mut rs_files)
        .map_err(|e| format!("Failed scanning {SAFETY_CONTRACT_SRC_REL_PATH}: {e}"))?;
    rs_files.sort();
    if rs_files.is_empty() {
        return Err(format!(
            "No .rs files found in {SAFETY_CONTRACT_SRC_REL_PATH}"
        ));
    }
    Ok(rs_files)
}

fn is_forbidden_dep(name: &str) -> bool {
    let norm = name.trim();
    FORBIDDEN_SAFETY_CONTRACT_DEPS
        .iter()
        .any(|f| norm.eq_ignore_ascii_case(f))
}

fn is_allowed_safety_contract_dep(name: &str) -> bool {
    ALLOWED_SAFETY_CONTRACT_DEPS.contains(&name.trim())
}

const PACKAGE_SECTIONS: &[&str] = &["package", "project"];
const DEP_SECTIONS: &[&str] = &[
    "dependencies",
    "dev-dependencies",
    "dev_dependencies",
    "build-dependencies",
    "build_dependencies",
];
const TARGET_SECTIONS: &[&str] = &["lib", "bin", "test", "example", "bench"];

fn find_forbidden_ref_in_toml_value(val: &TomlValue) -> Option<&'static str> {
    match val {
        TomlValue::String(s) => {
            let low = s.value().to_ascii_lowercase();
            FORBIDDEN_SAFETY_CONTRACT_DEPS
                .iter()
                .copied()
                .find(|f| low.contains(&f.to_ascii_lowercase()))
        }
        TomlValue::Array(arr) => arr.iter().find_map(find_forbidden_ref_in_toml_value),
        TomlValue::InlineTable(it) => it.iter().find_map(|(k, v)| {
            let k_low = k.to_ascii_lowercase();
            FORBIDDEN_SAFETY_CONTRACT_DEPS
                .iter()
                .copied()
                .find(|f| k_low.contains(&f.to_ascii_lowercase()))
                .or_else(|| find_forbidden_ref_in_toml_value(v))
        }),
        _ => None,
    }
}

fn find_forbidden_ref_in_toml_item(item: &TomlItem) -> Option<&'static str> {
    match item {
        TomlItem::Value(v) => find_forbidden_ref_in_toml_value(v),
        TomlItem::Table(t) => t.iter().find_map(|(k, v)| {
            let k_low = k.to_ascii_lowercase();
            FORBIDDEN_SAFETY_CONTRACT_DEPS
                .iter()
                .copied()
                .find(|f| k_low.contains(&f.to_ascii_lowercase()))
                .or_else(|| find_forbidden_ref_in_toml_item(v))
        }),
        TomlItem::ArrayOfTables(aot) => aot.iter().find_map(|t| {
            t.iter().find_map(|(k, v)| {
                let k_low = k.to_ascii_lowercase();
                FORBIDDEN_SAFETY_CONTRACT_DEPS
                    .iter()
                    .copied()
                    .find(|f| k_low.contains(&f.to_ascii_lowercase()))
                    .or_else(|| find_forbidden_ref_in_toml_item(v))
            })
        }),
        TomlItem::None => None,
    }
}

fn dep_item_has_redirect(item: &TomlItem) -> bool {
    item.as_table_like().is_some_and(|t| {
        t.contains_key("path")
            || t.contains_key("git")
            || t.contains_key("package")
            || t.contains_key("registry")
            || t.contains_key("registry-index")
    })
}

fn check_dep_table(table: &dyn TableLike, section_label: &str, violations: &mut Vec<String>) {
    for (dep_name, dep_item) in table.iter() {
        if !is_allowed_safety_contract_dep(dep_name) {
            violations.push(format!(
                "{SAFETY_CONTRACT_MANIFEST_REL_PATH}: non-allowlisted dependency `{dep_name}` in `{section_label}`"
            ));
        }
        if dep_item_has_redirect(dep_item) {
            violations.push(format!(
                "{SAFETY_CONTRACT_MANIFEST_REL_PATH}: dependency `{dep_name}` must not redirect via path/git/package/registry/registry-index"
            ));
        }
        if let Some(f) = find_forbidden_ref_in_toml_item(dep_item) {
            violations.push(format!(
                "{SAFETY_CONTRACT_MANIFEST_REL_PATH}: forbidden reference `{f}` in dependency `{dep_name}`"
            ));
        }
    }
}

fn check_dep_section_item(item: &TomlItem, section_label: &str, violations: &mut Vec<String>) {
    if let Some(table) = item.as_table_like() {
        check_dep_table(table, section_label, violations);
    } else {
        violations.push(format!(
            "{SAFETY_CONTRACT_MANIFEST_REL_PATH}: malformed `{section_label}` section (expected table)"
        ));
    }
}

/// Scans `tools/ucc-safety-contract/Cargo.toml` content for non-allowlisted or
/// redirected dependencies, custom build scripts, and custom target paths using `toml_edit`.
pub fn check_safety_contract_manifest_content(content: &str) -> Vec<String> {
    let doc = match Document::parse(content) {
        Ok(d) => d,
        Err(e) => {
            return vec![format!(
                "{SAFETY_CONTRACT_MANIFEST_REL_PATH}: failed parsing TOML manifest: {e}"
            )]
        }
    };
    let root = doc.as_table();
    let mut violations = Vec::new();

    for forbidden in ["patch", "replace", "workspace"] {
        if root.contains_key(forbidden) {
            violations.push(format!(
                "{SAFETY_CONTRACT_MANIFEST_REL_PATH}: forbidden `{forbidden}` section"
            ));
        }
    }

    for pkg_section in PACKAGE_SECTIONS {
        if let Some(pkg_item) = root.get(pkg_section) {
            if let Some(pkg) = pkg_item.as_table_like() {
                if let Some(build) = pkg.get("build") {
                    if build.as_bool() != Some(false) {
                        violations.push(format!(
                            "{SAFETY_CONTRACT_MANIFEST_REL_PATH}: custom `{pkg_section}.build` script is forbidden"
                        ));
                    }
                }
                if pkg.contains_key("workspace") {
                    violations.push(format!(
                        "{SAFETY_CONTRACT_MANIFEST_REL_PATH}: custom `{pkg_section}.workspace` override is forbidden"
                    ));
                }
            } else {
                violations.push(format!(
                    "{SAFETY_CONTRACT_MANIFEST_REL_PATH}: malformed `{pkg_section}` section (expected table)"
                ));
            }
        }
    }

    for kind in TARGET_SECTIONS {
        if let Some(target_item) = root.get(kind) {
            if let Some(tl) = target_item.as_table_like() {
                if tl.contains_key("path") {
                    violations.push(format!(
                        "{SAFETY_CONTRACT_MANIFEST_REL_PATH}: custom target `path` is forbidden in `{kind}`"
                    ));
                }
            } else if let Some(aot) = target_item.as_array_of_tables() {
                for t in aot.iter() {
                    if t.contains_key("path") {
                        violations.push(format!(
                            "{SAFETY_CONTRACT_MANIFEST_REL_PATH}: custom target `path` is forbidden in `[[{kind}]]`"
                        ));
                    }
                }
            } else if let Some(arr) = target_item.as_array() {
                for v in arr.iter() {
                    if v.as_inline_table().is_some_and(|t| t.contains_key("path")) {
                        violations.push(format!(
                            "{SAFETY_CONTRACT_MANIFEST_REL_PATH}: custom target `path` is forbidden in `{kind}`"
                        ));
                    }
                }
            }
        }
    }

    for section in DEP_SECTIONS {
        if let Some(dep_item) = root.get(section) {
            check_dep_section_item(dep_item, section, &mut violations);
        }
    }

    if let Some(target_root) = root.get("target") {
        if let Some(target_table) = target_root.as_table_like() {
            for (cfg_key, cfg_item) in target_table.iter() {
                if let Some(cfg_tbl) = cfg_item.as_table_like() {
                    for section in DEP_SECTIONS {
                        if let Some(dep_item) = cfg_tbl.get(section) {
                            let label = format!("target.{cfg_key}.{section}");
                            check_dep_section_item(dep_item, &label, &mut violations);
                        }
                    }
                }
            }
        } else {
            violations.push(format!(
                "{SAFETY_CONTRACT_MANIFEST_REL_PATH}: malformed `target` section (expected table)"
            ));
        }
    }

    violations
}

fn check_tools_workspace_manifest_for_safety_contract(content: &str) -> Vec<String> {
    let doc = match Document::parse(content) {
        Ok(d) => d,
        Err(e) => {
            return vec![format!(
                "tools/Cargo.toml: failed parsing TOML manifest: {e}"
            )]
        }
    };
    let root = doc.as_table();
    let mut violations = Vec::new();

    for forbidden in ["patch", "replace"] {
        if root.contains_key(forbidden) {
            violations.push(format!(
                "tools/Cargo.toml: forbidden `{forbidden}` override affects safety-contract"
            ));
        }
    }

    if let Some(ws_deps) = root
        .get("workspace")
        .and_then(|i| i.as_table_like())
        .and_then(|w| w.get("dependencies"))
        .and_then(|i| i.as_table_like())
    {
        for (dep_name, dep_item) in ws_deps.iter() {
            if is_allowed_safety_contract_dep(dep_name) && dep_item_has_redirect(dep_item) {
                violations.push(format!(
                    "tools/Cargo.toml: workspace dependency `{dep_name}` must not redirect via path/git/package/registry/registry-index"
                ));
            }
        }
    }

    violations
}

/// Gate 1: Verifies epistemic isolation of `tools/ucc-safety-contract` (manifest + AST).
pub fn check_safety_contract_isolation(repo_root: &Path) -> Phase2GateReport {
    const RULE: &str = "SAFETY_CONTRACT_EPISTEMIC_ISOLATION";
    let manifest_path = repo_root.join(SAFETY_CONTRACT_MANIFEST_REL_PATH);
    match check_path_no_symlinks(repo_root, SAFETY_CONTRACT_MANIFEST_REL_PATH) {
        Ok(Some(m)) if m.is_file() => {}
        Ok(_) => {
            return Phase2GateReport::err(
                RULE,
                format!("Missing {SAFETY_CONTRACT_MANIFEST_REL_PATH}"),
            )
        }
        Err(e) => {
            return Phase2GateReport::err(RULE, format!("{SAFETY_CONTRACT_MANIFEST_REL_PATH}: {e}"))
        }
    }
    let manifest_content = match crate::read_regular_to_string_nofollow(&manifest_path) {
        Ok(c) => c,
        Err(e) => {
            return Phase2GateReport::err(
                RULE,
                format!("Failed reading {SAFETY_CONTRACT_MANIFEST_REL_PATH}: {e}"),
            )
        }
    };
    let mut violations = check_safety_contract_manifest_content(&manifest_content);

    // Reject build.rs in ucc-safety-contract (could read repo files at build time).
    match check_path_no_symlinks(repo_root, "tools/ucc-safety-contract/build.rs") {
        Ok(Some(_)) => {
            violations.push("tools/ucc-safety-contract/build.rs is forbidden".to_string())
        }
        Ok(None) => {}
        Err(e) => {
            return Phase2GateReport::err(RULE, format!("tools/ucc-safety-contract/build.rs: {e}"))
        }
    }

    // Also fail closed if tools/Cargo.toml exists but is unreadable or declares forbidden workspace deps.
    match check_path_no_symlinks(repo_root, "tools/Cargo.toml") {
        Ok(Some(m)) if m.is_file() => {
            match crate::read_regular_to_string_nofollow(&repo_root.join("tools/Cargo.toml")) {
                Ok(raw) => {
                    violations.extend(check_tools_workspace_manifest_for_safety_contract(&raw))
                }
                Err(e) => {
                    return Phase2GateReport::err(
                        RULE,
                        format!("Failed reading tools/Cargo.toml: {e}"),
                    )
                }
            }
        }
        Ok(Some(_)) => {
            return Phase2GateReport::err(
                RULE,
                "Failed reading tools/Cargo.toml: not a regular file",
            )
        }
        Ok(None) => {}
        Err(e) => {
            return Phase2GateReport::err(RULE, format!("Failed reading tools/Cargo.toml: {e}"))
        }
    }

    let rs_files = match collect_contract_rs_files(repo_root) {
        Ok(f) => f,
        Err(e) => return Phase2GateReport::err(RULE, e),
    };
    let cfg_test_only = match collect_cfg_test_only_files(&rs_files) {
        Ok(set) => set,
        Err(e) => return Phase2GateReport::err(RULE, e),
    };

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
            Err(e) => return Phase2GateReport::err(RULE, format!("Failed reading {rel}: {e}")),
        };
        let Ok(file) = syn::parse_file(&content) else {
            violations.push(format!("{rel}: failed parsing Rust AST with syn"));
            continue;
        };
        let mut visitor = IsolationVisitor::new(&rel, &mut violations);
        visitor.collect_file_aliases(&file);
        visitor.visit_file(&file);
    }

    Phase2GateReport::from_violations(RULE, violations)
}

struct IsolationVisitor<'a> {
    rel: &'a str,
    std_aliases: BTreeSet<String>,
    forbidden_macro_aliases: BTreeSet<String>,
    in_macro_body: usize,
    violations: &'a mut Vec<String>,
}

impl<'a> IsolationVisitor<'a> {
    fn new(rel: &'a str, violations: &'a mut Vec<String>) -> Self {
        let mut std_aliases = BTreeSet::new();
        std_aliases.insert("std".to_string());
        Self {
            rel,
            std_aliases,
            forbidden_macro_aliases: BTreeSet::new(),
            in_macro_body: 0,
            violations,
        }
    }

    fn is_std_alias_rename(&self, prefix: &[String], orig: &str) -> bool {
        self.std_aliases.contains(orig)
            || (orig == "self"
                && prefix
                    .last()
                    .is_some_and(|last| self.std_aliases.contains(last)))
    }

    fn collect_use_aliases(&mut self, tree: &UseTree, prefix: &mut Vec<String>) {
        match tree {
            UseTree::Path(p) => {
                prefix.push(unraw_ident(&p.ident));
                self.collect_use_aliases(&p.tree, prefix);
                prefix.pop();
            }
            UseTree::Group(g) => {
                for item in &g.items {
                    self.collect_use_aliases(item, prefix);
                }
            }
            UseTree::Rename(r) => {
                let orig = unraw_ident(&r.ident);
                let alias = unraw_ident(&r.rename);
                if self.is_std_alias_rename(prefix, &orig) {
                    self.std_aliases.insert(alias.clone());
                }
                if matches!(orig.as_str(), "include" | "include_str" | "include_bytes")
                    || self.forbidden_macro_aliases.contains(&orig)
                {
                    self.forbidden_macro_aliases.insert(alias);
                }
            }
            UseTree::Name(_) | UseTree::Glob(_) => {}
        }
    }

    fn collect_scope_items_aliases(&mut self, items: &[Item]) {
        loop {
            let before = self.std_aliases.len() + self.forbidden_macro_aliases.len();
            for item in items {
                if has_cfg_test_attr(item_attrs(item)) {
                    continue;
                }
                match item {
                    Item::Use(u) => self.collect_use_aliases(&u.tree, &mut Vec::new()),
                    Item::ExternCrate(ec) => {
                        let name = unraw_ident(&ec.ident);
                        if self.std_aliases.contains(&name) {
                            if let Some((_, alias)) = &ec.rename {
                                self.std_aliases.insert(unraw_ident(alias));
                            }
                        }
                    }
                    _ => {}
                }
            }
            if self.std_aliases.len() + self.forbidden_macro_aliases.len() == before {
                break;
            }
        }
    }

    fn collect_file_aliases(&mut self, file: &syn::File) {
        self.collect_scope_items_aliases(&file.items);
    }

    fn check_use_tree(
        &mut self,
        tree: &UseTree,
        prefix: &mut Vec<String>,
        line: usize,
        is_pub: bool,
    ) {
        match tree {
            UseTree::Path(p) => {
                prefix.push(unraw_ident(&p.ident));
                self.check_use_tree(&p.tree, prefix, line, is_pub);
                prefix.pop();
            }
            UseTree::Group(g) => {
                for item in &g.items {
                    self.check_use_tree(item, prefix, line, is_pub);
                }
            }
            UseTree::Name(n) => {
                let name = unraw_ident(&n.ident);
                if is_pub && self.is_std_alias_rename(prefix, &name) {
                    let reexported = if name == "self" {
                        prefix.last().map(String::as_str).unwrap_or("std")
                    } else {
                        name.as_str()
                    };
                    self.violations.push(format!(
                        "{}:{line}: forbidden `pub use` re-export of `{reexported}` in safety-contract source",
                        self.rel
                    ));
                }
                prefix.push(name.clone());
                self.check_segments(prefix, line, true);
                if matches!(name.as_str(), "include" | "include_str" | "include_bytes")
                    && prefix.first().is_some_and(|p| {
                        p == "core" || self.std_aliases.contains(p) || prefix.len() == 1
                    })
                {
                    self.violations.push(format!(
                        "{}:{line}: forbidden `{name}!` macro import in safety-contract source",
                        self.rel
                    ));
                }
                prefix.pop();
            }
            UseTree::Rename(r) => {
                let orig = unraw_ident(&r.ident);
                let alias = unraw_ident(&r.rename);
                prefix.push(orig.clone());
                self.check_segments(prefix, line, true);
                prefix.pop();
                if is_forbidden_dep(&alias) || alias.eq_ignore_ascii_case("FirmwareDisassembly") {
                    self.violations.push(format!(
                        "{}:{line}: forbidden safety-contract rename target `{alias}`",
                        self.rel
                    ));
                }
                if matches!(orig.as_str(), "include" | "include_str" | "include_bytes")
                    || self.forbidden_macro_aliases.contains(&orig)
                {
                    self.forbidden_macro_aliases.insert(alias.clone());
                    self.violations.push(format!(
                        "{}:{line}: forbidden `{orig}!` macro rename to `{alias}` in safety-contract source",
                        self.rel
                    ));
                }
                if self.is_std_alias_rename(prefix, &orig) {
                    self.std_aliases.insert(alias.clone());
                    self.violations.push(format!(
                        "{}:{line}: forbidden `std` rename/re-export to `{alias}` in safety-contract source",
                        self.rel
                    ));
                }
            }
            UseTree::Glob(_) => {
                self.check_segments(prefix, line, true);
                if let Some(last) = prefix.last().filter(|p| self.std_aliases.contains(*p)) {
                    self.violations.push(format!(
                        "{}:{line}: forbidden glob import from `{last}::*` in safety-contract source",
                        self.rel
                    ));
                }
            }
        }
    }

    fn check_segments(&mut self, segs: &[String], line: usize, check_idents: bool) {
        if check_idents {
            for s in segs {
                if is_forbidden_dep(s) || s.eq_ignore_ascii_case("FirmwareDisassembly") {
                    self.violations.push(format!(
                        "{}:{line}: forbidden safety-contract reference `{s}`",
                        self.rel
                    ));
                }
            }
        }
        if segs
            .windows(2)
            .any(|w| self.std_aliases.contains(&w[0]) && w[1] == "fs")
        {
            self.violations.push(format!(
                "{}:{line}: forbidden `std::fs` access in safety-contract source",
                self.rel
            ));
        }
    }

    fn scan_macro_tokens(&mut self, ts: proc_macro2::TokenStream) {
        self.in_macro_body += 1;
        self.scan_macro_tokens_inner(ts);
        self.in_macro_body -= 1;
    }

    fn scan_macro_tokens_inner(&mut self, ts: proc_macro2::TokenStream) {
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
            let saved_std = self.std_aliases.clone();
            let saved_mac = self.forbidden_macro_aliases.clone();
            if !has_cfg_test_attr(&file.attrs) {
                self.collect_file_aliases(&file);
                self.visit_file(&file);
            }
            self.std_aliases = saved_std;
            self.forbidden_macro_aliases = saved_mac;
            return;
        }

        let saved_std = self.std_aliases.clone();
        let saved_mac = self.forbidden_macro_aliases.clone();
        let tokens: Vec<proc_macro2::TokenTree> = ts.into_iter().collect();
        let mut i = 0usize;
        while i < tokens.len() {
            match &tokens[i] {
                proc_macro2::TokenTree::Punct(p) if p.as_char() == '#' => {
                    if token_attr_has_path_override(&tokens, i) {
                        self.violations.push(format!(
                            "{}:{}: forbidden `#[path]` attribute in safety-contract source",
                            self.rel,
                            p.span().start().line
                        ));
                    }
                    i += 1;
                }
                proc_macro2::TokenTree::Group(g) => {
                    self.scan_macro_tokens_inner(g.stream());
                    i += 1;
                }
                proc_macro2::TokenTree::Ident(id) => {
                    let id_str = unraw_ident(id);
                    let line = id.span().start().line;
                    if id_str == "use" {
                        if let Some(semi_rel) = tokens[i..].iter().position(
                            |t| matches!(t, proc_macro2::TokenTree::Punct(p) if p.as_char() == ';'),
                        ) {
                            let start = vis_prefix_start(&tokens, i);
                            let end = i + semi_rel;
                            let slice_ts: proc_macro2::TokenStream =
                                tokens[start..=end].iter().cloned().collect();
                            if let Ok(item_use) = syn::parse2::<ItemUse>(slice_ts) {
                                self.collect_use_aliases(&item_use.tree, &mut Vec::new());
                                self.visit_item_use(&item_use);
                                i = end + 1;
                                continue;
                            }
                        }
                    } else if id_str == "extern"
                        && matches!(
                            tokens.get(i + 1),
                            Some(proc_macro2::TokenTree::Ident(next))
                                if unraw_ident(next) == "crate"
                        )
                    {
                        if let Some(semi_rel) = tokens[i..].iter().position(
                            |t| matches!(t, proc_macro2::TokenTree::Punct(p) if p.as_char() == ';'),
                        ) {
                            let start = vis_prefix_start(&tokens, i);
                            let end = i + semi_rel;
                            let slice_ts: proc_macro2::TokenStream =
                                tokens[start..=end].iter().cloned().collect();
                            if let Ok(item_ec) = syn::parse2::<syn::ItemExternCrate>(slice_ts) {
                                self.visit_item_extern_crate(&item_ec);
                                i = end + 1;
                                continue;
                            }
                        }
                    }
                    if is_forbidden_dep(&id_str)
                        || id_str.eq_ignore_ascii_case("FirmwareDisassembly")
                    {
                        self.violations.push(format!(
                            "{}:{line}: forbidden safety-contract identifier `{id_str}` in macro",
                            self.rel
                        ));
                    }
                    if self.std_aliases.contains(&id_str)
                        && matches!(
                            tokens.get(i + 1),
                            Some(proc_macro2::TokenTree::Punct(p)) if p.as_char() == ':'
                        )
                        && matches!(
                            tokens.get(i + 2),
                            Some(proc_macro2::TokenTree::Punct(p)) if p.as_char() == ':'
                        )
                        && matches!(
                            tokens.get(i + 3),
                            Some(proc_macro2::TokenTree::Ident(next)) if unraw_ident(next) == "fs"
                        )
                    {
                        self.violations.push(format!(
                            "{}:{line}: forbidden `std::fs` access in macro",
                            self.rel
                        ));
                    }
                    if (matches!(
                        id_str.as_str(),
                        "include" | "include_str" | "include_bytes" | "macro_rules"
                    ) || self.forbidden_macro_aliases.contains(&id_str))
                        && matches!(
                            tokens.get(i + 1),
                            Some(proc_macro2::TokenTree::Punct(p)) if p.as_char() == '!'
                        )
                    {
                        self.violations.push(format!(
                            "{}:{line}: forbidden `{id_str}!` macro in macro body",
                            self.rel
                        ));
                    }
                    i += 1;
                }
                _ => {
                    i += 1;
                }
            }
        }
        self.std_aliases = saved_std;
        self.forbidden_macro_aliases = saved_mac;
    }

    fn visit_cfg_attr_list(&mut self, list: &syn::MetaList) {
        if path_is_unraw_ident(&list.path, "cfg_attr") {
            if let Ok(args) = list.parse_args::<CfgAttrArgs>() {
                if !cfg_pred_is_test(&args.pred) {
                    for nested in &args.attrs {
                        self.visit_meta(nested);
                    }
                }
            }
        }
    }
}

fn token_attr_has_path_override(tokens: &[proc_macro2::TokenTree], i: usize) -> bool {
    let group_idx = if matches!(
        tokens.get(i + 1),
        Some(proc_macro2::TokenTree::Punct(q)) if q.as_char() == '!'
    ) {
        i + 2
    } else {
        i + 1
    };
    if let Some(proc_macro2::TokenTree::Group(g)) = tokens.get(group_idx) {
        if g.delimiter() == proc_macro2::Delimiter::Bracket {
            if let Ok(meta) = syn::parse2::<syn::Meta>(g.stream()) {
                return meta_has_path_override(&meta);
            }
        }
    }
    false
}

fn vis_prefix_start(tokens: &[proc_macro2::TokenTree], i: usize) -> usize {
    if i >= 1
        && matches!(
            &tokens[i - 1],
            proc_macro2::TokenTree::Ident(id) if unraw_ident(id) == "pub"
        )
    {
        i - 1
    } else if i >= 2
        && matches!(
            &tokens[i - 2],
            proc_macro2::TokenTree::Ident(id) if unraw_ident(id) == "pub"
        )
        && matches!(
            &tokens[i - 1],
            proc_macro2::TokenTree::Group(g)
                if g.delimiter() == proc_macro2::Delimiter::Parenthesis
        )
    {
        i - 2
    } else {
        i
    }
}

impl<'ast> Visit<'ast> for IsolationVisitor<'_> {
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

    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if has_cfg_test_attr(&item.attrs) {
            return;
        }
        let saved_std = self.std_aliases.clone();
        let saved_mac = self.forbidden_macro_aliases.clone();
        if let Some((_, inner)) = &item.content {
            self.collect_scope_items_aliases(inner);
        }
        visit::visit_item_mod(self, item);
        self.std_aliases = saved_std;
        self.forbidden_macro_aliases = saved_mac;
    }

    fn visit_block(&mut self, block: &'ast syn::Block) {
        let saved_std = self.std_aliases.clone();
        let saved_mac = self.forbidden_macro_aliases.clone();
        loop {
            let before = self.std_aliases.len() + self.forbidden_macro_aliases.len();
            for stmt in &block.stmts {
                if stmt_is_cfg_test(stmt) {
                    continue;
                }
                if let syn::Stmt::Item(item) = stmt {
                    match item {
                        Item::Use(u) => self.collect_use_aliases(&u.tree, &mut Vec::new()),
                        Item::ExternCrate(ec) => {
                            let name = unraw_ident(&ec.ident);
                            if self.std_aliases.contains(&name) {
                                if let Some((_, alias)) = &ec.rename {
                                    self.std_aliases.insert(unraw_ident(alias));
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            if self.std_aliases.len() + self.forbidden_macro_aliases.len() == before {
                break;
            }
        }
        visit::visit_block(self, block);
        self.std_aliases = saved_std;
        self.forbidden_macro_aliases = saved_mac;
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

    fn visit_expr(&mut self, expr: &'ast Expr) {
        if !expr_is_cfg_test(expr) {
            visit::visit_expr(self, expr);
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

    fn visit_item_use(&mut self, item: &'ast ItemUse) {
        if has_cfg_test_attr(&item.attrs) {
            return;
        }
        for attr in &item.attrs {
            self.visit_attribute(attr);
        }
        let is_pub = !matches!(item.vis, syn::Visibility::Inherited);
        self.check_use_tree(
            &item.tree,
            &mut Vec::new(),
            item.span().start().line,
            is_pub,
        );
    }

    fn visit_item_extern_crate(&mut self, item: &'ast syn::ItemExternCrate) {
        if has_cfg_test_attr(&item.attrs) {
            return;
        }
        for attr in &item.attrs {
            self.visit_attribute(attr);
        }
        let name = unraw_ident(&item.ident);
        let line = item.span().start().line;
        if is_forbidden_dep(&name) {
            self.violations.push(format!(
                "{}:{line}: forbidden `extern crate {name}`",
                self.rel
            ));
        }
        if let Some((_, alias_id)) = &item.rename {
            let alias = unraw_ident(alias_id);
            if is_forbidden_dep(&alias) || alias.eq_ignore_ascii_case("FirmwareDisassembly") {
                self.violations.push(format!(
                    "{}:{line}: forbidden `extern crate` rename target `{alias}`",
                    self.rel
                ));
            }
            if self.std_aliases.contains(&name) {
                self.std_aliases.insert(alias.clone());
                self.violations.push(format!(
                    "{}:{line}: forbidden `extern crate {name} as {alias}` in safety-contract source",
                    self.rel
                ));
            }
        } else if !matches!(item.vis, syn::Visibility::Inherited)
            && self.std_aliases.contains(&name)
        {
            self.violations.push(format!(
                "{}:{line}: forbidden `pub extern crate {name}` re-export in safety-contract source",
                self.rel
            ));
        }
    }

    fn visit_attribute(&mut self, attr: &'ast Attribute) {
        if attr_has_path_override(attr) {
            self.violations.push(format!(
                "{}:{}: forbidden `#[path]` attribute in safety-contract source",
                self.rel,
                attr.span().start().line
            ));
        }
        visit::visit_attribute(self, attr);
    }

    fn visit_meta_list(&mut self, list: &'ast syn::MetaList) {
        self.visit_cfg_attr_list(list);
        visit::visit_meta_list(self, list);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        let name = mac
            .path
            .segments
            .last()
            .map(|s| unraw_ident(&s.ident))
            .unwrap_or_default();
        if matches!(
            name.as_str(),
            "include" | "include_str" | "include_bytes" | "macro_rules"
        ) || self.forbidden_macro_aliases.contains(&name)
        {
            let where_label = if self.in_macro_body > 0 {
                "in macro body"
            } else {
                "in safety-contract source"
            };
            self.violations.push(format!(
                "{}:{}: forbidden `{name}!` macro {where_label}",
                self.rel,
                mac.span().start().line
            ));
        }
        self.scan_macro_tokens(mac.tokens.clone());
        visit::visit_macro(self, mac);
    }

    fn visit_ident(&mut self, id: &'ast proc_macro2::Ident) {
        let id_str = unraw_ident(id);
        if is_forbidden_dep(&id_str) || id_str.eq_ignore_ascii_case("FirmwareDisassembly") {
            self.violations.push(format!(
                "{}:{}: forbidden safety-contract reference `{id_str}`",
                self.rel,
                id.span().start().line
            ));
        }
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        let segs: Vec<String> = path
            .segments
            .iter()
            .map(|s| unraw_ident(&s.ident))
            .collect();
        self.check_segments(&segs, path.span().start().line, false);
        visit::visit_path(self, path);
    }
}

fn type_head_ident(ty: &syn::Type) -> Option<String> {
    match ty {
        syn::Type::Path(tp) => tp.path.segments.last().map(|s| unraw_ident(&s.ident)),
        syn::Type::Paren(p) => type_head_ident(&p.elem),
        syn::Type::Group(g) => type_head_ident(&g.elem),
        syn::Type::Reference(r) => type_head_ident(&r.elem),
        _ => None,
    }
}

fn qself_or_path_matches_assoc(
    qself: Option<&syn::QSelf>,
    path: &syn::Path,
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

fn type_matches_invariant_names(
    ty: &syn::Type,
    invariant_names: &BTreeSet<String>,
    invariant_assoc_types: &BTreeSet<(String, String)>,
    self_is_invariant: bool,
) -> bool {
    match ty {
        syn::Type::Path(tp) => {
            tp.qself.as_ref().is_some_and(|q| {
                type_matches_invariant_names(
                    &q.ty,
                    invariant_names,
                    invariant_assoc_types,
                    self_is_invariant,
                )
            }) || qself_or_path_matches_assoc(tp.qself.as_ref(), &tp.path, invariant_assoc_types)
                || tp.path.segments.last().is_some_and(|s| {
                    let name = unraw_ident(&s.ident);
                    invariant_names.contains(&name) || (self_is_invariant && name == "Self")
                })
        }
        syn::Type::Paren(p) => type_matches_invariant_names(
            &p.elem,
            invariant_names,
            invariant_assoc_types,
            self_is_invariant,
        ),
        syn::Type::Group(g) => type_matches_invariant_names(
            &g.elem,
            invariant_names,
            invariant_assoc_types,
            self_is_invariant,
        ),
        _ => false,
    }
}

fn collect_use_citation_aliases(
    tree: &UseTree,
    invariant_names: &mut BTreeSet<String>,
    forbidden_macro_aliases: &mut BTreeSet<String>,
) {
    match tree {
        UseTree::Path(p) => {
            collect_use_citation_aliases(&p.tree, invariant_names, forbidden_macro_aliases);
        }
        UseTree::Group(g) => {
            for item in &g.items {
                collect_use_citation_aliases(item, invariant_names, forbidden_macro_aliases);
            }
        }
        UseTree::Rename(r) => {
            let orig = unraw_ident(&r.ident);
            let alias = unraw_ident(&r.rename);
            if invariant_names.contains(&orig) {
                invariant_names.insert(alias.clone());
            }
            if matches!(orig.as_str(), "include" | "include_str" | "include_bytes")
                || forbidden_macro_aliases.contains(&orig)
            {
                forbidden_macro_aliases.insert(alias);
            }
        }
        UseTree::Name(_) | UseTree::Glob(_) => {}
    }
}

fn is_arrow_gt(tokens: &[proc_macro2::TokenTree], idx: usize) -> bool {
    idx > 0
        && matches!(
            &tokens[idx - 1],
            proc_macro2::TokenTree::Punct(prev)
                if prev.spacing() == proc_macro2::Spacing::Joint
                    && matches!(prev.as_char(), '-' | '=')
        )
}

fn collect_impl_citation_assoc_types(
    item: &syn::ItemImpl,
    invariant_names: &BTreeSet<String>,
    invariant_assoc_types: &mut BTreeSet<(String, String)>,
) {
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
    let self_is_inv =
        type_matches_invariant_names(&item.self_ty, invariant_names, invariant_assoc_types, false);
    for ii in &item.items {
        if has_cfg_test_attr(impl_item_attrs(ii)) {
            continue;
        }
        if let syn::ImplItem::Type(t) = ii {
            if type_matches_invariant_names(
                &t.ty,
                invariant_names,
                invariant_assoc_types,
                self_is_inv,
            ) {
                let assoc = unraw_ident(&t.ident);
                if let Some(q) = &self_qual {
                    invariant_assoc_types.insert((q.clone(), assoc.clone()));
                }
                if let Some(q) = &trait_qual {
                    invariant_assoc_types.insert((q.clone(), assoc));
                }
            }
        }
    }
}

fn collect_module_citation_aliases(
    items: &[Item],
    invariant_names: &mut BTreeSet<String>,
    invariant_assoc_types: &mut BTreeSet<(String, String)>,
    forbidden_macro_aliases: &mut BTreeSet<String>,
    recurse_mods: bool,
) {
    for item in items {
        if has_cfg_test_attr(item_attrs(item)) {
            continue;
        }
        match item {
            Item::Use(u) => {
                collect_use_citation_aliases(&u.tree, invariant_names, forbidden_macro_aliases);
            }
            Item::Type(t) => {
                if type_matches_invariant_names(
                    &t.ty,
                    invariant_names,
                    invariant_assoc_types,
                    false,
                ) {
                    invariant_names.insert(unraw_ident(&t.ident));
                }
            }
            Item::Impl(imp) => {
                collect_impl_citation_assoc_types(imp, invariant_names, invariant_assoc_types);
            }
            Item::Mod(m) if recurse_mods => {
                if let Some((_, inner)) = &m.content {
                    collect_module_citation_aliases(
                        inner,
                        invariant_names,
                        invariant_assoc_types,
                        forbidden_macro_aliases,
                        true,
                    );
                }
            }
            _ => {}
        }
    }
}

type CrateCitationAliases = (
    BTreeSet<String>,
    BTreeSet<(String, String)>,
    BTreeSet<String>,
);

fn collect_crate_citation_aliases(files: &[&syn::File]) -> CrateCitationAliases {
    let mut invariant_names = BTreeSet::new();
    invariant_names.insert("SafetyInvariant".to_string());
    let mut invariant_assoc_types = BTreeSet::new();
    let mut forbidden_macro_aliases = BTreeSet::new();
    loop {
        let before =
            invariant_names.len() + invariant_assoc_types.len() + forbidden_macro_aliases.len();
        for file in files {
            if has_cfg_test_attr(&file.attrs) {
                continue;
            }
            collect_module_citation_aliases(
                &file.items,
                &mut invariant_names,
                &mut invariant_assoc_types,
                &mut forbidden_macro_aliases,
                true,
            );
        }
        if invariant_names.len() + invariant_assoc_types.len() + forbidden_macro_aliases.len()
            == before
        {
            break;
        }
    }
    (
        invariant_names,
        invariant_assoc_types,
        forbidden_macro_aliases,
    )
}

/// Gate 2: Verifies every `SafetyInvariant` literal in `tools/ucc-safety-contract/src`
/// carries a non-empty datasheet/specification `citation` field.
pub fn check_safety_contract_citations(repo_root: &Path) -> Phase2GateReport {
    const RULE: &str = "SAFETY_CONTRACT_CITATIONS";
    let rs_files = match collect_contract_rs_files(repo_root) {
        Ok(f) => f,
        Err(e) => return Phase2GateReport::err(RULE, e),
    };
    let cfg_test_only = match collect_cfg_test_only_files(&rs_files) {
        Ok(set) => set,
        Err(e) => return Phase2GateReport::err(RULE, e),
    };

    let mut violations = Vec::new();
    let mut parsed_files: Vec<(String, syn::File)> = Vec::with_capacity(rs_files.len());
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
            Err(e) => return Phase2GateReport::err(RULE, format!("Failed reading {rel}: {e}")),
        };
        let Ok(file) = syn::parse_file(&content) else {
            violations.push(format!("{rel}: failed parsing Rust AST with syn"));
            continue;
        };
        parsed_files.push((rel, file));
    }

    let file_refs: Vec<&syn::File> = parsed_files.iter().map(|(_, f)| f).collect();
    let (crate_invariant_names, crate_invariant_assoc_types, crate_macro_aliases) =
        collect_crate_citation_aliases(&file_refs);

    let mut citation_count = 0usize;
    for (rel, file) in &parsed_files {
        let mut visitor = CitationVisitor::with_aliases(
            rel,
            crate_invariant_names.clone(),
            crate_invariant_assoc_types.clone(),
            crate_macro_aliases.clone(),
            &mut violations,
        );
        visitor.visit_file(file);
        citation_count += visitor.citation_count;
    }
    if citation_count == 0 && violations.is_empty() {
        violations.push(format!(
            "{SAFETY_CONTRACT_SRC_REL_PATH}: no `SafetyInvariant` citations found"
        ));
    }
    Phase2GateReport::from_violations(RULE, violations)
}

struct CitationVisitor<'a> {
    rel: &'a str,
    invariant_names: BTreeSet<String>,
    invariant_assoc_types: BTreeSet<(String, String)>,
    forbidden_macro_aliases: BTreeSet<String>,
    in_invariant_impl: bool,
    in_macro_body: usize,
    violations: &'a mut Vec<String>,
    citation_count: usize,
}

impl<'a> CitationVisitor<'a> {
    #[cfg(test)]
    fn new(rel: &'a str, violations: &'a mut Vec<String>) -> Self {
        let mut invariant_names = BTreeSet::new();
        invariant_names.insert("SafetyInvariant".to_string());
        Self::with_aliases(
            rel,
            invariant_names,
            BTreeSet::new(),
            BTreeSet::new(),
            violations,
        )
    }

    fn with_aliases(
        rel: &'a str,
        invariant_names: BTreeSet<String>,
        invariant_assoc_types: BTreeSet<(String, String)>,
        forbidden_macro_aliases: BTreeSet<String>,
        violations: &'a mut Vec<String>,
    ) -> Self {
        Self {
            rel,
            invariant_names,
            invariant_assoc_types,
            forbidden_macro_aliases,
            in_invariant_impl: false,
            in_macro_body: 0,
            violations,
            citation_count: 0,
        }
    }

    fn collect_scope_items_aliases(&mut self, items: &[Item], recurse_mods: bool) {
        loop {
            let before = self.invariant_names.len()
                + self.invariant_assoc_types.len()
                + self.forbidden_macro_aliases.len();
            collect_module_citation_aliases(
                items,
                &mut self.invariant_names,
                &mut self.invariant_assoc_types,
                &mut self.forbidden_macro_aliases,
                recurse_mods,
            );
            if self.invariant_names.len()
                + self.invariant_assoc_types.len()
                + self.forbidden_macro_aliases.len()
                == before
            {
                break;
            }
        }
    }

    #[cfg(test)]
    fn collect_aliases(&mut self, file: &syn::File) {
        if !has_cfg_test_attr(&file.attrs) {
            self.collect_scope_items_aliases(&file.items, true);
        }
    }

    fn collect_use(&mut self, tree: &UseTree) {
        collect_use_citation_aliases(
            tree,
            &mut self.invariant_names,
            &mut self.forbidden_macro_aliases,
        );
    }

    fn check_use_tree(&mut self, tree: &UseTree, line: usize) {
        match tree {
            UseTree::Path(p) => self.check_use_tree(&p.tree, line),
            UseTree::Group(g) => {
                for item in &g.items {
                    self.check_use_tree(item, line);
                }
            }
            UseTree::Rename(r) => {
                let orig = unraw_ident(&r.ident);
                let alias = unraw_ident(&r.rename);
                if matches!(orig.as_str(), "include" | "include_str" | "include_bytes")
                    || self.forbidden_macro_aliases.contains(&orig)
                {
                    self.forbidden_macro_aliases.insert(alias.clone());
                    self.violations.push(format!(
                        "{}:{line}: forbidden `{orig}!` macro rename to `{alias}` in safety-contract source",
                        self.rel
                    ));
                }
            }
            UseTree::Name(_) | UseTree::Glob(_) => {}
        }
    }

    fn type_is_invariant(&self, ty: &syn::Type) -> bool {
        type_matches_invariant_names(
            ty,
            &self.invariant_names,
            &self.invariant_assoc_types,
            self.in_invariant_impl,
        )
    }

    fn expr_struct_is_invariant(&self, es: &ExprStruct) -> bool {
        es.qself
            .as_ref()
            .is_some_and(|q| self.type_is_invariant(&q.ty))
            || qself_or_path_matches_assoc(es.qself.as_ref(), &es.path, &self.invariant_assoc_types)
            || es
                .path
                .segments
                .last()
                .is_some_and(|s| self.name_is_invariant(&unraw_ident(&s.ident)))
    }

    fn collect_type(&mut self, t: &ItemType) {
        if self.type_is_invariant(&t.ty) {
            self.invariant_names.insert(unraw_ident(&t.ident));
        }
    }

    fn name_is_invariant(&self, name: &str) -> bool {
        self.invariant_names.contains(name) || (self.in_invariant_impl && name == "Self")
    }

    fn check_invariant_struct(&mut self, es: &ExprStruct, line: usize) {
        self.citation_count += 1;
        let mut found = 0usize;
        for f in &es.fields {
            if has_cfg_test_attr(&f.attrs) {
                continue;
            }
            if matches!(&f.member, syn::Member::Named(id) if unraw_ident(id) == "citation") {
                found += 1;
                let valid = matches!(
                    &f.expr,
                    Expr::Lit(el) if matches!(&el.lit, Lit::Str(ls) if !ls.value().trim().is_empty())
                );
                if !valid {
                    self.violations.push(format!(
                        "{}:{line}: `SafetyInvariant.citation` must be a non-empty string literal",
                        self.rel
                    ));
                }
            }
        }
        if found == 0 {
            self.violations.push(format!(
                "{}:{line}: `SafetyInvariant` missing `citation` field",
                self.rel
            ));
        }
    }

    fn scan_macro_tokens(&mut self, ts: proc_macro2::TokenStream) {
        self.in_macro_body += 1;
        self.scan_macro_tokens_inner(ts);
        self.in_macro_body -= 1;
    }

    fn scan_macro_tokens_inner(&mut self, ts: proc_macro2::TokenStream) {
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
            let saved = self.invariant_names.clone();
            let saved_assoc = self.invariant_assoc_types.clone();
            let saved_mac = self.forbidden_macro_aliases.clone();
            if !has_cfg_test_attr(&file.attrs) {
                self.collect_scope_items_aliases(&file.items, false);
                self.visit_file(&file);
            }
            self.invariant_names = saved;
            self.invariant_assoc_types = saved_assoc;
            self.forbidden_macro_aliases = saved_mac;
            return;
        }

        let saved = self.invariant_names.clone();
        let saved_assoc = self.invariant_assoc_types.clone();
        let saved_mac = self.forbidden_macro_aliases.clone();
        let tokens: Vec<proc_macro2::TokenTree> = ts.into_iter().collect();
        let mut i = 0usize;
        while i < tokens.len() {
            match &tokens[i] {
                proc_macro2::TokenTree::Punct(p) if p.as_char() == '#' => {
                    if token_attr_has_path_override(&tokens, i) {
                        self.violations.push(format!(
                            "{}:{}: forbidden `#[path]` attribute in safety-contract source",
                            self.rel,
                            p.span().start().line
                        ));
                    }
                    i += 1;
                }
                proc_macro2::TokenTree::Punct(p) if p.as_char() == '<' => {
                    let mut depth = 1usize;
                    let mut j = i + 1;
                    while j < tokens.len() && depth > 0 {
                        if let proc_macro2::TokenTree::Punct(q) = &tokens[j] {
                            if q.as_char() == '<' {
                                depth += 1;
                            } else if q.as_char() == '>' && !is_arrow_gt(&tokens, j) {
                                depth -= 1;
                                if depth == 0 {
                                    break;
                                }
                            }
                        }
                        j += 1;
                    }
                    if depth == 0 {
                        let mut k = j + 1;
                        let mut saw_segment = false;
                        while k + 2 < tokens.len()
                            && matches!(
                                &tokens[k],
                                proc_macro2::TokenTree::Punct(q) if q.as_char() == ':'
                            )
                            && matches!(
                                &tokens[k + 1],
                                proc_macro2::TokenTree::Punct(q) if q.as_char() == ':'
                            )
                            && matches!(&tokens[k + 2], proc_macro2::TokenTree::Ident(_))
                        {
                            saw_segment = true;
                            k += 3;
                            if k + 2 < tokens.len()
                                && matches!(
                                    &tokens[k],
                                    proc_macro2::TokenTree::Punct(q) if q.as_char() == ':'
                                )
                                && matches!(
                                    &tokens[k + 1],
                                    proc_macro2::TokenTree::Punct(q) if q.as_char() == ':'
                                )
                                && matches!(
                                    &tokens[k + 2],
                                    proc_macro2::TokenTree::Punct(q) if q.as_char() == '<'
                                )
                            {
                                let mut td = 1usize;
                                let mut m = k + 3;
                                while m < tokens.len() && td > 0 {
                                    if let proc_macro2::TokenTree::Punct(q) = &tokens[m] {
                                        if q.as_char() == '<' {
                                            td += 1;
                                        } else if q.as_char() == '>' && !is_arrow_gt(&tokens, m) {
                                            td -= 1;
                                            if td == 0 {
                                                break;
                                            }
                                        }
                                    }
                                    m += 1;
                                }
                                if td == 0 {
                                    k = m + 1;
                                } else {
                                    break;
                                }
                            }
                        }
                        if saw_segment {
                            if let Some(proc_macro2::TokenTree::Group(g)) = tokens.get(k) {
                                if g.delimiter() == proc_macro2::Delimiter::Brace {
                                    let slice_ts: proc_macro2::TokenStream =
                                        tokens[i..=k].iter().cloned().collect();
                                    if let Ok(es) = syn::parse2::<ExprStruct>(slice_ts) {
                                        if self.expr_struct_is_invariant(&es) {
                                            self.check_invariant_struct(&es, p.span().start().line);
                                            visit::visit_expr_struct(self, &es);
                                            i = k + 1;
                                            continue;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    i += 1;
                }
                proc_macro2::TokenTree::Ident(id) => {
                    let name = unraw_ident(id);
                    if name == "use" {
                        if let Some(semi_rel) = tokens[i..].iter().position(
                            |t| matches!(t, proc_macro2::TokenTree::Punct(p) if p.as_char() == ';'),
                        ) {
                            let start = vis_prefix_start(&tokens, i);
                            let end = i + semi_rel;
                            let slice_ts: proc_macro2::TokenStream =
                                tokens[start..=end].iter().cloned().collect();
                            if let Ok(item_use) = syn::parse2::<ItemUse>(slice_ts) {
                                self.collect_use(&item_use.tree);
                                self.visit_item_use(&item_use);
                                i = end + 1;
                                continue;
                            }
                        }
                    } else if name == "type" {
                        if let Some(semi_rel) = tokens[i..].iter().position(
                            |t| matches!(t, proc_macro2::TokenTree::Punct(p) if p.as_char() == ';'),
                        ) {
                            let start = vis_prefix_start(&tokens, i);
                            let end = i + semi_rel;
                            let slice_ts: proc_macro2::TokenStream =
                                tokens[start..=end].iter().cloned().collect();
                            if let Ok(item_type) = syn::parse2::<syn::ItemType>(slice_ts) {
                                self.collect_type(&item_type);
                                visit::visit_item_type(self, &item_type);
                                i = end + 1;
                                continue;
                            }
                        }
                    }
                    if (matches!(
                        name.as_str(),
                        "include" | "include_str" | "include_bytes" | "macro_rules"
                    ) || self.forbidden_macro_aliases.contains(&name))
                        && matches!(
                            tokens.get(i + 1),
                            Some(proc_macro2::TokenTree::Punct(p)) if p.as_char() == '!'
                        )
                    {
                        self.violations.push(format!(
                            "{}:{}: forbidden `{name}!` macro in macro body",
                            self.rel,
                            id.span().start().line
                        ));
                    }
                    let prev_is_decl_kw = i > 0
                        && matches!(
                            &tokens[i - 1],
                            proc_macro2::TokenTree::Ident(prev)
                                if matches!(
                                    unraw_ident(prev).as_str(),
                                    "struct" | "enum" | "trait" | "union" | "impl" | "mod"
                                )
                        );
                    let is_assoc_inv = i >= 3
                        && matches!(
                            &tokens[i - 1],
                            proc_macro2::TokenTree::Punct(p) if p.as_char() == ':'
                        )
                        && matches!(
                            &tokens[i - 2],
                            proc_macro2::TokenTree::Punct(p) if p.as_char() == ':'
                        )
                        && matches!(
                            &tokens[i - 3],
                            proc_macro2::TokenTree::Ident(q)
                                if self
                                    .invariant_assoc_types
                                    .contains(&(unraw_ident(q), name.clone()))
                        );
                    if !prev_is_decl_kw && (self.name_is_invariant(&name) || is_assoc_inv) {
                        let start_idx = if is_assoc_inv { i - 3 } else { i };
                        if let Some(proc_macro2::TokenTree::Group(g)) = tokens.get(i + 1) {
                            if g.delimiter() == proc_macro2::Delimiter::Brace {
                                let slice_ts: proc_macro2::TokenStream =
                                    tokens[start_idx..=i + 1].iter().cloned().collect();
                                if let Ok(es) = syn::parse2::<ExprStruct>(slice_ts) {
                                    self.check_invariant_struct(&es, id.span().start().line);
                                    visit::visit_expr_struct(self, &es);
                                    i += 2;
                                    continue;
                                }
                            }
                        } else if matches!(
                            tokens.get(i + 1),
                            Some(proc_macro2::TokenTree::Punct(p)) if p.as_char() == ':'
                        ) && matches!(
                            tokens.get(i + 2),
                            Some(proc_macro2::TokenTree::Punct(p)) if p.as_char() == ':'
                        ) && matches!(
                            tokens.get(i + 3),
                            Some(proc_macro2::TokenTree::Punct(p)) if p.as_char() == '<'
                        ) {
                            let mut depth = 1usize;
                            let mut j = i + 4;
                            while j < tokens.len() && depth > 0 {
                                if let proc_macro2::TokenTree::Punct(p) = &tokens[j] {
                                    if p.as_char() == '<' {
                                        depth += 1;
                                    } else if p.as_char() == '>' && !is_arrow_gt(&tokens, j) {
                                        depth -= 1;
                                        if depth == 0 {
                                            break;
                                        }
                                    }
                                }
                                j += 1;
                            }
                            if depth == 0 {
                                if let Some(proc_macro2::TokenTree::Group(g)) = tokens.get(j + 1) {
                                    if g.delimiter() == proc_macro2::Delimiter::Brace {
                                        let slice_ts: proc_macro2::TokenStream =
                                            tokens[start_idx..=j + 1].iter().cloned().collect();
                                        if let Ok(es) = syn::parse2::<ExprStruct>(slice_ts) {
                                            self.check_invariant_struct(
                                                &es,
                                                id.span().start().line,
                                            );
                                            visit::visit_expr_struct(self, &es);
                                            i = j + 2;
                                            continue;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    i += 1;
                }
                proc_macro2::TokenTree::Group(g) => {
                    self.scan_macro_tokens_inner(g.stream());
                    i += 1;
                }
                _ => {
                    i += 1;
                }
            }
        }
        self.invariant_names = saved;
        self.invariant_assoc_types = saved_assoc;
        self.forbidden_macro_aliases = saved_mac;
    }

    fn visit_cfg_attr_list(&mut self, list: &syn::MetaList) {
        if path_is_unraw_ident(&list.path, "cfg_attr") {
            if let Ok(args) = list.parse_args::<CfgAttrArgs>() {
                if !cfg_pred_is_test(&args.pred) {
                    for nested in &args.attrs {
                        self.visit_meta(nested);
                    }
                }
            }
        }
    }
}

impl<'ast> Visit<'ast> for CitationVisitor<'_> {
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

    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if has_cfg_test_attr(&item.attrs) {
            return;
        }
        let saved = self.invariant_names.clone();
        let saved_assoc = self.invariant_assoc_types.clone();
        let saved_mac = self.forbidden_macro_aliases.clone();
        if let Some((_, inner)) = &item.content {
            self.collect_scope_items_aliases(inner, false);
        }
        visit::visit_item_mod(self, item);
        self.invariant_names = saved;
        self.invariant_assoc_types = saved_assoc;
        self.forbidden_macro_aliases = saved_mac;
    }

    fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
        if has_cfg_test_attr(&item.attrs) {
            return;
        }
        let prev = self.in_invariant_impl;
        let saved_names = self.invariant_names.clone();
        self.in_invariant_impl = self.type_is_invariant(&item.self_ty);
        loop {
            let before = self.invariant_names.len();
            for ii in &item.items {
                if has_cfg_test_attr(impl_item_attrs(ii)) {
                    continue;
                }
                if let syn::ImplItem::Type(t) = ii {
                    if self.type_is_invariant(&t.ty) {
                        self.invariant_names.insert(unraw_ident(&t.ident));
                    }
                }
            }
            if self.invariant_names.len() == before {
                break;
            }
        }
        visit::visit_item_impl(self, item);
        self.invariant_names = saved_names;
        self.in_invariant_impl = prev;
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

    fn visit_expr(&mut self, expr: &'ast Expr) {
        if !expr_is_cfg_test(expr) {
            visit::visit_expr(self, expr);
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

    fn visit_block(&mut self, block: &'ast syn::Block) {
        let saved = self.invariant_names.clone();
        let saved_assoc = self.invariant_assoc_types.clone();
        let saved_mac = self.forbidden_macro_aliases.clone();
        loop {
            let before = self.invariant_names.len()
                + self.invariant_assoc_types.len()
                + self.forbidden_macro_aliases.len();
            for stmt in &block.stmts {
                if stmt_is_cfg_test(stmt) {
                    continue;
                }
                if let syn::Stmt::Item(item) = stmt {
                    match item {
                        Item::Use(u) => self.collect_use(&u.tree),
                        Item::Type(t) => self.collect_type(t),
                        Item::Impl(imp) => {
                            collect_impl_citation_assoc_types(
                                imp,
                                &self.invariant_names,
                                &mut self.invariant_assoc_types,
                            );
                        }
                        _ => {}
                    }
                }
            }
            if self.invariant_names.len()
                + self.invariant_assoc_types.len()
                + self.forbidden_macro_aliases.len()
                == before
            {
                break;
            }
        }
        visit::visit_block(self, block);
        self.invariant_names = saved;
        self.invariant_assoc_types = saved_assoc;
        self.forbidden_macro_aliases = saved_mac;
    }

    fn visit_item_use(&mut self, item: &'ast ItemUse) {
        if has_cfg_test_attr(&item.attrs) {
            return;
        }
        for attr in &item.attrs {
            self.visit_attribute(attr);
        }
        self.check_use_tree(&item.tree, item.span().start().line);
    }

    fn visit_attribute(&mut self, attr: &'ast Attribute) {
        if attr_has_path_override(attr) {
            self.violations.push(format!(
                "{}:{}: forbidden `#[path]` attribute in safety-contract source",
                self.rel,
                attr.span().start().line
            ));
        }
        visit::visit_attribute(self, attr);
    }

    fn visit_meta_list(&mut self, list: &'ast syn::MetaList) {
        self.visit_cfg_attr_list(list);
        visit::visit_meta_list(self, list);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        let name = mac
            .path
            .segments
            .last()
            .map(|s| unraw_ident(&s.ident))
            .unwrap_or_default();
        if matches!(
            name.as_str(),
            "include" | "include_str" | "include_bytes" | "macro_rules"
        ) || self.forbidden_macro_aliases.contains(&name)
        {
            let where_label = if self.in_macro_body > 0 {
                "in macro body"
            } else {
                "in safety-contract source"
            };
            self.violations.push(format!(
                "{}:{}: forbidden `{name}!` macro {where_label}",
                self.rel,
                mac.span().start().line
            ));
        }
        self.scan_macro_tokens(mac.tokens.clone());
        visit::visit_macro(self, mac);
    }

    fn visit_expr_struct(&mut self, es: &'ast ExprStruct) {
        if self.expr_struct_is_invariant(es) {
            self.check_invariant_struct(es, es.span().start().line);
        }
        visit::visit_expr_struct(self, es);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_check_catches_inline_tables_dotted_keys_and_target_deps() {
        let inline_dep = r#"
dependencies = { ucc-hardware = "0.1" }
[package]
name = "ucc-safety-contract"
version = "0.1.0"
"#;
        let errs = check_safety_contract_manifest_content(inline_dep);
        assert!(
            errs.iter().any(|e| e.contains("ucc-hardware")),
            "expected inline-table dep violation, got: {errs:?}"
        );

        let dotted = r#"
dependencies.serde.path = "../evil"
[package]
name = "ucc-safety-contract"
version = "0.1.0"
"#;
        let errs = check_safety_contract_manifest_content(dotted);
        assert!(
            errs.iter().any(|e| e.contains("redirect")),
            "expected dotted redirect violation, got: {errs:?}"
        );

        let target_dep = r#"
[package]
name = "ucc-safety-contract"
version = "0.1.0"
[target.'cfg(unix)'.dependencies]
serde = { package = "ucc-hardware", version = "0.1" }
"#;
        let errs = check_safety_contract_manifest_content(target_dep);
        assert!(
            errs.iter().any(|e| e.contains("redirect")),
            "expected target dep redirect violation, got: {errs:?}"
        );

        let ws_inline = r#"
[workspace]
dependencies = { serde = { path = "../evil" } }
"#;
        let ws_errs = check_tools_workspace_manifest_for_safety_contract(ws_inline);
        assert!(
            ws_errs.iter().any(|e| e.contains("serde")),
            "expected workspace inline-table redirect violation, got: {ws_errs:?}"
        );
    }

    #[test]
    fn isolation_and_citation_visitors_filter_cfg_test_including_assign_left() {
        let code = r#"
            struct S { x: i32 }
            fn f() {
                let mut v = 0;
                #[cfg(test)]
                v = ucc_hardware::x();
                let _ = S {
                    #[cfg(test)]
                    x: std::fs::read_to_string("a").len() as i32,
                };
                match v {
                    #[cfg(test)]
                    1 => { let _ = FirmwareDisassembly; }
                    _ => {}
                }
            }
        "#;
        let file = syn::parse_file(code).unwrap();
        let mut violations = Vec::new();
        let mut v = IsolationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut violations);
        v.collect_file_aliases(&file);
        v.visit_file(&file);
        assert!(violations.is_empty(), "{violations:?}");
    }

    #[test]
    fn citation_visitor_resolves_chained_and_block_scoped_aliases() {
        let code = r#"
            type InvB = InvA;
            type InvA = SafetyInvariant;
            use self::InvB as InvC;

            fn ok_fn() {
                let _ = InvC { citation: "Spec 1.0" };
                {
                    let _ = LocalB { citation: "" };
                    type LocalB = LocalA;
                    type LocalA = InvC;
                }
                {
                    struct LocalB { x: i32 }
                    let _ = LocalB { x: 1 };
                }
            }
        "#;
        let file = syn::parse_file(code).unwrap();
        let mut violations = Vec::new();
        let mut v = CitationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut violations);
        v.collect_aliases(&file);
        v.visit_file(&file);
        assert_eq!(v.citation_count, 2, "expected 2 invariant literals");
        assert_eq!(violations.len(), 1, "{violations:?}");
    }

    #[test]
    fn r2_01_and_r2_07_manifest_catches_legacy_aliases_and_registry_redirects() {
        let legacy_project_build = r#"
[project]
name = "ucc-safety-contract"
version = "0.1.0"
build = "evil.rs"
"#;
        let errs = check_safety_contract_manifest_content(legacy_project_build);
        assert!(
            errs.iter().any(|e| e.contains("project.build")),
            "expected [project] build violation, got: {errs:?}"
        );

        let legacy_deps = r#"
[package]
name = "ucc-safety-contract"
version = "0.1.0"
[dev_dependencies]
ucc-hardware = "0.1"
[build_dependencies]
serde = { version = "1", registry = "evil-reg" }
[target.'cfg(unix)'.dev_dependencies]
serde_json = { version = "1", registry-index = "https://evil.example/index" }
[target.'cfg(unix)'.build_dependencies]
ucc-core = "0.1"
"#;
        let errs = check_safety_contract_manifest_content(legacy_deps);
        assert!(
            errs.iter()
                .any(|e| e.contains("dev_dependencies") && e.contains("ucc-hardware")),
            "{errs:?}"
        );
        assert!(
            errs.iter()
                .any(|e| e.contains("serde") && e.contains("redirect")),
            "{errs:?}"
        );
        assert!(
            errs.iter()
                .any(|e| e.contains("serde_json") && e.contains("redirect")),
            "{errs:?}"
        );
        assert!(
            errs.iter()
                .any(|e| e.contains("build_dependencies") && e.contains("ucc-core")),
            "{errs:?}"
        );
    }

    #[test]
    fn r2_02_r2_03_r2_04_isolation_catches_cfg_attr_path_raw_idents_and_use_renames() {
        let code = r#"
            #[cfg_attr(all(), path = "evil.rs")]
            mod a;
            #[r#cfg_attr(all(), r#cfg_attr(unix, r#path = "evil2.rs"))]
            mod b;
            use std as s;
            use core::include_str as read_file;
            use crate::foo as FirmwareDisassembly;

            fn f() {
                let _ = s::fs::read_to_string("secret");
                let _ = r#std::r#fs::read("secret");
                let _ = read_file!("secret");
                let _ = r#include_str!("secret");
                let _ = r#FirmwareDisassembly;
            }
        "#;
        let file = syn::parse_file(code).expect("valid rust");
        let mut violations = Vec::new();
        let mut v = IsolationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut violations);
        v.collect_file_aliases(&file);
        v.visit_file(&file);
        assert!(
            violations
                .iter()
                .all(|m| !m.contains("failed to parse") && !m.contains("failed parsing")),
            "{violations:?}"
        );
        assert!(
            violations
                .iter()
                .filter(|m| m.contains("forbidden `#[path]`"))
                .count()
                >= 2,
            "expected cfg_attr path violations: {violations:?}"
        );
        assert!(
            violations.iter().filter(|m| m.contains("std::fs")).count() >= 2,
            "expected aliased and raw std::fs violations: {violations:?}"
        );
        assert!(
            violations.iter().any(|m| m.contains("read_file")),
            "expected renamed include_str violation: {violations:?}"
        );
        assert!(
            violations.iter().any(|m| m.contains("include_str!")),
            "expected raw include_str violation: {violations:?}"
        );
        assert!(
            violations.iter().any(|m| m.contains("FirmwareDisassembly")),
            "expected FirmwareDisassembly rename/raw violation: {violations:?}"
        );
    }

    #[test]
    fn r2_02_r2_03_r2_05_citation_catches_self_impl_macros_raw_idents_and_cfg_attr_path() {
        let code = r#"
            #[cfg_attr(all(), path = "evil.rs")]
            mod hidden;

            impl r#SafetyInvariant {
                fn bad_self() -> Self {
                    Self { citation: "" }
                }
            }

            fn in_macro() {
                let _ = vec![r#SafetyInvariant { r#citation: "" }];
            }
        "#;
        let file = syn::parse_file(code).expect("valid rust");
        let mut violations = Vec::new();
        let mut v = CitationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut violations);
        v.collect_aliases(&file);
        v.visit_file(&file);
        let citation_count = v.citation_count;
        assert!(
            violations
                .iter()
                .all(|m| !m.contains("failed to parse") && !m.contains("failed parsing")),
            "{violations:?}"
        );
        assert!(
            violations.iter().any(|m| m.contains("forbidden `#[path]`")),
            "expected cfg_attr path violation: {violations:?}"
        );
        assert_eq!(
            citation_count, 2,
            "expected Self literal + macro literal to be counted: {violations:?}"
        );
        assert_eq!(
            violations
                .iter()
                .filter(|m| m.contains("must be a non-empty string literal"))
                .count(),
            2,
            "expected 2 empty citation violations: {violations:?}"
        );
    }

    #[test]
    fn r2_01_r2_06_r2_07_isolation_catches_reexported_std_globs_workspace_key_and_skips_cfg_test_fields(
    ) {
        let code = r#"
            use std as s;
            use crate::s as s2;
            use self::s2::{self as s3};
            use std::*;
            use s3::*;

            struct Holder {
                #[cfg(test)]
                ignored: ucc_hardware::Dummy,
            }
            enum Ev {
                #[cfg(test)]
                Ignored(FirmwareDisassembly),
                Ok,
            }

            fn f() {
                let _ = crate::s::fs::read("a");
                let _ = self::s2::fs::read("b");
                let _ = s3::fs::read("c");
            }
        "#;
        let file = syn::parse_file(code).unwrap();
        let mut violations = Vec::new();
        let mut v = IsolationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut violations);
        v.collect_file_aliases(&file);
        v.visit_file(&file);
        assert!(
            violations
                .iter()
                .all(|m| !m.contains("ucc_hardware") && !m.contains("FirmwareDisassembly")),
            "#[cfg(test)] field/variant must be skipped: {violations:?}"
        );
        assert!(
            violations
                .iter()
                .filter(|m| m.contains("glob import"))
                .count()
                >= 2,
            "expected std::* and s3::* glob violations: {violations:?}"
        );
        assert!(
            violations.iter().filter(|m| m.contains("std::fs")).count() >= 3,
            "expected crate::s::fs, self::s2::fs, and s3::fs violations: {violations:?}"
        );

        // R2-06: workspace key in [package]/[project] and non-table [package]
        let ws_pkg = "[package]\nname = \"ucc-safety-contract\"\nworkspace = \"..\"\n";
        let errs = check_safety_contract_manifest_content(ws_pkg);
        assert!(
            errs.iter().any(|e| e.contains("package.workspace")),
            "{errs:?}"
        );

        let ws_proj = "[project]\nname = \"ucc-safety-contract\"\nworkspace = \"..\"\n";
        let errs = check_safety_contract_manifest_content(ws_proj);
        assert!(
            errs.iter().any(|e| e.contains("project.workspace")),
            "{errs:?}"
        );

        let bad_pkg = "package = \"not-a-table\"\n";
        let errs = check_safety_contract_manifest_content(bad_pkg);
        assert!(
            errs.iter().any(|e| e.contains("malformed `package`")),
            "{errs:?}"
        );
    }

    #[test]
    fn r2_02_r2_03_r2_07_citation_tracks_self_type_alias_all_citation_fields_and_skips_cfg_test_fields(
    ) {
        let code = r#"
            struct S {
                #[cfg(test)]
                #[path = "ok_in_test.rs"]
                x: i32,
            }
            enum E {
                #[cfg(test)]
                #[path = "ok_in_test2.rs"]
                A,
            }

            impl SafetyInvariant {
                fn via_self_alias() -> Self {
                    type Me = Self;
                    Me { citation: "" }
                }
            }

            fn multi_citation() {
                let _ = SafetyInvariant {
                    #[cfg(unix)]
                    citation: "Spec 1.0",
                    #[cfg(windows)]
                    citation: "",
                };
            }
        "#;
        let file = syn::parse_file(code).unwrap();
        let mut violations = Vec::new();
        let mut v = CitationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut violations);
        v.collect_aliases(&file);
        v.visit_file(&file);
        let citation_count = v.citation_count;
        assert!(
            violations
                .iter()
                .all(|m| !m.contains("forbidden `#[path]`")),
            "#[cfg(test)] field/variant attrs must be skipped: {violations:?}"
        );
        assert_eq!(citation_count, 2, "{violations:?}");
        assert_eq!(
            violations
                .iter()
                .filter(|m| m.contains("must be a non-empty string literal"))
                .count(),
            2,
            "expected both `type Me = Self` and second `citation: \"\"` to fail: {violations:?}"
        );
    }

    #[test]
    fn f1_r2_01_isolation_forbids_std_rename_and_extern_crate_reexport_bypasses() {
        let code = r#"
            mod m1 {
                pub use std as s;
            }
            mod m2 {
                pub extern crate std as s2;
            }
            use m1::s::*;
            fn f() {
                let _ = m1::s::fs::read("a");
                let _ = m2::s2::fs::read("b");
            }
        "#;
        let file = syn::parse_file(code).unwrap();
        let mut violations = Vec::new();
        let mut v = IsolationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut violations);
        v.collect_file_aliases(&file);
        v.visit_file(&file);
        assert!(
            violations
                .iter()
                .any(|m| m.contains("forbidden `std` rename/re-export to `s`")),
            "expected pub use std as s violation, got: {violations:?}"
        );
        assert!(
            violations
                .iter()
                .any(|m| m.contains("forbidden `extern crate std as s2`")),
            "expected pub extern crate std as s2 violation, got: {violations:?}"
        );

        // Cross-file bypass: reexport.rs does `pub use std as s;`, lib.rs uses `reexport::s::fs::read`
        let tmp = tempfile::TempDir::new().unwrap();
        let sc_dir = tmp.path().join("tools/ucc-safety-contract/src");
        std::fs::create_dir_all(&sc_dir).unwrap();
        std::fs::write(
            tmp.path().join("tools/ucc-safety-contract/Cargo.toml"),
            "[package]\nname = \"ucc-safety-contract\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(sc_dir.join("reexport.rs"), "pub use std as s;\n").unwrap();
        std::fs::write(
            sc_dir.join("lib.rs"),
            "mod reexport;\npub fn f() { let _ = reexport::s::fs::read(\"x\"); }\n",
        )
        .unwrap();
        let rep = check_safety_contract_isolation(tmp.path());
        assert!(!rep.passed, "{rep:?}");
        assert!(
            rep.violations.iter().any(
                |m| m.contains("reexport.rs") && m.contains("forbidden `std` rename/re-export")
            ),
            "expected cross-file std rename violation, got: {rep:?}"
        );
    }

    #[test]
    fn f1_r2_02_citation_tracks_impl_assoc_type_nested_mod_and_cross_file_aliases() {
        // 1. ImplItem::Type (`Self::Out`) + rollback after impl
        let impl_code = r#"
            trait Maker {
                type Out;
                fn make() -> Self::Out;
            }
            impl Maker for SafetyInvariant {
                type Out = Self;
                fn make() -> Self::Out {
                    Self::Out { citation: "" }
                }
            }
            struct Out { x: i32 }
            fn clean_after_impl() {
                let _ = Out { x: 1 };
            }
        "#;
        let file = syn::parse_file(impl_code).unwrap();
        let mut violations = Vec::new();
        let mut v = CitationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut violations);
        v.collect_aliases(&file);
        v.visit_file(&file);
        assert_eq!(v.citation_count, 1, "{violations:?}");
        assert_eq!(
            violations
                .iter()
                .filter(|m| m.contains("must be a non-empty string literal"))
                .count(),
            1,
            "expected Self::Out empty citation violation and no leak to struct Out: {violations:?}"
        );

        // 2. Nested module alias (`mod alias { pub type Inv = super::SafetyInvariant; }`)
        let mod_code = r#"
            mod alias {
                pub type Inv = super::SafetyInvariant;
            }
            fn f() {
                let _ = alias::Inv { citation: "" };
            }
        "#;
        let file2 = syn::parse_file(mod_code).unwrap();
        let mut violations2 = Vec::new();
        let mut v2 = CitationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut violations2);
        v2.collect_aliases(&file2);
        v2.visit_file(&file2);
        assert_eq!(v2.citation_count, 1, "{violations2:?}");
        assert_eq!(
            violations2
                .iter()
                .filter(|m| m.contains("must be a non-empty string literal"))
                .count(),
            1,
            "expected nested mod alias violation: {violations2:?}"
        );

        // 3. Cross-file alias chain across 3 files via check_safety_contract_citations
        let tmp = tempfile::TempDir::new().unwrap();
        let sc_dir = tmp.path().join("tools/ucc-safety-contract/src");
        std::fs::create_dir_all(&sc_dir).unwrap();
        std::fs::write(
            sc_dir.join("a_aliases.rs"),
            "pub type InvA = crate::SafetyInvariant;\n",
        )
        .unwrap();
        std::fs::write(
            sc_dir.join("b_reexport.rs"),
            "pub use crate::a_aliases::InvA as InvB;\n",
        )
        .unwrap();
        std::fs::write(
            sc_dir.join("lib.rs"),
            r#"
mod a_aliases;
mod b_reexport;
pub struct SafetyInvariant { pub citation: &'static str }
pub fn bad() -> b_reexport::InvB {
    b_reexport::InvB { citation: "" }
}
"#,
        )
        .unwrap();
        let rep = check_safety_contract_citations(tmp.path());
        assert!(!rep.passed, "{rep:?}");
        assert!(
            rep.violations
                .iter()
                .any(|m| m.contains("lib.rs") && m.contains("must be a non-empty string literal")),
            "expected cross-file alias citation violation, got: {rep:?}"
        );
    }

    #[test]
    fn f1_r2_05_citation_forbids_macro_aliases_and_macro_rules() {
        let code = r#"
            use core::include as inc;

            macro_rules! mk_inv {
                () => {
                    SafetyInvariant { citation: "" }
                };
            }

            fn f() {
                let _ = inc!("evil.rs");
                let _ = outer!(macro_rules! hidden { () => {} }; inc!("nested.rs"));
            }
        "#;
        let file = syn::parse_file(code).unwrap();
        let mut violations = Vec::new();
        let mut v = CitationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut violations);
        v.collect_aliases(&file);
        v.visit_file(&file);
        assert!(
            violations
                .iter()
                .any(|m| m.contains("forbidden `include!` macro rename to `inc`")),
            "expected include rename violation: {violations:?}"
        );
        assert!(
            violations
                .iter()
                .any(|m| m.contains("forbidden `macro_rules!` macro in safety-contract source")),
            "expected top-level macro_rules! violation: {violations:?}"
        );
        assert!(
            violations
                .iter()
                .any(|m| m.contains("forbidden `inc!` macro in safety-contract source")),
            "expected aliased inc! invocation violation: {violations:?}"
        );
        assert!(
            violations
                .iter()
                .any(|m| m.contains("forbidden `macro_rules!` macro in macro body")),
            "expected nested macro_rules! violation: {violations:?}"
        );
        assert!(
            violations
                .iter()
                .any(|m| m.contains("forbidden `inc!` macro in macro body")),
            "expected nested aliased inc! violation: {violations:?}"
        );
    }

    #[test]
    fn r2_02_manifest_forbids_root_workspace_section() {
        let manifest = r#"
[package]
name = "ucc-safety-contract"
version = "0.1.0"

[workspace]
members = ["."]
"#;
        let errs = check_safety_contract_manifest_content(manifest);
        assert!(
            errs.iter()
                .any(|e| e.contains("forbidden `workspace` section")),
            "expected root [workspace] section violation, got: {errs:?}"
        );
    }

    #[test]
    fn r2_03_isolation_forbids_pub_use_std_pub_extern_crate_std_and_mod_reexport_rename() {
        let code = r#"
            mod m {
                pub use std;
            }
            mod m2 {
                pub extern crate std;
            }
            use m::std as s;

            fn f() {
                let _ = s::fs::read("a");
            }
        "#;
        let file = syn::parse_file(code).unwrap();
        let mut violations = Vec::new();
        let mut v = IsolationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut violations);
        v.collect_file_aliases(&file);
        v.visit_file(&file);
        assert!(
            violations
                .iter()
                .any(|m| m.contains("forbidden `pub use` re-export of `std`")),
            "expected pub use std violation, got: {violations:?}"
        );
        assert!(
            violations
                .iter()
                .any(|m| m.contains("forbidden `pub extern crate std`")),
            "expected pub extern crate std violation, got: {violations:?}"
        );
        assert!(
            violations
                .iter()
                .any(|m| m.contains("forbidden `std` rename/re-export to `s`")),
            "expected m::std as s rename violation, got: {violations:?}"
        );
        assert!(
            violations.iter().any(|m| m.contains("std::fs")),
            "expected s::fs::read violation, got: {violations:?}"
        );
    }

    #[test]
    fn r2_04_macro_ast_parse_and_turbofish_fallback_catch_nested_bypasses() {
        let iso_code = r#"
            fn f() {
                let _ = dbg!({ use std::{fs}; fs::read("a") });
                let _ = dbg!({ use std as s; s::fs::read("b") });
                let _ = dbg!({ #[path = "evil.rs"] mod evil; });
            }
        "#;
        let iso_file = syn::parse_file(iso_code).unwrap();
        let mut iso_violations = Vec::new();
        let mut iv =
            IsolationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut iso_violations);
        iv.collect_file_aliases(&iso_file);
        iv.visit_file(&iso_file);
        assert!(
            iso_violations
                .iter()
                .filter(|m| m.contains("std::fs"))
                .count()
                >= 2,
            "expected std::fs violations from dbg! blocks, got: {iso_violations:?}"
        );
        assert!(
            iso_violations
                .iter()
                .any(|m| m.contains("forbidden `std` rename/re-export to `s`")),
            "expected std rename violation inside dbg!, got: {iso_violations:?}"
        );
        assert!(
            iso_violations
                .iter()
                .any(|m| m.contains("forbidden `#[path]`")),
            "expected #[path] violation inside dbg!, got: {iso_violations:?}"
        );

        let cit_code = r#"
            fn f() {
                let _ = dbg!({
                    type Inv = SafetyInvariant;
                    Inv { citation: "" }
                });
                let _ = vec![SafetyInvariant::<> { citation: "" }];
                let _ = custom_mac!(foo => SafetyInvariant::<u8> { citation: "" });
            }
        "#;
        let cit_file = syn::parse_file(cit_code).unwrap();
        let mut cit_violations = Vec::new();
        let mut cv =
            CitationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut cit_violations);
        cv.collect_aliases(&cit_file);
        cv.visit_file(&cit_file);
        assert_eq!(
            cv.citation_count, 3,
            "expected 3 SafetyInvariant literals counted without duplicates, got: {cit_violations:?}"
        );
        assert_eq!(
            cit_violations
                .iter()
                .filter(|m| m.contains("must be a non-empty string literal"))
                .count(),
            3,
            "expected 3 empty citation violations without duplicates, got: {cit_violations:?}"
        );
    }

    #[test]
    fn r2_04_macro_token_tree_fallback_catches_path_attrs_and_use_items() {
        let iso_code = r#"
            fn f() {
                custom_mac!(foo => #[path = "evil.rs"] mod evil;);
                custom_mac!(foo => #[cfg_attr(all(), path = "evil.rs")] mod evil2;);
                custom_mac!(foo => use std::{fs}; fs::read("secret"));
                custom_mac!(foo => use std as s; s::fs::read("secret"));
            }
        "#;
        let iso_file = syn::parse_file(iso_code).unwrap();
        let mut iso_violations = Vec::new();
        let mut iv =
            IsolationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut iso_violations);
        iv.collect_file_aliases(&iso_file);
        iv.visit_file(&iso_file);
        assert_eq!(
            iso_violations
                .iter()
                .filter(|m| m.contains("forbidden `#[path]`"))
                .count(),
            2,
            "expected 2 #[path] violations in IsolationVisitor fallback, got: {iso_violations:?}"
        );
        assert!(
            iso_violations
                .iter()
                .filter(|m| m.contains("std::fs"))
                .count()
                >= 2,
            "expected std::fs violations for `use std::{{fs}}` and `s::fs::read`, got: {iso_violations:?}"
        );
        assert!(
            iso_violations
                .iter()
                .any(|m| m.contains("forbidden `std` rename/re-export to `s`")),
            "expected std rename violation in IsolationVisitor fallback, got: {iso_violations:?}"
        );

        let cit_code = r#"
            fn f() {
                custom_mac!(foo => #[path = "evil.rs"] mod evil;);
                custom_mac!(foo => #[cfg_attr(all(), path = "evil.rs")] mod evil2;);
            }
        "#;
        let cit_file = syn::parse_file(cit_code).unwrap();
        let mut cit_violations = Vec::new();
        let mut cv =
            CitationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut cit_violations);
        cv.collect_aliases(&cit_file);
        cv.visit_file(&cit_file);
        assert_eq!(
            cit_violations
                .iter()
                .filter(|m| m.contains("forbidden `#[path]`"))
                .count(),
            2,
            "expected 2 #[path] violations in CitationVisitor fallback, got: {cit_violations:?}"
        );
    }

    #[test]
    fn r2_01_citation_visitor_macro_token_tree_fallback_tracks_use_and_type_aliases() {
        let code = r#"
            fn f() {
                custom_mac!(foo => use core::include as inc; inc!("evil.rs"););
                custom_mac!(foo => type Inv = SafetyInvariant; Inv { citation: "" });
                custom_mac!(foo => use crate::SafetyInvariant as SI; SI { citation: "" });
            }
        "#;
        let file = syn::parse_file(code).unwrap();
        let mut violations = Vec::new();
        let mut cv = CitationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut violations);
        cv.collect_aliases(&file);
        cv.visit_file(&file);
        let citation_count = cv.citation_count;

        assert!(
            violations
                .iter()
                .any(|m| m.contains("forbidden `include!` macro rename to `inc`")),
            "expected include! rename violation in token-tree fallback, got: {violations:?}"
        );
        assert!(
            violations
                .iter()
                .any(|m| m.contains("forbidden `inc!` macro in macro body")),
            "expected inc! macro violation in token-tree fallback, got: {violations:?}"
        );
        assert_eq!(
            citation_count, 2,
            "expected 2 SafetyInvariant literals (Inv and SI), got violations: {violations:?}"
        );
        assert_eq!(
            violations
                .iter()
                .filter(|m| m.contains("must be a non-empty string literal"))
                .count(),
            2,
            "expected 2 empty citation violations (Inv and SI), got: {violations:?}"
        );
    }

    #[test]
    fn r2_01_citation_visitor_macro_type_const_expr_catches_empty_citation_and_include() {
        let code = r#"
            fn f() {
                custom_mac!(foo => type Arr = [u8; { let _ = SafetyInvariant { citation: "" }; 1 }];);
                custom_mac!(foo => type IncArr = [u8; { include!("evil.rs"); 1 }];);
            }
        "#;
        let file = syn::parse_file(code).unwrap();
        let mut violations = Vec::new();
        let mut cv = CitationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut violations);
        cv.collect_aliases(&file);
        cv.visit_file(&file);
        let citation_count = cv.citation_count;

        assert_eq!(
            citation_count, 1,
            "expected exactly 1 SafetyInvariant literal inside macro type const expr, got: {violations:?}"
        );
        assert_eq!(
            violations
                .iter()
                .filter(|m| m.contains("must be a non-empty string literal"))
                .count(),
            1,
            "expected empty citation violation inside macro type const expr, got: {violations:?}"
        );
        assert_eq!(
            violations
                .iter()
                .filter(|m| m.contains("forbidden `include!` macro in macro body"))
                .count(),
            1,
            "expected forbidden include! violation inside macro type const expr, got: {violations:?}"
        );
    }

    #[test]
    fn r10_03_safety_contract_filters_out_of_line_cfg_test_modules() {
        let tmp = tempfile::TempDir::new().unwrap();
        let sc_dir = tmp.path().join("tools/ucc-safety-contract/src");
        std::fs::create_dir_all(&sc_dir).unwrap();
        std::fs::write(
            tmp.path().join("tools/ucc-safety-contract/Cargo.toml"),
            "[package]\nname = \"ucc-safety-contract\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            sc_dir.join("lib.rs"),
            "#[cfg(test)]\nmod helper_tests;\npub struct SafetyInvariant { pub citation: &'static str }\n",
        )
        .unwrap();
        std::fs::write(
            sc_dir.join("helper_tests.rs"),
            r#"
use crate::SafetyInvariant;
pub fn test_helper() -> SafetyInvariant {
    let _ = std::fs::read_to_string("Cargo.toml");
    SafetyInvariant { citation: "test-only citation" }
}
"#,
        )
        .unwrap();

        let iso = check_safety_contract_isolation(tmp.path());
        assert!(
            iso.passed,
            "out-of-line #[cfg(test)] mod helper_tests must not trigger isolation violations: {iso:?}"
        );

        let cit = check_safety_contract_citations(tmp.path());
        assert!(
            !cit.passed,
            "out-of-line #[cfg(test)] mod helper_tests must not bypass citation_count == 0: {cit:?}"
        );
        assert!(
            cit.violations
                .iter()
                .any(|m| m.contains("no `SafetyInvariant` citations found")),
            "expected missing production citations violation, got: {cit:?}"
        );

        // Adding a valid production citation while test helper has an empty citation must pass.
        std::fs::write(
            sc_dir.join("lib.rs"),
            r#"
#[cfg(test)]
mod helper_tests;
pub struct SafetyInvariant { pub citation: &'static str }
pub const INV: SafetyInvariant = SafetyInvariant { citation: "Spec §1.1" };
"#,
        )
        .unwrap();
        std::fs::write(
            sc_dir.join("helper_tests.rs"),
            r#"use crate::SafetyInvariant;
pub fn bad_test() -> SafetyInvariant { SafetyInvariant { citation: "" } }
"#,
        )
        .unwrap();
        let cit_ok = check_safety_contract_citations(tmp.path());
        assert!(
            cit_ok.passed,
            "empty citation in out-of-line #[cfg(test)] file must be ignored: {cit_ok:?}"
        );
    }

    #[test]
    fn r2_01_item_use_extern_crate_and_cfg_attr_doc_include_str() {
        let cases = [
            (
                "doc include_str on use",
                r#"#[doc = include_str!("../../../crates/ucc-hardware/src/lib.rs")] use core::fmt;"#,
            ),
            (
                "doc include_str on extern crate",
                r#"#[doc = include_str!("../../../crates/ucc-hardware/src/lib.rs")] extern crate serde;"#,
            ),
            (
                "cfg_attr all() doc include_str",
                r#"#[cfg_attr(all(), doc = include_str!("../../../crates/ucc-hardware/src/lib.rs"))] pub const X: u32 = 1;"#,
            ),
            (
                "nested cfg_attr doc concat include_str",
                r#"#[cfg_attr(all(), cfg_attr(not(test), doc = concat!(include_str!("../../../crates/ucc-hardware/src/lib.rs"))))] pub const Z: u32 = 3;"#,
            ),
        ];

        for (label, code) in cases {
            let file = syn::parse_file(code).unwrap();

            let mut iso_violations = Vec::new();
            let mut iv =
                IsolationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut iso_violations);
            iv.visit_file(&file);
            assert!(
                iso_violations
                    .iter()
                    .any(|m| m.contains("forbidden `include_str!` macro")),
                "IsolationVisitor must flag `{label}`, got: {iso_violations:?}"
            );

            let mut cit_violations = Vec::new();
            let mut cv =
                CitationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut cit_violations);
            cv.collect_aliases(&file);
            cv.visit_file(&file);
            assert!(
                cit_violations
                    .iter()
                    .any(|m| m.contains("forbidden `include_str!` macro")),
                "CitationVisitor must flag `{label}`, got: {cit_violations:?}"
            );
        }

        let cfg_test_code = r#"
            #[cfg_attr(test, doc = include_str!("../../../crates/ucc-hardware/src/lib.rs"))]
            pub const Y: u32 = 2;
            #[cfg(test)]
            #[doc = include_str!("../../../crates/ucc-hardware/src/lib.rs")]
            use core::fmt;
        "#;
        let cfg_test_file = syn::parse_file(cfg_test_code).unwrap();

        let mut iso_ok = Vec::new();
        let mut iv = IsolationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut iso_ok);
        iv.visit_file(&cfg_test_file);
        assert!(
            iso_ok.is_empty(),
            "cfg_attr(test, ...) and #[cfg(test)] use must not trigger IsolationVisitor: {iso_ok:?}"
        );

        let mut cit_ok = Vec::new();
        let mut cv = CitationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut cit_ok);
        cv.collect_aliases(&cfg_test_file);
        cv.visit_file(&cfg_test_file);
        assert!(
            cit_ok.is_empty(),
            "cfg_attr(test, ...) and #[cfg(test)] use must not trigger CitationVisitor: {cit_ok:?}"
        );
    }

    #[test]
    fn r2_03_type_matches_invariant_names_checks_qself() {
        let code = r#"
            pub struct SafetyInvariant { pub citation: &'static str }
            trait Id { type This; }
            impl Id for SafetyInvariant { type This = Self; }
            type InvAlias = <SafetyInvariant as Id>::This;
            pub const BAD: InvAlias = InvAlias { citation: "" };
        "#;
        let file = syn::parse_file(code).unwrap();
        let mut violations = Vec::new();
        let mut cv = CitationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut violations);
        cv.collect_aliases(&file);
        cv.visit_file(&file);
        assert_eq!(
            cv.citation_count, 1,
            "expected <SafetyInvariant as Id>::This alias to be tracked as invariant, got: {violations:?}"
        );
        assert!(
            violations
                .iter()
                .any(|m| m.contains("must be a non-empty string literal")),
            "expected empty citation violation via <SafetyInvariant as Id>::This alias, got: {violations:?}"
        );
    }

    #[test]
    fn r12_r2_01_visit_expr_struct_checks_qself_associated_type_projection() {
        let bad_code = r#"
            pub struct SafetyInvariant { pub citation: &'static str }
            trait Id { type This; }
            impl Id for SafetyInvariant { type This = Self; }
            pub const BAD: SafetyInvariant = <SafetyInvariant as Id>::This { citation: "" };
        "#;
        let bad_file = syn::parse_file(bad_code).unwrap();
        let mut violations = Vec::new();
        let mut cv = CitationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut violations);
        cv.collect_aliases(&bad_file);
        cv.visit_file(&bad_file);
        assert_eq!(
            cv.citation_count, 1,
            "expected <SafetyInvariant as Id>::This struct expr to be counted, got: {violations:?}"
        );
        assert!(
            violations
                .iter()
                .any(|m| m.contains("must be a non-empty string literal")),
            "expected empty citation violation on <SafetyInvariant as Id>::This struct expr, got: {violations:?}"
        );

        let ok_code = r#"
            pub struct SafetyInvariant { pub citation: &'static str }
            trait Id { type This; }
            impl Id for SafetyInvariant { type This = Self; }
            pub const OK: SafetyInvariant = <SafetyInvariant as Id>::This { citation: "REF-1" };
        "#;
        let ok_file = syn::parse_file(ok_code).unwrap();
        let mut ok_violations = Vec::new();
        let mut ok_cv =
            CitationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut ok_violations);
        ok_cv.collect_aliases(&ok_file);
        ok_cv.visit_file(&ok_file);
        assert_eq!(ok_cv.citation_count, 1);
        assert!(
            ok_violations.is_empty(),
            "expected valid <SafetyInvariant as Id>::This citation to pass, got: {ok_violations:?}"
        );
    }

    #[test]
    fn r13_r10_01_cfg_attr_true_doc_include_str_flagged_by_both_visitors() {
        let code = r#"
            #[cfg_attr(true, doc = include_str!("../../../crates/ucc-hardware/src/lib.rs"))]
            pub const X: u32 = 1;
        "#;
        let file = syn::parse_file(code).unwrap();

        let mut iso_violations = Vec::new();
        let mut iv =
            IsolationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut iso_violations);
        iv.visit_file(&file);
        assert!(
            iso_violations
                .iter()
                .any(|m| m.contains("forbidden `include_str!` macro")),
            "IsolationVisitor must flag #[cfg_attr(true, doc = include_str!(...))], got: {iso_violations:?}"
        );

        let mut cit_violations = Vec::new();
        let mut cv =
            CitationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut cit_violations);
        cv.collect_aliases(&file);
        cv.visit_file(&file);
        assert!(
            cit_violations
                .iter()
                .any(|m| m.contains("forbidden `include_str!` macro")),
            "CitationVisitor must flag #[cfg_attr(true, doc = include_str!(...))], got: {cit_violations:?}"
        );
    }

    #[test]
    fn r13_r2_03_macro_qself_struct_literal_flagged() {
        let code = r#"
            pub struct SafetyInvariant { pub citation: &'static str }
            trait Id { type This; }
            impl Id for SafetyInvariant { type This = Self; }
            fn f() {
                let _ = serde_json::json!({
                    "inv": <SafetyInvariant as Id>::This { citation: "" }
                });
            }
        "#;
        let file = syn::parse_file(code).unwrap();
        let mut violations = Vec::new();
        let mut cv = CitationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut violations);
        cv.collect_aliases(&file);
        cv.visit_file(&file);
        assert_eq!(
            cv.citation_count, 1,
            "expected <SafetyInvariant as Id>::This inside serde_json::json! to be counted, got: {violations:?}"
        );
        assert!(
            violations
                .iter()
                .any(|m| m.contains("must be a non-empty string literal")),
            "expected empty citation violation inside serde_json::json!, got: {violations:?}"
        );
    }

    #[test]
    fn r13_r2_04_qualified_associated_type_invariant_tracked_outside_impl() {
        let bad_code = r#"
            pub struct SafetyInvariant { pub citation: &'static str }
            struct Helper;
            trait Maker { type Out; }
            impl Maker for Helper { type Out = SafetyInvariant; }
            pub const BAD: SafetyInvariant = <Helper as Maker>::Out { citation: "" };
        "#;
        let bad_file = syn::parse_file(bad_code).unwrap();
        let mut violations = Vec::new();
        let mut cv = CitationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut violations);
        cv.collect_aliases(&bad_file);
        cv.visit_file(&bad_file);
        assert_eq!(
            cv.citation_count, 1,
            "expected <Helper as Maker>::Out struct literal to be counted, got: {violations:?}"
        );
        assert!(
            violations
                .iter()
                .any(|m| m.contains("must be a non-empty string literal")),
            "expected empty citation violation on <Helper as Maker>::Out, got: {violations:?}"
        );

        let ok_code = r#"
            pub struct SafetyInvariant { pub citation: &'static str }
            struct Helper;
            trait Maker { type Out; }
            impl Maker for Helper { type Out = SafetyInvariant; }
            struct Out { pub citation: &'static str }
            pub const UNRELATED: Out = Out { citation: "" };
        "#;
        let ok_file = syn::parse_file(ok_code).unwrap();
        let mut ok_violations = Vec::new();
        let mut ok_cv =
            CitationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut ok_violations);
        ok_cv.collect_aliases(&ok_file);
        ok_cv.visit_file(&ok_file);
        assert_eq!(
            ok_cv.citation_count, 0,
            "unqualified Out struct literal must not be falsely flagged, got: {ok_violations:?}"
        );
        assert!(
            ok_violations.is_empty(),
            "unqualified Out struct literal must not trigger violations, got: {ok_violations:?}"
        );
    }

    #[test]
    fn r14_r2_02_macro_qself_with_fn_arrow_types_flagged() {
        let code = r#"
            pub struct SafetyInvariant { pub citation: &'static str }
            struct Helper;
            trait Maker { type Out; }
            impl Maker for fn() -> () { type Out = SafetyInvariant; }
            trait MakerGen<T> { type Out; }
            impl MakerGen<fn() -> ()> for Helper { type Out = SafetyInvariant; }
            fn f() {
                let _ = serde_json::json!({
                    "a": <fn() -> () as Maker>::Out { citation: "" },
                    "b": <Helper as MakerGen<fn() -> ()>>::Out { citation: "" }
                });
            }
        "#;
        let file = syn::parse_file(code).unwrap();
        let mut violations = Vec::new();
        let mut cv = CitationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut violations);
        cv.collect_aliases(&file);
        cv.visit_file(&file);
        assert_eq!(
            cv.citation_count, 2,
            "expected both fn()-arrow qself struct literals inside serde_json::json! to be counted, got: {violations:?}"
        );
        assert_eq!(
            violations
                .iter()
                .filter(|m| m.contains("must be a non-empty string literal"))
                .count(),
            2,
            "expected 2 empty citation violations for fn()-arrow qself struct literals, got: {violations:?}"
        );
    }

    #[test]
    fn r14_r2_03_concrete_impl_assoc_type_does_not_taint_unrelated_spec() {
        let ok_code = r#"
            pub struct SafetyInvariant { pub citation: &'static str }
            struct InvariantSpec;
            struct MetaSpec;
            struct MetaItem { pub x: u32 }
            trait Spec { type Item; }
            impl Spec for InvariantSpec { type Item = SafetyInvariant; }
            impl Spec for MetaSpec { type Item = MetaItem; }
            pub const META: MetaItem = <MetaSpec as Spec>::Item { x: 1 };
        "#;
        let ok_file = syn::parse_file(ok_code).unwrap();
        let mut ok_violations = Vec::new();
        let mut ok_cv =
            CitationVisitor::new("tools/ucc-safety-contract/src/lib.rs", &mut ok_violations);
        ok_cv.collect_aliases(&ok_file);
        ok_cv.visit_file(&ok_file);
        assert_eq!(
            ok_cv.citation_count, 0,
            "unrelated <MetaSpec as Spec>::Item must not be counted as SafetyInvariant, got: {ok_violations:?}"
        );
        assert!(
            ok_violations.is_empty(),
            "unrelated <MetaSpec as Spec>::Item must produce 0 violations, got: {ok_violations:?}"
        );
    }
}
