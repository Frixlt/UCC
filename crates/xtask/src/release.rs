// SPDX-License-Identifier: GPL-3.0-or-later

//! Release helpers for `xtask release`, including PKGBUILD `sha256sums` automation
//! and `bash -n` shell syntax validation.

use crate::sha256_reader;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Source of the release tarball SHA-256 digest written into `PKGBUILD`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseChecksumSource {
    /// Compute SHA-256 directly from a local release tarball file.
    Tarball(PathBuf),
    /// Use a pre-computed 64-character hex SHA-256 digest.
    Digest(String),
}

/// Parsed CLI arguments for `cargo xtask release`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseArgs {
    pub version: String,
    pub dry_run: bool,
    pub checksum: Option<ReleaseChecksumSource>,
}

/// Parses `cargo xtask release <X.Y.Z[-pre]> [--dry-run] [--tarball <path> | --sha256 <hex>]`.
pub fn parse_release_args(args: &[String]) -> Result<ReleaseArgs, String> {
    let usage = concat!(
        "Usage: cargo xtask release <X.Y.Z[-prerelease]> ",
        "[--dry-run] [--tarball <path> | --sha256 <hex>]"
    );
    let mut version: Option<String> = None;
    let mut dry_run = false;
    let mut tarball: Option<PathBuf> = None;
    let mut sha256: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dry-run" => dry_run = true,
            "--tarball" => {
                if tarball.is_some() {
                    return Err(format!("Duplicate --tarball flag\n{usage}"));
                }
                i += 1;
                let path = args
                    .get(i)
                    .ok_or_else(|| format!("--tarball requires a file path\n{usage}"))?;
                if path.is_empty() {
                    return Err(format!("--tarball path must not be empty\n{usage}"));
                }
                tarball = Some(PathBuf::from(path));
            }
            "--sha256" => {
                if sha256.is_some() {
                    return Err(format!("Duplicate --sha256 flag\n{usage}"));
                }
                i += 1;
                let digest = args.get(i).ok_or_else(|| {
                    format!("--sha256 requires a 64-character hex digest\n{usage}")
                })?;
                sha256 = Some(validate_sha256_hex(digest)?);
            }
            other if other.starts_with('-') => {
                return Err(format!("Unknown release flag: {other}\n{usage}"));
            }
            other => {
                if version.is_some() {
                    return Err(format!(
                        "Unexpected extra release argument: {other}\n{usage}"
                    ));
                }
                version = Some(other.to_string());
            }
        }
        i += 1;
    }

    if tarball.is_some() && sha256.is_some() {
        return Err(format!(
            "Specify at most one of --tarball or --sha256\n{usage}"
        ));
    }

    let version = version.ok_or_else(|| usage.to_string())?;
    let checksum = match (tarball, sha256) {
        (Some(path), None) => Some(ReleaseChecksumSource::Tarball(path)),
        (None, Some(digest)) => Some(ReleaseChecksumSource::Digest(digest)),
        (None, None) => None,
        (Some(_), Some(_)) => unreachable!(),
    };
    Ok(ReleaseArgs {
        version,
        dry_run,
        checksum,
    })
}

/// Validates and normalizes a 64-character hexadecimal SHA-256 digest to lowercase.
pub fn validate_sha256_hex(digest: &str) -> Result<String, String> {
    let trimmed = digest.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "Invalid SHA-256 digest '{digest}': expected exactly 64 hexadecimal characters"
        ));
    }
    Ok(trimmed.to_ascii_lowercase())
}

/// Computes the lowercase SHA-256 hex digest of a regular, non-empty file.
pub fn compute_file_sha256(path: &Path) -> Result<String, String> {
    let (file, meta) = crate::open_regular_file_nonblock(path)
        .map_err(|e| format!("Cannot access release tarball '{}': {e}", path.display()))?;
    if meta.len() == 0 {
        return Err(format!(
            "Release tarball '{}' is empty (0 bytes)",
            path.display()
        ));
    }
    let (bytes_read, digest) = sha256_reader(file)
        .map_err(|e| format!("Cannot read release tarball '{}': {e}", path.display()))?;
    if bytes_read == 0 {
        return Err(format!(
            "Release tarball '{}' is empty (0 bytes)",
            path.display()
        ));
    }
    Ok(digest)
}

/// Resolves a [`ReleaseChecksumSource`] into a validated lowercase 64-character SHA-256 hex digest.
pub fn resolve_release_sha256(source: &ReleaseChecksumSource) -> Result<String, String> {
    match source {
        ReleaseChecksumSource::Tarball(path) => compute_file_sha256(path),
        ReleaseChecksumSource::Digest(digest) => validate_sha256_hex(digest),
    }
}

/// Validates shell / `PKGBUILD` syntax using system `bash -n` when `bash` is available.
pub fn validate_bash_syntax(content: &str, label: &str) -> Result<(), String> {
    let mut child = match Command::new("bash")
        .arg("-n")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("Failed spawning `bash -n` for {label}: {e}")),
    };
    let stdin = child.stdin.take();
    let (write_res, wait_res) = std::thread::scope(|s| {
        let writer = s.spawn(move || {
            if let Some(mut stdin) = stdin {
                let res = stdin.write_all(content.as_bytes());
                drop(stdin);
                res
            } else {
                Ok(())
            }
        });
        let wait_res = child.wait_with_output();
        let write_res = writer.join().unwrap_or_else(|_| {
            Err(std::io::Error::other(
                "`bash -n` stdin writer thread panicked",
            ))
        });
        (write_res, wait_res)
    });
    let output = wait_res.map_err(|e| format!("Failed waiting for `bash -n` on {label}: {e}"))?;
    if !output.status.success() {
        if let Err(e) = write_res {
            if e.kind() != std::io::ErrorKind::BrokenPipe {
                return Err(format!(
                    "Failed writing to `bash -n` stdin for {label}: {e}"
                ));
            }
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "`bash -n` syntax check failed for {label}: {}",
            stderr.trim()
        ));
    }
    write_res.map_err(|e| format!("Failed writing to `bash -n` stdin for {label}: {e}"))?;
    Ok(())
}

fn is_bash_comment_start_with_glued_at(
    bytes: &[u8],
    i: usize,
    start: usize,
    glued_at_start: bool,
    prev_closed_word_paren: bool,
) -> bool {
    if i == start && glued_at_start {
        return false;
    }
    if i == 0 {
        return true;
    }
    if prev_closed_word_paren && bytes[i - 1] == b')' {
        return false;
    }
    matches!(
        bytes[i - 1],
        b' ' | b'\t' | b'\r' | b'(' | b')' | b';' | b'&' | b'|' | b'<' | b'>'
    ) && !has_odd_leading_backslashes(bytes, i - 1)
}

fn is_process_subst_start(bytes: &[u8], i: usize) -> bool {
    i + 1 < bytes.len()
        && matches!(bytes[i], b'<' | b'>')
        && bytes[i + 1] == b'('
        && (i == 0 || bytes[i - 1] != bytes[i])
}

fn is_array_assign_open_paren(bytes: &[u8], paren_idx: usize) -> bool {
    if paren_idx < 2 || bytes[paren_idx - 1] != b'=' {
        return false;
    }
    let ident_end = if paren_idx >= 3 && bytes[paren_idx - 2] == b'+' {
        paren_idx - 2
    } else {
        paren_idx - 1
    };
    let mut ident_start = ident_end;
    while ident_start > 0
        && (bytes[ident_start - 1].is_ascii_alphanumeric() || bytes[ident_start - 1] == b'_')
    {
        ident_start -= 1;
    }
    if ident_start == ident_end
        || !(bytes[ident_start].is_ascii_alphabetic() || bytes[ident_start] == b'_')
    {
        return false;
    }
    ident_start == 0
        || (matches!(
            bytes[ident_start - 1],
            b' ' | b'\t' | b'\r' | b'\n' | b';' | b'&' | b'|' | b'(' | b')' | b'{' | b'}'
        ) && !has_odd_leading_backslashes(bytes, ident_start - 1))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DqEmbedKind {
    CmdSubst { paren_depth: usize },
    ParamExp { in_dq: bool },
    NestedDq,
    NestedSq,
    NestedAnsiSq,
}

fn step_embed_stack(
    bytes: &[u8],
    i: usize,
    stack: &mut Vec<DqEmbedKind>,
    last_closed_word_paren_end: &mut Option<usize>,
) -> usize {
    let len = bytes.len();
    let b = bytes[i];
    match stack.last_mut() {
        Some(DqEmbedKind::NestedSq) => {
            if b == b'\'' {
                stack.pop();
            }
            i + 1
        }
        Some(DqEmbedKind::NestedAnsiSq) => {
            if b == b'\\' && i + 1 < len {
                return i + 2;
            }
            if b == b'\'' {
                stack.pop();
            }
            i + 1
        }
        Some(DqEmbedKind::NestedDq) => {
            if b == b'\\' && i + 1 < len {
                return i + 2;
            }
            if b == b'$' && i + 1 < len {
                if bytes[i + 1] == b'{' {
                    stack.push(DqEmbedKind::ParamExp { in_dq: true });
                    return i + 2;
                }
                if bytes[i + 1] == b'(' {
                    stack.push(DqEmbedKind::CmdSubst { paren_depth: 0 });
                    return i + 2;
                }
            }
            if b == b'"' {
                stack.pop();
            }
            i + 1
        }
        Some(&mut DqEmbedKind::ParamExp { in_dq }) => {
            if b == b'\\' && i + 1 < len {
                return i + 2;
            }
            if b == b'$' && i + 1 < len {
                if !in_dq && bytes[i + 1] == b'\'' {
                    stack.push(DqEmbedKind::NestedAnsiSq);
                    return i + 2;
                }
                if bytes[i + 1] == b'{' {
                    stack.push(DqEmbedKind::ParamExp { in_dq });
                    return i + 2;
                }
                if bytes[i + 1] == b'(' {
                    stack.push(DqEmbedKind::CmdSubst { paren_depth: 0 });
                    return i + 2;
                }
            }
            match b {
                b'\'' if !in_dq => stack.push(DqEmbedKind::NestedSq),
                b'"' => stack.push(DqEmbedKind::NestedDq),
                b'}' => {
                    stack.pop();
                }
                _ => {}
            }
            i + 1
        }
        Some(DqEmbedKind::CmdSubst { paren_depth }) => {
            if b == b'\\' && i + 1 < len {
                return i + 2;
            }
            if b == b'$' && i + 1 < len {
                if bytes[i + 1] == b'\'' {
                    stack.push(DqEmbedKind::NestedAnsiSq);
                    return i + 2;
                }
                if bytes[i + 1] == b'{' {
                    stack.push(DqEmbedKind::ParamExp { in_dq: false });
                    return i + 2;
                }
                if bytes[i + 1] == b'(' {
                    stack.push(DqEmbedKind::CmdSubst { paren_depth: 0 });
                    return i + 2;
                }
            }
            if is_process_subst_start(bytes, i) {
                stack.push(DqEmbedKind::CmdSubst { paren_depth: 0 });
                return i + 2;
            }
            match b {
                b'\'' => stack.push(DqEmbedKind::NestedSq),
                b'"' => stack.push(DqEmbedKind::NestedDq),
                b'#' if is_bash_comment_start_with_glued_at(
                    bytes,
                    i,
                    0,
                    false,
                    *last_closed_word_paren_end == Some(i),
                ) =>
                {
                    return len;
                }
                b'(' if is_array_assign_open_paren(bytes, i) => {
                    stack.push(DqEmbedKind::CmdSubst { paren_depth: 0 });
                }
                b'(' => *paren_depth += 1,
                b')' => {
                    if *paren_depth > 0 {
                        *paren_depth -= 1;
                    } else {
                        stack.pop();
                        *last_closed_word_paren_end = Some(i + 1);
                    }
                }
                _ => {}
            }
            i + 1
        }
        None => i + 1,
    }
}

fn step_in_dq(
    bytes: &[u8],
    i: usize,
    in_dq: &mut bool,
    stack: &mut Vec<DqEmbedKind>,
    last_closed_word_paren_end: &mut Option<usize>,
) -> usize {
    if !stack.is_empty() {
        return step_embed_stack(bytes, i, stack, last_closed_word_paren_end);
    }
    let len = bytes.len();
    let b = bytes[i];
    if b == b'\\' && i + 1 < len {
        return i + 2;
    }
    if b == b'$' && i + 1 < len {
        if bytes[i + 1] == b'{' {
            stack.push(DqEmbedKind::ParamExp { in_dq: true });
            return i + 2;
        }
        if bytes[i + 1] == b'(' {
            stack.push(DqEmbedKind::CmdSubst { paren_depth: 0 });
            return i + 2;
        }
    }
    if b == b'"' {
        *in_dq = false;
    }
    i + 1
}

/// Shared quote, backslash-escape, and unquoted `${...}` / `$(...)` / `$((...))`
/// expansion state for single-line Bash scanners.
#[derive(Debug, Clone, Default)]
struct BashQuoteState {
    in_sq: bool,
    in_ansi_sq: bool,
    in_dq: bool,
    dq_embed_stack: Vec<DqEmbedKind>,
    param_embed_stack: Vec<DqEmbedKind>,
    paren_stack: Vec<ParenKind>,
    last_closed_word_paren_end: Option<usize>,
}

impl BashQuoteState {
    fn just_closed_word_paren_at(&self, i: usize) -> bool {
        self.last_closed_word_paren_end == Some(i)
    }

    /// Advances past quoted characters, backslash escapes, and unquoted `${...}` / `$(...)` /
    /// `$((...))` expansions. Returns `Some(next_i)` if byte `bytes[i]` was consumed by
    /// quote/escape/expansion state, or `None` if `bytes[i]` is an ordinary unquoted top-level
    /// character for the caller.
    fn step(&mut self, bytes: &[u8], i: usize) -> Option<usize> {
        let len = bytes.len();
        let b = bytes[i];
        if self.in_sq {
            if b == b'\'' {
                self.in_sq = false;
            }
            return Some(i + 1);
        }
        if self.in_ansi_sq {
            if b == b'\\' && i + 1 < len {
                return Some(i + 2);
            }
            if b == b'\'' {
                self.in_ansi_sq = false;
            }
            return Some(i + 1);
        }
        if self.in_dq {
            return Some(step_in_dq(
                bytes,
                i,
                &mut self.in_dq,
                &mut self.dq_embed_stack,
                &mut self.last_closed_word_paren_end,
            ));
        }
        if !self.param_embed_stack.is_empty() {
            return Some(step_embed_stack(
                bytes,
                i,
                &mut self.param_embed_stack,
                &mut self.last_closed_word_paren_end,
            ));
        }
        if b == b'\\' && i + 1 < len {
            return Some(i + 2);
        }
        if b == b'$' && i + 1 < len {
            if bytes[i + 1] == b'\'' {
                self.in_ansi_sq = true;
                return Some(i + 2);
            }
            if bytes[i + 1] == b'{' {
                self.param_embed_stack
                    .push(DqEmbedKind::ParamExp { in_dq: false });
                return Some(i + 2);
            }
            if bytes[i + 1] == b'(' {
                self.param_embed_stack
                    .push(DqEmbedKind::CmdSubst { paren_depth: 0 });
                return Some(i + 2);
            }
        }
        if is_process_subst_start(bytes, i) {
            self.param_embed_stack
                .push(DqEmbedKind::CmdSubst { paren_depth: 0 });
            return Some(i + 2);
        }
        match b {
            b'\'' => {
                self.in_sq = true;
                Some(i + 1)
            }
            b'"' => {
                self.in_dq = true;
                Some(i + 1)
            }
            b'(' => {
                let kind = if is_array_assign_open_paren(bytes, i) {
                    ParenKind::CmdSubst
                } else {
                    ParenKind::Subshell
                };
                self.paren_stack.push(kind);
                None
            }
            b')' => {
                if self.paren_stack.pop() == Some(ParenKind::CmdSubst) {
                    self.last_closed_word_paren_end = Some(i + 1);
                }
                None
            }
            _ => None,
        }
    }
}

fn ends_with_word_closing_paren(bytes: &[u8], start: usize, glued_at_start: bool) -> bool {
    if bytes.last() != Some(&b')') {
        return false;
    }
    if start >= bytes.len() {
        return glued_at_start;
    }
    let mut qs = BashQuoteState::default();
    let mut i = start;
    while i < bytes.len() {
        if let Some(next_i) = qs.step(bytes, i) {
            i = next_i;
            continue;
        }
        i += 1;
    }
    qs.just_closed_word_paren_at(bytes.len())
}

/// Strips a trailing `# ...` shell comment starting from byte offset `start` outside
/// single/ANSI-C/double quotes, unquoted `${...}` / `$(...)` / `$((...))` expansions,
/// and backslash escapes. When `glued_at_start` is `true`, a `#` at byte offset `start`
/// is glued to the preceding token (via `\<newline>` or a closing multiline `$(...)` /
/// `$((...))`) and therefore does not start a comment.
pub fn strip_bash_comment_from_with_glued(line: &str, start: usize, glued_at_start: bool) -> &str {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut qs = BashQuoteState::default();
    let mut i = start;
    while i < len {
        if let Some(next_i) = qs.step(bytes, i) {
            i = next_i;
            continue;
        }
        if bytes[i] == b'#'
            && is_bash_comment_start_with_glued_at(
                bytes,
                i,
                start,
                glued_at_start,
                qs.just_closed_word_paren_at(i),
            )
        {
            return &line[..i];
        }
        i += 1;
    }
    line
}

/// Strips a trailing `# ...` shell comment starting from byte offset `start` outside
/// single/ANSI-C/double quotes, unquoted `${...}` parameter expansions (including nested
/// quotes and `$(...)`), and backslash escapes.
pub fn strip_bash_comment_from(line: &str, start: usize) -> &str {
    strip_bash_comment_from_with_glued(line, start, false)
}

/// Strips a trailing `# ...` shell comment outside single/ANSI-C/double quotes and backslash escapes.
pub fn strip_bash_comment(line: &str) -> &str {
    strip_bash_comment_from(line, 0)
}

fn split_top_level_func_header_with_brace(line: &str) -> Option<(usize, &str)> {
    if line.starts_with(char::is_whitespace) {
        return None;
    }
    let code = strip_bash_comment(line).trim_end();
    let brace_idx = code.find('{')?;
    let before_brace = &code[..brace_idx];
    let after_header = &code[brace_idx..];
    let after_brace = &after_header[1..];
    if !after_brace.is_empty() && !after_brace.starts_with([' ', '\t']) {
        return None;
    }
    let before = before_brace.trim_end();
    if let Some(name) = before.strip_suffix("()") {
        let name = name.trim_end();
        let name = name
            .strip_prefix("function")
            .filter(|r| r.starts_with(|c: char| c.is_ascii_whitespace()))
            .map(str::trim)
            .unwrap_or(name);
        if !name.is_empty()
            && !name
                .chars()
                .any(|c| c.is_whitespace() || matches!(c, ';' | '=' | '{' | '}' | '(' | ')'))
        {
            return Some((brace_idx, after_header));
        }
    }
    if before_brace.len() > before.len() {
        if let Some(rest) = before.strip_prefix("function") {
            if rest.starts_with(|c: char| c.is_ascii_whitespace()) {
                let name = rest.trim();
                if !name.is_empty()
                    && !name.chars().any(|c| {
                        c.is_whitespace() || matches!(c, ';' | '=' | '{' | '}' | '(' | ')')
                    })
                {
                    return Some((brace_idx, after_header));
                }
            }
        }
    }
    None
}

/// Returns `true` if `line` starts a top-level shell function definition
/// (`name() { ...`, `function name() { ...`, or `function name { ...`).
pub fn is_top_level_func_start(line: &str) -> bool {
    split_top_level_func_header_with_brace(line).is_some()
}

/// Returns `true` if `line` closes a top-level shell function body (`}` at column 0,
/// optionally followed by whitespace, redirections, command separators, or a `#` comment).
pub fn is_top_level_func_end(line: &str) -> bool {
    if line.starts_with(char::is_whitespace) {
        return false;
    }
    let code = strip_bash_comment(line);
    let bytes = code.as_bytes();
    bytes.first() == Some(&b'}')
        && (bytes.len() == 1
            || matches!(
                bytes[1],
                b' ' | b'\t' | b'\r' | b';' | b'&' | b'|' | b'<' | b'>' | b')'
            ))
}

fn next_statement_offset_after_with_glued(
    line: &str,
    after_pos: usize,
    glued_at_start: bool,
) -> Option<usize> {
    let code = strip_bash_comment_from_with_glued(line, after_pos, glued_at_start);
    let tail = &code[after_pos..];
    let segments = split_bash_statements(tail);
    if segments.len() >= 2 {
        let next_start = after_pos + segments[1].0;
        if !code[next_start..].trim().is_empty() {
            return Some(next_start);
        }
    }
    None
}

fn next_statement_offset_after(line: &str, after_pos: usize) -> Option<usize> {
    next_statement_offset_after_with_glued(line, after_pos, false)
}

fn skip_attached_word_suffix(
    line: &str,
    after_pos: usize,
    glued_at_start: bool,
    allow_glued_ident_subscript: bool,
) -> usize {
    let code = strip_bash_comment_from_with_glued(line, after_pos, glued_at_start);
    let tail = &code[after_pos..];
    let tail_effective = if ends_with_unescaped_backslash(tail) {
        let no_cr = tail.strip_suffix('\r').unwrap_or(tail);
        &no_cr[..no_cr.len() - 1]
    } else {
        tail
    };
    if tail_effective.is_empty() || tail_effective.starts_with([' ', '\t', '\r', ';', '&', '|']) {
        return after_pos;
    }
    let segments = split_bash_statements(tail_effective);
    let first_seg = &tail_effective[segments[0].0..segments[0].1];
    after_pos + scan_bash_word_end(first_seg, 0, allow_glued_ident_subscript)
}

fn top_level_tail_offset_after(
    line: &str,
    after_pos: usize,
    prior_in_cmd: bool,
    glued_at_start: bool,
) -> Option<(usize, bool)> {
    if !prior_in_cmd {
        let tail_start = skip_attached_word_suffix(line, after_pos, glued_at_start, false);
        let code = strip_bash_comment_from_with_glued(
            line,
            tail_start,
            tail_start == after_pos && glued_at_start,
        );
        let tail = &code[tail_start..];
        let tail_effective = if ends_with_unescaped_backslash(tail) {
            let no_cr = tail.strip_suffix('\r').unwrap_or(tail);
            &no_cr[..no_cr.len() - 1]
        } else {
            tail
        };
        if tail_effective.starts_with([' ', '\t']) && !tail_effective.trim().is_empty() {
            return Some((tail_start, true));
        }
    }
    next_statement_offset_after_with_glued(line, after_pos, glued_at_start).map(|off| (off, false))
}

/// Stateful shell manifest line tracker for PKGBUILD / kernel PKGBUILD / dkms.conf.
///
/// Tracks top-level function bodies (including multiline `func()\n{` openings),
/// multiline single/ANSI-C/double-quoted strings, arithmetic contexts (`$(( ... ))` / `(( ... ))`),
/// and heredocs (`<<EOF`, `<<'EOF'`, `<<-EOF`) so assignments inside strings, heredocs, or
/// functions are never misparsed or rewritten.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParenKind {
    Subshell,
    CmdSubst,
}

#[derive(Debug, Clone, Default)]
pub struct BashLineTracker {
    in_func: bool,
    pending_func_brace: bool,
    in_sq: bool,
    in_ansi_sq: bool,
    in_dq: bool,
    dq_embed_stack: Vec<DqEmbedKind>,
    param_embed_stack: Vec<DqEmbedKind>,
    paren_stack: Vec<ParenKind>,
    arith_paren_depths: Vec<(usize, bool)>,
    last_closed_word_paren: bool,
    pending_heredocs: Vec<(String, bool)>,
    prev_line_continued: bool,
    prev_line_continued_by_op: bool,
    prev_line_continues_command: bool,
    prev_line_glued_token: bool,
    prev_line_glued_keyword_or_builtin: GluedKeywordKind,
    prev_line_assign_builtin: Option<AssignBuiltinState>,
    prev_line_has_assign_prefix: bool,
    multiline_in_command: bool,
    multiline_assign_builtin: Option<AssignBuiltinState>,
    multiline_has_assign_prefix: bool,
    tail_assign_builtin: Option<AssignBuiltinState>,
    tail_has_assign_prefix: bool,
}

impl BashLineTracker {
    /// Creates a new [`BashLineTracker`] at top-level state.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` if the previous line ended at top-level with an unescaped trailing `\`
    /// line continuation or an implicit binary continuation operator (`&&`, `||`, `|`, `|&`),
    /// making it unsafe to insert a new top-level statement before the next line.
    #[must_use]
    pub fn prev_line_continued(&self) -> bool {
        self.prev_line_continued
    }

    /// Returns `true` if the previous line ended at top-level with an unescaped trailing `\`
    /// that continues an active non-assignment command, meaning segment 0 of the next line
    /// cannot start a top-level assignment.
    #[must_use]
    pub fn prev_line_continues_command(&self) -> bool {
        self.prev_line_continues_command
    }

    /// Returns `true` if the previous line ended at top-level with an unescaped trailing `\`
    /// directly after a non-whitespace, non-separator character, gluing the leading word of
    /// segment 0 on the next line onto the previous token.
    #[must_use]
    pub fn prev_line_glued_token(&self) -> bool {
        self.prev_line_glued_token
    }

    /// Returns `true` if the previous line ended at top-level with an unescaped trailing `\`
    /// directly glued to a bare compound keyword or assignment-builtin name (`export\`, `if\`,
    /// etc.), so a non-whitespace word glued on the next line forms an ordinary command name
    /// (unless an identifier keyword/builtin is glued to an assignment suffix like `foo=1`).
    #[must_use]
    pub fn prev_line_glued_keyword_or_builtin(&self) -> bool {
        self.prev_line_glued_keyword_or_builtin != GluedKeywordKind::None
    }

    fn prev_line_glued_keyword_kind(&self) -> GluedKeywordKind {
        self.prev_line_glued_keyword_or_builtin
    }

