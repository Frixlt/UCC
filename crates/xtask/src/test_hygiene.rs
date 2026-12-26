// SPDX-License-Identifier: GPL-3.0-or-later
//! Ratchet-based `test-hygiene` gate scanning test code for `thread::sleep` / `tokio::time::sleep`.
use crate::arch_check::{
    gate_json, has_cfg_test_attr, preprocess_rust_source, to_repo_rel, unraw_ident,
};
use proc_macro2::{TokenStream, TokenTree};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{Attribute, ExprPath, Item, ItemFn, ItemMod, Macro, Meta, Path as SynPath};

pub const TEST_HYGIENE_BASELINE_REL_PATH: &str = "crates/xtask/test_hygiene_baseline.json";

fn load_baseline(repo_root: &Path) -> Result<BTreeMap<String, usize>, String> {
    let path = repo_root.join(TEST_HYGIENE_BASELINE_REL_PATH);
    let raw = crate::read_regular_to_string_nofollow(&path)
        .map_err(|e| format!("{TEST_HYGIENE_BASELINE_REL_PATH}: {e}"))?;
    let val: Value =
        serde_json::from_str(&raw).map_err(|e| format!("{TEST_HYGIENE_BASELINE_REL_PATH}: {e}"))?;
    let obj = val["files"]
        .as_object()
        .ok_or_else(|| format!("{TEST_HYGIENE_BASELINE_REL_PATH}: missing `files` object"))?;
    let mut files = BTreeMap::new();
    for (k, v) in obj {
        let n = v
            .as_u64()
            .ok_or_else(|| format!("{TEST_HYGIENE_BASELINE_REL_PATH}: invalid count for `{k}`"))?;
        files.insert(k.clone(), n as usize);
    }
    Ok(files)
}

fn is_test_attr(attrs: &[Attribute]) -> bool {
    if has_cfg_test_attr(attrs) {
        return true;
    }
    attrs.iter().any(|a| {
        let segs: Vec<String> = match &a.meta {
            Meta::Path(p) => p.segments.iter().map(|s| s.ident.to_string()).collect(),
            Meta::List(l) => l
                .path
                .segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect(),
            Meta::NameValue(_) => return false,
        };
        let refs: Vec<&str> = segs.iter().map(|s| unraw_ident(s)).collect();
        matches!(refs.as_slice(), ["test"] | ["tokio", "test"])
    })
}

fn path_is_sleep(p: &SynPath) -> bool {
    let segs: Vec<String> = p
        .segments
        .iter()
        .map(|s| unraw_ident(&s.ident.to_string()).to_owned())
        .collect();
    let refs: Vec<&str> = segs.iter().map(String::as_str).collect();
    let n = refs.len();
    (n >= 2 && refs[n - 2] == "thread" && refs[n - 1] == "sleep")
        || (n >= 3 && refs[n - 3] == "tokio" && refs[n - 2] == "time" && refs[n - 1] == "sleep")
}

struct SleepVisitor {
    in_test: bool,
    lines: Vec<usize>,
    sleep_aliases: Vec<String>,
}

impl SleepVisitor {
    fn collect_use_tree(&mut self, prefix: &[&str], tree: &syn::UseTree) {
        match tree {
            syn::UseTree::Path(p) => {
                let id = p.ident.to_string();
                let mut next = prefix.to_vec();
                next.push(unraw_ident(&id));
                self.collect_use_tree(&next, &p.tree);
            }
            syn::UseTree::Group(g) => {
                for item in &g.items {
                    self.collect_use_tree(prefix, item);
                }
            }
            syn::UseTree::Name(n) => {
                let id = n.ident.to_string();
                if unraw_ident(&id) == "sleep"
                    && (prefix.ends_with(&["thread"]) || prefix.ends_with(&["tokio", "time"]))
                {
                    self.sleep_aliases.push("sleep".to_owned());
                }
            }
            syn::UseTree::Rename(r) => {
                let src = r.ident.to_string();
                let rename = r.rename.to_string();
                if unraw_ident(&src) == "sleep"
                    && (prefix.ends_with(&["thread"]) || prefix.ends_with(&["tokio", "time"]))
                {
                    self.sleep_aliases.push(unraw_ident(&rename).to_owned());
                }
            }
            syn::UseTree::Glob(_) => {}
        }
    }

