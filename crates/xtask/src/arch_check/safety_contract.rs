// SPDX-License-Identifier: GPL-3.0-or-later

//! `syn`-based epistemic isolation (`SAFETY_CONTRACT_EPISTEMIC_ISOLATION`) and
//! datasheet citation (`SAFETY_CONTRACT_CITATIONS`) checks for `tools/ucc-safety-contract`.

use std::collections::BTreeSet;
use std::path::Path;

use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{Attribute, Expr, ExprStruct, Item, ItemType, ItemUse, Lit, UseTree};

use super::manifests::{
    combine_multiline_toml_statements, split_once_outside_quotes, split_toml_key_segments,
};
use super::rust_ast::has_cfg_test_attr;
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

fn is_dep_section(s: &str) -> bool {
    matches!(
        s,
        "dependencies" | "dev-dependencies" | "build-dependencies"
    )
}

fn extract_dep_from_segs(segs: &[String]) -> Option<(&str, &[String])> {
    let idx = segs.iter().position(|s| is_dep_section(s))?;
    let dep = segs.get(idx + 1)?.as_str();
    Some((dep, &segs[idx + 2..]))
}

fn rhs_has_redirect_key(rhs: &str) -> bool {
    let trimmed = rhs.trim();
    if !trimmed.starts_with('{') {
        return false;
    }
    let inner = trimmed.trim_start_matches('{').trim_end_matches('}');
    let mut start = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut depth = 0usize;
    let mut entries = Vec::new();
    for (i, ch) in inner.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        match ch {
            '"' => in_double = true,
            '\'' => in_single = true,
            '{' | '[' => depth += 1,
            '}' | ']' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                entries.push(&inner[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    entries.push(&inner[start..]);
    entries.into_iter().any(|entry| {
        split_once_outside_quotes(entry, '=').is_some_and(|(k, _)| {
            split_toml_key_segments(k)
                .first()
                .is_some_and(|seg| matches!(seg.as_str(), "path" | "git" | "package"))
        })
    })
}

/// Scans `tools/ucc-safety-contract/Cargo.toml` content for non-allowlisted or
/// redirected dependencies, custom build scripts, and custom target paths.
pub fn check_safety_contract_manifest_content(content: &str) -> Vec<String> {
    let (mut violations, mut section_segs) = (Vec::new(), Vec::new());
    for (line_no, stmt) in combine_multiline_toml_statements(content) {
        if stmt.starts_with('[') && stmt.ends_with(']') {
            section_segs = split_toml_key_segments(stmt.trim_matches(|c| c == '[' || c == ']'));
            if section_segs
                .first()
                .is_some_and(|s| matches!(s.as_str(), "patch" | "replace"))
            {
                violations.push(format!(
                    "{SAFETY_CONTRACT_MANIFEST_REL_PATH}:{line_no}: forbidden `{stmt}` section"
                ));
            }
            if let Some((dep, _)) = extract_dep_from_segs(&section_segs) {
                if !is_allowed_safety_contract_dep(dep) {
                    violations.push(format!(
                        "{SAFETY_CONTRACT_MANIFEST_REL_PATH}:{line_no}: non-allowlisted dependency `{dep}` in `{stmt}`"
                    ));
                }
            }
            continue;
        }
        if let Some((lhs, rhs)) = split_once_outside_quotes(&stmt, '=') {
            let mut full_segs = section_segs.clone();
            full_segs.extend(split_toml_key_segments(lhs));
            if full_segs
                .first()
                .is_some_and(|s| matches!(s.as_str(), "patch" | "replace"))
            {
                violations.push(format!(
                    "{SAFETY_CONTRACT_MANIFEST_REL_PATH}:{line_no}: forbidden patch/replace entry `{stmt}`"
                ));
                continue;
            }
            if full_segs.len() == 2 && full_segs[0] == "package" && full_segs[1] == "build" {
                if rhs.trim() != "false" {
                    violations.push(format!(
                        "{SAFETY_CONTRACT_MANIFEST_REL_PATH}:{line_no}: custom `package.build` script is forbidden (`{stmt}`)"
                    ));
                }
                continue;
            }
            if full_segs.len() == 2
                && matches!(
                    full_segs[0].as_str(),
                    "lib" | "bin" | "test" | "example" | "bench"
                )
                && full_segs[1] == "path"
            {
                violations.push(format!(
                    "{SAFETY_CONTRACT_MANIFEST_REL_PATH}:{line_no}: custom target `path` is forbidden (`{stmt}`)"
                ));
                continue;
            }
            if let Some((dep, rest)) = extract_dep_from_segs(&full_segs) {
                if !is_allowed_safety_contract_dep(dep) {
                    violations.push(format!(
                        "{SAFETY_CONTRACT_MANIFEST_REL_PATH}:{line_no}: non-allowlisted dependency `{dep}`"
                    ));
                }
                let redirect_key = rest
                    .first()
                    .is_some_and(|k| matches!(k.as_str(), "path" | "git" | "package"));
                if redirect_key || rhs_has_redirect_key(rhs) {
                    violations.push(format!(
                        "{SAFETY_CONTRACT_MANIFEST_REL_PATH}:{line_no}: dependency `{dep}` must not redirect via path/git/package"
                    ));
                }
                let rhs_low = rhs.to_ascii_lowercase();
                if let Some(f) = FORBIDDEN_SAFETY_CONTRACT_DEPS
                    .iter()
                    .find(|f| rhs_low.contains(&f.to_ascii_lowercase()))
                {
                    violations.push(format!(
                        "{SAFETY_CONTRACT_MANIFEST_REL_PATH}:{line_no}: forbidden reference `{f}` in dependency `{stmt}`"
                    ));
                }
            }
        }
    }
    violations
}

fn check_tools_workspace_manifest_for_safety_contract(content: &str) -> Vec<String> {
    let (mut violations, mut section_segs) = (Vec::new(), Vec::new());
    for (line_no, stmt) in combine_multiline_toml_statements(content) {
        if stmt.starts_with('[') && stmt.ends_with(']') {
            section_segs = split_toml_key_segments(stmt.trim_matches(|c| c == '[' || c == ']'));
            if section_segs
                .first()
                .is_some_and(|s| matches!(s.as_str(), "patch" | "replace"))
            {
                violations.push(format!(
                    "tools/Cargo.toml:{line_no}: forbidden `{stmt}` override affects safety-contract"
                ));
            }
            continue;
        }
        if let Some((lhs, rhs)) = split_once_outside_quotes(&stmt, '=') {
            let mut full_segs = section_segs.clone();
            full_segs.extend(split_toml_key_segments(lhs));
            if full_segs
                .first()
                .is_some_and(|s| matches!(s.as_str(), "patch" | "replace"))
            {
                violations.push(format!(
                    "tools/Cargo.toml:{line_no}: forbidden `{stmt}` override affects safety-contract"
                ));
                continue;
            }
            if full_segs.len() >= 3
                && full_segs[0] == "workspace"
                && full_segs[1] == "dependencies"
                && is_allowed_safety_contract_dep(&full_segs[2])
            {
                let dep = &full_segs[2];
                let redirect_key = full_segs
                    .get(3)
                    .is_some_and(|k| matches!(k.as_str(), "path" | "git" | "package"));
                if redirect_key || rhs_has_redirect_key(rhs) {
                    violations.push(format!(
                        "tools/Cargo.toml:{line_no}: workspace dependency `{dep}` must not redirect via path/git/package"
                    ));
                }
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

    for path in &rs_files {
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
        let mut visitor = IsolationVisitor {
            rel: &rel,
            violations: &mut violations,
        };
        visitor.visit_file(&file);
    }

    Phase2GateReport::from_violations(RULE, violations)
}

struct IsolationVisitor<'a> {
    rel: &'a str,
    violations: &'a mut Vec<String>,
}

impl IsolationVisitor<'_> {
    fn check_use_tree(&mut self, tree: &UseTree, prefix: &mut Vec<String>, line: usize) {
        match tree {
            UseTree::Path(p) => {
                prefix.push(p.ident.to_string());
                self.check_use_tree(&p.tree, prefix, line);
                prefix.pop();
            }
            UseTree::Group(g) => {
                for item in &g.items {
                    self.check_use_tree(item, prefix, line);
                }
            }
            UseTree::Name(n) => {
                prefix.push(n.ident.to_string());
                self.check_segments(prefix, line, true);
                prefix.pop();
            }
            UseTree::Rename(r) => {
                prefix.push(r.ident.to_string());
                self.check_segments(prefix, line, true);
                prefix.pop();
            }
            UseTree::Glob(_) => self.check_segments(prefix, line, true),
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
        if segs.len() >= 2 && segs[0] == "std" && segs[1] == "fs" {
            self.violations.push(format!(
                "{}:{line}: forbidden `std::fs` access in safety-contract source",
                self.rel
            ));
        }
    }

    fn scan_macro_tokens(&mut self, ts: proc_macro2::TokenStream) {
        let tokens: Vec<proc_macro2::TokenTree> = ts.into_iter().collect();
        for (i, tt) in tokens.iter().enumerate() {
            match tt {
                proc_macro2::TokenTree::Group(g) => self.scan_macro_tokens(g.stream()),
                proc_macro2::TokenTree::Ident(id) => {
                    let id_str = id.to_string();
                    let line = id.span().start().line;
                    if is_forbidden_dep(&id_str)
                        || id_str.eq_ignore_ascii_case("FirmwareDisassembly")
                    {
                        self.violations.push(format!(
                            "{}:{line}: forbidden safety-contract identifier `{id_str}` in macro",
                            self.rel
                        ));
                    }
                    if id_str == "std"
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
                            Some(proc_macro2::TokenTree::Ident(next)) if next == "fs"
                        )
                    {
                        self.violations.push(format!(
                            "{}:{line}: forbidden `std::fs` access in macro",
                            self.rel
                        ));
                    }
                }
                _ => {}
            }
        }
    }
}

impl<'ast> Visit<'ast> for IsolationVisitor<'_> {
    fn visit_item(&mut self, item: &'ast Item) {
        if !has_cfg_test_attr(super::rust_ast::item_attrs(item)) {
            visit::visit_item(self, item);
        }
    }

    fn visit_item_use(&mut self, item: &'ast ItemUse) {
        self.check_use_tree(&item.tree, &mut Vec::new(), item.span().start().line);
    }

    fn visit_item_extern_crate(&mut self, item: &'ast syn::ItemExternCrate) {
        if has_cfg_test_attr(&item.attrs) {
            return;
        }
        let name = item.ident.to_string();
        if is_forbidden_dep(&name) {
            self.violations.push(format!(
                "{}:{}: forbidden `extern crate {name}`",
                self.rel,
                item.span().start().line
            ));
        }
    }

    fn visit_attribute(&mut self, attr: &'ast Attribute) {
        if attr
            .path()
            .segments
            .last()
            .is_some_and(|s| s.ident == "path")
        {
            self.violations.push(format!(
                "{}:{}: forbidden `#[path]` attribute in safety-contract source",
                self.rel,
                attr.span().start().line
            ));
        }
        visit::visit_attribute(self, attr);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        let name = mac
            .path
            .segments
            .last()
            .map(|s| s.ident.to_string())
            .unwrap_or_default();
        if matches!(
            name.as_str(),
            "include" | "include_str" | "include_bytes" | "macro_rules"
        ) {
            self.violations.push(format!(
                "{}:{}: forbidden `{name}!` macro in safety-contract source",
                self.rel,
                mac.span().start().line
            ));
        }
        self.scan_macro_tokens(mac.tokens.clone());
        visit::visit_macro(self, mac);
    }

    fn visit_ident(&mut self, id: &'ast proc_macro2::Ident) {
        let id_str = id.to_string();
        if is_forbidden_dep(&id_str) || id_str.eq_ignore_ascii_case("FirmwareDisassembly") {
            self.violations.push(format!(
                "{}:{}: forbidden safety-contract reference `{id_str}`",
                self.rel,
                id.span().start().line
            ));
        }
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        let segs: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
        self.check_segments(&segs, path.span().start().line, false);
        visit::visit_path(self, path);
    }
}

/// Gate 2: Verifies every `SafetyInvariant` literal in `tools/ucc-safety-contract/src`
/// carries a non-empty datasheet/specification `citation` field.
pub fn check_safety_contract_citations(repo_root: &Path) -> Phase2GateReport {
    const RULE: &str = "SAFETY_CONTRACT_CITATIONS";
    let rs_files = match collect_contract_rs_files(repo_root) {
        Ok(f) => f,
        Err(e) => return Phase2GateReport::err(RULE, e),
    };

    let mut violations = Vec::new();
    let mut citation_count = 0usize;
    for path in &rs_files {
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
        let mut visitor = CitationVisitor::new(&rel, &mut violations);
        visitor.collect_aliases(&file);
        visitor.visit_file(&file);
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
    violations: &'a mut Vec<String>,
    citation_count: usize,
}

impl<'a> CitationVisitor<'a> {
    fn new(rel: &'a str, violations: &'a mut Vec<String>) -> Self {
        let mut invariant_names = BTreeSet::new();
        invariant_names.insert("SafetyInvariant".to_string());
        Self {
            rel,
            invariant_names,
            violations,
            citation_count: 0,
        }
    }

    fn collect_items_aliases(&mut self, items: &[Item]) {
        for item in items {
            if has_cfg_test_attr(super::rust_ast::item_attrs(item)) {
                continue;
            }
            match item {
                Item::Use(u) => self.collect_use(&u.tree),
                Item::Type(t) => self.collect_type(t),
                Item::Mod(m) => {
                    if let Some((_, inner)) = &m.content {
                        self.collect_items_aliases(inner);
                    }
                }
                _ => {}
            }
        }
    }

    fn collect_aliases(&mut self, file: &syn::File) {
        self.collect_items_aliases(&file.items);
    }

    fn collect_use(&mut self, tree: &UseTree) {
        match tree {
            UseTree::Path(p) => self.collect_use(&p.tree),
            UseTree::Group(g) => g.items.iter().for_each(|i| self.collect_use(i)),
            UseTree::Rename(r) if r.ident == "SafetyInvariant" => {
                self.invariant_names.insert(r.rename.to_string());
            }
            _ => {}
        }
    }

    fn collect_type(&mut self, t: &ItemType) {
        if let syn::Type::Path(tp) = &*t.ty {
            if tp
                .path
                .segments
                .last()
                .is_some_and(|s| self.invariant_names.contains(&s.ident.to_string()))
            {
                self.invariant_names.insert(t.ident.to_string());
            }
        }
    }
}

impl<'ast> Visit<'ast> for CitationVisitor<'_> {
    fn visit_item(&mut self, item: &'ast Item) {
        if !has_cfg_test_attr(super::rust_ast::item_attrs(item)) {
            visit::visit_item(self, item);
        }
    }

    fn visit_attribute(&mut self, attr: &'ast Attribute) {
        if attr
            .path()
            .segments
            .last()
            .is_some_and(|s| s.ident == "path")
        {
            self.violations.push(format!(
                "{}:{}: forbidden `#[path]` attribute in safety-contract source",
                self.rel,
                attr.span().start().line
            ));
        }
        visit::visit_attribute(self, attr);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        let name = mac
            .path
            .segments
            .last()
            .map(|s| s.ident.to_string())
            .unwrap_or_default();
        if matches!(name.as_str(), "include" | "include_str" | "include_bytes") {
            self.violations.push(format!(
                "{}:{}: forbidden `{name}!` macro in safety-contract source",
                self.rel,
                mac.span().start().line
            ));
        }
        visit::visit_macro(self, mac);
    }

    fn visit_expr_struct(&mut self, es: &'ast ExprStruct) {
        let is_inv = es
            .path
            .segments
            .last()
            .is_some_and(|s| self.invariant_names.contains(&s.ident.to_string()));
        if is_inv {
            self.citation_count += 1;
            let line = es.span().start().line;
            let cit_field = es.fields.iter().find(|f| match &f.member {
                syn::Member::Named(id) => id == "citation",
                _ => false,
            });
            match cit_field {
                Some(f) => {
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
                None => self.violations.push(format!(
                    "{}:{line}: `SafetyInvariant` missing `citation` field",
                    self.rel
                )),
            }
        }
        visit::visit_expr_struct(self, es);
    }
}