    /// Returns `Some((allow_plus_flags, seen_double_dash))` if the previous line ended at
    /// top-level with an unescaped trailing `\` inside an assignment builtin (`export`,
    /// `readonly`, `declare`, `typeset`), so segment 0 of the next line continues parsing
    /// builtin flags and assignments.
    #[must_use]
    pub fn prev_line_assign_builtin(&self) -> Option<(bool, bool)> {
        self.prev_line_assign_builtin
    }

    /// Returns `true` if the previous line ended at top-level with an unescaped trailing `\`
    /// after one or more leading assignments, so segment 0 of the next line already has a
    /// leading assignment prefix.
    #[must_use]
    pub fn prev_line_has_assign_prefix(&self) -> bool {
        self.prev_line_has_assign_prefix
    }

    /// Returns `Some((allow_plus_flags, seen_double_dash))` if the most recent
    /// `top_level_tail_offset_and_advance` returned a same-statement tail offset (`col_offset > 0`)
    /// after closing a multiline quote/expression inside an assignment builtin.
    #[must_use]
    pub fn tail_assign_builtin(&self) -> Option<(bool, bool)> {
        self.tail_assign_builtin
    }

    /// Returns `true` if the most recent `top_level_tail_offset_and_advance` returned a
    /// same-statement tail offset (`col_offset > 0`) after closing a multiline quote/expression
    /// that already had a leading assignment prefix.
    #[must_use]
    pub fn tail_has_assign_prefix(&self) -> bool {
        self.tail_has_assign_prefix
    }

    fn clear_line_continuation(&mut self) {
        self.prev_line_continued = false;
        self.prev_line_continued_by_op = false;
        self.prev_line_continues_command = false;
        self.prev_line_glued_token = false;
        self.prev_line_glued_keyword_or_builtin = GluedKeywordKind::None;
        self.prev_line_assign_builtin = None;
        self.prev_line_has_assign_prefix = false;
    }

    fn in_multiline_quote(&self) -> bool {
        self.in_sq || self.in_ansi_sq || self.in_dq
    }

    fn in_nested_expr(&self) -> bool {
        !self.paren_stack.is_empty()
            || !self.param_embed_stack.is_empty()
            || !self.arith_paren_depths.is_empty()
    }

    fn is_at_top_level_expr(&self) -> bool {
        !self.in_multiline_quote() && !self.in_nested_expr()
    }

    fn is_top_level_state(&self) -> bool {
        !self.in_func
            && !self.pending_func_brace
            && self.is_at_top_level_expr()
            && self.pending_heredocs.is_empty()
    }

    fn tail_ends_in_command_and_builtin(
        tail: &str,
        prior_in_cmd: bool,
        prior_builtin: Option<AssignBuiltinState>,
        prior_has_assign_prefix: bool,
    ) -> TailScanState {
        let segments = split_bash_statements(tail);
        let Some(&(last_start, last_end)) = segments.last() else {
            return TailScanState {
                in_command: prior_in_cmd,
                assign_builtin: if prior_in_cmd { None } else { prior_builtin },
                has_assigns: !prior_in_cmd && prior_has_assign_prefix,
                last_was_kw_or_builtin: GluedKeywordKind::None,
            };
        };
        if segments.len() == 1 && prior_in_cmd {
            return TailScanState {
                in_command: true,
                assign_builtin: None,
                has_assigns: false,
                last_was_kw_or_builtin: GluedKeywordKind::None,
            };
        }
        let (initial_builtin, initial_has_assign_prefix) = if segments.len() == 1 {
            (prior_builtin, prior_has_assign_prefix)
        } else {
            (None, false)
        };
        let last_seg = &tail[last_start..last_end];
        let scan = scan_leading_bash_assignments_with_state(
            last_seg,
            initial_builtin,
            initial_has_assign_prefix,
        );
        TailScanState {
            in_command: scan.in_command,
            assign_builtin: if scan.in_command {
                None
            } else {
                scan.assign_builtin
            },
            has_assigns: !scan.in_command
                && (initial_has_assign_prefix || !scan.assignments.is_empty()),
            last_was_kw_or_builtin: if scan.in_command {
                GluedKeywordKind::None
            } else {
                scan.last_was_kw_or_builtin
            },
        }
    }

    fn line_tail_ends_in_command_and_builtin(
        line: &str,
        start: usize,
        prior_in_cmd: bool,
        prior_builtin: Option<AssignBuiltinState>,
        prior_has_assign_prefix: bool,
        glued_at_start: bool,
    ) -> TailScanState {
        let code = strip_bash_comment_from_with_glued(line, start, glued_at_start);
        Self::tail_ends_in_command_and_builtin(
            &code[start..],
            prior_in_cmd,
            prior_builtin,
            prior_has_assign_prefix,
        )
    }

    fn finish_top_level_tail(
        &mut self,
        line: &str,
        start: usize,
        prior_in_cmd: bool,
        prior_builtin: Option<AssignBuiltinState>,
        prior_has_assign_prefix: bool,
        glued_at_start: bool,
    ) {
        if self.is_at_top_level_expr() {
            self.multiline_in_command = false;
            self.multiline_assign_builtin = None;
            self.multiline_has_assign_prefix = false;
        } else {
            let state = Self::line_tail_ends_in_command_and_builtin(
                line,
                start,
                prior_in_cmd,
                prior_builtin,
                prior_has_assign_prefix,
                glued_at_start,
            );
            self.multiline_in_command = state.in_command;
            self.multiline_assign_builtin = state.assign_builtin;
            self.multiline_has_assign_prefix = state.has_assigns;
        }
        self.update_line_continuation(
            line,
            Some(start),
            prior_in_cmd,
            prior_builtin,
            prior_has_assign_prefix,
            glued_at_start,
        );
    }

    fn update_line_continuation(
        &mut self,
        line: &str,
        top_level_start: Option<usize>,
        prior_in_cmd: bool,
        prior_builtin: Option<AssignBuiltinState>,
        prior_has_assign_prefix: bool,
        glued_at_start: bool,
    ) {
        let Some(start) = top_level_start.filter(|_| self.is_top_level_state()) else {
            self.clear_line_continuation();
            return;
        };
        let code = strip_bash_comment_from_with_glued(line, start, glued_at_start);
        let tail = &code[start..];
        if ends_with_unescaped_backslash(tail) {
            self.prev_line_continued = true;
            let tail_no_cr = tail.strip_suffix('\r').unwrap_or(tail);
            let tail_before_bs = &tail_no_cr[..tail_no_cr.len() - 1];
            self.prev_line_continued_by_op = ends_with_bash_continuation_operator(tail_before_bs)
                || (self.prev_line_continued_by_op && tail_before_bs.trim().is_empty());
            let code_no_cr = code.strip_suffix('\r').unwrap_or(code);
            let code_before_bs = &code_no_cr[..code_no_cr.len() - 1];
            let code_before_bytes = code_before_bs.as_bytes();
            let glued_token = if code_before_bytes.is_empty() {
                self.prev_line_glued_token
            } else {
                code_before_bytes.last().is_some_and(|&b| {
                    let unescaped = !has_odd_leading_backslashes(
                        code_before_bytes,
                        code_before_bytes.len() - 1,
                    );
                    let is_sep = (matches!(b, b' ' | b'\t' | b';' | b'&' | b'|') && unescaped)
                        || (b == b')'
                            && unescaped
                            && !ends_with_word_closing_paren(
                                code_before_bytes,
                                start,
                                glued_at_start,
                            ));
                    !is_sep
                })
            };
            let state = Self::tail_ends_in_command_and_builtin(
                tail_before_bs,
                prior_in_cmd,
                prior_builtin,
                prior_has_assign_prefix,
            );
            let has_assign_prefix = if state.in_command {
                false
            } else if tail_before_bs.trim().is_empty() {
                prior_has_assign_prefix || self.prev_line_has_assign_prefix
            } else {
                state.has_assigns
            };
            let glued_kw_or_builtin = if state.in_command || !glued_token {
                GluedKeywordKind::None
            } else if code_before_bytes.is_empty() {
                self.prev_line_glued_keyword_or_builtin
            } else {
                state.last_was_kw_or_builtin
            };
            self.prev_line_continues_command = state.in_command;
            self.prev_line_glued_token = glued_token;
            self.prev_line_glued_keyword_or_builtin = glued_kw_or_builtin;
            self.prev_line_assign_builtin = state.assign_builtin;
            self.prev_line_has_assign_prefix = has_assign_prefix;
        } else if ends_with_bash_continuation_operator(tail) {
            self.prev_line_continued = true;
            self.prev_line_continued_by_op = true;
            self.prev_line_continues_command = false;
            self.prev_line_glued_token = false;
            self.prev_line_glued_keyword_or_builtin = GluedKeywordKind::None;
            self.prev_line_assign_builtin = None;
            self.prev_line_has_assign_prefix = false;
        } else if self.prev_line_continued_by_op && tail.trim().is_empty() {
            self.prev_line_continued = true;
            self.prev_line_continues_command = false;
            self.prev_line_glued_token = false;
            self.prev_line_glued_keyword_or_builtin = GluedKeywordKind::None;
            self.prev_line_assign_builtin = None;
            self.prev_line_has_assign_prefix = false;
        } else {
            self.clear_line_continuation();
        }
    }

    fn is_top_level_func_header_without_brace(line: &str) -> bool {
        if line.starts_with(char::is_whitespace) {
            return false;
        }
        let code = strip_bash_comment(line).trim_end();
        let code = if ends_with_unescaped_backslash(code) {
            code[..code.len() - 1].trim_end()
        } else {
            code
        };
        if code.is_empty() || code.ends_with('{') {
            return false;
        }
        if let Some(name) = code.strip_suffix("()") {
            let name = name.trim_end();
            let name = name
                .strip_prefix("function")
                .filter(|r| r.starts_with(|c: char| c.is_ascii_whitespace()))
                .map(str::trim)
                .unwrap_or(name);
            return !name.is_empty()
                && !name
                    .chars()
                    .any(|c| c.is_whitespace() || matches!(c, ';' | '=' | '{' | '}' | '(' | ')'));
        }
        if let Some(rest) = code.strip_prefix("function") {
            if rest.starts_with(|c: char| c.is_ascii_whitespace()) {
                let name = rest.trim();
                return !name.is_empty()
                    && !name.chars().any(|c| {
                        c.is_whitespace() || matches!(c, ';' | '=' | '{' | '}' | '(' | ')')
                    });
            }
        }
        false
    }

    /// Returns `Some(end_offset)` (byte offset immediately after the closing `}`) if a `{ ...`
    /// group starting at index 0 of `code` (already comment-stripped and trimmed) is closed on
    /// the same line by a genuine closing `}` outside quotes and `${...}` parameter expansions.
    fn brace_group_closes_on_line(code: &str) -> Option<usize> {
        let bytes = code.as_bytes();
        let len = bytes.len();
        if len == 0 || bytes[0] != b'{' {
            return None;
        }
        let mut brace_depth = 1usize;
        let mut qs = BashQuoteState::default();
        let mut i = 1usize;
        while i < len {
            if let Some(next_i) = qs.step(bytes, i) {
                i = next_i;
                continue;
            }
            match bytes[i] {
                b'{' => {
                    let prev_ok = matches!(
                        bytes[i - 1],
                        b' ' | b'\t' | b';' | b'&' | b'|' | b'{' | b'('
                    );
                    let next_ok = i + 1 == len || matches!(bytes[i + 1], b' ' | b'\t');
                    if prev_ok && next_ok {
                        brace_depth += 1;
                    }
                }
                b'}' => {
                    // In Bash, a closing `}` on the same line as `{` must be preceded by a
                    // command terminator (`;`, `&`, nested `}`, or subshell `)`) with optional
                    // spaces/tabs, and not glued to a following word character.
                    let mut k = i;
                    while k > 0 && matches!(bytes[k - 1], b' ' | b'\t') {
                        k -= 1;
                    }
                    let prev_delim = k > 0 && matches!(bytes[k - 1], b';' | b'&' | b'}' | b')');
                    let next_delim = i + 1 == len
                        || matches!(
                            bytes[i + 1],
                            b' ' | b'\t' | b';' | b'&' | b'|' | b'<' | b'>' | b')'
                        );
                    if prev_delim && next_delim {
                        brace_depth = brace_depth.saturating_sub(1);
                        if brace_depth == 0 {
                            return Some(i + 1);
                        }
                    }
                }
                _ => {}
            }
            i += 1;
        }
        None
    }

    fn parse_heredoc_delim(bytes: &[u8], start: usize) -> Option<(String, bool, usize)> {
        let len = bytes.len();
        let mut i = start;
        let mut strip_tabs = false;
        if i < len && bytes[i] == b'-' {
            strip_tabs = true;
            i += 1;
        }
        while i < len && (bytes[i] == b' ' || bytes[i] == b'\t') {
            i += 1;
        }
        if i >= len {
            return None;
        }
        let mut delim = Vec::new();
        while i < len {
            let b = bytes[i];
            if b == b'\'' {
                i += 1;
                while i < len && bytes[i] != b'\'' {
                    delim.push(bytes[i]);
                    i += 1;
                }
                if i < len {
                    i += 1;
                }
            } else if b == b'"' {
                i += 1;
                while i < len && bytes[i] != b'"' {
                    if bytes[i] == b'\\' && i + 1 < len {
                        delim.push(bytes[i + 1]);
                        i += 2;
                    } else {
                        delim.push(bytes[i]);
                        i += 1;
                    }
                }
                if i < len {
                    i += 1;
                }
            } else if b == b'\\' && i + 1 < len {
                delim.push(bytes[i + 1]);
                i += 2;
            } else if matches!(
                b,
                b' ' | b'\t'
                    | b'\r'
                    | b'\n'
                    | b';'
                    | b'&'
                    | b'|'
                    | b'<'
                    | b'>'
                    | b'('
                    | b')'
                    | b'#'
            ) {
                break;
            } else {
                delim.push(b);
                i += 1;
            }
        }
        if delim.is_empty() {
            None
        } else {
            Some((String::from_utf8_lossy(&delim).into_owned(), strip_tabs, i))
        }
    }

    fn consume_multiline_quote_close(&mut self, line: &str) -> Option<usize> {
        let bytes = line.as_bytes();
        let len = bytes.len();
        let mut i = 0usize;
        let mut last_closed_word_paren_end: Option<usize> = None;
        while i < len {
            let b = bytes[i];
            if self.in_sq {
                if b == b'\'' {
                    self.in_sq = false;
                    return Some(i + 1);
                }
                i += 1;
                continue;
            }
            if self.in_ansi_sq {
                if b == b'\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if b == b'\'' {
                    self.in_ansi_sq = false;
                    return Some(i + 1);
                }
                i += 1;
                continue;
            }
            if self.in_dq {
                i = step_in_dq(
                    bytes,
                    i,
                    &mut self.in_dq,
                    &mut self.dq_embed_stack,
                    &mut last_closed_word_paren_end,
                );
                if !self.in_dq {
                    return Some(i);
                }
                continue;
            }
            break;
        }
        None
    }

    fn scan_quotes_and_heredocs(&mut self, line: &str) {
        self.scan_quotes_and_heredocs_from(line, 0);
    }

    fn scan_quotes_and_heredocs_with_glued(&mut self, line: &str, glued_at_start: bool) {
        let _ = self.scan_quotes_and_heredocs_until_top_level(line, 0, false, glued_at_start);
    }

    fn scan_quotes_and_heredocs_from(&mut self, line: &str, start: usize) {
        let _ = self.scan_quotes_and_heredocs_until_top_level(line, start, false, false);
    }

    fn scan_quotes_and_heredocs_from_with_glued(
        &mut self,
        line: &str,
        start: usize,
        glued_at_start: bool,
    ) {
        let _ = self.scan_quotes_and_heredocs_until_top_level(line, start, false, glued_at_start);
    }

    fn scan_quotes_and_heredocs_until_top_level(
        &mut self,
        line: &str,
        start: usize,
        stop_at_top_level: bool,
        glued_at_start: bool,
    ) -> Option<usize> {
        let bytes = line.as_bytes();
        let len = bytes.len();
        let mut i = start;
        let mut last_closed_word_paren_end: Option<usize> = None;
        self.last_closed_word_paren = false;
        while i < len {
            let b = bytes[i];
            if self.in_sq {
                if b == b'\'' {
                    self.in_sq = false;
                }
                i += 1;
                continue;
            }
            if self.in_ansi_sq {
                if b == b'\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if b == b'\'' {
                    self.in_ansi_sq = false;
                }
                i += 1;
                continue;
            }
            if self.in_dq {
                i = step_in_dq(
                    bytes,
                    i,
                    &mut self.in_dq,
                    &mut self.dq_embed_stack,
                    &mut last_closed_word_paren_end,
                );
                continue;
            }
            if !self.param_embed_stack.is_empty() {
                i = step_embed_stack(
                    bytes,
                    i,
                    &mut self.param_embed_stack,
                    &mut last_closed_word_paren_end,
                );
                if stop_at_top_level && self.is_at_top_level_expr() {
                    return Some(i);
                }
                continue;
            }
            if b == b'\\' && i + 1 < len {
                i += 2;
                continue;
            }
            // ANSI-C single-quoted string `$'...'`
            if b == b'$' && i + 1 < len && bytes[i + 1] == b'\'' {
                self.in_ansi_sq = true;
                i += 2;
                continue;
            }
            // Parameter expansion `${ ... }`
            if b == b'$' && i + 1 < len && bytes[i + 1] == b'{' {
                self.param_embed_stack
                    .push(DqEmbedKind::ParamExp { in_dq: false });
                i += 2;
                continue;
            }
            // Arithmetic expansion `$(( ... ))`
            if b == b'$' && i + 2 < len && bytes[i + 1] == b'(' && bytes[i + 2] == b'(' {
                self.arith_paren_depths.push((0, true));
                i += 3;
                continue;
            }
            // Arithmetic compound command `(( ... ))`
            if b == b'('
                && i + 1 < len
                && bytes[i + 1] == b'('
                && self.arith_paren_depths.is_empty()
            {
                self.arith_paren_depths.push((0, false));
                i += 2;
                continue;
            }
            if let Some((inner_depth, is_subst)) = self.arith_paren_depths.last_mut() {
                match b {
                    b'\'' => {
                        self.in_sq = true;
                        i += 1;
                    }
                    b'"' => {
                        self.in_dq = true;
                        i += 1;
                    }
                    b'(' => {
                        *inner_depth += 1;
                        i += 1;
                    }
                    b')' => {
                        if *inner_depth > 0 {
                            *inner_depth -= 1;
                            i += 1;
                        } else if i + 1 < len && bytes[i + 1] == b')' {
                            let closed_word = *is_subst;
                            self.arith_paren_depths.pop();
                            i += 2;
                            if closed_word {
                                last_closed_word_paren_end = Some(i);
                            }
                            if stop_at_top_level && self.is_at_top_level_expr() {
                                self.last_closed_word_paren = closed_word;
                                return Some(i);
                            }
                        } else {
                            // A single `)` at inner depth 0 means `((` / `$((` was a nested
                            // subshell (e.g. `((true); true)`), not an arithmetic context.
                            let fallback_kind = if *is_subst {
                                ParenKind::CmdSubst
                            } else {
                                ParenKind::Subshell
                            };
                            self.arith_paren_depths.pop();
                            self.paren_stack.push(fallback_kind);
                            i += 1;
                        }
                    }
                    _ => {
                        i += 1;
                    }
                }
                continue;
            }
            // Command substitution `$( ... )` or process substitution `<( ... )` / `>( ... )`
            // (distinct from subshell `(...)`)
            if (b == b'$' && i + 1 < len && bytes[i + 1] == b'(')
                || is_process_subst_start(bytes, i)
            {
                self.paren_stack.push(ParenKind::CmdSubst);
                i += 2;
                continue;
            }
            match b {
                b'\'' => {
                    self.in_sq = true;
                    i += 1;
                }
                b'"' => {
                    self.in_dq = true;
                    i += 1;
                }
                b'#' if is_bash_comment_start_with_glued_at(
                    bytes,
                    i,
                    start,
                    glued_at_start,
                    last_closed_word_paren_end == Some(i),
                ) =>
                {
                    break;
                }
                b'(' => {
                    let kind = if is_array_assign_open_paren(bytes, i) {
                        ParenKind::CmdSubst
                    } else {
                        ParenKind::Subshell
                    };
                    self.paren_stack.push(kind);
                    i += 1;
                }
                b')' => {
                    let closed_word = self.paren_stack.pop() == Some(ParenKind::CmdSubst);
                    if closed_word {
                        last_closed_word_paren_end = Some(i + 1);
                    }
                    if stop_at_top_level && self.is_at_top_level_expr() {
                        self.last_closed_word_paren = closed_word;
                        return Some(i + 1);
                    }
                    i += 1;
                }
                b'<' if i + 1 < len
                    && bytes[i + 1] == b'<'
                    && bytes.get(i + 2).copied() != Some(b'<') =>
                {
                    if let Some((delim, strip_tabs, next_i)) =
                        Self::parse_heredoc_delim(bytes, i + 2)
                    {
                        self.pending_heredocs.push((delim, strip_tabs));
                        i = next_i;
                    } else {
                        i += 2;
                    }
                }
                _ => {
                    i += 1;
                }
            }
        }
        None
    }

    /// Returns the starting byte offset of top-level Bash statements on `line` and advances
    /// stateful multiline tracking for subsequent lines.
    ///
    /// Returns `Some(0)` for ordinary top-level lines, `Some(tail_offset)` on a top-level line
    /// that closes a multiline single/ANSI-C/double-quoted string (pointing immediately after the
    /// closing quote), and `None` for heredoc bodies, unclosed multiline string lines, and
    /// function headers/bodies.
    pub fn top_level_tail_offset_and_advance(&mut self, line: &str) -> Option<usize> {
        self.tail_assign_builtin = None;
        self.tail_has_assign_prefix = false;
        if let Some((delim, strip_tabs)) = self.pending_heredocs.first() {
            let candidate = line.strip_suffix('\r').unwrap_or(line);
            let candidate = if *strip_tabs {
                candidate.trim_start_matches('\t')
            } else {
                candidate
            };
            if candidate == delim.as_str() {
                self.pending_heredocs.remove(0);
            }
            self.clear_line_continuation();
            return None;
        }

        if self.in_multiline_quote() {
            if let Some(tail_offset) = self.consume_multiline_quote_close(line) {
                if self.in_nested_expr() {
                    if let Some(expr_end) = self.scan_quotes_and_heredocs_until_top_level(
                        line,
                        tail_offset,
                        true,
                        false,
                    ) {
                        let closed_word_paren = self.last_closed_word_paren;
                        let prior_in_cmd = self.multiline_in_command;
                        let prior_builtin = self.multiline_assign_builtin;
                        let prior_has_assign_prefix = self.multiline_has_assign_prefix;
                        let tail_start =
                            skip_attached_word_suffix(line, expr_end, closed_word_paren, false);
                        self.scan_quotes_and_heredocs_from_with_glued(
                            line,
                            expr_end,
                            closed_word_paren,
                        );
                        self.finish_top_level_tail(
                            line,
                            tail_start,
                            prior_in_cmd,
                            prior_builtin,
                            prior_has_assign_prefix,
                            tail_start > expr_end || closed_word_paren,
                        );
                        if !self.in_func {
                            if let Some((offset, same_stmt)) = top_level_tail_offset_after(
                                line,
                                expr_end,
                                prior_in_cmd,
                                closed_word_paren,
                            ) {
                                if same_stmt {
                                    self.tail_assign_builtin = prior_builtin;
                                    self.tail_has_assign_prefix = prior_has_assign_prefix;
                                }
                                return Some(offset);
                            }
                        }
                    } else {
                        self.clear_line_continuation();
                    }
                } else {
                    let prior_in_cmd = self.multiline_in_command;
                    let prior_builtin = self.multiline_assign_builtin;
                    let prior_has_assign_prefix = self.multiline_has_assign_prefix;
                    let tail_start = skip_attached_word_suffix(line, tail_offset, false, false);
                    self.scan_quotes_and_heredocs_from(line, tail_offset);
                    self.finish_top_level_tail(
                        line,
                        tail_start,
                        prior_in_cmd,
                        prior_builtin,
                        prior_has_assign_prefix,
                        tail_start > tail_offset,
                    );
                    if !self.in_func {
                        if let Some((offset, same_stmt)) =
                            top_level_tail_offset_after(line, tail_offset, prior_in_cmd, false)
                        {
                            if same_stmt {
                                self.tail_assign_builtin = prior_builtin;
                                self.tail_has_assign_prefix = prior_has_assign_prefix;
                            }
                            return Some(offset);
                        }
                    }
                }
            } else {
                self.clear_line_continuation();
            }
            return None;
        }

        if self.in_nested_expr() {
            if let Some(expr_end) =
                self.scan_quotes_and_heredocs_until_top_level(line, 0, true, false)
            {
                let closed_word_paren = self.last_closed_word_paren;
                let prior_in_cmd = self.multiline_in_command;
                let prior_builtin = self.multiline_assign_builtin;
                let prior_has_assign_prefix = self.multiline_has_assign_prefix;
                let tail_start =
                    skip_attached_word_suffix(line, expr_end, closed_word_paren, false);
                self.scan_quotes_and_heredocs_from_with_glued(line, expr_end, closed_word_paren);
                self.finish_top_level_tail(
                    line,
                    tail_start,
                    prior_in_cmd,
                    prior_builtin,
                    prior_has_assign_prefix,
                    tail_start > expr_end || closed_word_paren,
                );
                if !self.in_func {
                    if let Some((offset, same_stmt)) =
                        top_level_tail_offset_after(line, expr_end, prior_in_cmd, closed_word_paren)
                    {
                        if same_stmt {
                            self.tail_assign_builtin = prior_builtin;
                            self.tail_has_assign_prefix = prior_has_assign_prefix;
                        }
                        return Some(offset);
                    }
                }
            } else {
                self.clear_line_continuation();
            }
            return None;
        }

        if self.in_func {
            if is_top_level_func_end(line) {
                self.in_func = false;
                self.scan_quotes_and_heredocs_from(line, 1);
                self.finish_top_level_tail(line, 1, false, None, false, false);
                return next_statement_offset_after(line, 1);
            }
            self.scan_quotes_and_heredocs(line);
            self.clear_line_continuation();
            return None;
        }

        if self.pending_func_brace {
            let code = strip_bash_comment(line);
            let trimmed_start = code.trim_start();
            let trimmed = trimmed_start.trim_end();
            if trimmed.is_empty() {
                self.clear_line_continuation();
                return None;
            }
            self.pending_func_brace = false;
            if trimmed.starts_with('{') {
                let brace_idx = code.len() - trimmed_start.len();
                self.scan_quotes_and_heredocs(line);
                if let Some(rel_end) = Self::brace_group_closes_on_line(trimmed) {
                    self.finish_top_level_tail(
                        line,
                        brace_idx + rel_end,
                        false,
                        None,
                        false,
                        false,
                    );
                    return next_statement_offset_after(line, brace_idx + rel_end);
                }
                self.in_func = true;
                self.multiline_in_command = false;
                self.multiline_assign_builtin = None;
                self.multiline_has_assign_prefix = false;
                self.clear_line_continuation();
                return None;
            }
        }

        if !self.prev_line_continues_command
            && !self.prev_line_glued_token
            && self.prev_line_assign_builtin.is_none()
            && !self.prev_line_has_assign_prefix
        {
            if let Some((brace_idx, after_header)) = split_top_level_func_header_with_brace(line) {
                self.scan_quotes_and_heredocs(line);
                if let Some(rel_end) = Self::brace_group_closes_on_line(after_header) {
                    self.finish_top_level_tail(
                        line,
                        brace_idx + rel_end,
                        false,
                        None,
                        false,
                        false,
                    );
                    return next_statement_offset_after(line, brace_idx + rel_end);
                }
                self.in_func = true;
                self.multiline_in_command = false;
                self.multiline_assign_builtin = None;
                self.multiline_has_assign_prefix = false;
                self.clear_line_continuation();
                return None;
            }

            if Self::is_top_level_func_header_without_brace(line) {
                self.pending_func_brace = true;
                self.multiline_in_command = false;
                self.multiline_assign_builtin = None;
                self.multiline_has_assign_prefix = false;
                self.clear_line_continuation();
                return None;
            }
        }

        let prior_in_cmd = self.prev_line_continues_command;
        let prior_glued = self.prev_line_glued_token;
        let prior_glued_kw_or_builtin = self.prev_line_glued_keyword_or_builtin;
        let prior_builtin = self.prev_line_assign_builtin;
        let prior_has_assign_prefix = self.prev_line_has_assign_prefix;
        let tail_start = if !prior_in_cmd && prior_glued {
            skip_attached_word_suffix(
                line,
                0,
                true,
                prior_glued_kw_or_builtin == GluedKeywordKind::IdentKwOrBuiltin,
            )
        } else {
            0
        };
        let (effective_prior_in_cmd, effective_prior_builtin, effective_prior_has_assign_prefix) =
            if !prior_in_cmd
                && prior_glued_kw_or_builtin != GluedKeywordKind::None
                && tail_start > 0
            {
                if glued_suffix_forms_assignment(prior_glued_kw_or_builtin, &line[..tail_start]) {
                    (false, None, true)
                } else {
                    (true, None, false)
                }
            } else {
                (prior_in_cmd, prior_builtin, prior_has_assign_prefix)
            };
        self.scan_quotes_and_heredocs_with_glued(line, prior_glued);
        self.finish_top_level_tail(
            line,
            tail_start,
            effective_prior_in_cmd,
            effective_prior_builtin,
            effective_prior_has_assign_prefix,
            prior_glued,
        );
        Some(0)
    }