    fn walk_tokens(&mut self, ts: TokenStream) {
        if !self.in_test {
            return;
        }
        let toks: Vec<TokenTree> = ts.into_iter().collect();
        for i in 0..toks.len() {
            match &toks[i] {
                TokenTree::Group(g) => self.walk_tokens(g.stream()),
                TokenTree::Ident(id) => {
                    let id_str = id.to_string();
                    let s = unraw_ident(&id_str);
                    let is_thread_sleep = s == "thread"
                        && matches!(
                            (toks.get(i + 1), toks.get(i + 2), toks.get(i + 3)),
                            (Some(TokenTree::Punct(a)), Some(TokenTree::Punct(b)), Some(TokenTree::Ident(m)))
                                if a.as_char() == ':' && b.as_char() == ':' && unraw_ident(&m.to_string()) == "sleep"
                        );
                    let is_tokio_sleep = s == "tokio"
                        && matches!(
                            (toks.get(i + 1), toks.get(i + 2), toks.get(i + 3), toks.get(i + 4), toks.get(i + 5), toks.get(i + 6)),
                            (Some(TokenTree::Punct(a)), Some(TokenTree::Punct(b)), Some(TokenTree::Ident(t)),
                             Some(TokenTree::Punct(c)), Some(TokenTree::Punct(d)), Some(TokenTree::Ident(m)))
                                if a.as_char() == ':' && b.as_char() == ':' && unraw_ident(&t.to_string()) == "time"
                                    && c.as_char() == ':' && d.as_char() == ':' && unraw_ident(&m.to_string()) == "sleep"
                        );
                    if is_thread_sleep || is_tokio_sleep {
                        self.lines.push(id.span().start().line);
                    }
                }
                _ => {}
            }
        }
    }
}

impl<'ast> Visit<'ast> for SleepVisitor {
    fn visit_item_mod(&mut self, m: &'ast ItemMod) {
        let prev = self.in_test;
        let prev_aliases = self.sleep_aliases.clone();
        if is_test_attr(&m.attrs) {
            self.in_test = true;
        }
        visit::visit_item_mod(self, m);
        self.in_test = prev;
        self.sleep_aliases = prev_aliases;
    }

    fn visit_item_fn(&mut self, f: &'ast ItemFn) {
        let prev = self.in_test;
        let prev_aliases = self.sleep_aliases.clone();
        if is_test_attr(&f.attrs) {
            self.in_test = true;
        }
        visit::visit_item_fn(self, f);
        self.in_test = prev;
        self.sleep_aliases = prev_aliases;
    }

    fn visit_item_use(&mut self, u: &'ast syn::ItemUse) {
        if self.in_test {
            self.collect_use_tree(&[], &u.tree);
        }
        visit::visit_item_use(self, u);
    }

    fn visit_item(&mut self, i: &'ast Item) {
        let prev = self.in_test;
        let attrs = match i {
            Item::Const(x) => &x.attrs,
            Item::Fn(x) => &x.attrs,
            Item::Impl(x) => &x.attrs,
            Item::Mod(x) => &x.attrs,
            Item::Static(x) => &x.attrs,
            Item::Struct(x) => &x.attrs,
            Item::Enum(x) => &x.attrs,
            Item::Trait(x) => &x.attrs,
            Item::Type(x) => &x.attrs,
            Item::Macro(x) => &x.attrs,
            _ => &[][..],
        };
        if has_cfg_test_attr(attrs) {
            self.in_test = true;
        }
        visit::visit_item(self, i);
        self.in_test = prev;
    }

    fn visit_expr_path(&mut self, ep: &'ast ExprPath) {
        if self.in_test {
            let is_alias = ep.path.segments.len() == 1
                && self
                    .sleep_aliases
                    .iter()
                    .any(|a| a == unraw_ident(&ep.path.segments[0].ident.to_string()));
            if path_is_sleep(&ep.path) || is_alias {
                self.lines.push(ep.path.span().start().line);
            }
        }
        visit::visit_expr_path(self, ep);
    }

    fn visit_macro(&mut self, m: &'ast Macro) {
        self.walk_tokens(m.tokens.clone());
        visit::visit_macro(self, m);
    }
}

// Repository directory discovery for test-hygiene scanning.
#[allow(clippy::disallowed_methods)]
fn collect_scan_dirs(repo_root: &Path) -> Result<Vec<(PathBuf, bool)>, String> {
    let crates_dir = repo_root.join("crates");
    if !crates_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut dirs = Vec::new();
    for entry in fs::read_dir(&crates_dir).map_err(|e| format!("crates/: {e}"))? {
        let path = entry.map_err(|e| e.to_string())?.path();
        let tests_dir = path.join("tests");
        if tests_dir.is_dir() {
            dirs.push((tests_dir, true));
        }
        let src_dir = path.join("src");
        if src_dir.is_dir() {
            dirs.push((src_dir, false));
        }
    }
    dirs.sort();
    Ok(dirs)
}