    /// Classifies whether `line` is a top-level shell statement eligible for assignment
    /// parsing/rewriting, and advances stateful multiline tracking for subsequent lines.
    pub fn is_top_level_statement_and_advance(&mut self, line: &str) -> bool {
        self.top_level_tail_offset_and_advance(line) == Some(0)
    }
}

#[derive(Debug, Clone, Default)]
struct ParenScanState {
    paren_depth: usize,
    param_embed_stack: Vec<DqEmbedKind>,
    in_sq: bool,
    in_ansi_sq: bool,
    in_dq: bool,
    dq_embed_stack: Vec<DqEmbedKind>,
}

fn bash_var_expansion_at(bytes: &[u8], i: usize, var_bytes: &[u8]) -> bool {
    if bytes.get(i) != Some(&b'$') {
        return false;
    }
    let after_dollar = &bytes[i + 1..];
    if after_dollar.starts_with(var_bytes) {
        let next = after_dollar.get(var_bytes.len()).copied();
        return !next.is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_');
    }
    if let Some(after_brace) = after_dollar.strip_prefix(b"{") {
        if after_brace.starts_with(var_bytes)
            && matches!(
                after_brace.get(var_bytes.len()).copied(),
                Some(b'}' | b':' | b'-' | b'+' | b'?' | b'=')
            )
        {
            return true;
        }
    }
    false
}

impl ParenScanState {
    fn scan_line_for_close_and_var(
        &mut self,
        line: &str,
        var: Option<&str>,
    ) -> (Option<usize>, bool) {
        let bytes = line.as_bytes();
        let len = bytes.len();
        let var_bytes = var.map(str::as_bytes);
        let mut found_var = false;
        let mut last_closed_word_paren_end: Option<usize> = None;
        let mut i = 0;
        while i < len {
            let b = bytes[i];
            if self.in_sq {
                if b == b'\'' {
                    self.in_sq = false;
                }
                i += 1;
                continue;
            }
            if self.in_ansi_sq {
                if b == b'\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if b == b'\'' {
                    self.in_ansi_sq = false;
                }
                i += 1;
                continue;
            }
            if self.in_dq {
                if let Some(vb) = var_bytes {
                    if b == b'$'
                        && !matches!(
                            self.dq_embed_stack.last(),
                            Some(DqEmbedKind::NestedSq | DqEmbedKind::NestedAnsiSq)
                        )
                        && bash_var_expansion_at(bytes, i, vb)
                    {
                        found_var = true;
                    }
                }
                i = step_in_dq(
                    bytes,
                    i,
                    &mut self.in_dq,
                    &mut self.dq_embed_stack,
                    &mut last_closed_word_paren_end,
                );
                continue;
            }
            if !self.param_embed_stack.is_empty() {
                if let Some(vb) = var_bytes {
                    if b == b'$'
                        && !matches!(
                            self.param_embed_stack.last(),
                            Some(DqEmbedKind::NestedSq | DqEmbedKind::NestedAnsiSq)
                        )
                        && bash_var_expansion_at(bytes, i, vb)
                    {
                        found_var = true;
                    }
                }
                i = step_embed_stack(
                    bytes,
                    i,
                    &mut self.param_embed_stack,
                    &mut last_closed_word_paren_end,
                );
                continue;
            }
            if b == b'\\' && i + 1 < len {
                i += 2;
                continue;
            }
            if b == b'$' && i + 1 < len && bytes[i + 1] == b'\'' {
                self.in_ansi_sq = true;
                i += 2;
                continue;
            }
            if let Some(vb) = var_bytes {
                if b == b'$' && bash_var_expansion_at(bytes, i, vb) {
                    found_var = true;
                }
            }
            if b == b'$' && bytes.get(i + 1) == Some(&b'{') {
                self.param_embed_stack
                    .push(DqEmbedKind::ParamExp { in_dq: false });
                i += 2;
                continue;
            }
            if (b == b'$' && bytes.get(i + 1) == Some(&b'(')) || is_process_subst_start(bytes, i) {
                self.param_embed_stack
                    .push(DqEmbedKind::CmdSubst { paren_depth: 0 });
                i += 2;
                continue;
            }
            match b {
                b'\'' => self.in_sq = true,
                b'"' => self.in_dq = true,
                b'#' if is_bash_comment_start_with_glued_at(
                    bytes,
                    i,
                    0,
                    false,
                    last_closed_word_paren_end == Some(i),
                ) =>
                {
                    break;
                }
                b'(' => self.paren_depth += 1,
                b')' => {
                    if self.paren_depth == 0 {
                        return (Some(i), found_var);
                    }
                    self.paren_depth -= 1;
                }
                _ => {}
            }
            i += 1;
        }
        (None, found_var)
    }

    fn find_close_paren(&mut self, line: &str) -> Option<usize> {
        self.scan_line_for_close_and_var(line, None).0
    }

    fn has_unclosed_state(&self) -> bool {
        self.in_sq
            || self.in_ansi_sq
            || self.in_dq
            || self.paren_depth != 0
            || !self.param_embed_stack.is_empty()
    }
}

fn has_odd_leading_backslashes(bytes: &[u8], idx: usize) -> bool {
    bytes[..idx]
        .iter()
        .rev()
        .take_while(|&&b| b == b'\\')
        .count()
        % 2
        == 1
}

/// Returns `true` if `s` (ignoring a single trailing `\r`) ends with an odd number of
/// consecutive backslashes (`\`), indicating an unescaped trailing backslash.
pub fn ends_with_unescaped_backslash(s: &str) -> bool {
    let trimmed = s.strip_suffix('\r').unwrap_or(s);
    let bs_count = trimmed.bytes().rev().take_while(|&b| b == b'\\').count();
    bs_count % 2 == 1
}

/// Returns `true` if comment-stripped top-level Bash code `s` ends with an unescaped
/// binary continuation operator (`&&`, `||`, `|`, or `|&`), excluding clobber redirection `>|`.
pub fn ends_with_bash_continuation_operator(s: &str) -> bool {
    let trimmed = s.trim_end();
    let bytes = trimmed.as_bytes();
    let len = bytes.len();
    if bytes.ends_with(b"&&") || bytes.ends_with(b"||") {
        return !has_odd_leading_backslashes(bytes, len - 2);
    }
    if bytes.ends_with(b"|&") {
        let is_clobber =
            len >= 3 && bytes[len - 3] == b'>' && !has_odd_leading_backslashes(bytes, len - 3);
        return !is_clobber && !has_odd_leading_backslashes(bytes, len - 2);
    }
    if bytes.ends_with(b"|") {
        let is_clobber =
            len >= 2 && bytes[len - 2] == b'>' && !has_odd_leading_backslashes(bytes, len - 2);
        return !is_clobber && !has_odd_leading_backslashes(bytes, len - 1);
    }
    false
}

fn check_unsupported_checksum_assignment(tok: &str) -> Result<(), String> {
    if tok.starts_with("_release_sha256+=")
        || tok.starts_with("_release_sha256[")
        || tok.starts_with("_release_sha256=(")
        || tok.starts_with("sha256sums+=")
        || tok.starts_with("sha256sums[")
        || (tok.starts_with("sha256sums=") && !tok.starts_with("sha256sums=("))
    {
        return Err(format!(
            "Unsupported checksum mutation '{tok}' in PKGBUILD; use plain _release_sha256=... or sha256sums=(...)"
        ));
    }
    Ok(())
}

/// Rewrites the release tarball SHA-256 checksum inside `PKGBUILD` content.
///
/// Supports our explicit top-level `_release_sha256='...'` variable (referenced by
/// `sha256sums=(...)`) as well as direct non-empty `sha256sums=(...)` arrays, and
/// validates shell syntax with `bash -n` when available.
pub fn rewrite_pkgbuild_sha256(content: &str, sha256: &str) -> Result<String, String> {
    let normalized = validate_sha256_hex(sha256)?;
    validate_bash_syntax(content, "PKGBUILD")?;

    let trailing_nl = content.ends_with('\n');
    let mut lines: Vec<String> = content
        .lines()
        .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
        .collect();

    // Pass 1: check for top-level `_release_sha256=...` outside shell function bodies,
    // multiline strings, and heredocs.
    let mut var_matches: Vec<(usize, usize, usize)> = Vec::new();
    let mut sha_refs_var = false;
    let mut tracker = BashLineTracker::new();
    let mut sha_paren_state: Option<ParenScanState> = None;
    for (idx, line) in lines.iter().enumerate() {
        let prev_continued = tracker.prev_line_continues_command();
        let prev_glued = tracker.prev_line_glued_token();
        let prev_glued_kw_or_builtin = tracker.prev_line_glued_keyword_kind();
        let prev_assign_builtin = tracker.prev_line_assign_builtin();
        let prev_has_assign_prefix = tracker.prev_line_has_assign_prefix();
        let (col_offset, seg0_assign_builtin, seg0_has_assign_prefix) =
            if let Some(ref mut paren_state) = sha_paren_state {
                tracker.scan_quotes_and_heredocs(line);
                let (close_pos, refs_var) =
                    paren_state.scan_line_for_close_and_var(line, Some("_release_sha256"));
                if refs_var {
                    sha_refs_var = true;
                }
                match close_pos {
                    Some(close_pos) => {
                        sha_paren_state = None;
                        let prior_builtin = tracker.multiline_assign_builtin;
                        let prior_has_assign_prefix = tracker.multiline_has_assign_prefix;
                        tracker.finish_top_level_tail(
                            line,
                            close_pos + 1,
                            false,
                            prior_builtin,
                            prior_has_assign_prefix,
                            false,
                        );
                        (close_pos + 1, prior_builtin, prior_has_assign_prefix)
                    }
                    None => {
                        tracker.clear_line_continuation();
                        continue;
                    }
                }
            } else {
                let Some(offset) = tracker.top_level_tail_offset_and_advance(line) else {
                    continue;
                };
                let (seg0_builtin, seg0_has_assign) = if offset == 0 {
                    (prev_assign_builtin, prev_has_assign_prefix)
                } else {
                    (
                        tracker.tail_assign_builtin(),
                        tracker.tail_has_assign_prefix(),
                    )
                };
                (offset, seg0_builtin, seg0_has_assign)
            };
        let code =
            strip_bash_comment_from_with_glued(line, col_offset, col_offset == 0 && prev_glued);
        let remainder = &code[col_offset..];
        for (seg_idx, (seg_start, seg_end)) in
            split_bash_statements(remainder).into_iter().enumerate()
        {
            if prev_continued && col_offset == 0 && seg_idx == 0 {
                continue;
            }
            let seg_full = &remainder[seg_start..seg_end];
            let glued_skip = if prev_glued && col_offset == 0 && seg_idx == 0 {
                scan_bash_word_end(
                    seg_full,
                    0,
                    prev_glued_kw_or_builtin == GluedKeywordKind::IdentKwOrBuiltin,
                )
            } else {
                0
            };
            let mut initial_builtin = if seg_idx == 0 {
                seg0_assign_builtin
            } else {
                None
            };
            let mut initial_has_assign_prefix = if seg_idx == 0 {
                seg0_has_assign_prefix
            } else {
                false
            };
            if prev_glued_kw_or_builtin != GluedKeywordKind::None && glued_skip > 0 {
                if glued_suffix_forms_assignment(prev_glued_kw_or_builtin, &seg_full[..glued_skip])
                {
                    initial_builtin = None;
                    initial_has_assign_prefix = true;
                } else {
                    continue;
                }
            }
            let seg = &seg_full[glued_skip..];
            for (tok_start, tok_end) in scan_leading_bash_assignments_with_state(
                seg,
                initial_builtin,
                initial_has_assign_prefix,
            )
            .assignments
            {
                let tok = &seg[tok_start..tok_end];
                check_unsupported_checksum_assignment(tok)?;
                if tok.starts_with("_release_sha256=") {
                    let mut tok_state = ParenScanState::default();
                    tok_state.find_close_paren(tok);
                    if tok_state.has_unclosed_state() || ends_with_unescaped_backslash(tok) {
                        return Err(
                            "Unsupported multiline _release_sha256= assignment in PKGBUILD"
                                .to_string(),
                        );
                    }
                    let abs_start = col_offset + seg_start + glued_skip + tok_start;
                    let abs_end = col_offset + seg_start + glued_skip + tok_end;
                    var_matches.push((idx, abs_start, abs_end));
                } else if let Some(after_open) = tok.strip_prefix("sha256sums=(") {
                    let mut paren_state = ParenScanState::default();
                    let (close_pos, refs_var) = paren_state
                        .scan_line_for_close_and_var(after_open, Some("_release_sha256"));
                    if refs_var {
                        sha_refs_var = true;
                    }
                    if close_pos.is_none() {
                        sha_paren_state = Some(paren_state);
                        break;
                    }
                }
            }
            if sha_paren_state.is_some() {
                break;
            }
        }
    }

    if sha_paren_state.is_some() {
        return Err("Unterminated sha256sums=(...) array in PKGBUILD".to_string());
    }

    if !var_matches.is_empty() {
        if var_matches.len() > 1 {
            return Err(format!(
                "Found {} _release_sha256= assignments in PKGBUILD; expected exactly 1",
                var_matches.len()
            ));
        }
        if !sha_refs_var {
            return Err(
                "Found _release_sha256= in PKGBUILD, but no top-level sha256sums=(...) references $_release_sha256"
                    .to_string(),
            );
        }
        let (idx, replace_start, replace_end) = var_matches[0];
        let orig = &lines[idx];
        lines[idx] = format!(
            "{}_release_sha256='{normalized}'{}",
            &orig[..replace_start],
            &orig[replace_end..]
        );
        let mut out = lines.join("\n");
        if trailing_nl {
            out.push('\n');
        }
        validate_bash_syntax(&out, "PKGBUILD (rewritten)")?;
        return Ok(out);
    }

    // Pass 2: fallback to direct non-empty `sha256sums=(...)` entry outside function bodies,
    // multiline strings, and heredocs.
    let mut replaced_count = 0usize;
    let mut tracker = BashLineTracker::new();
    let mut i = 0usize;
    let mut col_offset = 0usize;
    let mut pending_col_assign_builtin: Option<AssignBuiltinState> = None;
    let mut pending_col_has_assign_prefix = false;
    while i < lines.len() {
        let (
            prev_continued,
            prev_glued,
            prev_glued_kw_or_builtin,
            seg0_assign_builtin,
            seg0_has_assign_prefix,
        ) = if col_offset == 0 {
            pending_col_assign_builtin = None;
            pending_col_has_assign_prefix = false;
            let pc = tracker.prev_line_continues_command();
            let pg = tracker.prev_line_glued_token();
            let pgk = tracker.prev_line_glued_keyword_kind();
            let pb = tracker.prev_line_assign_builtin();
            let pha = tracker.prev_line_has_assign_prefix();
            let Some(offset) = tracker.top_level_tail_offset_and_advance(&lines[i]) else {
                i += 1;
                continue;
            };
            col_offset = offset;
            let (seg0_builtin, seg0_has_assign) = if offset == 0 {
                (pb, pha)
            } else {
                (
                    tracker.tail_assign_builtin(),
                    tracker.tail_has_assign_prefix(),
                )
            };
            (pc, pg, pgk, seg0_builtin, seg0_has_assign)
        } else {
            let pha = pending_col_has_assign_prefix;
            pending_col_has_assign_prefix = false;
            (
                false,
                false,
                GluedKeywordKind::None,
                pending_col_assign_builtin.take(),
                pha,
            )
        };
        let line_orig = lines[i].clone();
        let code = strip_bash_comment_from_with_glued(
            &line_orig,
            col_offset,
            col_offset == 0 && prev_glued,
        );
        let remainder = &code[col_offset..];
        let segments = split_bash_statements(remainder);
        let mut single_line_edits: Vec<(usize, usize, String)> = Vec::new();
        let mut multiline_open: Option<(usize, ParenScanState)> = None;

        'segs: for (seg_idx, (seg_start, seg_end)) in segments.into_iter().enumerate() {
            if prev_continued && col_offset == 0 && seg_idx == 0 {
                continue;
            }
            let seg_full = &remainder[seg_start..seg_end];
            let glued_skip = if prev_glued && col_offset == 0 && seg_idx == 0 {
                scan_bash_word_end(
                    seg_full,
                    0,
                    prev_glued_kw_or_builtin == GluedKeywordKind::IdentKwOrBuiltin,
                )
            } else {
                0
            };
            let mut initial_builtin = if seg_idx == 0 {
                seg0_assign_builtin
            } else {
                None
            };
            let mut initial_has_assign_prefix = if seg_idx == 0 {
                seg0_has_assign_prefix
            } else {
                false
            };
            if prev_glued_kw_or_builtin != GluedKeywordKind::None && glued_skip > 0 {
                if glued_suffix_forms_assignment(prev_glued_kw_or_builtin, &seg_full[..glued_skip])
                {
                    initial_builtin = None;
                    initial_has_assign_prefix = true;
                } else {
                    continue;
                }
            }
            let seg = &seg_full[glued_skip..];
            for (tok_start, tok_end) in scan_leading_bash_assignments_with_state(
                seg,
                initial_builtin,
                initial_has_assign_prefix,
            )
            .assignments
            {
                let tok = &seg[tok_start..tok_end];
                check_unsupported_checksum_assignment(tok)?;
                if !tok.starts_with("sha256sums=(") {
                    continue;
                }
                let stmt_start = col_offset + seg_start + glued_skip + tok_start;
                let open_end = stmt_start + "sha256sums=(".len();
                let tok_abs_end = col_offset + seg_start + glued_skip + tok_end;
                let after_open = &code[open_end..tok_abs_end];

                let mut paren_state = ParenScanState::default();
                if let Some(close_rel) = paren_state.find_close_paren(after_open) {
                    let inside = after_open[..close_rel].trim();
                    if !inside.is_empty() {
                        let extra = split_first_bash_token(inside).1.trim();
                        let repl = if extra.is_empty() {
                            format!("'{normalized}'")
                        } else {
                            format!("'{normalized}' {extra}")
                        };
                        single_line_edits.push((open_end, open_end + close_rel, repl));
                        replaced_count += 1;
                    }
                } else {
                    multiline_open = Some((open_end, paren_state));
                    break 'segs;
                }
            }
        }

        if let Some((open_end, mut paren_state)) = multiline_open {
            let after_open = &code[open_end..];
            // Multi-line sha256sums=( ... )
            let mut end_info: Option<(usize, usize)> = None;
            let mut first_entry_line = None;
            let after_open_trimmed = after_open.trim();
            if !after_open_trimmed.is_empty() && after_open_trimmed != "\\" {
                first_entry_line = Some(i);
            }
            for (j, line_j) in lines.iter().enumerate().skip(i + 1) {
                if first_entry_line.is_none() {
                    let cj = strip_bash_comment(line_j);
                    let cj_trimmed = cj.trim();
                    if !cj_trimmed.is_empty() && cj_trimmed != "\\" && !cj_trimmed.starts_with(')')
                    {
                        first_entry_line = Some(j);
                    }
                }
                if let Some(close_pos) = paren_state.find_close_paren(line_j) {
                    end_info = Some((j, close_pos));
                    break;
                }
            }
            let Some((end_j, mut end_close_pos)) = end_info else {
                return Err("Unterminated sha256sums=(...) array in PKGBUILD".to_string());
            };
            for line_j in &lines[(i + 1)..=end_j] {
                tracker.scan_quotes_and_heredocs(line_j);
            }
            if let Some(entry_idx) = first_entry_line {
                let ensure_closed_first_entry = |first_tok: &str| -> Result<(), String> {
                    let mut entry_state = ParenScanState::default();
                    entry_state.find_close_paren(first_tok);
                    if entry_state.has_unclosed_state() || ends_with_unescaped_backslash(first_tok)
                    {
                        return Err(
                            "Unsupported multiline first entry in sha256sums=(...)".to_string()
                        );
                    }
                    Ok(())
                };
                if entry_idx == i {
                    let prefix = &line_orig[..open_end];
                    let comment = &line_orig[code.len()..];
                    let ws_before_comment = &code[code.trim_end().len()..];
                    let (first_tok, rest) = split_first_bash_token(after_open.trim());
                    ensure_closed_first_entry(first_tok)?;
                    let extra = rest.trim();
                    lines[i] = if extra.is_empty() {
                        format!("{prefix}'{normalized}'{ws_before_comment}{comment}")
                    } else {
                        format!("{prefix}'{normalized}' {extra}{ws_before_comment}{comment}")
                    };
                } else if entry_idx == end_j {
                    let orig = &lines[entry_idx];
                    let entry_indent_len = orig.len() - orig.trim_start().len();
                    let entry_indent = &orig[..entry_indent_len];
                    let close_pos = end_close_pos.min(orig.len());
                    let before_close = orig[..close_pos].trim();
                    let tail = &orig[close_pos..];
                    let tail_len = tail.len();
                    let (first_tok, rest) = split_first_bash_token(before_close);
                    ensure_closed_first_entry(first_tok)?;
                    let extra = rest.trim();
                    lines[entry_idx] = if extra.is_empty() {
                        format!("{entry_indent}'{normalized}'{tail}")
                    } else {
                        format!("{entry_indent}'{normalized}' {extra}{tail}")
                    };
                    end_close_pos = lines[entry_idx].len() - tail_len;
                } else {
                    let orig = &lines[entry_idx];
                    let c = strip_bash_comment(orig);
                    let comment = &orig[c.len()..];
                    let entry_indent_len = orig.len() - orig.trim_start().len();
                    let entry_indent = &orig[..entry_indent_len];
                    let ws_before_comment = &c[c.trim_end().len()..];
                    let (first_tok, rest) = split_first_bash_token(c.trim());
                    ensure_closed_first_entry(first_tok)?;
                    let extra = rest.trim();
                    lines[entry_idx] = if extra.is_empty() {
                        format!("{entry_indent}'{normalized}'{ws_before_comment}{comment}")
                    } else {
                        format!("{entry_indent}'{normalized}' {extra}{ws_before_comment}{comment}")
                    };
                }
                replaced_count += 1;
            }
            for (start, end, repl) in single_line_edits.into_iter().rev() {
                lines[i].replace_range(start..end, &repl);
            }
            // Continue inspecting any statements after the closing `)` on `end_j` via the
            // same loop logic using `col_offset`.
            let next_offset = end_close_pos + 1;
            let prior_builtin = tracker.multiline_assign_builtin;
            let prior_has_assign_prefix = tracker.multiline_has_assign_prefix;
            tracker.finish_top_level_tail(
                &lines[end_j],
                next_offset.min(lines[end_j].len()),
                false,
                prior_builtin,
                prior_has_assign_prefix,
                false,
            );
            let end_code =
                strip_bash_comment_from(&lines[end_j], next_offset.min(lines[end_j].len()));
            if next_offset < end_code.len() {
                i = end_j;
                col_offset = next_offset;
                pending_col_assign_builtin = prior_builtin;
                pending_col_has_assign_prefix = prior_has_assign_prefix;
                continue;
            }
            i = end_j + 1;
            col_offset = 0;
            pending_col_assign_builtin = None;
            pending_col_has_assign_prefix = false;
            continue;
        }

        for (start, end, repl) in single_line_edits.into_iter().rev() {
            lines[i].replace_range(start..end, &repl);
        }
        i += 1;
        col_offset = 0;
    }

    match replaced_count {
        0 => Err(
            "Could not find _release_sha256= or a non-empty sha256sums=(...) entry in PKGBUILD"
                .to_string(),
        ),
        1 => {
            let mut out = lines.join("\n");
            if trailing_nl {
                out.push('\n');
            }
            validate_bash_syntax(&out, "PKGBUILD (rewritten)")?;
            Ok(out)
        }
        n => Err(format!(
            "Found {n} non-empty sha256sums=(...) entries in PKGBUILD; expected exactly 1"
        )),
    }
}