pub fn scan_test_sleep_counts(
    repo_root: &Path,
) -> Result<(usize, BTreeMap<String, Vec<usize>>), String> {
    let dirs = collect_scan_dirs(repo_root)?;
    let mut files_scanned = 0usize;
    let mut hits = BTreeMap::new();
    for (dir, is_tests_dir) in dirs {
        let rs_files = crate::walk_files_sorted(&dir, "rs", false)?;
        for file_path in rs_files {
            let rel = to_repo_rel(repo_root, &file_path);
            let raw = crate::read_regular_to_string_nofollow(&file_path)
                .map_err(|e| format!("{rel}: {e}"))?;
            let clean = preprocess_rust_source(&raw);
            let parsed = syn::parse_file(&clean).map_err(|e| format!("{rel}: parse error: {e}"))?;
            files_scanned += 1;
            let mut v = SleepVisitor {
                in_test: is_tests_dir,
                lines: Vec::new(),
                sleep_aliases: Vec::new(),
            };
            v.visit_file(&parsed);
            if !v.lines.is_empty() {
                v.lines.sort();
                hits.insert(rel, v.lines);
            }
        }
    }
    Ok((files_scanned, hits))
}

pub fn run_test_hygiene_check(repo_root: &Path) -> Value {
    let baseline = match load_baseline(repo_root) {
        Ok(b) => b,
        Err(e) => {
            return gate_json(
                "TEST_HYGIENE",
                Some(("files_scanned", 0)),
                json!([]),
                Some(e),
            );
        }
    };
    let (files_scanned, hits) = match scan_test_sleep_counts(repo_root) {
        Ok(r) => r,
        Err(e) => {
            return gate_json(
                "TEST_HYGIENE",
                Some(("files_scanned", 0)),
                json!([]),
                Some(e),
            );
        }
    };
    let mut grandfathered_files = 0usize;
    let mut total_sleeps = 0usize;
    let mut reductions = 0usize;
    let mut violations = Vec::new();
    for (rel, lines) in &hits {
        let count = lines.len();
        total_sleeps += count;
        match baseline.get(rel).copied() {
            None => violations.push(json!({
                "file": rel,
                "count": count,
                "lines": lines,
                "reason": "new_sleep_in_tests",
            })),
            Some(base_count) if count > base_count => violations.push(json!({
                "file": rel,
                "count": count,
                "baseline_count": base_count,
                "lines": lines,
                "reason": "sleep_count_increased",
            })),
            Some(base_count) => {
                grandfathered_files += 1;
                if count < base_count {
                    reductions += 1;
                }
            }
        }
    }
    for rel in baseline.keys() {
        if !hits.contains_key(rel) {
            reductions += 1;
        }
    }
    let mut rep = gate_json(
        "TEST_HYGIENE",
        Some(("files_scanned", files_scanned)),
        Value::Array(violations),
        None,
    );
    rep["total_sleeps"] = json!(total_sleeps);
    rep["grandfathered_files"] = json!(grandfathered_files);
    rep["reductions"] = json!(reductions);
    rep["baseline_path"] = json!(TEST_HYGIENE_BASELINE_REL_PATH);
    rep
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write_baseline(root: &Path, files: Value) {
        let p = root.join(TEST_HYGIENE_BASELINE_REL_PATH);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        let body = json!({ "files": files });
        fs::write(p, serde_json::to_string_pretty(&body).unwrap()).unwrap();
    }

    #[test]
    fn detects_test_sleeps_ignores_prod_and_comments_and_ratchets() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let src = root.join("crates/demo/src");
        let tests = root.join("crates/demo/tests");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&tests).unwrap();
        fs::write(
            src.join("lib.rs"),
            "pub fn prod() { std::thread::sleep(std::time::Duration::from_millis(1)); }\n\
             // thread::sleep in comment\n\
             #[cfg(test)]\nmod t {\n  async fn a() { tokio::time::sleep(std::time::Duration::from_millis(1)).await; }\n}\n",
        )
        .unwrap();
        fs::write(
            tests.join("it.rs"),
            "// no thread::sleep here\nfn ok() {}\n",
        )
        .unwrap();
        write_baseline(root, json!({ "crates/demo/src/lib.rs": 2 }));

        let rep = run_test_hygiene_check(root);
        assert_eq!(rep["passed"], true, "{rep}");
        assert_eq!(rep["total_sleeps"], 1);
        assert_eq!(rep["grandfathered_files"], 1);
        assert_eq!(rep["reductions"], 1);

        // New sleep in integration test must fail.
        fs::write(
            tests.join("it.rs"),
            "fn bad() { std::thread::sleep(std::time::Duration::from_millis(1)); }\n",
        )
        .unwrap();
        let rep = run_test_hygiene_check(root);
        assert_eq!(rep["passed"], false);
        assert_eq!(rep["violations"][0]["reason"], "new_sleep_in_tests");
    }
}