/// Splits a comment-stripped bash line into `(start, end)` byte ranges separated by
/// unquoted `;`, `&&`, `||`, `&`, or `|` outside quotes and parentheses (preserving
/// redirections such as `2>&1`, `&>`, and `>|`).
pub fn split_bash_statements(code: &str) -> Vec<(usize, usize)> {
    let bytes = code.as_bytes();
    let len = bytes.len();
    let mut ranges = Vec::new();
    let mut seg_start = 0usize;
    let mut qs = BashQuoteState::default();
    let mut paren_depth = 0usize;
    let mut i = 0;
    while i < len {
        if let Some(next_i) = qs.step(bytes, i) {
            i = next_i;
            continue;
        }
        match bytes[i] {
            b'(' => paren_depth += 1,
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b';' if paren_depth == 0 => {
                ranges.push((seg_start, i));
                seg_start = i + 1;
            }
            b'&' if paren_depth == 0 => {
                let is_redir = (i > 0 && matches!(bytes[i - 1], b'>' | b'<'))
                    || (i + 1 < len && bytes[i + 1] == b'>');
                if !is_redir {
                    ranges.push((seg_start, i));
                    if i + 1 < len && bytes[i + 1] == b'&' {
                        seg_start = i + 2;
                        i += 2;
                        continue;
                    }
                    seg_start = i + 1;
                }
            }
            b'|' if paren_depth == 0 => {
                let is_clobber = i > 0 && bytes[i - 1] == b'>';
                if !is_clobber {
                    ranges.push((seg_start, i));
                    if i + 1 < len && matches!(bytes[i + 1], b'|' | b'&') {
                        seg_start = i + 2;
                        i += 2;
                        continue;
                    }
                    seg_start = i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    ranges.push((seg_start, len));
    ranges
}

fn is_bash_assignment_token(tok: &str) -> bool {
    let bytes = tok.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    let mut i = 1;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        i += 1;
    }
    if bytes.get(i) == Some(&b'[') {
        i += 1;
        let mut bracket_depth = 1usize;
        let mut qs = BashQuoteState::default();
        while i < bytes.len() && bracket_depth > 0 {
            if let Some(next_i) = qs.step(bytes, i) {
                i = next_i;
                continue;
            }
            match bytes[i] {
                b'[' => bracket_depth += 1,
                b']' => bracket_depth -= 1,
                _ => {}
            }
            i += 1;
        }
        if bracket_depth != 0 {
            return false;
        }
    }
    if bytes.get(i) == Some(&b'+') {
        i += 1;
    }
    bytes.get(i) == Some(&b'=')
}

fn scan_bash_word_end(s: &str, start: usize, allow_glued_ident_subscript: bool) -> usize {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let subscript_open_pos = if allow_glued_ident_subscript {
        let mut k = start;
        while k < len && (bytes[k].is_ascii_alphanumeric() || bytes[k] == b'_') {
            k += 1;
        }
        if bytes.get(k) == Some(&b'[') {
            Some(k)
        } else {
            None
        }
    } else if start < len && (bytes[start].is_ascii_alphabetic() || bytes[start] == b'_') {
        let mut k = start + 1;
        while k < len && (bytes[k].is_ascii_alphanumeric() || bytes[k] == b'_') {
            k += 1;
        }
        if bytes.get(k) == Some(&b'[') {
            Some(k)
        } else {
            None
        }
    } else {
        None
    };
    let mut i = start;
    let mut qs = BashQuoteState::default();
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    while i < len {
        if let Some(next_i) = qs.step(bytes, i) {
            i = next_i;
            continue;
        }
        match bytes[i] {
            b'[' if bracket_depth > 0 || subscript_open_pos == Some(i) => {
                bracket_depth += 1;
            }
            b']' if bracket_depth > 0 => {
                bracket_depth -= 1;
            }
            b'(' => paren_depth += 1,
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b' ' | b'\t' | b'\r' | b'\n' if paren_depth == 0 && bracket_depth == 0 => return i,
            _ => {}
        }
        i += 1;
    }
    len
}

fn is_bash_identifier(tok: &str) -> bool {
    let bytes = tok.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes[1..]
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'_')
}

type AssignBuiltinState = (bool, bool);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum GluedKeywordKind {
    #[default]
    None,
    IdentKwOrBuiltin,
    NonIdentKw,
}

fn glued_suffix_forms_assignment(kind: GluedKeywordKind, suffix: &str) -> bool {
    kind == GluedKeywordKind::IdentKwOrBuiltin && is_bash_assignment_token(&format!("a{suffix}"))
}

struct TailScanState {
    in_command: bool,
    assign_builtin: Option<AssignBuiltinState>,
    has_assigns: bool,
    last_was_kw_or_builtin: GluedKeywordKind,
}

struct LeadingAssignmentsScan {
    assignments: Vec<(usize, usize)>,
    in_command: bool,
    assign_builtin: Option<AssignBuiltinState>,
    last_was_kw_or_builtin: GluedKeywordKind,
}

fn scan_leading_bash_assignments_with_state(
    seg: &str,
    initial_builtin: Option<AssignBuiltinState>,
    prior_has_assign_prefix: bool,
) -> LeadingAssignmentsScan {
    let bytes = seg.as_bytes();
    let len = bytes.len();
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut in_assign_builtin = initial_builtin.is_some();
    let (mut allow_plus_flags, mut seen_double_dash) = initial_builtin.unwrap_or((false, false));
    let mut last_was_kw_or_builtin = GluedKeywordKind::None;
    while i < len {
        while i < len && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
        }
        if i >= len {
            break;
        }
        let tok_end = scan_bash_word_end(seg, i, false);
        let tok = &seg[i..tok_end];
        if out.is_empty()
            && !prior_has_assign_prefix
            && !in_assign_builtin
            && matches!(
                tok,
                "if" | "while" | "until" | "then" | "else" | "elif" | "do" | "{" | "!"
            )
        {
            last_was_kw_or_builtin = if matches!(tok, "{" | "!") {
                GluedKeywordKind::NonIdentKw
            } else {
                GluedKeywordKind::IdentKwOrBuiltin
            };
            i = tok_end;
            continue;
        }
        if !in_assign_builtin && matches!(tok, "export" | "readonly" | "declare" | "typeset") {
            in_assign_builtin = true;
            allow_plus_flags = matches!(tok, "declare" | "typeset");
            last_was_kw_or_builtin = GluedKeywordKind::IdentKwOrBuiltin;
            i = tok_end;
            continue;
        }
        if in_assign_builtin {
            if !seen_double_dash && tok == "--" {
                seen_double_dash = true;
                last_was_kw_or_builtin = GluedKeywordKind::None;
                i = tok_end;
                continue;
            }
            if !seen_double_dash
                && (tok.starts_with('-') || (allow_plus_flags && tok.starts_with('+')))
            {
                last_was_kw_or_builtin = GluedKeywordKind::None;
                i = tok_end;
                continue;
            }
            if is_bash_assignment_token(tok) {
                out.push((i, tok_end));
                last_was_kw_or_builtin = GluedKeywordKind::None;
                i = tok_end;
                continue;
            }
            if is_bash_identifier(tok) {
                last_was_kw_or_builtin = GluedKeywordKind::None;
                i = tok_end;
                continue;
            }
            return LeadingAssignmentsScan {
                assignments: out,
                in_command: true,
                assign_builtin: None,
                last_was_kw_or_builtin: GluedKeywordKind::None,
            };
        }
        if !is_bash_assignment_token(tok) {
            return LeadingAssignmentsScan {
                assignments: out,
                in_command: true,
                assign_builtin: None,
                last_was_kw_or_builtin: GluedKeywordKind::None,
            };
        }
        out.push((i, tok_end));
        last_was_kw_or_builtin = GluedKeywordKind::None;
        i = tok_end;
    }
    let final_builtin = if in_assign_builtin {
        Some((allow_plus_flags, seen_double_dash))
    } else {
        None
    };
    LeadingAssignmentsScan {
        assignments: out,
        in_command: false,
        assign_builtin: final_builtin,
        last_was_kw_or_builtin,
    }
}

fn scan_leading_bash_assignments(seg: &str) -> (Vec<(usize, usize)>, bool) {
    let scan = scan_leading_bash_assignments_with_state(seg, None, false);
    (scan.assignments, scan.in_command)
}

/// Iterates leading `NAME=VALUE` assignment tokens in a simple Bash command segment `seg`,
/// skipping leading compound-command keywords (`if`, `while`, `until`, `then`, `else`, `elif`,
/// `do`, `{`, `!`) and assignment builtins (`export`, `readonly`, `declare`, `typeset` and their
/// `-*` / `+*` flags), and stopping at the first non-assignment command word.
pub fn iter_leading_bash_assignments(seg: &str) -> Vec<(usize, usize)> {
    scan_leading_bash_assignments(seg).0
}

/// Visits every top-level leading `NAME=VALUE` assignment token in shell manifest `content`
/// outside function bodies, multiline strings/expressions, heredocs, and continued command lines.
///
/// Calls `on_assignment(line_idx, line, tok_start, tok_end)` where `&line[tok_start..tok_end]`
/// is the assignment token.
pub fn for_each_top_level_bash_assignment<F>(
    content: &str,
    mut on_assignment: F,
) -> Result<(), String>
where
    F: FnMut(usize, &str, usize, usize) -> Result<(), String>,
{
    let mut tracker = BashLineTracker::new();
    for (idx, line) in content.lines().enumerate() {
        let prev_continues_cmd = tracker.prev_line_continues_command();
        let prev_glued = tracker.prev_line_glued_token();
        let prev_glued_kw_or_builtin = tracker.prev_line_glued_keyword_kind();
        let prev_assign_builtin = tracker.prev_line_assign_builtin();
        let prev_has_assign_prefix = tracker.prev_line_has_assign_prefix();
        let Some(col_offset) = tracker.top_level_tail_offset_and_advance(line) else {
            continue;
        };
        let (seg0_assign_builtin, seg0_has_assign_prefix) = if col_offset == 0 {
            (prev_assign_builtin, prev_has_assign_prefix)
        } else {
            (
                tracker.tail_assign_builtin(),
                tracker.tail_has_assign_prefix(),
            )
        };
        let code =
            strip_bash_comment_from_with_glued(line, col_offset, col_offset == 0 && prev_glued);
        let remainder = &code[col_offset..];
        for (seg_idx, (seg_start, seg_end)) in
            split_bash_statements(remainder).into_iter().enumerate()
        {
            if prev_continues_cmd && col_offset == 0 && seg_idx == 0 {
                continue;
            }
            let seg_full = &remainder[seg_start..seg_end];
            let glued_skip = if prev_glued && col_offset == 0 && seg_idx == 0 {
                scan_bash_word_end(
                    seg_full,
                    0,
                    prev_glued_kw_or_builtin == GluedKeywordKind::IdentKwOrBuiltin,
                )
            } else {
                0
            };
            let mut initial_builtin = if seg_idx == 0 {
                seg0_assign_builtin
            } else {
                None
            };
            let mut initial_has_assign_prefix = if seg_idx == 0 {
                seg0_has_assign_prefix
            } else {
                false
            };
            if prev_glued_kw_or_builtin != GluedKeywordKind::None && glued_skip > 0 {
                if glued_suffix_forms_assignment(prev_glued_kw_or_builtin, &seg_full[..glued_skip])
                {
                    initial_builtin = None;
                    initial_has_assign_prefix = true;
                } else {
                    continue;
                }
            }
            let seg = &seg_full[glued_skip..];
            for (tok_start, tok_end) in scan_leading_bash_assignments_with_state(
                seg,
                initial_builtin,
                initial_has_assign_prefix,
            )
            .assignments
            {
                let abs_start = col_offset + seg_start + glued_skip + tok_start;
                let abs_end = col_offset + seg_start + glued_skip + tok_end;
                on_assignment(idx, line, abs_start, abs_end)?;
            }
        }
    }
    Ok(())
}

fn split_first_bash_token(s: &str) -> (&str, &str) {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut qs = BashQuoteState::default();
    let mut paren_depth = 0usize;
    let mut i = 0;
    while i < len {
        if let Some(next_i) = qs.step(bytes, i) {
            i = next_i;
            continue;
        }
        match bytes[i] {
            b'(' => paren_depth += 1,
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b' ' | b'\t' | b'&' | b'|' | b';' if paren_depth == 0 => return (&s[..i], &s[i..]),
            _ => {}
        }
        i += 1;
    }
    (s, "")
}

/// Updates the release tarball SHA-256 checksum in the `PKGBUILD` file at `pkgbuild_path`.
pub fn update_pkgbuild_sha256(
    pkgbuild_path: &Path,
    sha256: &str,
    dry_run: bool,
) -> Result<bool, String> {
    let original = crate::read_regular_to_string_nofollow(pkgbuild_path)
        .map_err(|e| format!("Cannot read '{}': {e}", pkgbuild_path.display()))?;
    let rewritten = rewrite_pkgbuild_sha256(&original, sha256)?;
    let changed = rewritten != original;
    if !dry_run && changed {
        crate::atomic_write_bytes(pkgbuild_path, rewritten.as_bytes(), None)
            .map_err(|e| format!("Cannot write '{}': {e}", pkgbuild_path.display()))?;
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sha256_hex;
    use std::fs;

    const SAMPLE_HASH_A: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const SAMPLE_HASH_B: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

    const SAMPLE_PKGBUILD_VAR: &str = "\
pkgname=ucc-rusted
pkgver=1.0.0
pkgrel=1
_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'
if [[ -n ${UCC_SOURCE_DIR:-} ]]; then
  source=()
  sha256sums=()
else
  source=(\"$pkgname-$pkgver.tar.gz::$url/archive/refs/tags/v$pkgver.tar.gz\")
  sha256sums=(\"${UCC_TARBALL_SHA256:-$_release_sha256}\")
fi
prepare() {
  true
}
";

    const SAMPLE_PKGBUILD_SKIP: &str = "\
pkgname=ucc-rusted
pkgver=1.0.0
pkgrel=1
if [[ -n ${UCC_SOURCE_DIR:-} ]]; then
  source=()
  sha256sums=()
else
  source=(\"$pkgname-$pkgver.tar.gz::$url/archive/refs/tags/v$pkgver.tar.gz\")
  sha256sums=('SKIP')
fi
";

    #[test]
    fn parse_release_args_handles_flags_and_rejects_conflicts() {
        let parsed = parse_release_args(&["1.2.0".into(), "--dry-run".into()]).unwrap();
        assert_eq!(parsed.version, "1.2.0");
        assert!(parsed.dry_run);
        assert!(parsed.checksum.is_none());

        let with_hash =
            parse_release_args(&["1.2.0".into(), "--sha256".into(), SAMPLE_HASH_A.into()]).unwrap();
        assert_eq!(
            with_hash.checksum,
            Some(ReleaseChecksumSource::Digest(SAMPLE_HASH_A.to_string()))
        );

        assert!(parse_release_args(&[
            "1.2.0".into(),
            "--tarball".into(),
            "a.tar.gz".into(),
            "--sha256".into(),
            SAMPLE_HASH_A.into(),
        ])
        .is_err());
    }

    #[test]
    fn rewrite_pkgbuild_updates_release_var_and_direct_sha256sums() {
        let updated = rewrite_pkgbuild_sha256(SAMPLE_PKGBUILD_VAR, SAMPLE_HASH_A).unwrap();
        assert!(updated.contains(&format!("_release_sha256='{SAMPLE_HASH_A}'")));

        let upper = SAMPLE_HASH_B.to_ascii_uppercase();
        let updated2 = rewrite_pkgbuild_sha256(&updated, &upper).unwrap();
        assert!(updated2.contains(&format!("_release_sha256='{SAMPLE_HASH_B}'")));

        let direct = rewrite_pkgbuild_sha256(SAMPLE_PKGBUILD_SKIP, SAMPLE_HASH_A).unwrap();
        assert!(direct.contains(&format!("sha256sums=('{SAMPLE_HASH_A}')")));
    }

    #[test]
    fn rewrite_pkgbuild_rejects_invalid_hash_duplicates_and_syntax_errors() {
        assert!(rewrite_pkgbuild_sha256(SAMPLE_PKGBUILD_VAR, "SKIP").is_err());
        assert!(rewrite_pkgbuild_sha256(SAMPLE_PKGBUILD_VAR, "deadbeef").is_err());
        assert!(rewrite_pkgbuild_sha256("pkgname=ucc\nsha256sums=()\n", SAMPLE_HASH_A).is_err());
        let broken_bash = "pkgname=ucc\nif [[ -n x ]]; then\n  sha256sums=('SKIP')\n";
        assert!(rewrite_pkgbuild_sha256(broken_bash, SAMPLE_HASH_A).is_err());
    }

    #[test]
    fn compute_file_sha256_and_update_pkgbuild_work_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let tarball = dir.path().join("ucc-1.2.0.tar.gz");
        fs::write(&tarball, b"release payload").unwrap();
        let digest = compute_file_sha256(&tarball).unwrap();
        assert_eq!(digest, sha256_hex(b"release payload"));

        let pkgbuild = dir.path().join("PKGBUILD");
        fs::write(&pkgbuild, SAMPLE_PKGBUILD_VAR).unwrap();
        assert!(update_pkgbuild_sha256(&pkgbuild, &digest, true).unwrap());
        assert!(fs::read_to_string(&pkgbuild)
            .unwrap()
            .contains("00000000000000000000000000000000"));
        assert!(update_pkgbuild_sha256(&pkgbuild, &digest, false).unwrap());
        assert!(!update_pkgbuild_sha256(&pkgbuild, &digest, false).unwrap());
    }
    #[test]
    fn rewrite_pkgbuild_multiline_sha256sums_and_func_end_comment() {
        let valid_sha = "a".repeat(64);
        let pk_var = "pkgver=1.2.0\nbuild() {\n  _release_sha256='ignored'\n} # end build\n_release_sha256='SKIP'\nsha256sums=(\n  \"${UCC_TARBALL_SHA256:-$_release_sha256}\"\n  'SKIP'\n)\n";
        let out = rewrite_pkgbuild_sha256(pk_var, &valid_sha).expect("multiline var ref");
        assert!(out.contains(&format!("_release_sha256='{valid_sha}'")));
        assert!(out.contains("  _release_sha256='ignored'"));

        let pk_close = "pkgver=1.2.0\nsha256sums=(\n  'SKIP')\n";
        let out2 =
            rewrite_pkgbuild_sha256(pk_close, &valid_sha).expect("close paren on entry line");
        assert!(out2.contains(&format!("  '{valid_sha}')")));

        let pk_dup =
            "_release_sha256='a'\n_release_sha256='b'\nsha256sums=(\"$_release_sha256\")\n";
        assert!(rewrite_pkgbuild_sha256(pk_dup, &valid_sha).is_err());

        let pk_orphan = "_release_sha256='SKIP'\nsha256sums=('SKIP')\n";
        assert!(rewrite_pkgbuild_sha256(pk_orphan, &valid_sha).is_err());

        assert!(validate_bash_syntax("pkgver=1.2.0\n", "test").is_ok());
        assert!(validate_bash_syntax("if then fi\n", "test").is_err());
    }

    #[test]
    fn strip_bash_comment_handles_word_delimiters_and_preserves_param_len() {
        assert_eq!(strip_bash_comment("sha256sums=(# comment"), "sha256sums=(");
        assert_eq!(
            strip_bash_comment("build() {# comment"),
            "build() {# comment"
        );
        assert!(!is_top_level_func_start("build() {# comment"));
        assert_eq!(strip_bash_comment("build() { # comment"), "build() { ");
        assert!(is_top_level_func_start("build() { # comment"));
        assert_eq!(strip_bash_comment("echo {#foo"), "echo {#foo");
        assert_eq!(strip_bash_comment("echo ${#arr[@]}"), "echo ${#arr[@]}");
        assert_eq!(
            strip_bash_comment("echo ${#arr[@]} # len"),
            "echo ${#arr[@]} "
        );
        assert_eq!(strip_bash_comment("echo ${#var} # tail"), "echo ${#var} ");
        assert_eq!(strip_bash_comment("echo ${#var}"), "echo ${#var}");

        let pk = "pkgver=1.2.0\nbuild() { # comment\n  _release_sha256='ignored'\n}\nsha256sums=(# comment\n 'SKIP'\n)\n";
        let out = rewrite_pkgbuild_sha256(pk, SAMPLE_HASH_A).expect("comment after (");
        assert!(out.contains(&format!(" '{SAMPLE_HASH_A}'\n")));
        assert!(out.contains("sha256sums=(# comment\n"));
    }

    #[test]
    fn rewrite_pkgbuild_pass1_requires_real_var_expansion_inside_sha256sums() {
        // Single-quoted literal '$_release_sha256' does not expand the variable.
        let pk_sq = "_release_sha256='SKIP'\nsha256sums=('$_release_sha256')\n";
        assert!(rewrite_pkgbuild_sha256(pk_sq, SAMPLE_HASH_A).is_err());

        // Longer variable name prefix "$_release_sha256_alt" is a different variable.
        let pk_prefix = "_release_sha256='SKIP'\nsha256sums=(\"$_release_sha256_alt\")\n";
        assert!(rewrite_pkgbuild_sha256(pk_prefix, SAMPLE_HASH_A).is_err());

        // Expansion after closing `)` on the same line is outside sha256sums=(...).
        let pk_after = "_release_sha256='SKIP'\nsha256sums=('SKIP'); echo \"$_release_sha256\"\n";
        assert!(rewrite_pkgbuild_sha256(pk_after, SAMPLE_HASH_A).is_err());

        // Real braced expansion inside sha256sums=(...) is accepted.
        let pk_ok = "_release_sha256='SKIP'\nsha256sums=(\"${_release_sha256}\")\n";
        let out = rewrite_pkgbuild_sha256(pk_ok, SAMPLE_HASH_A).expect("real braced expansion");
        assert!(out.contains(&format!("_release_sha256='{SAMPLE_HASH_A}'")));
    }

    #[test]
    fn r4_04_is_top_level_func_start_supports_function_keyword_without_parens() {
        assert!(is_top_level_func_start("function build {"));
        assert!(!is_top_level_func_start("function build{ # comment"));
        assert!(is_top_level_func_start("function build { # comment"));
        assert!(is_top_level_func_start("function\tpackage_ucc-rusted {"));
        assert!(is_top_level_func_start("function build() {"));
        assert!(!is_top_level_func_start("  function build {"));
        assert!(!is_top_level_func_start("function {"));
        assert!(!is_top_level_func_start("function_helper {"));
        assert!(!is_top_level_func_start("function a b {"));

        let pk = "pkgver=1.2.0\nfunction build {\n  _release_sha256='ignored'\n}\n_release_sha256='SKIP'\nsha256sums=(\"$_release_sha256\")\n";
        let out = rewrite_pkgbuild_sha256(pk, SAMPLE_HASH_A).expect("function build { skipped");
        assert!(out.contains(&format!("_release_sha256='{SAMPLE_HASH_A}'")));
        assert!(out.contains("  _release_sha256='ignored'"));
    }

    #[test]
    fn r4_04_rewrite_pkgbuild_pass1_preserves_semicolon_chained_assignments() {
        let pk = "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'; pkgrel=1 # keep\nsha256sums=(\"$_release_sha256\")\n";
        let out = rewrite_pkgbuild_sha256(pk, SAMPLE_HASH_A).expect("preserve trailing ; pkgrel=1");
        assert!(
            out.contains(&format!(
                "_release_sha256='{SAMPLE_HASH_A}'; pkgrel=1 # keep\n"
            )),
            "expected trailing `; pkgrel=1 # keep` preserved, got:\n{out}"
        );

        let pk_leading =
            "pkgrel=1; _release_sha256='old;semi'; sha256sums=(\"$_release_sha256\")\n";
        let out2 = rewrite_pkgbuild_sha256(pk_leading, SAMPLE_HASH_B)
            .expect("preserve leading and trailing ; statements");
        assert_eq!(
            out2,
            format!(
                "pkgrel=1; _release_sha256='{SAMPLE_HASH_B}'; sha256sums=(\"$_release_sha256\")\n"
            )
        );

        let pk_dup_same_line =
            "_release_sha256='a'; _release_sha256='b'\nsha256sums=(\"$_release_sha256\")\n";
        assert!(rewrite_pkgbuild_sha256(pk_dup_same_line, SAMPLE_HASH_A).is_err());
    }

    #[test]
    fn r10_04_validate_bash_syntax_large_input_with_syntax_error_does_not_deadlock() {
        let mut large_valid = String::with_capacity(140 * 1024);
        for i in 0..3000 {
            large_valid.push_str(&format!(
                "var_{i}='value_{i}_padding_padding_padding_padding'\n"
            ));
        }
        assert!(large_valid.len() > 128 * 1024);
        validate_bash_syntax(&large_valid, "large_valid").expect("large valid script must pass");

        // Syntax error near the start followed by > 128 KiB of payload to exercise BrokenPipe / pipe concurrency.
        let mut large_broken = String::from("if then fi\n");
        large_broken.push_str(&large_valid);
        let err = validate_bash_syntax(&large_broken, "large_broken")
            .expect_err("large broken script must fail without deadlocking");
        assert!(
            err.contains("`bash -n` syntax check failed"),
            "expected bash syntax error, got: {err}"
        );
    }

    #[test]
    fn r4_01_pass2_handles_multi_statement_sha256sums_lines() {
        // Duplicate sha256sums on the same line must be detected and rejected.
        let dup_same_line = "pkgver=1.2.0\nsha256sums=('SKIP'); sha256sums=('SKIP')\n";
        let err = rewrite_pkgbuild_sha256(dup_same_line, SAMPLE_HASH_A)
            .expect_err("duplicate sha256sums on same line must fail");
        assert!(err.contains("Found 2"), "unexpected error: {err}");

        // `source=(...); sha256sums=('SKIP')` on a single line must rewrite sha256sums while preserving source.
        let source_and_sha =
            "pkgver=1.2.0\nsource=('ucc-1.2.0.tar.gz'); sha256sums=('SKIP') # keep\n";
        let out = rewrite_pkgbuild_sha256(source_and_sha, SAMPLE_HASH_A)
            .expect("source + sha256sums on same line must succeed");
        assert_eq!(
            out,
            format!("pkgver=1.2.0\nsource=('ucc-1.2.0.tar.gz'); sha256sums=('{SAMPLE_HASH_A}') # keep\n")
        );

        // Empty sha256sums=() followed by non-empty sha256sums=('SKIP') on the same line.
        let empty_then_skip = "pkgver=1.2.0\nsha256sums=(); sha256sums=('SKIP')\n";
        let out2 = rewrite_pkgbuild_sha256(empty_then_skip, SAMPLE_HASH_B)
            .expect("empty then non-empty sha256sums must succeed");
        assert_eq!(
            out2,
            format!("pkgver=1.2.0\nsha256sums=(); sha256sums=('{SAMPLE_HASH_B}')\n")
        );

        // Multi-line sha256sums=(...) starting after `source=(...);`.
        let multi_after_source = "pkgver=1.2.0\nsource=('a.tar.gz'); sha256sums=(\n  'SKIP'\n)\n";
        let out3 = rewrite_pkgbuild_sha256(multi_after_source, SAMPLE_HASH_A)
            .expect("multiline sha256sums after source must succeed");
        assert_eq!(
            out3,
            format!("pkgver=1.2.0\nsource=('a.tar.gz'); sha256sums=(\n  '{SAMPLE_HASH_A}'\n)\n")
        );

        // Multi-line sha256sums followed by another sha256sums on closing line must fail.
        let multi_dup = "pkgver=1.2.0\nsha256sums=(\n  'SKIP'\n); sha256sums=('SKIP')\n";
        let err2 = rewrite_pkgbuild_sha256(multi_dup, SAMPLE_HASH_A)
            .expect_err("multiline + trailing sha256sums must fail");
        assert!(err2.contains("Found 2"), "unexpected error: {err2}");
    }

    #[test]
    fn r4_02_pass1_preserves_trailing_tokens_and_commands_after_release_sha256() {
        let with_space_assign =
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000' pkgrel=1\nsha256sums=(\"$_release_sha256\")\n";
        let out = rewrite_pkgbuild_sha256(with_space_assign, SAMPLE_HASH_A)
            .expect("space-separated trailing assignment must be preserved");
        assert_eq!(
            out,
            format!(
                "_release_sha256='{SAMPLE_HASH_A}' pkgrel=1\nsha256sums=(\"$_release_sha256\")\n"
            )
        );

        let with_and_cmd =
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000' && pkgrel=1\nsha256sums=(\"$_release_sha256\")\n";
        let out2 = rewrite_pkgbuild_sha256(with_and_cmd, SAMPLE_HASH_B)
            .expect("&& trailing command must be preserved");
        assert_eq!(
            out2,
            format!("_release_sha256='{SAMPLE_HASH_B}' && pkgrel=1\nsha256sums=(\"$_release_sha256\")\n")
        );

        let with_tight_and = "_release_sha256='old'&&pkgrel=1\nsha256sums=(\"$_release_sha256\")\n";
        let out3 = rewrite_pkgbuild_sha256(with_tight_and, SAMPLE_HASH_A)
            .expect("unspaced && trailing command must be preserved");
        assert_eq!(
            out3,
            format!(
                "_release_sha256='{SAMPLE_HASH_A}'&&pkgrel=1\nsha256sums=(\"$_release_sha256\")\n"
            )
        );
    }

    #[test]
    fn r6_bash_line_tracker_handles_arithmetic_ansi_sq_func_brace_and_heredoc_closing_brace() {
        // R6-01: `<<` inside `$(( ... ))` and `(( ... ))` must NOT start a heredoc.
        let mut t = BashLineTracker::new();
        assert!(t.is_top_level_statement_and_advance("mask=$((1 << 4))"));
        assert!(t.is_top_level_statement_and_advance("_release_sha256='SKIP'"));
        assert!(t.is_top_level_statement_and_advance("if (( flags & (1 << 2) )); then"));
        assert!(t.is_top_level_statement_and_advance("  pkgrel=1"));
        assert!(t.is_top_level_statement_and_advance("fi"));
        // Nested parens with adjacent `)))` in arithmetic:
        assert!(t.is_top_level_statement_and_advance("if (( flags & (1 << 2))); then"));
        assert!(t.is_top_level_statement_and_advance("  pkgrel=2"));

        // R6-02: ANSI-C single-quoted `$'don\'t'` must not desync quote state.
        let mut t2 = BashLineTracker::new();
        assert!(t2.is_top_level_statement_and_advance("note=$'don\\'t'"));
        assert!(t2.is_top_level_statement_and_advance("_release_sha256='SKIP'"));
        // Escaped backslash right before closing quote:
        assert!(t2.is_top_level_statement_and_advance("slash=$'a\\\\'"));
        assert!(t2.is_top_level_statement_and_advance("pkgrel=1"));
        // Multiline ANSI-C string:
        assert!(t2.is_top_level_statement_and_advance("multi=$'line1\\'"));
        assert!(!t2.is_top_level_statement_and_advance("_release_sha256='inside'"));
        assert!(!t2.is_top_level_statement_and_advance("end'"));
        assert!(t2.is_top_level_statement_and_advance("pkgrel=2"));

        // R6-04: `func()\n{ local x=${foo}` must stay in_func until real closing `}`.
        let mut t3 = BashLineTracker::new();
        assert!(!t3.is_top_level_statement_and_advance("helper()"));
        assert!(!t3.is_top_level_statement_and_advance("{ local x=${foo}"));
        assert!(!t3.is_top_level_statement_and_advance("  _release_sha256='ignored'"));
        assert!(!t3.is_top_level_statement_and_advance("}"));
        assert!(t3.is_top_level_statement_and_advance("_release_sha256='real'"));

        // Single-line `func()\n{ local x=${foo}; }` DOES close on the same line.
        let mut t4 = BashLineTracker::new();
        assert!(!t4.is_top_level_statement_and_advance("helper()"));
        assert!(!t4.is_top_level_statement_and_advance("{ local x=${foo}; }"));
        assert!(t4.is_top_level_statement_and_advance("_release_sha256='real'"));

        // Heredoc containing `}` in column 0 inside a function must not prematurely close function.
        let pk_heredoc = "\
pkgver=1.2.0
build()
{ local x=${foo}
  cat <<'EOF'
}
EOF
  _release_sha256='ignored_in_func'
}
mask=$((1 << 4))
note=$'don\\'t'
_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'
sha256sums=(\"$_release_sha256\")
";
        let out = rewrite_pkgbuild_sha256(pk_heredoc, SAMPLE_HASH_A).expect(
            "heredoc with col-0 brace, multiline func brace, arith shift, and ANSI-C quote",
        );
        assert!(out.contains("  _release_sha256='ignored_in_func'\n"));
        assert!(out.contains(&format!("\n_release_sha256='{SAMPLE_HASH_A}'\n")));
    }

    #[test]
    fn r4_01_splits_logical_pipe_background_and_space_chained_assignments() {
        // Duplicate `_release_sha256` separated by `&&` must fail closed.
        let dup_and =
            "_release_sha256='a' && _release_sha256='b'\nsha256sums=(\"$_release_sha256\")\n";
        let err = rewrite_pkgbuild_sha256(dup_and, SAMPLE_HASH_A)
            .expect_err("duplicate _release_sha256 separated by && must fail");
        assert!(err.contains("Found 2"), "unexpected error: {err}");

        // Duplicate `_release_sha256` separated by space in same simple command must fail closed.
        let dup_space =
            "_release_sha256='a' _release_sha256='b'\nsha256sums=(\"$_release_sha256\")\n";
        let err2 = rewrite_pkgbuild_sha256(dup_space, SAMPLE_HASH_A)
            .expect_err("duplicate _release_sha256 separated by space must fail");
        assert!(err2.contains("Found 2"), "unexpected error: {err2}");

        // Duplicate `sha256sums` separated by `&&` must fail closed.
        let dup_sha_and = "pkgver=1.2.0\nsha256sums=('SKIP') && sha256sums=('OLD')\n";
        let err3 = rewrite_pkgbuild_sha256(dup_sha_and, SAMPLE_HASH_A)
            .expect_err("duplicate sha256sums separated by && must fail");
        assert!(err3.contains("Found 2"), "unexpected error: {err3}");

        // `pkgrel=1 && sha256sums=('SKIP')` must be found and rewritten while preserving `pkgrel=1 &&`.
        let and_sha = "pkgver=1.2.0\npkgrel=1 && sha256sums=('SKIP')\n";
        let out = rewrite_pkgbuild_sha256(and_sha, SAMPLE_HASH_A)
            .expect("pkgrel=1 && sha256sums=('SKIP') must succeed");
        assert_eq!(
            out,
            format!("pkgver=1.2.0\npkgrel=1 && sha256sums=('{SAMPLE_HASH_A}')\n")
        );

        // `pkgrel=1 sha256sums=('SKIP')` (space-chained assignment) must be rewritten.
        let space_sha = "pkgver=1.2.0\npkgrel=1 sha256sums=('SKIP')\n";
        let out2 = rewrite_pkgbuild_sha256(space_sha, SAMPLE_HASH_B)
            .expect("space-chained sha256sums must succeed");
        assert_eq!(
            out2,
            format!("pkgver=1.2.0\npkgrel=1 sha256sums=('{SAMPLE_HASH_B}')\n")
        );

        // Non-assignment command stops assignment scanning (`echo _release_sha256='arg'` is NOT an assignment).
        let echo_arg = "echo _release_sha256='arg'\n_release_sha256='old'\nsha256sums=(\"$_release_sha256\")\n";
        let out3 = rewrite_pkgbuild_sha256(echo_arg, SAMPLE_HASH_A)
            .expect("argument to echo must not count as duplicate assignment");
        assert!(out3.contains("echo _release_sha256='arg'\n"));
        assert!(out3.contains(&format!("\n_release_sha256='{SAMPLE_HASH_A}'\n")));
    }

    #[test]
    fn r4_02_processes_tail_after_multiline_sha256sums_closing_paren() {
        // Pass 1: `); _release_sha256='stale'` after multiline `sha256sums=(...)` must be caught as duplicate.
        let pass1_tail_dup = "\
_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'
sha256sums=(
  \"$_release_sha256\"
); _release_sha256='stale'
";
        let err = rewrite_pkgbuild_sha256(pass1_tail_dup, SAMPLE_HASH_A)
            .expect_err("trailing _release_sha256 after multiline sha256sums close must fail");
        assert!(err.contains("Found 2"), "unexpected error: {err}");

        // Pass 2: `); sha256sums=(\n  'SECOND'\n)` after multiline `sha256sums=(...)` must be caught as duplicate.
        let pass2_tail_dup = "\
pkgver=1.2.0
sha256sums=(
  'FIRST'
); sha256sums=(
  'SECOND'
)
";
        let err2 = rewrite_pkgbuild_sha256(pass2_tail_dup, SAMPLE_HASH_A)
            .expect_err("second multiline sha256sums on closing line must fail as duplicate");
        assert!(err2.contains("Found 2"), "unexpected error: {err2}");

        // Pass 2: empty first multiline array followed by a second multiline array on the closing line.
        let pass2_empty_then_multi = "\
pkgver=1.2.0
sha256sums=(
); sha256sums=(
  'SECOND'
)
";
        let out = rewrite_pkgbuild_sha256(pass2_empty_then_multi, SAMPLE_HASH_B)
            .expect("empty multiline array followed by non-empty multiline array must succeed");
        assert_eq!(
            out,
            format!("pkgver=1.2.0\nsha256sums=(\n); sha256sums=(\n  '{SAMPLE_HASH_B}'\n)\n")
        );
    }

    #[test]
    fn r10_07_compute_file_sha256_rejects_directory_via_open_regular_file_nonblock() {
        let dir = tempfile::tempdir().unwrap();
        let err = compute_file_sha256(dir.path())
            .expect_err("directory path must be rejected by compute_file_sha256");
        assert!(
            err.contains("not a regular file"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn f2_r4_01_nested_subshell_does_not_leak_arith_state_into_comments_or_heredocs() {
        let pk = "\
((true); true)
# don't break
_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'
sha256sums=(\"$_release_sha256\")
cat <<'EOF'
_release_sha256='inside_heredoc'
EOF
";
        let out = rewrite_pkgbuild_sha256(pk, SAMPLE_HASH_A)
            .expect("nested subshell must not break subsequent comment or heredoc");
        assert!(out.contains(&format!("\n_release_sha256='{SAMPLE_HASH_A}'\n")));
        assert!(out.contains("_release_sha256='inside_heredoc'\n"));
    }

    #[test]
    fn f2_r4_02_generalized_function_headers_with_inline_code_and_param_expansion() {
        // Form 1: `build() { local x=1` (multiline body starting on header line)
        let pk1 = "\
build() { local x=1
  _release_sha256='inside'
}
_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'
sha256sums=(\"$_release_sha256\")
";
        let out1 = rewrite_pkgbuild_sha256(pk1, SAMPLE_HASH_A)
            .expect("build() { local x=1 must enter function body");
        assert!(out1.contains("  _release_sha256='inside'\n"));
        assert!(out1.contains(&format!("\n_release_sha256='{SAMPLE_HASH_A}'\n")));

        // Form 2: `build() { true; _release_sha256='inside'; }` (single-line function)
        let pk2 = "\
build() { true; _release_sha256='inside'; }
_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'
sha256sums=(\"$_release_sha256\")
";
        let out2 = rewrite_pkgbuild_sha256(pk2, SAMPLE_HASH_B)
            .expect("single-line function must skip body and exit function on same line");
        assert!(out2.contains("build() { true; _release_sha256='inside'; }\n"));
        assert!(out2.contains(&format!("\n_release_sha256='{SAMPLE_HASH_B}'\n")));

        // Form 3: `function build { local x=${foo}` (brace inside ${foo} must not close function)
        let pk3 = "\
function build { local x=${foo}
  _release_sha256='inside'
}
_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'
sha256sums=(\"$_release_sha256\")
";
        let out3 = rewrite_pkgbuild_sha256(pk3, SAMPLE_HASH_A)
            .expect("function build { local x=${foo} must remain inside function until }");
        assert!(out3.contains("  _release_sha256='inside'\n"));
        assert!(out3.contains(&format!("\n_release_sha256='{SAMPLE_HASH_A}'\n")));
    }

    #[test]
    fn f2_r4_03_nested_parens_inside_sha256sums_pass1_and_pass2() {
        // Pass 1: command substitution $(true) before "$_release_sha256" must not terminate paren search.
        let pk1 = "\
_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'
sha256sums=($(true) \"$_release_sha256\")
";
        let out1 = rewrite_pkgbuild_sha256(pk1, SAMPLE_HASH_A)
            .expect("Pass 1 must track paren depth across $(true)");
        assert!(out1.contains(&format!("_release_sha256='{SAMPLE_HASH_A}'\n")));

        // Pass 2: command substitution $(echo SKIP) with internal space must be replaced as one token.
        let pk2 = "pkgver=1.2.0\nsha256sums=($(echo SKIP) 'SECOND')\n";
        let out2 = rewrite_pkgbuild_sha256(pk2, SAMPLE_HASH_B)
            .expect("Pass 2 must track paren depth in split_first_bash_token");
        assert_eq!(
            out2,
            format!("pkgver=1.2.0\nsha256sums=('{SAMPLE_HASH_B}' 'SECOND')\n")
        );
        validate_bash_syntax(&out2, "f2_r4_03_pass2")
            .expect("rewritten PKGBUILD must be valid bash");
    }

    #[test]
    fn f2_r4_04_compound_keywords_and_assignment_builtins() {
        // Duplicate via `if true; then _release_sha256='stale'; fi`
        let dup_if = "\
_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'
if true; then _release_sha256='stale'; fi
sha256sums=(\"$_release_sha256\")
";
        let err1 = rewrite_pkgbuild_sha256(dup_if, SAMPLE_HASH_A)
            .expect_err("duplicate _release_sha256 after `then` must fail");
        assert!(err1.contains("Found 2"), "unexpected error: {err1}");

        // Duplicate via `export _release_sha256='stale'`
        let dup_export = "\
_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'
export _release_sha256='stale'
sha256sums=(\"$_release_sha256\")
";
        let err2 = rewrite_pkgbuild_sha256(dup_export, SAMPLE_HASH_A)
            .expect_err("duplicate _release_sha256 via export must fail");
        assert!(err2.contains("Found 2"), "unexpected error: {err2}");

        // Duplicate via `declare -a sha256sums=('OLD')`
        let dup_declare = "\
pkgver=1.2.0
sha256sums=('SKIP')
declare -a sha256sums=('OLD')
";
        let err3 = rewrite_pkgbuild_sha256(dup_declare, SAMPLE_HASH_A)
            .expect_err("duplicate sha256sums via declare -a must fail");
        assert!(err3.contains("Found 2"), "unexpected error: {err3}");

        // Positive: `if ...; then sha256sums=('SKIP'); fi`
        let pos_if =
            "pkgver=1.2.0\nif [[ -n ${UCC_USE_TARBALL:-1} ]]; then sha256sums=('SKIP'); fi\n";
        let out = rewrite_pkgbuild_sha256(pos_if, SAMPLE_HASH_B)
            .expect("sha256sums after `then` must be rewritten");
        assert_eq!(
            out,
            format!(
                "pkgver=1.2.0\nif [[ -n ${{UCC_USE_TARBALL:-1}} ]]; then sha256sums=('{SAMPLE_HASH_B}'); fi\n"
            )
        );
    }

    #[test]
    fn f2_r4_05_hash_after_open_brace_is_not_a_comment() {
        let pk = "\
echo {#foo 'bar
_release_sha256='inside'
'
_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'
sha256sums=(\"$_release_sha256\")
";
        let out = rewrite_pkgbuild_sha256(pk, SAMPLE_HASH_A)
            .expect("echo {#foo 'bar must keep single-quote tracking active");
        assert!(out.contains("_release_sha256='inside'\n"));
        assert!(out.contains(&format!("\n_release_sha256='{SAMPLE_HASH_A}'\n")));
    }

    #[test]
    fn f2_r4_06_top_level_statements_after_multiline_quote_close_on_same_line() {
        // Pass 1: `_release_sha256='stale'` after closing multiline quote must be caught as duplicate.
        let pk_dup = "\
_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'
msg='line1
line2'; _release_sha256='stale'
sha256sums=(\"$_release_sha256\")
";
        let err = rewrite_pkgbuild_sha256(pk_dup, SAMPLE_HASH_A)
            .expect_err("trailing _release_sha256 after multiline quote close must fail");
        assert!(err.contains("Found 2"), "unexpected error: {err}");

        // Pass 2: `sha256sums=('SKIP')` after closing multiline quote must be rewritten.
        let pk_pass2 = "\
pkgver=1.2.0
msg='line1
line2'; sha256sums=('SKIP')
";
        let out = rewrite_pkgbuild_sha256(pk_pass2, SAMPLE_HASH_B)
            .expect("sha256sums after multiline quote close must be rewritten");
        assert_eq!(
            out,
            format!("pkgver=1.2.0\nmsg='line1\nline2'; sha256sums=('{SAMPLE_HASH_B}')\n")
        );
    }

    #[test]
    fn r4_01_multiline_quote_tail_skips_glued_word_and_command_args() {
        // Glued word after closing multiline quote must not be treated as a new assignment.
        let glued = "\
_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'
foo='a
b'_release_sha256='c'
sha256sums=(\"$_release_sha256\")
";
        let out_glued = rewrite_pkgbuild_sha256(glued, SAMPLE_HASH_A)
            .expect("glued tail after multiline quote must not trigger duplicate");
        assert!(out_glued.contains("b'_release_sha256='c'\n"));
        assert!(out_glued.contains(&format!("_release_sha256='{SAMPLE_HASH_A}'\n")));

        // Command argument after closing multiline quote must not be treated as a new assignment.
        let echo_var = "\
_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'
echo 'a
b' _release_sha256='c'
sha256sums=(\"$_release_sha256\")
";
        let out_echo_var = rewrite_pkgbuild_sha256(echo_var, SAMPLE_HASH_A)
            .expect("command arg after multiline quote must not trigger duplicate");
        assert!(out_echo_var.contains("b' _release_sha256='c'\n"));
        assert!(out_echo_var.contains(&format!("_release_sha256='{SAMPLE_HASH_A}'\n")));

        // Pass 2: command arg after multiline quote must not be rewritten (and tracker skips tail without `;`).
        let echo_arr = "\
pkgver=1.2.0
echo 'a
b' sha256sums='arg'
sha256sums=('SKIP')
";
        let out_echo_arr = rewrite_pkgbuild_sha256(echo_arr, SAMPLE_HASH_B)
            .expect("sha256sums arg to echo after multiline quote must be ignored");
        assert!(out_echo_arr.contains("b' sha256sums='arg'\n"));
        assert!(out_echo_arr.contains(&format!("sha256sums=('{SAMPLE_HASH_B}')\n")));
        let mut t = BashLineTracker::new();
        assert_eq!(t.top_level_tail_offset_and_advance("echo 'a"), Some(0));
        assert_eq!(
            t.top_level_tail_offset_and_advance("b' sha256sums=('arg')"),
            None
        );

        // Statement after `;` following multiline quote close must still be detected.
        let semi_dup = "\
_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'
msg='a
b'; _release_sha256='stale'
sha256sums=(\"$_release_sha256\")
";
        let err = rewrite_pkgbuild_sha256(semi_dup, SAMPLE_HASH_A).expect_err(
            "statement after `;` on multiline quote close must still fail as duplicate",
        );
        assert!(err.contains("Found 2"), "unexpected error: {err}");
    }

    #[test]
    fn r4_02_function_close_tails_redirects_and_subshell_braces() {
        // Form 1: same-line closed function with trailing statement after `;`.
        let same_line_tail = "\
_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'
helper() { true; }; _release_sha256='stale'
sha256sums=(\"$_release_sha256\")
";
        let err1 = rewrite_pkgbuild_sha256(same_line_tail, SAMPLE_HASH_A)
            .expect_err("trailing _release_sha256 after same-line closed function must fail");
        assert!(err1.contains("Found 2"), "unexpected error: {err1}");

        // Form 2: multiline function closing with trailing statement `}; _release_sha256='stale'`.
        let multiline_tail = "\
_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'
helper() {
  true
}; _release_sha256='stale'
sha256sums=(\"$_release_sha256\")
";
        let err2 = rewrite_pkgbuild_sha256(multiline_tail, SAMPLE_HASH_A)
            .expect_err("trailing _release_sha256 after `};` must fail");
        assert!(err2.contains("Found 2"), "unexpected error: {err2}");

        // Form 3: multiline function closing with redirect `} >/dev/null` must exit function body.
        let multiline_redir = "\
helper() {
  _release_sha256='inside'
} >/dev/null
_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'
sha256sums=(\"$_release_sha256\")
";
        let out3 = rewrite_pkgbuild_sha256(multiline_redir, SAMPLE_HASH_A)
            .expect("`} >/dev/null` must close function body so next line is top-level");
        assert!(out3.contains("  _release_sha256='inside'\n"));
        assert!(out3.contains(&format!("\n_release_sha256='{SAMPLE_HASH_A}'\n")));

        // Form 4: subshell `)` before `}` and `(` before `{` in single-line function.
        let subshell_fn = "\
helper() { ( { true; } ) }
_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'
sha256sums=(\"$_release_sha256\")
";
        let out4 = rewrite_pkgbuild_sha256(subshell_fn, SAMPLE_HASH_B)
            .expect("single-line function with nested `(` / `)` around `{ ... }` must close");
        assert!(out4.contains(&format!("\n_release_sha256='{SAMPLE_HASH_B}'\n")));
    }

    #[test]
    fn r4_03_plus_flags_if_while_until_and_fail_closed_mutations() {
        // `declare +r` and `if` leading keyword must detect duplicates.
        let dup_declare_plus = "\
_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'
declare +r _release_sha256='stale'
sha256sums=(\"$_release_sha256\")
";
        let err_decl = rewrite_pkgbuild_sha256(dup_declare_plus, SAMPLE_HASH_A)
            .expect_err("declare +r duplicate must fail");
        assert!(err_decl.contains("Found 2"), "unexpected error: {err_decl}");

        let dup_if = "\
_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'
if _release_sha256='stale'; then true; fi
sha256sums=(\"$_release_sha256\")
";
        let err_if = rewrite_pkgbuild_sha256(dup_if, SAMPLE_HASH_A)
            .expect_err("if leading assignment duplicate must fail");
        assert!(err_if.contains("Found 2"), "unexpected error: {err_if}");

        // Fail-closed mutations: += and [...]
        for bad in [
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n_release_sha256+='x'\nsha256sums=(\"$_release_sha256\")\n",
            "_release_sha256[0]='0000000000000000000000000000000000000000000000000000000000000000'\nsha256sums=(\"$_release_sha256\")\n",
            "pkgver=1.2.0\nsha256sums=('SKIP')\nsha256sums+=('extra')\n",
            "pkgver=1.2.0\nsha256sums=('SKIP')\nsha256sums[0]='override'\n",
        ] {
            let err = rewrite_pkgbuild_sha256(bad, SAMPLE_HASH_A)
                .expect_err("unsupported += / [...] checksum mutation must fail closed");
            assert!(
                err.contains("Unsupported checksum mutation"),
                "unexpected error: {err}"
            );
        }
    }

    #[test]
    fn r4_04_nested_dq_inside_param_expansion_and_cmd_subst() {
        let pk = "\
msg1=\"${var:-\"don't\"}\" # trailing comment
msg2=\"$(echo \"don't\")\" # another comment
_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'
sha256sums=(\"$_release_sha256\")
";
        assert_eq!(
            strip_bash_comment("msg1=\"${var:-\"don't\"}\" # trailing comment"),
            "msg1=\"${var:-\"don't\"}\" "
        );
        assert_eq!(
            strip_bash_comment("msg2=\"$(echo \"don't\")\" # another comment"),
            "msg2=\"$(echo \"don't\")\" "
        );
        let out = rewrite_pkgbuild_sha256(pk, SAMPLE_HASH_A)
            .expect("nested quotes inside ${...} and $(...) must not leak quote state");
        assert!(out.contains(&format!("\n_release_sha256='{SAMPLE_HASH_A}'\n")));
    }

    #[test]
    fn r4_05_multiline_sha256sums_preserves_paren_and_quote_state_across_lines() {
        // Pass 1: multiline single-quoted string with `)` inside sha256sums=(...) before $_release_sha256
        let pass1_pk = "\
_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'
sha256sums=(
  'line1
  )'
  \"$_release_sha256\"
)
";
        let out1 = rewrite_pkgbuild_sha256(pass1_pk, SAMPLE_HASH_A)
            .expect("Pass 1 must keep quote state across multiline sha256sums");
        assert!(out1.contains(&format!("_release_sha256='{SAMPLE_HASH_A}'\n")));

        // Pass 2: multiline $(...) inside sha256sums=(...) must not close on inner `)`
        let pass2_pk = "\
pkgver=1.2.0
sha256sums=(
  'SKIP'
  $(
    echo extra
  )
)
";
        let out2 = rewrite_pkgbuild_sha256(pass2_pk, SAMPLE_HASH_B)
            .expect("Pass 2 must track paren_depth across multiline sha256sums");
        assert!(out2.contains(&format!("  '{SAMPLE_HASH_B}'\n")));
    }
    #[test]
    fn r7_r4_01_nested_dq_across_all_bash_scanners() {
        // 1. scan_bash_word_end: nested `"a b"` inside `${var:-"a b"}` must not split the word
        //    so trailing `_release_sha256='stale'` is still detected as a duplicate.
        let dup_word = concat!(
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "foo=\"${var:-\"a b\"}\" _release_sha256='stale'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let err_dup = rewrite_pkgbuild_sha256(dup_word, SAMPLE_HASH_A)
            .expect_err("duplicate _release_sha256 after nested dq assignment must fail");
        assert!(err_dup.contains("Found 2"), "unexpected error: {err_dup}");

        // 2. split_bash_statements: `; _release_sha256='fake'` inside `${var:-"..."}` must not
        //    split into a separate statement or produce a false match.
        let no_false_split = concat!(
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "msg=\"${var:-\"a; _release_sha256='fake'\"}\"\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out_no_split = rewrite_pkgbuild_sha256(no_false_split, SAMPLE_HASH_A)
            .expect("nested dq with `;` inside ${...} must not cause false duplicate");
        assert!(out_no_split.contains(&format!("_release_sha256='{SAMPLE_HASH_A}'\n")));
        assert!(out_no_split.contains("msg=\"${var:-\"a; _release_sha256='fake'\"}\"\n"));

        // 3. ParenScanState + split_first_bash_token: `)` inside `${A:-")"}` must not close
        //    `sha256sums=(...)` before `"$_release_sha256"`.
        let nested_paren = concat!(
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"${A:-\")\"}\" \"$_release_sha256\")\n",
        );
        let out_paren = rewrite_pkgbuild_sha256(nested_paren, SAMPLE_HASH_B)
            .expect("nested dq `)` inside ${A:-\")\"} must not prematurely close sha256sums");
        assert!(out_paren.contains(&format!("_release_sha256='{SAMPLE_HASH_B}'\n")));
        assert_eq!(
            split_first_bash_token("\"${var:-\"a b\"}\" 'second'"),
            ("\"${var:-\"a b\"}\"", " 'second'")
        );

        // 4. brace_group_closes_on_line: `; }` inside `${var:-"; }"}` must not close `build()`.
        let nested_brace = concat!(
            "build() { x=\"${var:-\"; }\"}\"\n",
            "  _release_sha256='inside'\n",
            "}\n",
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out_brace = rewrite_pkgbuild_sha256(nested_brace, SAMPLE_HASH_A)
            .expect("nested dq `; }` inside ${...} must not prematurely close function body");
        assert!(out_brace.contains("  _release_sha256='inside'\n"));
        assert!(out_brace.contains(&format!("\n_release_sha256='{SAMPLE_HASH_A}'\n")));
    }

    #[test]
    fn r7_r4_02_cmd_subst_param_exp_and_comments_in_dq() {
        let single_line = concat!(
            "msg=\"$(echo ${var:-(})\"\n",
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out1 = rewrite_pkgbuild_sha256(single_line, SAMPLE_HASH_A)
            .expect("`(` inside ${var:-(} within $(...) must not leak paren_depth");
        assert!(out1.contains(&format!("_release_sha256='{SAMPLE_HASH_A}'\n")));

        let multiline_comment = concat!(
            "msg=\"$(\n",
            "  echo hi # don't\n",
            ")\"\n",
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out2 = rewrite_pkgbuild_sha256(multiline_comment, SAMPLE_HASH_B)
            .expect("apostrophe inside `#` comment within multiline $(...) must not leak quote");
        assert!(out2.contains(&format!("_release_sha256='{SAMPLE_HASH_B}'\n")));
    }

    #[test]
    fn r7_r4_03_r10_01_stateful_multiline_sha256sums_var_expansion() {
        // Counterexample 1: multiline double-quoted string closes on line 2, followed by
        // single-quoted `'$_release_sha256'` which is NOT expanded -> must fail closed.
        let fail_case = concat!(
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\n",
            "  \"line1\n",
            "  line2\" '$_release_sha256'\n",
            ")\n",
        );
        let err = rewrite_pkgbuild_sha256(fail_case, SAMPLE_HASH_A)
            .expect_err("single-quoted '$_release_sha256' after multiline dq must fail closed");
        assert!(
            err.contains("no top-level sha256sums=(...) references $_release_sha256"),
            "unexpected error: {err}"
        );

        // Counterexample 2: multiline single-quoted string closes on line 2, followed by
        // double-quoted `"$_release_sha256"` which IS expanded -> must succeed.
        let ok_case = concat!(
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\n",
            "  'line1\n",
            "  line2' \"$_release_sha256\"\n",
            ")\n",
        );
        let out = rewrite_pkgbuild_sha256(ok_case, SAMPLE_HASH_A)
            .expect("double-quoted $_release_sha256 after multiline sq must succeed");
        assert!(out.contains(&format!("_release_sha256='{SAMPLE_HASH_A}'\n")));
    }

    #[test]
    fn r7_r4_04_reject_scalar_sha256sums_and_array_release_sha256() {
        for bad in [
            "pkgver=1.2.0\nsha256sums='SKIP'\n",
            "pkgver=1.2.0\n_release_sha256=('0000000000000000000000000000000000000000000000000000000000000000')\nsha256sums=(\"$_release_sha256\")\n",
        ] {
            let err = rewrite_pkgbuild_sha256(bad, SAMPLE_HASH_A)
                .expect_err("scalar sha256sums= or array _release_sha256=(...) must fail closed");
            assert!(
                err.contains("Unsupported checksum mutation"),
                "unexpected error: {err}"
            );
        }
    }

    #[test]
    fn r7_r4_05_reject_multiline_first_entry_in_sha256sums() {
        let multiline_next_line = concat!(
            "pkgver=1.2.0\n",
            "sha256sums=(\n",
            "  'line1\n",
            "  line2'\n",
            "  'extra'\n",
            ")\n",
        );
        let err1 = rewrite_pkgbuild_sha256(multiline_next_line, SAMPLE_HASH_A)
            .expect_err("multiline first entry in sha256sums must fail closed");
        assert_eq!(
            err1,
            "Unsupported multiline first entry in sha256sums=(...)"
        );

        let multiline_same_line = concat!(
            "pkgver=1.2.0\n",
            "sha256sums=('line1\n",
            "  line2'\n",
            ")\n",
        );
        let err2 = rewrite_pkgbuild_sha256(multiline_same_line, SAMPLE_HASH_A)
            .expect_err("multiline first entry on opening sha256sums line must fail closed");
        assert_eq!(
            err2,
            "Unsupported multiline first entry in sha256sums=(...)"
        );
    }

    #[test]
    fn r8_r4_01_param_exp_in_paren_scan_state_and_multiline_first_entry() {
        let paren_in_param_exp = concat!(
            "sha256sums=(${A:-(} 'SKIP')\n",
            "_release_sha256='stale'\n",
            "echo \"$_release_sha256\"\n",
        );
        let err1 = rewrite_pkgbuild_sha256(paren_in_param_exp, SAMPLE_HASH_A)
            .expect_err("`(` inside ${A:-(} must not leak paren_depth and swallow _release_sha256");
        assert!(
            err1.contains("no top-level sha256sums=(...) references $_release_sha256"),
            "unexpected error: {err1}"
        );

        let multiline_param_exp = concat!(
            "pkgver=1.2.0\n",
            "sha256sums=(\n",
            "  ${VAR:-\n",
            "  SKIP\n",
            "}\n",
            ")\n",
        );
        let err2 = rewrite_pkgbuild_sha256(multiline_param_exp, SAMPLE_HASH_A)
            .expect_err("multiline ${VAR:-...} first entry in sha256sums must fail closed");
        assert_eq!(
            err2,
            "Unsupported multiline first entry in sha256sums=(...)"
        );
    }

    #[test]
    fn r8_r4_02_param_exp_in_cmd_subst_handles_single_quotes() {
        let quoted_brace = concat!(
            "msg=\"$(echo ${var:-'a}b'})\"\n",
            "_release_sha256='stale'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out = rewrite_pkgbuild_sha256(quoted_brace, SAMPLE_HASH_A).expect(
            "single-quoted `}` inside $(echo ${var:-'a}b'}) must not prematurely close ParamExp",
        );
        assert!(out.contains(&format!("_release_sha256='{SAMPLE_HASH_A}'\n")));

        let quoted_var_in_param = concat!(
            "_release_sha256='stale'\n",
            "sha256sums=(\"$(echo ${var:-'$_release_sha256'})\")\n",
        );
        let err = rewrite_pkgbuild_sha256(quoted_var_in_param, SAMPLE_HASH_B).expect_err(
            "single-quoted '$_release_sha256' inside $(echo ${var:-...}) is not expanded",
        );
        assert!(
            err.contains("no top-level sha256sums=(...) references $_release_sha256"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn r8_r4_03_reject_backslash_line_continuation_in_checksums() {
        let var_cont = concat!(
            "_release_sha256=\\\n",
            "'0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let err1 = rewrite_pkgbuild_sha256(var_cont, SAMPLE_HASH_A)
            .expect_err("backslash line continuation in _release_sha256= must fail closed");
        assert!(
            err1.contains("Unsupported multiline _release_sha256="),
            "unexpected error: {err1}"
        );

        let arr_cont = concat!(
            "pkgver=1.2.0\n",
            "sha256sums=(\n",
            "  foo\\\n",
            "bar\n",
            ")\n",
        );
        let err2 = rewrite_pkgbuild_sha256(arr_cont, SAMPLE_HASH_A)
            .expect_err("backslash line continuation in sha256sums first entry must fail closed");
        assert_eq!(
            err2,
            "Unsupported multiline first entry in sha256sums=(...)"
        );
    }

    #[test]
    fn r8_r4_04_reject_spaced_subscript_sha256sums_assignment() {
        let spaced_subscript = concat!(
            "pkgver=1.2.0\n",
            "sha256sums=('0000000000000000000000000000000000000000000000000000000000000000')\n",
            "sha256sums[0 + 0]='override'\n",
        );
        let err = rewrite_pkgbuild_sha256(spaced_subscript, SAMPLE_HASH_A).expect_err(
            "sha256sums[0 + 0]='override' must be detected as unsupported checksum mutation",
        );
        assert!(
            err.contains("Unsupported checksum mutation"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn r8_r10_02_complex_quoted_subscripts_in_leading_assignments() {
        let nested_dq_subscript = concat!(
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "arr[\"${x:-\"]\"}\"]=1 _release_sha256='stale'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let err1 = rewrite_pkgbuild_sha256(nested_dq_subscript, SAMPLE_HASH_A)
            .expect_err("duplicate _release_sha256 after nested-dq subscript assignment must fail");
        assert!(
            err1.contains("Found 2 _release_sha256="),
            "unexpected error: {err1}"
        );

        let ansi_sq_subscript = concat!(
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "arr[$'a\\'b']=1 _release_sha256='stale'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let err2 = rewrite_pkgbuild_sha256(ansi_sq_subscript, SAMPLE_HASH_A)
            .expect_err("duplicate _release_sha256 after ansi-sq subscript assignment must fail");
        assert!(
            err2.contains("Found 2 _release_sha256="),
            "unexpected error: {err2}"
        );
    }

    #[test]
    fn r9_r4_01_multiline_param_exp_and_arith_in_tracker() {
        // 1. Closing `}` of multiline `${VAR:-\n}` at column 0 inside a function must not
        //    prematurely close `in_func`.
        let func_param = concat!(
            "build() {\n",
            "  x=${VAR:-\n",
            "}\n",
            "  _release_sha256='fake_inside_func'\n",
            "}\n",
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out = rewrite_pkgbuild_sha256(func_param, SAMPLE_HASH_A)
            .expect("column-0 `}` closing `${VAR:-` inside function must not exit in_func");
        assert!(out.contains("  _release_sha256='fake_inside_func'\n"));
        assert!(out.contains(&format!("\n_release_sha256='{SAMPLE_HASH_A}'\n")));

        // 2. Assignments inside multiline `${...}` or `$((...))` are not top-level, while
        //    statements after closing `};` or `));` ARE top-level.
        let multiline_param_and_arith = concat!(
            "x=${VAR:-\n",
            "_release_sha256='fake_in_param'\n",
            "}; _release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "n=$(( 1 +\n",
            "_release_sha256=0\n",
            "))\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out2 = rewrite_pkgbuild_sha256(multiline_param_and_arith, SAMPLE_HASH_B)
            .expect("multiline ${...} and $((...)) must not yield false top-level matches");
        assert!(out2.contains("_release_sha256='fake_in_param'\n"));
        assert!(out2.contains(&format!("}}; _release_sha256='{SAMPLE_HASH_B}'\n")));
    }

    #[test]
    fn r9_r4_03_nested_cmd_subst_inside_unquoted_param_exp() {
        // `}` inside `$(echo })` must not prematurely close `${A:-...}`.
        let nested_cmd = concat!(
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(${A:-$(echo })} \"$_release_sha256\")\n",
        );
        let out = rewrite_pkgbuild_sha256(nested_cmd, SAMPLE_HASH_A)
            .expect("`}` inside $(echo }) inside ${A:-...} must not close param expansion");
        assert!(out.contains(&format!("_release_sha256='{SAMPLE_HASH_A}'\n")));

        // Single-line function with `${A:-$(echo })}` must still close on the outer `}`.
        let one_line_func = concat!(
            "helper() { x=${A:-$(echo })}; }; _release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out2 = rewrite_pkgbuild_sha256(one_line_func, SAMPLE_HASH_B)
            .expect("single-line func with ${A:-$(echo })} must close on outer brace");
        assert!(out2.contains(&format!("}}; _release_sha256='{SAMPLE_HASH_B}'\n")));
    }

    #[test]
    fn r9_r4_02_bash_scanners_track_unquoted_param_exp() {
        // 1. strip_bash_comment_from: `#` inside `${A:- #not_comment}` is not a comment.
        let comment_case = concat!(
            "x=${A:- #not_comment}; _release_sha256='stale'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out1 = rewrite_pkgbuild_sha256(comment_case, SAMPLE_HASH_A)
            .expect("`#` inside unquoted ${A:- #not_comment} must not strip trailing assignment");
        assert!(out1.contains(&format!(
            "x=${{A:- #not_comment}}; _release_sha256='{SAMPLE_HASH_A}'\n"
        )));

        // 2. scan_bash_word_end + ParenScanState: `)` inside `${A:-)}` must not close array.
        let rparen_case = concat!(
            "_release_sha256='stale'\n",
            "sha256sums=(${A:-)} \"$_release_sha256\")\n",
        );
        let out2 = rewrite_pkgbuild_sha256(rparen_case, SAMPLE_HASH_A)
            .expect("`)` inside ${A:-)} must not prematurely close sha256sums=(...)");
        assert!(out2.contains(&format!("_release_sha256='{SAMPLE_HASH_A}'\n")));

        // 3. split_first_bash_token: space inside `${A:-a b}` must not split the first entry.
        let space_case = "sha256sums=(${A:-a b} 'SECOND')\n";
        let out3 = rewrite_pkgbuild_sha256(space_case, SAMPLE_HASH_A)
            .expect("space inside ${A:-a b} must stay part of the first array token");
        assert_eq!(out3, format!("sha256sums=('{SAMPLE_HASH_A}' 'SECOND')\n"));

        // 4. split_bash_statements: `;` inside `${A:-; ...}` must not split into a new statement.
        let semi_case = concat!(
            "x=${A:-; _release_sha256='fake'}\n",
            "_release_sha256='stale'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out4 = rewrite_pkgbuild_sha256(semi_case, SAMPLE_HASH_A)
            .expect("`;` inside ${A:-; ...} must not create a fake _release_sha256= assignment");
        assert!(out4.contains("x=${A:-; _release_sha256='fake'}\n"));
        assert!(out4.contains(&format!("\n_release_sha256='{SAMPLE_HASH_A}'\n")));

        // 5. scan_bash_word_end + is_bash_assignment_token: `]` inside `arr[${x:-]}]=1`.
        let bracket_case = concat!(
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "arr[${x:-]}]=1 _release_sha256='stale'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let err5 = rewrite_pkgbuild_sha256(bracket_case, SAMPLE_HASH_A)
            .expect_err("duplicate _release_sha256= after arr[${x:-]}]=1 must be detected");
        assert!(
            err5.contains("Found 2 _release_sha256="),
            "unexpected error: {err5}"
        );
    }

    #[test]
    fn r9_r6_01_r6_02_line_continuation_in_tracker_and_pkgbuild_sha256() {
        // 1. BashLineTracker tracks `prev_line_continued` after closing multiline quote/expr
        //    with trailing `\`, but NOT inside unclosed quotes or comments.
        let mut t = BashLineTracker::new();
        assert_eq!(t.top_level_tail_offset_and_advance("echo \"a"), Some(0));
        assert!(!t.prev_line_continued());
        assert_eq!(t.top_level_tail_offset_and_advance("b\" \\"), None);
        assert!(t.prev_line_continued());
        assert_eq!(t.top_level_tail_offset_and_advance("\"c\""), Some(0));
        assert!(!t.prev_line_continued());

        // Unclosed quote ending with `\` must NOT set prev_line_continued.
        assert_eq!(
            t.top_level_tail_offset_and_advance("msg='hello \\"),
            Some(0)
        );
        assert!(!t.prev_line_continued());
        assert_eq!(
            t.top_level_tail_offset_and_advance("world'; pkgver=1.2.0"),
            Some(7)
        );
        assert!(!t.prev_line_continued());

        // Comment ending with `\` must NOT set prev_line_continued.
        assert_eq!(
            t.top_level_tail_offset_and_advance("foo # comment \\"),
            Some(0)
        );
        assert!(!t.prev_line_continued());

        // 2. Pass 1: `echo \\\n_release_sha256='arg'` is ignored, while
        //    `echo \\\n  arg; _release_sha256='old'` rewrites the second segment.
        let pass1_cont = concat!(
            "echo \\\n",
            "_release_sha256='arg'\n",
            "echo \\\n",
            "  arg; _release_sha256='old'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out1 = rewrite_pkgbuild_sha256(pass1_cont, SAMPLE_HASH_A)
            .expect("Pass 1 must skip continued first segment and rewrite second segment");
        assert!(out1.contains("echo \\\n_release_sha256='arg'\n"));
        assert!(out1.contains(&format!("  arg; _release_sha256='{SAMPLE_HASH_A}'\n")));

        // 3. Pass 2: `echo \\\nsha256sums='arg'` is ignored (not flagged as unsupported mutation),
        //    while `echo \\\n  arg; sha256sums=('old')` rewrites the second segment.
        let pass2_cont = concat!(
            "echo \\\n",
            "sha256sums='arg'\n",
            "echo \\\n",
            "  arg; sha256sums=('old')\n",
        );
        let out2 = rewrite_pkgbuild_sha256(pass2_cont, SAMPLE_HASH_B)
            .expect("Pass 2 must skip continued first segment and rewrite second segment");
        assert!(out2.contains("echo \\\nsha256sums='arg'\n"));
        assert!(out2.contains(&format!("  arg; sha256sums=('{SAMPLE_HASH_B}')\n")));
    }

    #[test]
    fn r10_r4_01_r6_01_continuation_command_vs_assignment_and_multiline_array() {
        // 1. `true && \`, `pkgname=ucc; \`, `pkgrel=1 \`, `export \`, `declare -a \`
        //    set `prev_line_continued` (unsafe insert) but NOT `prev_line_continues_command`.
        for line in [
            "true && \\",
            "pkgname=ucc; \\",
            "pkgrel=1 \\",
            "export \\",
            "declare -a \\",
            "\\",
        ] {
            let mut t = BashLineTracker::new();
            assert_eq!(t.top_level_tail_offset_and_advance(line), Some(0));
            assert!(
                t.prev_line_continued(),
                "expected prev_line_continued=true for {line:?}"
            );
            assert!(
                !t.prev_line_continues_command(),
                "expected prev_line_continues_command=false for {line:?}"
            );
        }

        // 2. Non-assignment commands set `prev_line_continues_command`; glued assignments
        //    set `prev_line_glued_token` without marking the whole next segment as a command.
        for line in ["echo foo \\", "cat \\", "foo\\"] {
            let mut t = BashLineTracker::new();
            assert_eq!(t.top_level_tail_offset_and_advance(line), Some(0));
            assert!(t.prev_line_continued());
            assert!(
                t.prev_line_continues_command(),
                "expected prev_line_continues_command=true for {line:?}"
            );
        }
        let mut t_glued_assign = BashLineTracker::new();
        assert_eq!(
            t_glued_assign.top_level_tail_offset_and_advance("pkgrel=1\\"),
            Some(0)
        );
        assert!(t_glued_assign.prev_line_continued());
        assert!(!t_glued_assign.prev_line_continues_command());
        assert!(t_glued_assign.prev_line_glued_token());

        // 3. `echo "a\nb" \` continues a command, whereas `sha256sums=(\n 'SKIP'\n) \`
        //    closes a leading assignment so the next line is a fresh assignment position.
        let mut t_cmd = BashLineTracker::new();
        assert_eq!(t_cmd.top_level_tail_offset_and_advance("echo \"a"), Some(0));
        assert_eq!(t_cmd.top_level_tail_offset_and_advance("b\" \\"), None);
        assert!(t_cmd.prev_line_continued());
        assert!(t_cmd.prev_line_continues_command());

        let mut t_arr = BashLineTracker::new();
        assert_eq!(
            t_arr.top_level_tail_offset_and_advance("sha256sums=("),
            Some(0)
        );
        assert_eq!(t_arr.top_level_tail_offset_and_advance("  'SKIP'"), None);
        assert_eq!(t_arr.top_level_tail_offset_and_advance(") \\"), None);
        assert!(t_arr.prev_line_continued());
        assert!(!t_arr.prev_line_continues_command());

        // 4. `pkgrel=1 \\n_release_sha256='stale'` must be detected as a duplicate assignment.
        let dup_var = concat!(
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "pkgrel=1 \\\n",
            "_release_sha256='stale'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let err_var = rewrite_pkgbuild_sha256(dup_var, SAMPLE_HASH_A)
            .expect_err("duplicate _release_sha256= after `pkgrel=1 \\` must be detected");
        assert!(
            err_var.contains("Found 2 _release_sha256="),
            "unexpected error: {err_var}"
        );

        // 5. `sha256sums=(\n 'SKIP'\n) \\\nsha256sums=('STALE')` must be detected as duplicate.
        let dup_arr = concat!(
            "sha256sums=(\n",
            "  'SKIP'\n",
            ") \\\n",
            "sha256sums=('STALE')\n",
        );
        let err_arr = rewrite_pkgbuild_sha256(dup_arr, SAMPLE_HASH_A)
            .expect_err("duplicate sha256sums= after multiline array + `\\` must be detected");
        assert!(
            err_arr.contains("Found 2 non-empty sha256sums="),
            "unexpected error: {err_arr}"
        );

        // 6. Glued token `foo\\\n_release_sha256=1` is NOT a top-level assignment.
        let glued = concat!(
            "foo\\\n",
            "_release_sha256=1\n",
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out_glued = rewrite_pkgbuild_sha256(glued, SAMPLE_HASH_A)
            .expect("glued token continuation must not create a false _release_sha256=");
        assert!(out_glued.contains(&format!("\n_release_sha256='{SAMPLE_HASH_A}'\n")));
    }

    #[test]
    fn r10_r4_02_func_header_with_trailing_backslash_enters_func_body() {
        for header in ["build() \\", "function build \\", "function build() \\"] {
            let pkgbuild = format!(
                concat!(
                    "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
                    "sha256sums=(\"$_release_sha256\")\n",
                    "{header}\n",
                    "{{\n",
                    "  _release_sha256='inside'\n",
                    "}}\n",
                ),
                header = header,
            );
            let out = rewrite_pkgbuild_sha256(&pkgbuild, SAMPLE_HASH_A)
                .unwrap_or_else(|e| panic!("header {header:?} must enter function body: {e}"));
            assert!(out.contains(&format!("_release_sha256='{SAMPLE_HASH_A}'\n")));
            assert!(out.contains("  _release_sha256='inside'\n"));
        }
    }

    #[test]
    fn r10_r6_02_operator_continuation_sets_prev_line_continued_without_command_skip() {
        for line in [
            "pkgver=1.0.0; false &&",
            "pkgver=1.0.0; false ||",
            "pkgver=1.0.0; echo hi |",
            "pkgver=1.0.0; echo hi |&",
            "pkgver=1.0.0; false && # trailing comment",
        ] {
            let mut t = BashLineTracker::new();
            assert_eq!(t.top_level_tail_offset_and_advance(line), Some(0));
            assert!(
                t.prev_line_continued(),
                "operator continuation must set prev_line_continued for {line:?}"
            );
            assert!(
                !t.prev_line_continues_command(),
                "operator continuation must not set prev_line_continues_command for {line:?}"
            );
        }

        // Clobber redirect `>|`, escaped `\|`, background `&`, and comments must NOT trigger.
        for line in [
            "echo hi >|",
            "echo hi \\|",
            "echo hi \\&&",
            "echo hi &",
            "echo hi # &&",
            "echo \"hi |\"",
        ] {
            assert!(
                !ends_with_bash_continuation_operator(strip_bash_comment(line)),
                "unexpected operator continuation for {line:?}"
            );
        }
    }

    #[test]
    fn r10_02_for_each_top_level_bash_assignment_handles_continuations() {
        let script = concat!(
            "true && \\\n",
            "pkgver=9.9.9\n",
            "pkgname=ucc; \\\n",
            "pkgrel=2\n",
            "echo \\\n",
            "  epoch=99\n",
            "export \\\n",
            "  epoch=3\n",
        );
        let mut found = Vec::new();
        for_each_top_level_bash_assignment(script, |_idx, line, start, end| {
            found.push(line[start..end].to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(
            found,
            vec!["pkgver=9.9.9", "pkgname=ucc", "pkgrel=2", "epoch=3"]
        );
    }

    #[test]
    fn r11_r4_01_assign_builtin_state_preserved_across_line_continuations() {
        let declare_arr = concat!(
            "pkgname=ucc-rusted\n",
            "declare \\\n",
            "  -a sha256sums=('SKIP')\n",
        );
        let out_arr = rewrite_pkgbuild_sha256(declare_arr, SAMPLE_HASH_A)
            .expect("declare + backslash + -a sha256sums must be rewritten");
        assert!(out_arr.contains(&format!("  -a sha256sums=('{SAMPLE_HASH_A}')\n")));

        let declare_plus = concat!(
            "pkgname=ucc-rusted\n",
            "declare \\\n",
            "  +i \\\n",
            "  sha256sums=('SKIP')\n",
        );
        let out_plus = rewrite_pkgbuild_sha256(declare_plus, SAMPLE_HASH_B)
            .expect("declare + backslash + +i + sha256sums must be rewritten");
        assert!(out_plus.contains(&format!("  sha256sums=('{SAMPLE_HASH_B}')\n")));

        let export_var = concat!(
            "export \\\n",
            "  foo \\\n",
            "  _release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out_var = rewrite_pkgbuild_sha256(export_var, SAMPLE_HASH_A)
            .expect("export + backslash + ident + _release_sha256 must be rewritten");
        assert!(out_var.contains(&format!("  _release_sha256='{SAMPLE_HASH_A}'\n")));

        // After `--`, `-a` is no longer a builtin flag so subsequent tokens are not assignments.
        let mut found = Vec::new();
        for_each_top_level_bash_assignment(
            "export \\\n  -- \\\n  -a epoch=9\n",
            |_idx, line, start, end| {
                found.push(line[start..end].to_string());
                Ok(())
            },
        )
        .unwrap();
        assert!(
            found.is_empty(),
            "expected no assignments after `-- -a`, got {found:?}"
        );

        let mut tracker = BashLineTracker::new();
        assert_eq!(
            tracker.top_level_tail_offset_and_advance("declare \\"),
            Some(0)
        );
        assert_eq!(tracker.prev_line_assign_builtin(), Some((true, false)));
        assert_eq!(
            tracker.top_level_tail_offset_and_advance("  -- \\"),
            Some(0)
        );
        assert_eq!(tracker.prev_line_assign_builtin(), Some((true, true)));
        assert_eq!(
            tracker.top_level_tail_offset_and_advance("  foo=1"),
            Some(0)
        );
        assert_eq!(tracker.prev_line_assign_builtin(), None);
    }

    #[test]
    fn r11_r4_02_multiline_quote_and_array_close_preserves_space_separated_assignment() {
        let after_array = concat!("source=(\n", "  'foo.tar.gz'\n", ") sha256sums=('SKIP')\n",);
        let out_arr = rewrite_pkgbuild_sha256(after_array, SAMPLE_HASH_A)
            .expect("space-separated sha256sums after multiline array must be rewritten");
        assert!(out_arr.contains(&format!(") sha256sums=('{SAMPLE_HASH_A}')\n")));

        let after_quote = concat!(
            "x='a\n",
            "b' _release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out_quote = rewrite_pkgbuild_sha256(after_quote, SAMPLE_HASH_A)
            .expect("space-separated _release_sha256 after multiline quote must be rewritten");
        assert!(out_quote.contains(&format!("b' _release_sha256='{SAMPLE_HASH_A}'\n")));

        let after_glued = concat!(
            "x='a\n",
            "b'foo _release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out_glued = rewrite_pkgbuild_sha256(after_glued, SAMPLE_HASH_B)
            .expect("glued word then space-separated _release_sha256 must be rewritten");
        assert!(out_glued.contains(&format!("b'foo _release_sha256='{SAMPLE_HASH_B}'\n")));

        // Command after closing quote or glued word + `;echo` must NOT treat args as assignments.
        let mut found = Vec::new();
        for_each_top_level_bash_assignment(
            concat!(
                "x='a\n",
                "b' echo epoch=1\n",
                "echo 'a\n",
                "b' epoch=2\n",
                "x='a\n",
                "b'foo;echo epoch=3\n",
            ),
            |_idx, line, start, end| {
                found.push(line[start..end].to_string());
                Ok(())
            },
        )
        .unwrap();
        assert!(
            !found.iter().any(|t| t.starts_with("epoch=")),
            "command arguments after multiline quote must not be parsed as assignments: {found:?}"
        );

        // Closing line offset must be >= 1 so is_top_level_statement_and_advance stays false.
        let mut t = BashLineTracker::new();
        assert!(t.is_top_level_statement_and_advance("source=("));
        assert!(!t.is_top_level_statement_and_advance("  'foo.tar.gz'"));
        assert!(!t.is_top_level_statement_and_advance(") sha256sums=('SKIP')"));
    }

    #[test]
    fn r11_r4_03_operator_before_backslash_preserves_continued_across_blank_lines() {
        let mut t = BashLineTracker::new();
        assert_eq!(t.top_level_tail_offset_and_advance("false && \\"), Some(0));
        assert!(t.prev_line_continued());
        assert!(!t.prev_line_continues_command());
        assert_eq!(t.top_level_tail_offset_and_advance(""), Some(0));
        assert!(
            t.prev_line_continued(),
            "blank line after `false && \\` must keep prev_line_continued=true"
        );
        assert!(!t.prev_line_continues_command());
        assert_eq!(t.top_level_tail_offset_and_advance("echo hi"), Some(0));
        assert!(!t.prev_line_continued());

        let mut t2 = BashLineTracker::new();
        assert_eq!(t2.top_level_tail_offset_and_advance("false &&"), Some(0));
        assert_eq!(t2.top_level_tail_offset_and_advance("  \\"), Some(0));
        assert_eq!(t2.top_level_tail_offset_and_advance(""), Some(0));
        assert!(
            t2.prev_line_continued(),
            "blank line after `false &&` + `  \\` must keep prev_line_continued=true"
        );
    }

    #[test]
    fn r11_r4_04_continued_command_does_not_enter_func_body() {
        let script = concat!(
            "echo \\\n",
            "function foo {\n",
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out = rewrite_pkgbuild_sha256(script, SAMPLE_HASH_A)
            .expect("continued `echo \\` + `function foo {` must not enter function body");
        assert!(out.contains(&format!("_release_sha256='{SAMPLE_HASH_A}'\n")));

        let mut t = BashLineTracker::new();
        assert_eq!(t.top_level_tail_offset_and_advance("echo \\"), Some(0));
        assert!(t.prev_line_continues_command());
        assert_eq!(t.top_level_tail_offset_and_advance("foo()"), Some(0));
        assert_eq!(t.top_level_tail_offset_and_advance("{"), Some(0));
        assert_eq!(t.top_level_tail_offset_and_advance("epoch=1"), Some(0));
    }

    #[test]
    fn r12_r4_01_multiline_quote_close_with_attached_suffix_preserves_assignment_context() {
        let with_backslash = concat!(
            "foo=\"a\n",
            "b\"suffix \\\n",
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out_bs = rewrite_pkgbuild_sha256(with_backslash, SAMPLE_HASH_A)
            .expect("attached suffix + backslash after multiline quote must not set in_cmd");
        assert!(out_bs.contains(&format!("_release_sha256='{SAMPLE_HASH_A}'\n")));

        let chained_multiline = concat!(
            "foo=\"a\n",
            "b\"suffix bar=\"c\n",
            "d\" _release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out_chain = rewrite_pkgbuild_sha256(chained_multiline, SAMPLE_HASH_B).expect(
            "attached suffix before second multiline assignment must preserve in_cmd=false",
        );
        assert!(out_chain.contains(&format!("d\" _release_sha256='{SAMPLE_HASH_B}'\n")));

        // Verify a genuine command after the attached suffix still marks in_cmd=true.
        let mut found = Vec::new();
        for_each_top_level_bash_assignment(
            concat!("foo=\"a\n", "b\"suffix echo \\\n", "epoch=1\n",),
            |_idx, line, start, end| {
                found.push(line[start..end].to_string());
                Ok(())
            },
        )
        .unwrap();
        assert!(
            !found.iter().any(|t| t.starts_with("epoch=")),
            "genuine command after attached suffix must not parse args as assignments: {found:?}"
        );
    }

    #[test]
    fn r12_r4_02_multiline_quote_preserves_assign_builtin_state() {
        let script = concat!(
            "export foo=\"line1\n",
            "line2\" bar _release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out = rewrite_pkgbuild_sha256(script, SAMPLE_HASH_A)
            .expect("export + multiline quote + ident + _release_sha256 must be rewritten");
        assert!(out.contains(&format!("line2\" bar _release_sha256='{SAMPLE_HASH_A}'\n")));

        // Also verify Pass 2 (sha256sums) and for_each_top_level_bash_assignment.
        let pass2_script = concat!(
            "declare -a foo=\"line1\n",
            "line2\" bar sha256sums=('SKIP')\n",
        );
        let out_p2 = rewrite_pkgbuild_sha256(pass2_script, SAMPLE_HASH_B)
            .expect("declare + multiline quote + ident + sha256sums must be rewritten");
        assert!(out_p2.contains(&format!("line2\" bar sha256sums=('{SAMPLE_HASH_B}')\n")));

        let mut found = Vec::new();
        for_each_top_level_bash_assignment(
            concat!(
                "export foo=\"line1\n",
                "line2\" bar epoch=7\n",
                "export baz=\"line1\n",
                "line2\"; bar epoch=8\n",
            ),
            |_idx, line, start, end| {
                found.push(line[start..end].to_string());
                Ok(())
            },
        )
        .unwrap();
        assert!(
            found.iter().any(|t| t == "epoch=7"),
            "expected epoch=7 under export after multiline quote: {found:?}"
        );
        assert!(
            !found.iter().any(|t| t == "epoch=8"),
            "statement after `;` must not inherit export builtin state: {found:?}"
        );
    }

    #[test]
    fn r12_r4_03_glued_token_continuation_skips_only_glued_word() {
        let with_leading_space = concat!(
            "foo=1\\\n",
            " _release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out_ws = rewrite_pkgbuild_sha256(with_leading_space, SAMPLE_HASH_A)
            .expect("foo=1\\ + newline + space + _release_sha256 must be rewritten");
        assert!(out_ws.contains(&format!(" _release_sha256='{SAMPLE_HASH_A}'\n")));

        let with_glued_suffix = concat!(
            "foo=1\\\n",
            "bar _release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out_bar = rewrite_pkgbuild_sha256(with_glued_suffix, SAMPLE_HASH_B)
            .expect("foo=1\\ + newline + bar + _release_sha256 must be rewritten");
        assert!(out_bar.contains(&format!("bar _release_sha256='{SAMPLE_HASH_B}'\n")));

        // Pass 2 (`sha256sums`) and chained continuation after glued suffix.
        let pass2_glued = concat!("foo=1\\\n", "bar sha256sums=('SKIP')\n");
        let out_p2 = rewrite_pkgbuild_sha256(pass2_glued, SAMPLE_HASH_A)
            .expect("foo=1\\ + newline + bar + sha256sums must be rewritten");
        assert!(out_p2.contains(&format!("bar sha256sums=('{SAMPLE_HASH_A}')\n")));

        // Directly glued assignment name without whitespace is part of foo's value, NOT a new var.
        let mut found = Vec::new();
        for_each_top_level_bash_assignment(
            concat!(
                "foo=1\\\n",
                "epoch=9 bar=2\n",
                "baz=1\\\n",
                "qux \\\n",
                "pkgrel=3\n",
            ),
            |_idx, line, start, end| {
                found.push(line[start..end].to_string());
                Ok(())
            },
        )
        .unwrap();
        assert!(
            !found.iter().any(|t| t == "epoch=9"),
            "glued token epoch=9 must be skipped as suffix of foo=1: {found:?}"
        );
        assert!(
            found.iter().any(|t| t == "bar=2"),
            "assignment after glued token must be discovered: {found:?}"
        );
        assert!(
            found.iter().any(|t| t == "pkgrel=3"),
            "assignment on line after glued suffix + backslash must be discovered: {found:?}"
        );
    }

    #[test]
    fn r12_r4_04_assign_builtin_continuation_does_not_enter_func_body() {
        let script = concat!(
            "export \\\n",
            "function foo\n",
            "{ _release_sha256='0000000000000000000000000000000000000000000000000000000000000000'; }\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out = rewrite_pkgbuild_sha256(script, SAMPLE_HASH_A)
            .expect("export \\ + function foo must not be misclassified as function header");
        assert!(out.contains(&format!("{{ _release_sha256='{SAMPLE_HASH_A}'; }}\n")));

        let mut t = BashLineTracker::new();
        assert_eq!(t.top_level_tail_offset_and_advance("export \\"), Some(0));
        assert_eq!(t.prev_line_assign_builtin(), Some((false, false)));
        assert_eq!(t.top_level_tail_offset_and_advance("function foo"), Some(0));
        assert_eq!(t.top_level_tail_offset_and_advance("{ epoch=1; }"), Some(0));
    }

    #[test]
    fn r12_r4_05_multiline_sha256sums_skips_standalone_backslash_continuation() {
        let script = concat!(
            "pkgname=ucc-rusted\n",
            "sha256sums=( \\\n",
            "  'SKIP'\n",
            ")\n",
        );
        let out = rewrite_pkgbuild_sha256(script, SAMPLE_HASH_A)
            .expect("sha256sums=( \\ + newline + 'SKIP' must rewrite first entry cleanly");
        assert_eq!(
            out,
            format!("pkgname=ucc-rusted\nsha256sums=( \\\n  '{SAMPLE_HASH_A}'\n)\n")
        );
    }
    #[test]
    fn r13_r4_01_multiline_sha256sums_close_preserves_assign_builtin() {
        // Pass 1: closing multiline `sha256sums=(...)` under `declare -a` preserves builtin
        // state so `bar` is parsed as an identifier and the trailing duplicate `_release_sha256=`
        // is detected instead of silently missed.
        let pass1_dup = concat!(
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "declare -a sha256sums=(\n",
            "  \"$_release_sha256\"\n",
            ") bar _release_sha256='stale'\n",
        );
        let err1 = rewrite_pkgbuild_sha256(pass1_dup, SAMPLE_HASH_A).expect_err(
            "trailing _release_sha256= after declare -a sha256sums=(...) must be detected",
        );
        assert!(
            err1.contains("Found 2 _release_sha256="),
            "unexpected Pass 1 error: {err1}"
        );

        // Pass 2: closing multiline `sha256sums=(...)` under `declare -a` preserves builtin
        // state on `col_offset > 0` so trailing duplicate `sha256sums=('SECOND')` is detected.
        let pass2_dup = concat!(
            "declare -a sha256sums=(\n",
            "  'SKIP'\n",
            ") bar sha256sums=('SECOND')\n",
        );
        let err2 = rewrite_pkgbuild_sha256(pass2_dup, SAMPLE_HASH_A).expect_err(
            "trailing sha256sums=('SECOND') after declare -a sha256sums=(...) must be detected",
        );
        assert!(
            err2.contains("Found 2 non-empty sha256sums="),
            "unexpected Pass 2 error: {err2}"
        );
    }

    #[test]
    fn r13_r4_02_assign_prefix_continuation_does_not_enter_func_body() {
        // `foo=1 \` followed by `function bar {` invokes command `function`, not a function def.
        let same_line_brace = concat!(
            "foo=1 \\\n",
            "function bar {\n",
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out1 = rewrite_pkgbuild_sha256(same_line_brace, SAMPLE_HASH_A)
            .expect("foo=1 \\ + function bar { must not swallow top-level _release_sha256=");
        assert!(out1.contains(&format!("_release_sha256='{SAMPLE_HASH_A}'\n")));

        // `foo=1 \` followed by `function bar` + next-line `{ _release_sha256='...'; }`
        let next_line_brace = concat!(
            "foo=1 \\\n",
            "function bar\n",
            "{ _release_sha256='0000000000000000000000000000000000000000000000000000000000000000'; }\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out2 = rewrite_pkgbuild_sha256(next_line_brace, SAMPLE_HASH_B)
            .expect("foo=1 \\ + function bar + next-line brace must not enter pending_func_brace");
        assert!(out2.contains(&format!("{{ _release_sha256='{SAMPLE_HASH_B}'; }}\n")));

        // Sanity check: `foo=1; \` followed by a real function header still enters function body.
        let real_func_after_semi = concat!(
            "foo=1; \\\n",
            "function bar() {\n",
            "  _release_sha256='1111111111111111111111111111111111111111111111111111111111111111'\n",
            "}\n",
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out3 = rewrite_pkgbuild_sha256(real_func_after_semi, SAMPLE_HASH_A)
            .expect("foo=1; \\ + function bar() { must still skip function body");
        assert!(out3.contains(
            "  _release_sha256='1111111111111111111111111111111111111111111111111111111111111111'\n"
        ));
        assert!(out3.contains(&format!("\n_release_sha256='{SAMPLE_HASH_A}'\n")));
    }

    #[test]
    fn r13_r4_03_glued_keyword_or_builtin_continuation_forms_command() {
        // `export\` + `foo _release_sha256='fake'` glues into command `exportfoo`.
        let glued_export = concat!(
            "export\\\n",
            "foo _release_sha256='1111111111111111111111111111111111111111111111111111111111111111'\n",
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out1 = rewrite_pkgbuild_sha256(glued_export, SAMPLE_HASH_A)
            .expect("export\\ + foo _release_sha256= must be treated as command exportfoo");
        assert!(out1.contains(
            "foo _release_sha256='1111111111111111111111111111111111111111111111111111111111111111'\n"
        ));
        assert!(out1.contains(&format!("\n_release_sha256='{SAMPLE_HASH_A}'\n")));

        // `if\` + `foo _release_sha256='fake'` glues into command `iffoo`.
        let glued_if = concat!(
            "if\\\n",
            "foo _release_sha256='1111111111111111111111111111111111111111111111111111111111111111'\n",
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out2 = rewrite_pkgbuild_sha256(glued_if, SAMPLE_HASH_B)
            .expect("if\\ + foo _release_sha256= must be treated as command iffoo");
        assert!(out2.contains(
            "foo _release_sha256='1111111111111111111111111111111111111111111111111111111111111111'\n"
        ));
        assert!(out2.contains(&format!("\n_release_sha256='{SAMPLE_HASH_B}'\n")));

        // Leading whitespace after `export\` does NOT glue onto `export`, so `_release_sha256=`
        // is still rewritten.
        let export_with_space = concat!(
            "export\\\n",
            " _release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out3 = rewrite_pkgbuild_sha256(export_with_space, SAMPLE_HASH_A)
            .expect("export\\ + space + _release_sha256= must still be rewritten");
        assert!(out3.contains(&format!(" _release_sha256='{SAMPLE_HASH_A}'\n")));

        // Chained continuation after glued keyword/builtin + `for_each_top_level_bash_assignment`.
        let mut found = Vec::new();
        for_each_top_level_bash_assignment(
            concat!(
                "export\\\n",
                "foo \\\n",
                "epoch=1\n",
                "if\\\n",
                "bar; pkgrel=2\n",
            ),
            |_idx, line, start, end| {
                found.push(line[start..end].to_string());
                Ok(())
            },
        )
        .unwrap();
        assert!(
            !found.iter().any(|t| t == "epoch=1"),
            "chained continuation after exportfoo must not parse epoch=1: {found:?}"
        );
        assert!(
            found.iter().any(|t| t == "pkgrel=2"),
            "statement after `;` following glued ifbar must still be discovered: {found:?}"
        );
    }

    #[test]
    fn r14_r4_01_glued_ident_keyword_or_builtin_forming_assignment() {
        // Pass 1: `export\` + `foo=1 _release_sha256='stale'` glues into assignment `exportfoo=1`,
        // so the subsequent `_release_sha256=` is still a leading top-level assignment.
        let glued_ident_assign = concat!(
            "export\\\n",
            "foo=1 _release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out1 = rewrite_pkgbuild_sha256(glued_ident_assign, SAMPLE_HASH_A)
            .expect("export\\ + foo=1 _release_sha256= must rewrite _release_sha256=");
        assert!(out1.contains(&format!("foo=1 _release_sha256='{SAMPLE_HASH_A}'\n")));

        // Pass 1: `export\` + `=1 _release_sha256='stale'` glues into assignment `export=1`.
        let glued_eq_assign = concat!(
            "export\\\n",
            "=1 _release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out_eq = rewrite_pkgbuild_sha256(glued_eq_assign, SAMPLE_HASH_B)
            .expect("export\\ + =1 _release_sha256= must rewrite _release_sha256=");
        assert!(out_eq.contains(&format!("=1 _release_sha256='{SAMPLE_HASH_B}'\n")));

        // Pass 2: `export\` + `foo=1 sha256sums=('SECOND')` must be detected as a top-level
        // sha256sums=(...) assignment (producing a duplicate error when another exists).
        let pass2_glued = concat!(
            "sha256sums=('FIRST')\n",
            "export\\\n",
            "foo=1 sha256sums=('SECOND')\n",
        );
        let err2 = rewrite_pkgbuild_sha256(pass2_glued, SAMPLE_HASH_A)
            .expect_err("export\\ + foo=1 sha256sums=('SECOND') must be detected in Pass 2");
        assert!(
            err2.contains("Found 2 non-empty sha256sums="),
            "unexpected Pass 2 error: {err2}"
        );

        // Non-ident keyword `{\` + `foo=1 _release_sha256='fake'` forms command `{foo=1`, NOT
        // an assignment, so `_release_sha256='fake'` must be ignored.
        let glued_non_ident = concat!(
            "{\\\n",
            "foo=1 _release_sha256='1111111111111111111111111111111111111111111111111111111111111111'\n",
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out3 = rewrite_pkgbuild_sha256(glued_non_ident, SAMPLE_HASH_A)
            .expect("{\\ + foo=1 _release_sha256= must be treated as command {foo=1");
        assert!(out3.contains(
            "foo=1 _release_sha256='1111111111111111111111111111111111111111111111111111111111111111'\n"
        ));
        assert!(out3.contains(&format!("\n_release_sha256='{SAMPLE_HASH_A}'\n")));

        // Glued assignment clears export builtin state and sets has_assign_prefix so `if` is
        // treated as a command name in `for_each_top_level_bash_assignment`.
        let mut found = Vec::new();
        for_each_top_level_bash_assignment(
            concat!(
                "export\\\n",
                "foo=1 pkgver=2\n",
                "export\\\n",
                "foo=1 if epoch=9\n",
                "{\\\n",
                "foo=1 pkgrel=9\n",
            ),
            |_idx, line, start, end| {
                found.push(line[start..end].to_string());
                Ok(())
            },
        )
        .unwrap();
        assert!(
            found.iter().any(|t| t == "pkgver=2"),
            "export\\ + foo=1 pkgver=2 must discover pkgver=2: {found:?}"
        );
        assert!(
            !found.iter().any(|t| t == "epoch=9"),
            "export\\ + foo=1 if epoch=9 must treat if as command: {found:?}"
        );
        assert!(
            !found.iter().any(|t| t == "pkgrel=9"),
            "{{\\ + foo=1 pkgrel=9 must treat {{foo=1 as command: {found:?}"
        );
    }

    #[test]
    fn r14_r4_02_multiline_assign_close_before_backslash_preserves_assign_prefix() {
        // Multiline string assignment closed before `\` + `function bar {` invokes command
        // `function`, not a function definition.
        let multiline_quote = concat!(
            "foo='a\n",
            "b' \\\n",
            "function bar {\n",
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out1 = rewrite_pkgbuild_sha256(multiline_quote, SAMPLE_HASH_A)
            .expect("foo='a\\nb' \\ + function bar { must not enter function body");
        assert!(out1.contains(&format!("_release_sha256='{SAMPLE_HASH_A}'\n")));

        // Multiline array assignment closed before `\` + `function bar {` invokes command
        // `function`, not a function definition.
        let multiline_array = concat!(
            "arr=(\n",
            "  1\n",
            ") \\\n",
            "function bar {\n",
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out2 = rewrite_pkgbuild_sha256(multiline_array, SAMPLE_HASH_B)
            .expect("arr=( 1 ) \\ + function bar { must not enter function body");
        assert!(out2.contains(&format!("_release_sha256='{SAMPLE_HASH_B}'\n")));

        // Pass 2: multiline `sha256sums=(...)` closed before `\` + `function bar {` must also
        // preserve `multiline_has_assign_prefix` so a subsequent duplicate `sha256sums=` is seen.
        let pass2_multiline_sha = concat!(
            "sha256sums=(\n",
            "  'FIRST'\n",
            ") \\\n",
            "function bar {\n",
            "sha256sums=('SECOND')\n",
        );
        let err3 = rewrite_pkgbuild_sha256(pass2_multiline_sha, SAMPLE_HASH_A).expect_err(
            "sha256sums=(...) \\ + function bar { must not hide trailing sha256sums=('SECOND')",
        );
        assert!(
            err3.contains("Found 2 non-empty sha256sums="),
            "unexpected Pass 2 error: {err3}"
        );
    }

    #[test]
    fn r14_r4_03_assign_prefix_blocks_compound_keyword_skip() {
        // `foo=1 \` followed by `if _release_sha256='fake'` runs command `if`, not a compound
        // `if` clause, so `_release_sha256='fake'` must be ignored.
        let continued_if = concat!(
            "foo=1 \\\n",
            "if _release_sha256='1111111111111111111111111111111111111111111111111111111111111111'\n",
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out1 = rewrite_pkgbuild_sha256(continued_if, SAMPLE_HASH_A)
            .expect("foo=1 \\ + if _release_sha256= must treat if as command");
        assert!(out1.contains(
            "if _release_sha256='1111111111111111111111111111111111111111111111111111111111111111'\n"
        ));
        assert!(out1.contains(&format!("\n_release_sha256='{SAMPLE_HASH_A}'\n")));

        // Closing a multiline assignment followed on the same line by `if _release_sha256='fake'`
        // also runs command `if`.
        let multiline_close_if = concat!(
            "foo='a\n",
            "b' if _release_sha256='1111111111111111111111111111111111111111111111111111111111111111'\n",
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out2 = rewrite_pkgbuild_sha256(multiline_close_if, SAMPLE_HASH_B)
            .expect("foo='a\\nb' if _release_sha256= must treat if as command");
        assert!(out2.contains(
            "b' if _release_sha256='1111111111111111111111111111111111111111111111111111111111111111'\n"
        ));
        assert!(out2.contains(&format!("\n_release_sha256='{SAMPLE_HASH_B}'\n")));

        // Verify `for_each_top_level_bash_assignment` also respects `prior_has_assign_prefix`
        // across line continuations and multiline closes, while still skipping `if` after `;`.
        let mut found = Vec::new();
        for_each_top_level_bash_assignment(
            concat!(
                "foo=1 \\\n",
                "if epoch=1\n",
                "bar='a\n",
                "b' if pkgrel=1\n",
                "baz='a\n",
                "b'; if pkgver=3\n",
            ),
            |_idx, line, start, end| {
                found.push(line[start..end].to_string());
                Ok(())
            },
        )
        .unwrap();
        assert!(
            !found.iter().any(|t| t == "epoch=1"),
            "foo=1 \\ + if epoch=1 must not parse epoch=1: {found:?}"
        );
        assert!(
            !found.iter().any(|t| t == "pkgrel=1"),
            "bar='a\\nb' if pkgrel=1 must not parse pkgrel=1: {found:?}"
        );
        assert!(
            found.iter().any(|t| t == "pkgver=3"),
            "baz='a\\nb'; if pkgver=3 must still parse pkgver=3 after ';': {found:?}"
        );
    }

    #[test]
    fn r15_r4_01_glued_ident_subscript_with_spaces() {
        // Pass 1: `export\` + `[1 + 1]=1 _release_sha256='1111...'` forms assignment
        // `export[1 + 1]=1` followed by top-level `_release_sha256=...`, so duplicate is caught.
        let pass1_bracket = concat!(
            "export\\\n",
            "[1 + 1]=1 _release_sha256='1111111111111111111111111111111111111111111111111111111111111111'\n",
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let err1 = rewrite_pkgbuild_sha256(pass1_bracket, SAMPLE_HASH_A)
            .expect_err("export\\ + [1 + 1]=1 _release_sha256= must detect duplicate");
        assert!(
            err1.contains("Found 2 _release_sha256="),
            "unexpected Pass 1 bracket error: {err1}"
        );

        // Pass 1: `export\` + `0[1 + 1]=1 _release_sha256='1111...'` forms assignment
        // `export0[1 + 1]=1` followed by top-level `_release_sha256=...`.
        let pass1_digit_bracket = concat!(
            "export\\\n",
            "0[1 + 1]=1 _release_sha256='1111111111111111111111111111111111111111111111111111111111111111'\n",
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let err2 = rewrite_pkgbuild_sha256(pass1_digit_bracket, SAMPLE_HASH_A)
            .expect_err("export\\ + 0[1 + 1]=1 _release_sha256= must detect duplicate");
        assert!(
            err2.contains("Found 2 _release_sha256="),
            "unexpected Pass 1 digit+bracket error: {err2}"
        );

        // Pass 2: duplicate `sha256sums=('SECOND')` after glued subscript assignments.
        let pass2_bracket = concat!(
            "sha256sums=('FIRST')\n",
            "export\\\n",
            "[1 + 1]=1 sha256sums=('SECOND')\n",
        );
        let err3 = rewrite_pkgbuild_sha256(pass2_bracket, SAMPLE_HASH_A)
            .expect_err("Pass 2: export\\ + [1 + 1]=1 sha256sums= must detect duplicate");
        assert!(
            err3.contains("Found 2 non-empty sha256sums="),
            "unexpected Pass 2 bracket error: {err3}"
        );

        let pass2_digit_bracket = concat!(
            "sha256sums=('FIRST')\n",
            "export\\\n",
            "0[1 + 1]=1 sha256sums=('SECOND')\n",
        );
        let err4 = rewrite_pkgbuild_sha256(pass2_digit_bracket, SAMPLE_HASH_A)
            .expect_err("Pass 2: export\\ + 0[1 + 1]=1 sha256sums= must detect duplicate");
        assert!(
            err4.contains("Found 2 non-empty sha256sums="),
            "unexpected Pass 2 digit+bracket error: {err4}"
        );

        // `for_each_top_level_bash_assignment` must also discover assignments following glued
        // subscript suffixes starting with `[` or digits before `[`.
        let mut found = Vec::new();
        for_each_top_level_bash_assignment(
            concat!(
                "export\\\n",
                "[1 + 1]=1 pkgver=2\n",
                "export\\\n",
                "0[1 + 1]=1 pkgrel=3\n",
            ),
            |_idx, line, start, end| {
                found.push(line[start..end].to_string());
                Ok(())
            },
        )
        .unwrap();
        assert!(
            found.iter().any(|t| t == "pkgver=2"),
            "export\\ + [1 + 1]=1 pkgver=2 must discover pkgver=2: {found:?}"
        );
        assert!(
            found.iter().any(|t| t == "pkgrel=3"),
            "export\\ + 0[1 + 1]=1 pkgrel=3 must discover pkgrel=3: {found:?}"
        );
    }

    #[test]
    fn r15_r4_02_glued_hash_at_col0_is_not_comment() {
        // Pass 1: `foo=\` + `#bar; _release_sha256='1111...'` glues `#bar` into `foo=#bar`,
        // so `; _release_sha256=...` is a live top-level assignment (duplicate detected).
        let pass1_glued_hash = concat!(
            "foo=\\\n",
            "#bar; _release_sha256='1111111111111111111111111111111111111111111111111111111111111111'\n",
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let err1 = rewrite_pkgbuild_sha256(pass1_glued_hash, SAMPLE_HASH_A)
            .expect_err("foo=\\ + #bar; _release_sha256= must detect duplicate");
        assert!(
            err1.contains("Found 2 _release_sha256="),
            "unexpected Pass 1 glued hash error: {err1}"
        );

        // Pass 2: `foo=\` + `#bar; sha256sums=('SECOND')` detects duplicate sha256sums=.
        let pass2_glued_hash = concat!(
            "sha256sums=('FIRST')\n",
            "foo=\\\n",
            "#bar; sha256sums=('SECOND')\n",
        );
        let err2 = rewrite_pkgbuild_sha256(pass2_glued_hash, SAMPLE_HASH_A)
            .expect_err("Pass 2: foo=\\ + #bar; sha256sums= must detect duplicate");
        assert!(
            err2.contains("Found 2 non-empty sha256sums="),
            "unexpected Pass 2 glued hash error: {err2}"
        );

        // Negative case: with whitespace before `\` (`foo= \`), `#comment` at col 0 remains a
        // shell comment and must not be parsed as code.
        let spaced_comment = concat!(
            "foo= \\\n",
            "#comment; _release_sha256='1111111111111111111111111111111111111111111111111111111111111111'\n",
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out_spaced = rewrite_pkgbuild_sha256(spaced_comment, SAMPLE_HASH_B)
            .expect("foo= \\ + #comment; _release_sha256= must keep # as comment");
        assert!(out_spaced.contains(
            "#comment; _release_sha256='1111111111111111111111111111111111111111111111111111111111111111'\n"
        ));
        assert!(out_spaced.contains(&format!("\n_release_sha256='{SAMPLE_HASH_B}'\n")));

        // `for_each_top_level_bash_assignment` handles both glued `#bar;` and spaced `#comment;`.
        let mut found = Vec::new();
        for_each_top_level_bash_assignment(
            concat!(
                "foo=\\\n",
                "#bar; pkgver=2\n",
                "bar= \\\n",
                "#comment; pkgrel=9\n",
            ),
            |_idx, line, start, end| {
                found.push(line[start..end].to_string());
                Ok(())
            },
        )
        .unwrap();
        assert!(
            found.iter().any(|t| t == "pkgver=2"),
            "foo=\\ + #bar; pkgver=2 must discover pkgver=2: {found:?}"
        );
        assert!(
            !found.iter().any(|t| t == "pkgrel=9"),
            "bar= \\ + #comment; pkgrel=9 must treat #comment as comment: {found:?}"
        );
    }

    #[test]
    fn r16_r4_01_escaped_delimiter_before_hash_is_not_comment() {
        // Pass 1: `foo=\ #bar; _release_sha256='1111...'` — escaped space is part of the word,
        // so `#bar` does not start a comment and `; _release_sha256=...` is a live duplicate.
        let pass1_escaped = concat!(
            "foo=\\ #bar; _release_sha256='1111111111111111111111111111111111111111111111111111111111111111'\n",
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let err1 = rewrite_pkgbuild_sha256(pass1_escaped, SAMPLE_HASH_A)
            .expect_err("Pass 1: foo=\\ #bar; _release_sha256= must detect duplicate");
        assert!(
            err1.contains("Found 2 _release_sha256="),
            "unexpected Pass 1 escaped-delimiter error: {err1}"
        );

        // Pass 2: `foo=\ #bar; sha256sums=('SECOND')` detects duplicate `sha256sums=`.
        let pass2_escaped = concat!(
            "sha256sums=('FIRST')\n",
            "foo=\\ #bar; sha256sums=('SECOND')\n",
        );
        let err2 = rewrite_pkgbuild_sha256(pass2_escaped, SAMPLE_HASH_A)
            .expect_err("Pass 2: foo=\\ #bar; sha256sums= must detect duplicate");
        assert!(
            err2.contains("Found 2 non-empty sha256sums="),
            "unexpected Pass 2 escaped-delimiter error: {err2}"
        );

        // Contrasting case: even number of backslashes (`foo=\\ #comment; ...`) leaves space
        // unescaped, so `#comment` stays a comment.
        let even_bs = concat!(
            "foo=\\\\ #comment; _release_sha256='1111111111111111111111111111111111111111111111111111111111111111'\n",
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out_even = rewrite_pkgbuild_sha256(even_bs, SAMPLE_HASH_B)
            .expect("foo=\\\\ #comment must keep # as comment");
        assert!(out_even.contains(&format!("\n_release_sha256='{SAMPLE_HASH_B}'\n")));

        // `for_each_top_level_bash_assignment` discovers assignments after `\ #bar;` and `\;`,
        // while keeping `\\ #comment;` commented out.
        let mut found = Vec::new();
        for_each_top_level_bash_assignment(
            concat!(
                "foo=\\ #bar; pkgver=2\n",
                "bar=\\;#baz; pkgrel=3\n",
                "baz=\\\\ #comment; epoch=9\n",
            ),
            |_idx, line, start, end| {
                found.push(line[start..end].to_string());
                Ok(())
            },
        )
        .unwrap();
        assert!(
            found.iter().any(|t| t == "pkgver=2"),
            "foo=\\ #bar; pkgver=2 must discover pkgver=2: {found:?}"
        );
        assert!(
            found.iter().any(|t| t == "pkgrel=3"),
            "bar=\\;#baz; pkgrel=3 must discover pkgrel=3: {found:?}"
        );
        assert!(
            !found.iter().any(|t| t == "epoch=9"),
            "baz=\\\\ #comment; epoch=9 must treat #comment as comment: {found:?}"
        );
    }

    #[test]
    fn r16_r4_02_cmd_and_arith_subst_close_glues_hash_unlike_subshell() {
        // Pass 2: `foo=$(echo a)#bar; sha256sums=('SECOND')` glues `#bar` to `$(...)`.
        let pass2_cmd_subst = concat!(
            "sha256sums=('FIRST')\n",
            "foo=$(echo a)#bar; sha256sums=('SECOND')\n",
        );
        let err1 = rewrite_pkgbuild_sha256(pass2_cmd_subst, SAMPLE_HASH_A)
            .expect_err("foo=$(echo a)#bar; sha256sums= must detect duplicate");
        assert!(
            err1.contains("Found 2 non-empty sha256sums="),
            "unexpected Pass 2 cmd-subst error: {err1}"
        );

        // Pass 1: `foo=$((1))#bar; _release_sha256='1111...'` glues `#bar` to `$((...))`.
        let pass1_arith_subst = concat!(
            "foo=$((1))#bar; _release_sha256='1111111111111111111111111111111111111111111111111111111111111111'\n",
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let err2 = rewrite_pkgbuild_sha256(pass1_arith_subst, SAMPLE_HASH_A)
            .expect_err("foo=$((1))#bar; _release_sha256= must detect duplicate");
        assert!(
            err2.contains("Found 2 _release_sha256="),
            "unexpected Pass 1 arith-subst error: {err2}"
        );

        // Multiline Pass 2: `foo=$(echo a\n)#bar; sha256sums=('SECOND')`.
        let multiline_cmd_subst = concat!(
            "sha256sums=('FIRST')\n",
            "foo=$(echo a\n",
            ")#bar; sha256sums=('SECOND')\n",
        );
        let err3 = rewrite_pkgbuild_sha256(multiline_cmd_subst, SAMPLE_HASH_A)
            .expect_err("multiline foo=$(echo a\\n)#bar; sha256sums= must detect duplicate");
        assert!(
            err3.contains("Found 2 non-empty sha256sums="),
            "unexpected multiline cmd-subst error: {err3}"
        );

        // Contrasting subshell case: `(true)#comment; _release_sha256='1111...'` keeps `#comment`
        // as a comment.
        let subshell_comment = concat!(
            "(true)#comment; _release_sha256='1111111111111111111111111111111111111111111111111111111111111111'\n",
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out_subshell = rewrite_pkgbuild_sha256(subshell_comment, SAMPLE_HASH_B)
            .expect("(true)#comment must keep # as comment");
        assert!(out_subshell.contains(&format!("\n_release_sha256='{SAMPLE_HASH_B}'\n")));

        // `for_each_top_level_bash_assignment` handles single-line and multiline `$(...)` /
        // `$((...))` while keeping subshell `(true)#comment` commented out.
        let mut found = Vec::new();
        for_each_top_level_bash_assignment(
            concat!(
                "foo=$(echo a)#bar; pkgver=2\n",
                "bar=$((1))#baz; pkgrel=3\n",
                "baz=$(echo a\n",
                ")#qux; epoch=4\n",
                "(true)#comment; pkgname=ignored\n",
            ),
            |_idx, line, start, end| {
                found.push(line[start..end].to_string());
                Ok(())
            },
        )
        .unwrap();
        assert!(
            found.iter().any(|t| t == "pkgver=2"),
            "foo=$(echo a)#bar; pkgver=2 must discover pkgver=2: {found:?}"
        );
        assert!(
            found.iter().any(|t| t == "pkgrel=3"),
            "bar=$((1))#baz; pkgrel=3 must discover pkgrel=3: {found:?}"
        );
        assert!(
            found.iter().any(|t| t == "epoch=4"),
            "multiline baz=$(echo a\\n)#qux; epoch=4 must discover epoch=4: {found:?}"
        );
        assert!(
            !found.iter().any(|t| t == "pkgname=ignored"),
            "(true)#comment; pkgname=ignored must treat #comment as comment: {found:?}"
        );
    }

    #[test]
    fn r16_r4_03_subshell_close_before_backslash_is_separator_unlike_cmd_subst() {
        // Subshell `(true)\` + `#comment; _release_sha256='1111...'` must NOT glue `#comment`;
        // the commented assignment is ignored and the real `_release_sha256=` is rewritten.
        let subshell_cont = concat!(
            "(true)\\\n",
            "#comment; _release_sha256='1111111111111111111111111111111111111111111111111111111111111111'\n",
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out_subshell = rewrite_pkgbuild_sha256(subshell_cont, SAMPLE_HASH_B)
            .expect("(true)\\ + #comment; _release_sha256= must keep #comment as comment");
        assert!(out_subshell.contains(
            "#comment; _release_sha256='1111111111111111111111111111111111111111111111111111111111111111'\n"
        ));
        assert!(out_subshell.contains(&format!("\n_release_sha256='{SAMPLE_HASH_B}'\n")));

        // Contrasting case: `foo=$(echo a)\` + `#bar; _release_sha256='1111...'` MUST glue `#bar`
        // onto `$(echo a)` and detect the duplicate live `_release_sha256=`.
        let cmd_subst_cont = concat!(
            "foo=$(echo a)\\\n",
            "#bar; _release_sha256='1111111111111111111111111111111111111111111111111111111111111111'\n",
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let err_cmd = rewrite_pkgbuild_sha256(cmd_subst_cont, SAMPLE_HASH_A)
            .expect_err("foo=$(echo a)\\ + #bar; _release_sha256= must detect duplicate");
        assert!(
            err_cmd.contains("Found 2 _release_sha256="),
            "unexpected cmd-subst continuation error: {err_cmd}"
        );

        // Also check `for_each_top_level_bash_assignment` for `(true)\`, `foo=$(echo a)\`,
        // and `bar=$((1))\`.
        let mut found = Vec::new();
        for_each_top_level_bash_assignment(
            concat!(
                "(true)\\\n",
                "#comment; pkgver=9\n",
                "foo=$(echo a)\\\n",
                "#bar; pkgrel=2\n",
                "bar=$((1))\\\n",
                "#baz; epoch=3\n",
            ),
            |_idx, line, start, end| {
                found.push(line[start..end].to_string());
                Ok(())
            },
        )
        .unwrap();
        assert!(
            !found.iter().any(|t| t == "pkgver=9"),
            "(true)\\ + #comment; pkgver=9 must treat #comment as comment: {found:?}"
        );
        assert!(
            found.iter().any(|t| t == "pkgrel=2"),
            "foo=$(echo a)\\ + #bar; pkgrel=2 must discover pkgrel=2: {found:?}"
        );
        assert!(
            found.iter().any(|t| t == "epoch=3"),
            "bar=$((1))\\ + #baz; epoch=3 must discover epoch=3: {found:?}"
        );
    }

    #[test]
    fn r17_r4_01_nested_cmd_subst_close_glues_hash_inside_outer_cmd_subst() {
        // Double-quoted nested command substitution: `foo="$(echo $(echo b)#c)"` must not treat
        // `#c)"` as a comment that swallows the closing `)"` and hides subsequent `_release_sha256=`.
        let dq_nested = concat!(
            "foo=\"$(echo $(echo b)#c)\"\n",
            "_release_sha256='1111111111111111111111111111111111111111111111111111111111111111'\n",
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let err1 = rewrite_pkgbuild_sha256(dq_nested, SAMPLE_HASH_A)
            .expect_err("foo=\"$(echo $(echo b)#c)\" + duplicate _release_sha256= must error");
        assert!(
            err1.contains("Found 2 _release_sha256="),
            "unexpected Pass 1 nested CmdSubst error: {err1}"
        );

        // Unquoted nested command substitution: `foo=$(echo $(echo b)#c); sha256sums=('SECOND')`
        // must close both `$(...)` levels and detect the duplicate `sha256sums=`.
        let unquoted_nested = concat!(
            "sha256sums=('FIRST')\n",
            "foo=$(echo $(echo b)#c); sha256sums=('SECOND')\n",
        );
        let err2 = rewrite_pkgbuild_sha256(unquoted_nested, SAMPLE_HASH_A)
            .expect_err("foo=$(echo $(echo b)#c); sha256sums=('SECOND') must detect duplicate");
        assert!(
            err2.contains("Found 2 non-empty sha256sums="),
            "unexpected Pass 2 nested CmdSubst error: {err2}"
        );
    }

    #[test]
    fn r17_r4_02_multiline_tail_attached_cmd_subst_glues_next_line_hash() {
        // Multiline double quote closed with attached `$(echo c)\` before `#baz; _release_sha256=`.
        let dq_tail_cmd = concat!(
            "foo=\"a\n",
            "b\"$(echo c)\\\n",
            "#baz; _release_sha256='1111111111111111111111111111111111111111111111111111111111111111'\n",
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let err1 = rewrite_pkgbuild_sha256(dq_tail_cmd, SAMPLE_HASH_A).expect_err(
            "multiline dq + $(echo c)\\ + #baz; _release_sha256= must detect duplicate",
        );
        assert!(
            err1.contains("Found 2 _release_sha256="),
            "unexpected Pass 1 multiline dq tail error: {err1}"
        );

        // Multiline `$(...)` closed with attached `x$(echo b)\` before `#baz; sha256sums=('SECOND')`.
        let cmd_tail_cmd = concat!(
            "sha256sums=('FIRST')\n",
            "foo=$(echo a\n",
            ")x$(echo b)\\\n",
            "#baz; sha256sums=('SECOND')\n",
        );
        let err2 = rewrite_pkgbuild_sha256(cmd_tail_cmd, SAMPLE_HASH_A).expect_err(
            "multiline $(...) + )x$(echo b)\\ + #baz; sha256sums= must detect duplicate",
        );
        assert!(
            err2.contains("Found 2 non-empty sha256sums="),
            "unexpected Pass 2 multiline cmd tail error: {err2}"
        );
    }

    #[test]
    fn r17_r4_03_cmd_subst_close_glues_hash_inside_sha256sums_array() {
        // Single-line `sha256sums=($(echo a)#bar "$_release_sha256")` must not treat `#bar` as a
        // comment so `$_release_sha256` and the closing `)` are recognized.
        let single_line = concat!(
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=($(echo a)#bar \"$_release_sha256\")\n",
        );
        let out_single = rewrite_pkgbuild_sha256(single_line, SAMPLE_HASH_B)
            .expect("single-line sha256sums=($(echo a)#bar \"$_release_sha256\") must succeed");
        assert!(out_single.contains(&format!("_release_sha256='{SAMPLE_HASH_B}'\n")));

        // Multi-line `sha256sums=(\n  $(echo a)#bar "$_release_sha256"\n)` must also recognize
        // `$_release_sha256`.
        let multi_line = concat!(
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\n",
            "  $(echo a)#bar \"$_release_sha256\"\n",
            ")\n",
        );
        let out_multi = rewrite_pkgbuild_sha256(multi_line, SAMPLE_HASH_B).expect(
            "multi-line sha256sums=(\n  $(echo a)#bar \"$_release_sha256\"\n) must succeed",
        );
        assert!(out_multi.contains(&format!("_release_sha256='{SAMPLE_HASH_B}'\n")));
    }

    #[test]
    fn r17_r4_04_process_subst_and_array_assign_close_glue_hash() {
        // Process substitution: `true <(echo a)#bar; sha256sums=('SECOND')` glues `#bar` onto
        // `<(...)` so `; sha256sums=('SECOND')` is detected as a duplicate.
        let proc_subst = concat!(
            "sha256sums=('FIRST')\n",
            "true <(echo a)#bar; sha256sums=('SECOND')\n",
        );
        let err1 = rewrite_pkgbuild_sha256(proc_subst, SAMPLE_HASH_A)
            .expect_err("true <(echo a)#bar; sha256sums=('SECOND') must detect duplicate");
        assert!(
            err1.contains("Found 2 non-empty sha256sums="),
            "unexpected process-subst error: {err1}"
        );

        // Array assignment: `foo=(a b)#bar; sha256sums=('SECOND')` glues `#bar` onto `foo=(a b)`
        // so `; sha256sums=('SECOND')` is detected as a duplicate.
        let array_assign = concat!(
            "sha256sums=('FIRST')\n",
            "foo=(a b)#bar; sha256sums=('SECOND')\n",
        );
        let err2 = rewrite_pkgbuild_sha256(array_assign, SAMPLE_HASH_A)
            .expect_err("foo=(a b)#bar; sha256sums=('SECOND') must detect duplicate");
        assert!(
            err2.contains("Found 2 non-empty sha256sums="),
            "unexpected array-assign error: {err2}"
        );
    }
}
