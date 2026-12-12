// SPDX-License-Identifier: GPL-3.0-or-later

//! Release helpers for `xtask release`, including PKGBUILD `sha256sums` automation.

use crate::sha256_reader;
use std::fs;
use std::path::{Path, PathBuf};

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
            "--dry-run" => {
                dry_run = true;
            }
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
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(crate::o_nonblock_flag());
    }
    let file = opts
        .open(path)
        .map_err(|e| format!("Cannot access release tarball '{}': {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("Cannot access release tarball '{}': {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "Release tarball path '{}' is not a regular file",
            path.display()
        ));
    }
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

fn find_unquoted_close_paren(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut in_single = false;
    let mut in_ansi_single = false;
    let mut in_double = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_double {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                i = BashBraceTracker::scan_param_expansion(bytes, i + 2, true);
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        if in_ansi_single {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'\'' {
                in_ansi_single = false;
            }
            i += 1;
            continue;
        }
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if b == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
            in_ansi_single = true;
            i += 2;
            continue;
        }
        if b == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
            i = BashBraceTracker::scan_param_expansion(bytes, i + 2, false);
            continue;
        }
        if b == b'"' {
            in_double = true;
        } else if b == b'\'' {
            in_single = true;
        } else if b == b')' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn first_shell_token_span(s: &str) -> Result<Option<(usize, usize)>, String> {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= len {
        return Ok(None);
    }
    let start = i;
    while i < len {
        let b = bytes[i];
        if b == b'$' && i + 1 < len && bytes[i + 1] == b'\'' {
            i += 2;
            let mut closed = false;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'\'' {
                    i += 1;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err("Unterminated ANSI-C quoted token in sha256sums=(...)".to_string());
            }
            continue;
        }
        if b == b'\'' {
            i += 1;
            while i < len && bytes[i] != b'\'' {
                i += 1;
            }
            if i >= len {
                return Err("Unterminated single-quoted token in sha256sums=(...)".to_string());
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            i += 1;
            let mut escaped = false;
            let mut closed = false;
            while i < len {
                if escaped {
                    escaped = false;
                } else if bytes[i] == b'\\' {
                    escaped = true;
                } else if bytes[i] == b'$' && i + 1 < len && bytes[i + 1] == b'{' {
                    i = BashBraceTracker::scan_param_expansion(bytes, i + 2, true);
                    continue;
                } else if bytes[i] == b'"' {
                    i += 1;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err("Unterminated double-quoted token in sha256sums=(...)".to_string());
            }
            continue;
        }
        if b == b'$' && i + 1 < len && bytes[i + 1] == b'{' {
            i = BashBraceTracker::scan_param_expansion(bytes, i + 2, false);
            continue;
        }
        if b.is_ascii_whitespace() || matches!(b, b')' | b';' | b'&' | b'|' | b'<' | b'>' | b'(') {
            break;
        }
        if b == b'\\' && i + 1 < len {
            i += 2;
            continue;
        }
        i += 1;
    }
    Ok((start < i).then_some((start, i)))
}

/// Strips a Bash `#` comment outside single/double quotes.
///
/// In POSIX/Bash shell syntax, `#` starts a comment only when unquoted and either
/// at the beginning of a word (start of line or preceded by whitespace or a shell
/// metacharacter `; ( ) & | < >`). Parameter expansions like `${#arr[@]}` or
/// unquoted `foo#bar` are preserved intact.
pub fn strip_bash_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_single = false;
    let mut in_ansi_single = false;
    let mut in_double = false;
    let mut prev_escaped = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_ansi_single {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                prev_escaped = false;
                continue;
            }
            if b == b'\'' {
                in_ansi_single = false;
            }
            prev_escaped = false;
            i += 1;
            continue;
        }
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            prev_escaped = false;
            i += 1;
            continue;
        }
        if in_double {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                prev_escaped = false;
                continue;
            }
            if b == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                i = BashBraceTracker::scan_param_expansion(bytes, i + 2, true);
                prev_escaped = false;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
            prev_escaped = false;
            i += 1;
            continue;
        }
        match b {
            b'\\' if i + 1 < bytes.len() => {
                prev_escaped = true;
                i += 2;
            }
            b'$' if i + 1 < bytes.len() && bytes[i + 1] == b'\'' => {
                in_ansi_single = true;
                prev_escaped = false;
                i += 2;
            }
            b'\'' => {
                in_single = true;
                prev_escaped = false;
                i += 1;
            }
            b'"' => {
                in_double = true;
                prev_escaped = false;
                i += 1;
            }
            b'$' if i + 1 < bytes.len() && bytes[i + 1] == b'{' => {
                i = BashBraceTracker::scan_param_expansion(bytes, i + 2, false);
                prev_escaped = false;
            }
            b'#' => {
                let starts_comment = !prev_escaped
                    && (i == 0
                        || matches!(
                            bytes[i - 1],
                            b' ' | b'\t' | b';' | b'(' | b')' | b'&' | b'|' | b'<' | b'>'
                        ));
                if starts_comment {
                    return &line[..i];
                }
                prev_escaped = false;
                i += 1;
            }
            _ => {
                prev_escaped = false;
                i += 1;
            }
        }
    }
    line
}

fn shell_expr_references_var(expr: &str, var_name: &str) -> bool {
    shell_expr_references_var_inner(expr, var_name, false)
}

fn shell_expr_references_var_inner(expr: &str, var_name: &str, outer_in_double: bool) -> bool {
    let bytes = expr.as_bytes();
    let var_bytes = var_name.as_bytes();
    let is_var_char = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut in_single = false;
    let mut in_ansi_single = false;
    let mut in_double = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_ansi_single {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'\'' {
                in_ansi_single = false;
            }
            i += 1;
            continue;
        }
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
                i += 1;
                continue;
            }
        } else {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'$' && !outer_in_double && i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                in_ansi_single = true;
                i += 2;
                continue;
            }
            if b == b'\'' && !outer_in_double {
                in_single = true;
                i += 1;
                continue;
            }
            if b == b'"' {
                in_double = true;
                i += 1;
                continue;
            }
        }
        if b == b'$' {
            let after_dollar = i + 1;
            if after_dollar < bytes.len() && bytes[after_dollar] == b'{' {
                let name_start = after_dollar + 1;
                let effective_dq = in_double || outer_in_double;
                let (end, closed) =
                    BashBraceTracker::scan_param_expansion_closed(bytes, name_start, effective_dq);
                if closed && bytes[name_start..].starts_with(var_bytes) {
                    let after_name = name_start + var_bytes.len();
                    if after_name < bytes.len()
                        && matches!(
                            bytes[after_name],
                            b'}' | b':'
                                | b'-'
                                | b'+'
                                | b'?'
                                | b'='
                                | b'#'
                                | b'%'
                                | b'/'
                                | b'^'
                                | b','
                                | b'@'
                        )
                    {
                        return true;
                    }
                }
                if closed
                    && end > name_start + 1
                    && shell_expr_references_var_inner(
                        &expr[name_start..end - 1],
                        var_name,
                        effective_dq,
                    )
                {
                    return true;
                }
                i = end;
                continue;
            } else if bytes[after_dollar..].starts_with(var_bytes) {
                let after_name = after_dollar + var_bytes.len();
                if after_name == bytes.len() || !is_var_char(bytes[after_name]) {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

fn scan_bash_array_line(
    line: &str,
    in_single: &mut bool,
    in_ansi_single: &mut bool,
    in_double: &mut bool,
) -> (String, bool) {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut prev_escaped = false;
    let mut out = String::with_capacity(line.len());
    while i < bytes.len() {
        let b = bytes[i];
        if *in_ansi_single {
            if b == b'\\' && i + 1 < bytes.len() {
                let next_ch = line[i + 1..].chars().next().unwrap_or('\0');
                out.push('\\');
                out.push(next_ch);
                i += 1 + next_ch.len_utf8();
                prev_escaped = false;
                continue;
            }
            if b == b'\'' {
                *in_ansi_single = false;
            }
            let ch = line[i..].chars().next().unwrap_or('\0');
            out.push(ch);
            i += ch.len_utf8();
            prev_escaped = false;
            continue;
        }
        if *in_single {
            if b == b'\'' {
                *in_single = false;
            }
            let ch = line[i..].chars().next().unwrap_or('\0');
            out.push(ch);
            i += ch.len_utf8();
            prev_escaped = false;
            continue;
        }
        if *in_double {
            if b == b'\\' && i + 1 < bytes.len() {
                let next_ch = line[i + 1..].chars().next().unwrap_or('\0');
                out.push('\\');
                out.push(next_ch);
                i += 1 + next_ch.len_utf8();
                prev_escaped = false;
                continue;
            }
            if b == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                let next = BashBraceTracker::scan_param_expansion(bytes, i + 2, true);
                out.push_str(&line[i..next]);
                i = next;
                prev_escaped = false;
                continue;
            }
            if b == b'"' {
                *in_double = false;
            }
            let ch = line[i..].chars().next().unwrap_or('\0');
            out.push(ch);
            i += ch.len_utf8();
            prev_escaped = false;
            continue;
        }
        if b == b'\\' && i + 1 < bytes.len() {
            let next_ch = line[i + 1..].chars().next().unwrap_or('\0');
            out.push('\\');
            out.push(next_ch);
            i += 1 + next_ch.len_utf8();
            prev_escaped = true;
            continue;
        }
        if b == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
            *in_ansi_single = true;
            out.push_str("$'");
            i += 2;
            prev_escaped = false;
            continue;
        }
        if b == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
            let next = BashBraceTracker::scan_param_expansion(bytes, i + 2, false);
            out.push_str(&line[i..next]);
            i = next;
            prev_escaped = false;
            continue;
        }
        if b == b'#'
            && !prev_escaped
            && (i == 0
                || bytes[i - 1].is_ascii_whitespace()
                || matches!(bytes[i - 1], b'(' | b')' | b';' | b'&' | b'|'))
        {
            break;
        }
        prev_escaped = false;
        if b == b'\'' {
            *in_single = true;
            out.push('\'');
            i += 1;
            continue;
        }
        if b == b'"' {
            *in_double = true;
            out.push('"');
            i += 1;
            continue;
        }
        if b == b')' {
            return (out, true);
        }
        let ch = line[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    (out, false)
}

#[derive(Default, Clone, Copy)]
struct BashParamFrame {
    in_double: bool,
    p_sq: bool,
    p_ansi_sq: bool,
    p_dq: bool,
}

#[derive(Default, Clone, Copy)]
struct BashCmdSubFrame {
    paren_depth: usize,
    in_sq: bool,
    in_ansi_sq: bool,
    in_dq: bool,
    outer_param_depth: usize,
}

#[derive(Default)]
pub struct BashBraceTracker {
    brace_depth: usize,
    in_sq: bool,
    in_ansi_sq: bool,
    in_dq: bool,
    param_stack: Vec<BashParamFrame>,
    cmdsub_stack: Vec<BashCmdSubFrame>,
    arith_parens: Vec<usize>,
    heredoc_active: std::collections::VecDeque<(String, bool)>,
    heredoc_pending: std::collections::VecDeque<(String, bool)>,
    in_line_continuation: bool,
}

impl BashBraceTracker {
    pub fn is_top_level(&self) -> bool {
        self.brace_depth == 0
            && !self.in_sq
            && !self.in_ansi_sq
            && !self.in_dq
            && self.param_stack.is_empty()
            && self.cmdsub_stack.is_empty()
            && self.arith_parens.is_empty()
            && self.heredoc_active.is_empty()
            && self.heredoc_pending.is_empty()
            && !self.in_line_continuation
    }

    fn is_brace_word_boundary(b: &[u8], idx: usize, prev_escaped: bool) -> bool {
        if prev_escaped {
            return false;
        }
        let prev_ok =
            idx == 0 || matches!(b[idx - 1], b' ' | b'\t' | b';' | b'(' | b')' | b'&' | b'|');
        let next_ok = idx + 1 >= b.len()
            || matches!(
                b[idx + 1],
                b' ' | b'\t' | b';' | b'(' | b')' | b'&' | b'|' | b'<' | b'>'
            );
        prev_ok && next_ok
    }

    fn parse_heredoc_delim(line: &str, start_after_ltlt: usize) -> Option<(String, bool, usize)> {
        let b = line.as_bytes();
        let mut bi = start_after_ltlt;
        let strip_tabs = if bi < b.len() && b[bi] == b'-' {
            bi += 1;
            true
        } else {
            false
        };
        while bi < b.len() && matches!(b[bi], b' ' | b'\t') {
            bi += 1;
        }
        if bi >= b.len() {
            return None;
        }
        let mut delim = String::new();
        let mut in_s = false;
        let mut in_ansi_s = false;
        let mut in_d = false;
        let mut saw_quote = false;
        while bi < b.len() {
            let cb = b[bi];
            if in_ansi_s {
                if cb == b'\\' {
                    if bi + 1 >= b.len() {
                        return None;
                    }
                    let next_ch = line[bi + 1..].chars().next()?;
                    delim.push(next_ch);
                    bi += 1 + next_ch.len_utf8();
                    continue;
                }
                if cb == b'\'' {
                    in_ansi_s = false;
                    bi += 1;
                    continue;
                }
                let ch = line[bi..].chars().next()?;
                delim.push(ch);
                bi += ch.len_utf8();
            } else if in_s {
                if cb == b'\'' {
                    in_s = false;
                    bi += 1;
                    continue;
                }
                let ch = line[bi..].chars().next()?;
                delim.push(ch);
                bi += ch.len_utf8();
            } else if in_d {
                if cb == b'\\' {
                    if bi + 1 >= b.len() {
                        return None;
                    }
                    if matches!(b[bi + 1], b'$' | b'`' | b'"' | b'\\') {
                        let next_ch = line[bi + 1..].chars().next()?;
                        delim.push(next_ch);
                        bi += 1 + next_ch.len_utf8();
                        continue;
                    }
                }
                if cb == b'"' {
                    in_d = false;
                    bi += 1;
                    continue;
                }
                let ch = line[bi..].chars().next()?;
                delim.push(ch);
                bi += ch.len_utf8();
            } else {
                if matches!(
                    cb,
                    b' ' | b'\t' | b';' | b'&' | b'|' | b'(' | b')' | b'<' | b'>'
                ) || (cb == b'#' && delim.is_empty() && !saw_quote)
                {
                    break;
                }
                if cb == b'\\' {
                    if bi + 1 >= b.len() {
                        return None;
                    }
                    let next_ch = line[bi + 1..].chars().next()?;
                    delim.push(next_ch);
                    bi += 1 + next_ch.len_utf8();
                    continue;
                }
                if cb == b'$' && bi + 1 < b.len() && b[bi + 1] == b'\'' {
                    in_ansi_s = true;
                    saw_quote = true;
                    bi += 2;
                    continue;
                }
                if cb == b'$' && bi + 1 < b.len() && b[bi + 1] == b'"' {
                    in_d = true;
                    saw_quote = true;
                    bi += 2;
                    continue;
                }
                if cb == b'\'' {
                    in_s = true;
                    saw_quote = true;
                    bi += 1;
                    continue;
                }
                if cb == b'"' {
                    in_d = true;
                    saw_quote = true;
                    bi += 1;
                    continue;
                }
                let ch = line[bi..].chars().next()?;
                delim.push(ch);
                bi += ch.len_utf8();
            }
        }
        if (delim.is_empty() && !saw_quote) || in_s || in_ansi_s || in_d {
            None
        } else {
            Some((delim, strip_tabs, bi))
        }
    }

    fn scan_param_expansion_closed(
        b: &[u8],
        start_after_open: usize,
        in_double: bool,
    ) -> (usize, bool) {
        Self::scan_param_expansion_closed_depth(b, start_after_open, in_double, 0)
    }

    fn scan_param_expansion_closed_depth(
        b: &[u8],
        start_after_open: usize,
        in_double: bool,
        depth: usize,
    ) -> (usize, bool) {
        if depth >= 64 {
            return (b.len(), false);
        }
        let mut bi = start_after_open;
        let mut p_sq = false;
        let mut p_ansi_sq = false;
        let mut p_dq = false;
        while bi < b.len() {
            let cb = b[bi];
            if p_ansi_sq {
                if cb == b'\\' && bi + 1 < b.len() {
                    bi += 2;
                    continue;
                }
                if cb == b'\'' {
                    p_ansi_sq = false;
                }
            } else if p_sq {
                if cb == b'\'' {
                    p_sq = false;
                }
            } else if p_dq {
                if cb == b'\\' && bi + 1 < b.len() {
                    bi += 2;
                    continue;
                }
                if cb == b'$' && bi + 1 < b.len() && b[bi + 1] == b'{' {
                    let (next_bi, closed) =
                        Self::scan_param_expansion_closed_depth(b, bi + 2, true, depth + 1);
                    if !closed {
                        return (next_bi, false);
                    }
                    bi = next_bi;
                    continue;
                }
                if cb == b'"' {
                    p_dq = false;
                }
            } else if cb == b'\\' && bi + 1 < b.len() {
                bi += 2;
                continue;
            } else if cb == b'$' && !in_double && bi + 1 < b.len() && b[bi + 1] == b'\'' {
                p_ansi_sq = true;
                bi += 2;
                continue;
            } else if cb == b'\'' && !in_double {
                p_sq = true;
            } else if cb == b'"' {
                p_dq = true;
            } else if cb == b'$' && bi + 1 < b.len() && b[bi + 1] == b'{' {
                let (next_bi, closed) =
                    Self::scan_param_expansion_closed_depth(b, bi + 2, in_double, depth + 1);
                if !closed {
                    return (next_bi, false);
                }
                bi = next_bi;
                continue;
            } else if cb == b'}' {
                return (bi + 1, true);
            }
            bi += 1;
        }
        (bi, false)
    }

    fn scan_param_expansion(b: &[u8], start_after_open: usize, in_double: bool) -> usize {
        Self::scan_param_expansion_closed(b, start_after_open, in_double).0
    }

    pub fn feed_line(&mut self, line: &str) {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some((delim, strip_tabs)) = self.heredoc_active.front() {
            let candidate = if *strip_tabs {
                line.trim_start_matches('\t')
            } else {
                line
            };
            if candidate == delim {
                self.heredoc_active.pop_front();
            }
            return;
        }
        let b = line.as_bytes();
        let mut bi = 0usize;
        let mut prev_escaped = false;
        let mut next_line_continuation = false;
        while bi < b.len() {
            let cb = b[bi];
            let param_active = self.param_stack.len()
                > self
                    .cmdsub_stack
                    .last()
                    .map_or(0, |cs| cs.outer_param_depth);
            if param_active {
                if let Some(frame) = self.param_stack.last_mut() {
                    if frame.p_ansi_sq {
                        if cb == b'\\' && bi + 1 < b.len() {
                            bi += 2;
                            prev_escaped = false;
                            continue;
                        }
                        if cb == b'\'' {
                            frame.p_ansi_sq = false;
                        }
                    } else if frame.p_sq {
                        if cb == b'\'' {
                            frame.p_sq = false;
                        }
                    } else if frame.p_dq {
                        if cb == b'\\' && bi + 1 < b.len() {
                            bi += 2;
                            prev_escaped = false;
                            continue;
                        }
                        if cb == b'$' && bi + 1 < b.len() && b[bi + 1] == b'(' {
                            if self.cmdsub_stack.len() < 64 {
                                let outer_param_depth = self.param_stack.len();
                                self.cmdsub_stack.push(BashCmdSubFrame {
                                    outer_param_depth,
                                    ..BashCmdSubFrame::default()
                                });
                            }
                            bi += 2;
                            prev_escaped = false;
                            continue;
                        }
                        if cb == b'$' && bi + 1 < b.len() && b[bi + 1] == b'{' {
                            if self.param_stack.len() < 64 {
                                self.param_stack.push(BashParamFrame {
                                    in_double: true,
                                    ..BashParamFrame::default()
                                });
                            }
                            bi += 2;
                            prev_escaped = false;
                            continue;
                        }
                        if cb == b'"' {
                            frame.p_dq = false;
                        }
                    } else if cb == b'\\' && bi + 1 < b.len() {
                        bi += 2;
                        prev_escaped = false;
                        continue;
                    } else if cb == b'$' && bi + 1 < b.len() && b[bi + 1] == b'(' {
                        if self.cmdsub_stack.len() < 64 {
                            let outer_param_depth = self.param_stack.len();
                            self.cmdsub_stack.push(BashCmdSubFrame {
                                outer_param_depth,
                                ..BashCmdSubFrame::default()
                            });
                        }
                        bi += 2;
                        prev_escaped = false;
                        continue;
                    } else if cb == b'$'
                        && !frame.in_double
                        && bi + 1 < b.len()
                        && b[bi + 1] == b'\''
                    {
                        frame.p_ansi_sq = true;
                        bi += 2;
                        prev_escaped = false;
                        continue;
                    } else if cb == b'\'' && !frame.in_double {
                        frame.p_sq = true;
                    } else if cb == b'"' {
                        frame.p_dq = true;
                    } else if cb == b'$' && bi + 1 < b.len() && b[bi + 1] == b'{' {
                        let in_double = frame.in_double;
                        if self.param_stack.len() < 64 {
                            self.param_stack.push(BashParamFrame {
                                in_double,
                                ..BashParamFrame::default()
                            });
                        }
                        bi += 2;
                        prev_escaped = false;
                        continue;
                    } else if cb == b'}' {
                        self.param_stack.pop();
                    }
                    prev_escaped = false;
                    bi += 1;
                    continue;
                }
            }
            if let Some(cs) = self.cmdsub_stack.last_mut() {
                if cs.in_ansi_sq {
                    if cb == b'\\' && bi + 1 < b.len() {
                        bi += 2;
                        prev_escaped = false;
                        continue;
                    }
                    if cb == b'\'' {
                        cs.in_ansi_sq = false;
                    }
                } else if cs.in_sq {
                    if cb == b'\'' {
                        cs.in_sq = false;
                    }
                } else if cs.in_dq {
                    if cb == b'\\' && bi + 1 < b.len() {
                        bi += 2;
                        prev_escaped = false;
                        continue;
                    }
                    if cb == b'$' && bi + 1 < b.len() && b[bi + 1] == b'(' {
                        if self.cmdsub_stack.len() < 64 {
                            let outer_param_depth = self.param_stack.len();
                            self.cmdsub_stack.push(BashCmdSubFrame {
                                outer_param_depth,
                                ..BashCmdSubFrame::default()
                            });
                        }
                        bi += 2;
                        prev_escaped = false;
                        continue;
                    }
                    if cb == b'$' && bi + 1 < b.len() && b[bi + 1] == b'{' {
                        if self.param_stack.len() < 64 {
                            self.param_stack.push(BashParamFrame {
                                in_double: true,
                                ..BashParamFrame::default()
                            });
                        }
                        bi += 2;
                        prev_escaped = false;
                        continue;
                    }
                    if cb == b'"' {
                        cs.in_dq = false;
                    }
                } else if cb == b'#'
                    && !prev_escaped
                    && (bi == 0
                        || matches!(
                            b[bi - 1],
                            b' ' | b'\t' | b';' | b'(' | b')' | b'&' | b'|' | b'<' | b'>'
                        ))
                {
                    break;
                } else if cb == b'\\' && bi + 1 < b.len() {
                    bi += 2;
                    prev_escaped = true;
                    continue;
                } else if cb == b'$' && bi + 1 < b.len() && b[bi + 1] == b'\'' {
                    cs.in_ansi_sq = true;
                    bi += 2;
                    prev_escaped = false;
                    continue;
                } else if cb == b'\'' {
                    cs.in_sq = true;
                } else if cb == b'"' {
                    cs.in_dq = true;
                } else if cb == b'$' && bi + 1 < b.len() && b[bi + 1] == b'(' {
                    if self.cmdsub_stack.len() < 64 {
                        let outer_param_depth = self.param_stack.len();
                        self.cmdsub_stack.push(BashCmdSubFrame {
                            outer_param_depth,
                            ..BashCmdSubFrame::default()
                        });
                    }
                    bi += 2;
                    prev_escaped = false;
                    continue;
                } else if cb == b'$' && bi + 1 < b.len() && b[bi + 1] == b'{' {
                    if self.param_stack.len() < 64 {
                        self.param_stack.push(BashParamFrame {
                            in_double: false,
                            ..BashParamFrame::default()
                        });
                    }
                    bi += 2;
                    prev_escaped = false;
                    continue;
                } else if cb == b'(' {
                    cs.paren_depth += 1;
                } else if cb == b')' {
                    if cs.paren_depth > 0 {
                        cs.paren_depth -= 1;
                    } else {
                        self.cmdsub_stack.pop();
                    }
                }
                prev_escaped = false;
                bi += 1;
                continue;
            }
            if self.in_ansi_sq {
                if cb == b'\\' && bi + 1 < b.len() {
                    bi += 2;
                    prev_escaped = false;
                    continue;
                }
                if cb == b'\'' {
                    self.in_ansi_sq = false;
                }
                prev_escaped = false;
                bi += 1;
                continue;
            }
            if self.in_sq {
                if cb == b'\'' {
                    self.in_sq = false;
                }
                prev_escaped = false;
                bi += 1;
                continue;
            }
            if self.in_dq {
                if cb == b'\\' && bi + 1 < b.len() {
                    bi += 2;
                    prev_escaped = false;
                    continue;
                }
                if cb == b'$' && bi + 1 < b.len() && b[bi + 1] == b'(' {
                    if self.cmdsub_stack.len() < 64 {
                        let outer_param_depth = self.param_stack.len();
                        self.cmdsub_stack.push(BashCmdSubFrame {
                            outer_param_depth,
                            ..BashCmdSubFrame::default()
                        });
                    }
                    bi += 2;
                    prev_escaped = false;
                    continue;
                }
                if cb == b'$' && bi + 1 < b.len() && b[bi + 1] == b'{' {
                    if self.param_stack.len() < 64 {
                        self.param_stack.push(BashParamFrame {
                            in_double: true,
                            ..BashParamFrame::default()
                        });
                    }
                    bi += 2;
                    prev_escaped = false;
                    continue;
                }
                if cb == b'"' {
                    self.in_dq = false;
                }
                prev_escaped = false;
                bi += 1;
                continue;
            }
            if cb == b'#'
                && !prev_escaped
                && (bi == 0
                    || matches!(
                        b[bi - 1],
                        b' ' | b'\t' | b';' | b'(' | b')' | b'&' | b'|' | b'<' | b'>'
                    ))
            {
                break;
            }
            match cb {
                b'\\' => {
                    if bi + 1 < b.len() {
                        bi += 2;
                        prev_escaped = true;
                        continue;
                    } else {
                        next_line_continuation = true;
                        break;
                    }
                }
                b'\'' => self.in_sq = true,
                b'"' => self.in_dq = true,
                b'$' if bi + 1 < b.len() && b[bi + 1] == b'\'' => {
                    self.in_ansi_sq = true;
                    bi += 2;
                    prev_escaped = false;
                    continue;
                }
                b'$' if bi + 2 < b.len() && b[bi + 1] == b'(' && b[bi + 2] == b'(' => {
                    if self.arith_parens.len() < 64 {
                        self.arith_parens.push(0);
                    }
                    bi += 3;
                    prev_escaped = false;
                    continue;
                }
                b'$' if bi + 1 < b.len() && b[bi + 1] == b'{' => {
                    if self.param_stack.len() < 64 {
                        self.param_stack.push(BashParamFrame {
                            in_double: false,
                            ..BashParamFrame::default()
                        });
                    }
                    bi += 2;
                    prev_escaped = false;
                    continue;
                }
                b'(' if !self.arith_parens.is_empty() => {
                    if let Some(top) = self.arith_parens.last_mut() {
                        *top += 1;
                    }
                }
                b'(' if !prev_escaped
                    && (bi == 0
                        || matches!(b[bi - 1], b' ' | b'\t' | b';' | b'(' | b'&' | b'|'))
                    && bi + 1 < b.len()
                    && b[bi + 1] == b'(' =>
                {
                    if self.arith_parens.len() < 64 {
                        self.arith_parens.push(0);
                    }
                    bi += 2;
                    prev_escaped = false;
                    continue;
                }
                b')' if !self.arith_parens.is_empty() => {
                    if let Some(top) = self.arith_parens.last_mut() {
                        if *top > 0 {
                            *top -= 1;
                        } else if bi + 1 < b.len() && b[bi + 1] == b')' {
                            self.arith_parens.pop();
                            bi += 2;
                            prev_escaped = false;
                            continue;
                        } else {
                            // Single `)` at depth 0 means `((` was a nested subshell `( (`
                            // rather than an arithmetic command.
                            self.arith_parens.pop();
                        }
                    }
                }
                b'<' if bi + 2 < b.len() && b[bi + 1] == b'<' && b[bi + 2] == b'<' => {
                    while bi < b.len() && b[bi] == b'<' {
                        bi += 1;
                    }
                    prev_escaped = false;
                    continue;
                }
                b'<' if self.arith_parens.is_empty()
                    && (bi == 0 || b[bi - 1] != b'<')
                    && bi + 1 < b.len()
                    && b[bi + 1] == b'<'
                    && b.get(bi + 2) != Some(&b'<') =>
                {
                    if let Some((delim, strip_tabs, next_bi)) =
                        Self::parse_heredoc_delim(line, bi + 2)
                    {
                        self.heredoc_pending.push_back((delim, strip_tabs));
                        bi = next_bi;
                        prev_escaped = false;
                        continue;
                    }
                }
                b'{' if self.arith_parens.is_empty()
                    && Self::is_brace_word_boundary(b, bi, prev_escaped) =>
                {
                    self.brace_depth += 1;
                }
                b'}' if self.arith_parens.is_empty()
                    && Self::is_brace_word_boundary(b, bi, prev_escaped) =>
                {
                    self.brace_depth = self.brace_depth.saturating_sub(1);
                }
                _ => {}
            }
            prev_escaped = false;
            bi += 1;
        }
        self.in_line_continuation = next_line_continuation;
        if !self.in_line_continuation
            && !self.in_sq
            && !self.in_ansi_sq
            && !self.in_dq
            && self.param_stack.is_empty()
            && self.cmdsub_stack.is_empty()
            && self.arith_parens.is_empty()
            && !self.heredoc_pending.is_empty()
        {
            self.heredoc_active.append(&mut self.heredoc_pending);
        }
    }
}

fn sha256sums_references_release_var(lines: &[String]) -> bool {
    let mut tracker = BashBraceTracker::default();
    let mut i = 0usize;
    while i < lines.len() {
        let trimmed = lines[i].trim_start();
        let rest_opt = if tracker.is_top_level() {
            trimmed.strip_prefix("sha256sums=(")
        } else {
            None
        };
        let Some(rest) = rest_opt else {
            tracker.feed_line(&lines[i]);
            i += 1;
            continue;
        };
        let mut in_single = false;
        let mut in_ansi_single = false;
        let mut in_double = false;
        let mut combined = String::new();
        let (first_part, mut closed) =
            scan_bash_array_line(rest, &mut in_single, &mut in_ansi_single, &mut in_double);
        combined.push_str(&first_part);
        tracker.feed_line(&lines[i]);
        i += 1;
        while !closed && i < lines.len() {
            let (part, found_close) = scan_bash_array_line(
                &lines[i],
                &mut in_single,
                &mut in_ansi_single,
                &mut in_double,
            );
            combined.push('\n');
            combined.push_str(&part);
            closed = found_close;
            tracker.feed_line(&lines[i]);
            i += 1;
        }
        if closed
            && !in_single
            && !in_ansi_single
            && !in_double
            && shell_expr_references_var(&combined, "_release_sha256")
        {
            return true;
        }
    }
    false
}

/// Rewrites the release tarball SHA-256 checksum in a `PKGBUILD` with `sha256`.
///
/// Supports both:
/// - `_release_sha256='...'` (preserving `sha256sums=("${UCC_TARBALL_SHA256:-$_release_sha256}")`),
/// - direct non-empty single-line or multi-line `sha256sums=('...')` declarations (e.g. `'SKIP'`,
///   placeholders, or old hashes), preserving trailing `#` comments outside quotes.
///
/// Empty `sha256sums=()` declarations (used for local `UCC_SOURCE_DIR` builds) and all other
/// lines, comments, indentation, and trailing newline conventions are preserved verbatim.
pub fn rewrite_pkgbuild_sha256(content: &str, sha256: &str) -> Result<String, String> {
    let normalized = validate_sha256_hex(sha256)?;
    let trailing_nl = content.ends_with('\n');
    let mut lines: Vec<String> = content.lines().map(ToString::to_string).collect();

    // First, check for the `_release_sha256=...` variable pattern used with `UCC_TARBALL_SHA256`
    // at top-level (outside shell function bodies `{ ... }`, including indented `if/else` blocks).
    let mut release_var_count = 0usize;
    let mut tracker = BashBraceTracker::default();
    for line in &mut lines {
        let mut replacement = None;
        if tracker.is_top_level() {
            let code = strip_bash_comment(line);
            let comment_suffix = &line[code.len()..];
            let trimmed = code.trim_start();
            let indent = &code[..code.len() - trimmed.len()];
            if let Some(rest) = trimmed.strip_prefix("_release_sha256=") {
                let tok_end = if rest.starts_with(|c: char| c.is_ascii_whitespace()) {
                    0
                } else {
                    match first_shell_token_span(rest)? {
                        Some((_, end)) => end,
                        None => 0,
                    }
                };
                let trailing = &rest[tok_end..];
                replacement = Some(format!(
                    "{indent}_release_sha256='{normalized}'{trailing}{comment_suffix}"
                ));
                release_var_count += 1;
            }
        }
        if let Some(rep) = replacement {
            *line = rep;
        }
        tracker.feed_line(line);
    }
    if release_var_count == 1 {
        if !sha256sums_references_release_var(&lines) {
            return Err(
                "Found _release_sha256= in PKGBUILD, but no sha256sums=(...) entry references $_release_sha256"
                    .to_string(),
            );
        }
        let mut out = lines.join("\n");
        if trailing_nl {
            out.push('\n');
        }
        return Ok(out);
    }
    if release_var_count > 1 {
        return Err(format!(
            "Found {release_var_count} _release_sha256= entries in PKGBUILD; expected at most 1"
        ));
    }

    // Fallback: update the single non-empty top-level `sha256sums=(...)` entry directly.
    let mut replaced_count = 0usize;
    let mut fallback_tracker = BashBraceTracker::default();
    let mut i = 0usize;
    while i < lines.len() {
        if !fallback_tracker.is_top_level() {
            fallback_tracker.feed_line(&lines[i]);
            i += 1;
            continue;
        }
        let code = strip_bash_comment(&lines[i]);
        let code_trimmed_end = code.trim_end();
        let trimmed = code_trimmed_end.trim_start();
        let indent_len = code_trimmed_end.len() - trimmed.len();

        let Some(rest) = trimmed.strip_prefix("sha256sums=(") else {
            fallback_tracker.feed_line(&lines[i]);
            i += 1;
            continue;
        };

        if let Some(close_pos) = find_unquoted_close_paren(rest) {
            let inner = &rest[..close_pos];
            let after_close = &rest[close_pos + 1..];
            let inner_trimmed = inner.trim();
            if inner_trimmed.is_empty() {
                // Preserve local-source `sha256sums=()` branch untouched.
                fallback_tracker.feed_line(&lines[i]);
                i += 1;
                continue;
            }
            let indent = code[..indent_len].to_string();
            let ws_before_comment = code[code_trimmed_end.len()..].to_string();
            let comment_suffix = lines[i][code.len()..].to_string();
            let Some((_, first_end)) = first_shell_token_span(inner_trimmed)? else {
                fallback_tracker.feed_line(&lines[i]);
                i += 1;
                continue;
            };
            let trailing = inner_trimmed[first_end..].trim_start();
            let rebuilt = if trailing.is_empty() {
                format!("{indent}sha256sums=('{normalized}'){after_close}")
            } else {
                format!("{indent}sha256sums=('{normalized}' {trailing}){after_close}")
            };
            lines[i] = if comment_suffix.is_empty() {
                rebuilt
            } else {
                format!("{rebuilt}{ws_before_comment}{comment_suffix}")
            };
            replaced_count += 1;
            fallback_tracker.feed_line(&lines[i]);
            i += 1;
            continue;
        }

        // Multiline `sha256sums=( ... )`: scan forward for the closing `)` outside quotes/comments.
        let mut first_token_loc: Option<(usize, usize, usize)> = None;
        let mut closed_line: Option<usize> = None;
        let start_col = indent_len + "sha256sums=(".len();
        if let Some((rel_s, rel_e)) = first_shell_token_span(&code[start_col..])? {
            first_token_loc = Some((i, start_col + rel_s, start_col + rel_e));
        }

        let mut in_single = false;
        let mut in_ansi_single = false;
        let mut in_double = false;
        let _ = scan_bash_array_line(
            &code[start_col..],
            &mut in_single,
            &mut in_ansi_single,
            &mut in_double,
        );
        let mut j = i + 1;
        while j < lines.len() {
            let was_quoted = in_single || in_ansi_single || in_double;
            let (scanned, is_closed) = scan_bash_array_line(
                &lines[j],
                &mut in_single,
                &mut in_ansi_single,
                &mut in_double,
            );
            if !was_quoted && first_token_loc.is_none() {
                if let Some((rel_s, rel_e)) = first_shell_token_span(&scanned)? {
                    first_token_loc = Some((j, rel_s, rel_e));
                }
            }
            if is_closed {
                closed_line = Some(j);
                break;
            }
            j += 1;
        }

        let Some(end_idx) = closed_line else {
            return Err("Unterminated multiline sha256sums=(...) entry in PKGBUILD".to_string());
        };

        if let Some((tok_line, tok_start, tok_end)) = first_token_loc {
            let updated = {
                let target = &lines[tok_line];
                format!(
                    "{}'{normalized}'{}",
                    &target[..tok_start],
                    &target[tok_end..]
                )
            };
            lines[tok_line] = updated;
            replaced_count += 1;
        }
        for line_ref in &lines[i..=end_idx] {
            fallback_tracker.feed_line(line_ref);
        }
        i = end_idx + 1;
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
            Ok(out)
        }
        n => Err(format!(
            "Found {n} non-empty sha256sums=(...) entries in PKGBUILD; expected exactly 1"
        )),
    }
}

/// Updates the release tarball SHA-256 checksum in the `PKGBUILD` file at `pkgbuild_path`.
///
/// Returns `Ok(true)` if the file content changed (or would change under `dry_run`), and
/// `Ok(false)` if the checksum already matched `sha256`.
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

    const SAMPLE_HASH_A: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const SAMPLE_HASH_B: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

    const SAMPLE_PKGBUILD_VAR: &str = "\
# ucc-rusted release; no private settings or kernel driver bundled.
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
# ucc-rusted release; no private settings or kernel driver bundled.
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
prepare() {
  true
}
";

    #[test]
    fn rewrite_pkgbuild_updates_release_sha256_var_and_preserves_env_override() {
        let updated = rewrite_pkgbuild_sha256(SAMPLE_PKGBUILD_VAR, SAMPLE_HASH_A).unwrap();
        assert!(updated.contains(&format!("_release_sha256='{SAMPLE_HASH_A}'\n")));
        assert!(updated.contains("  sha256sums=(\"${UCC_TARBALL_SHA256:-$_release_sha256}\")\n"));
        assert!(updated.contains("  sha256sums=()\n"));
        assert!(updated.starts_with("# ucc-rusted release;"));
        assert!(updated.ends_with("prepare() {\n  true\n}\n"));

        // Updating an already-populated hash with an uppercase digest normalizes it.
        let upper = SAMPLE_HASH_B.to_ascii_uppercase();
        let updated2 = rewrite_pkgbuild_sha256(&updated, &upper).unwrap();
        assert!(updated2.contains(&format!("_release_sha256='{SAMPLE_HASH_B}'\n")));
        assert!(!updated2.contains(SAMPLE_HASH_A));
    }

    #[test]
    fn rewrite_pkgbuild_replaces_skip_and_preserves_local_branch_and_other_lines() {
        let updated = rewrite_pkgbuild_sha256(SAMPLE_PKGBUILD_SKIP, SAMPLE_HASH_A).unwrap();
        assert!(updated.contains("  sha256sums=()\n"));
        assert!(updated.contains(&format!("  sha256sums=('{SAMPLE_HASH_A}')\n")));
        assert!(!updated.contains("'SKIP'"));
        assert!(updated.starts_with("# ucc-rusted release;"));
        assert!(updated.ends_with("prepare() {\n  true\n}\n"));
    }

    #[test]
    fn rewrite_pkgbuild_replaces_existing_hash_and_normalizes_uppercase() {
        let with_old = rewrite_pkgbuild_sha256(SAMPLE_PKGBUILD_SKIP, SAMPLE_HASH_A).unwrap();
        let upper = SAMPLE_HASH_B.to_ascii_uppercase();
        let updated = rewrite_pkgbuild_sha256(&with_old, &upper).unwrap();
        assert!(updated.contains(&format!("  sha256sums=('{SAMPLE_HASH_B}')\n")));
        assert!(!updated.contains(SAMPLE_HASH_A));
        assert!(updated.contains("  sha256sums=()\n"));
    }

    #[test]
    fn rewrite_pkgbuild_replaces_double_quoted_placeholder_and_preserves_extra_entries() {
        let extra = "a".repeat(64);
        let input = format!("pkgname=ucc-rusted\nsha256sums=(\"REPLACE_WITH_SHA256\" '{extra}')\n");
        let updated = rewrite_pkgbuild_sha256(&input, SAMPLE_HASH_A).unwrap();
        assert_eq!(
            updated,
            format!("pkgname=ucc-rusted\nsha256sums=('{SAMPLE_HASH_A}' '{extra}')\n")
        );
    }

    #[test]
    fn rewrite_pkgbuild_preserves_inline_comment_and_handles_multiline_sha256sums() {
        let with_comment = "pkgname=ucc-rusted\n  sha256sums=('SKIP') # release tarball\n";
        let updated = rewrite_pkgbuild_sha256(with_comment, SAMPLE_HASH_A).unwrap();
        assert_eq!(
            updated,
            format!("pkgname=ucc-rusted\n  sha256sums=('{SAMPLE_HASH_A}') # release tarball\n")
        );

        let extra = "b".repeat(64);
        let multiline =
            format!("pkgname=ucc-rusted\nsha256sums=(\n  'SKIP' # main tarball\n  '{extra}'\n)\n");
        let updated_ml = rewrite_pkgbuild_sha256(&multiline, SAMPLE_HASH_A).unwrap();
        assert_eq!(
            updated_ml,
            format!(
                "pkgname=ucc-rusted\nsha256sums=(\n  '{SAMPLE_HASH_A}' # main tarball\n  '{extra}'\n)\n"
            )
        );

        let unterminated = "pkgname=ucc-rusted\nsha256sums=(\n  'SKIP'\n";
        let err = rewrite_pkgbuild_sha256(unterminated, SAMPLE_HASH_A).unwrap_err();
        assert!(
            err.contains("Unterminated multiline"),
            "expected diagnostic error for unterminated multiline sha256sums, got: {err}"
        );
    }

    #[test]
    fn rewrite_pkgbuild_rejects_invalid_digest_and_missing_or_duplicate_entries() {
        assert!(rewrite_pkgbuild_sha256(SAMPLE_PKGBUILD_VAR, "SKIP").is_err());
        assert!(rewrite_pkgbuild_sha256(SAMPLE_PKGBUILD_VAR, "deadbeef").is_err());
        assert!(rewrite_pkgbuild_sha256(SAMPLE_PKGBUILD_VAR, &"g".repeat(64)).is_err());

        let only_empty = "pkgname=ucc-rusted\nsha256sums=()\n";
        assert!(rewrite_pkgbuild_sha256(only_empty, SAMPLE_HASH_A).is_err());

        let duplicate_sums = "sha256sums=('SKIP')\nsha256sums=('SKIP')\n";
        assert!(rewrite_pkgbuild_sha256(duplicate_sums, SAMPLE_HASH_A).is_err());

        let duplicate_vars = "_release_sha256='0'\n_release_sha256='1'\n";
        assert!(rewrite_pkgbuild_sha256(duplicate_vars, SAMPLE_HASH_A).is_err());
    }

    #[test]
    fn update_pkgbuild_from_tarball_respects_dry_run_and_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let pkgbuild = tmp.path().join("PKGBUILD");
        let tarball = tmp.path().join("ucc-rusted-1.0.0.tar.gz");
        fs::write(&pkgbuild, SAMPLE_PKGBUILD_VAR).unwrap();
        fs::write(&tarball, b"release-tarball-payload").unwrap();

        let expected = compute_file_sha256(&tarball).unwrap();
        assert_eq!(expected, sha256_hex(b"release-tarball-payload"));

        // Dry run reports change without modifying the file.
        assert!(update_pkgbuild_sha256(&pkgbuild, &expected, true).unwrap());
        assert_eq!(fs::read_to_string(&pkgbuild).unwrap(), SAMPLE_PKGBUILD_VAR);

        // Real run updates PKGBUILD.
        assert!(update_pkgbuild_sha256(&pkgbuild, &expected, false).unwrap());
        let after = fs::read_to_string(&pkgbuild).unwrap();
        assert!(after.contains(&format!("_release_sha256='{expected}'\n")));

        // Second run is a no-op (idempotent).
        assert!(!update_pkgbuild_sha256(&pkgbuild, &expected, false).unwrap());
    }

    #[test]
    fn compute_file_sha256_rejects_missing_and_empty_files() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(compute_file_sha256(&tmp.path().join("missing.tar.gz")).is_err());

        let empty = tmp.path().join("empty.tar.gz");
        fs::write(&empty, b"").unwrap();
        assert!(compute_file_sha256(&empty).is_err());
    }

    #[test]
    fn parse_release_args_handles_flags_and_rejects_conflicts() {
        let parsed = parse_release_args(&[
            "1.0.0".to_string(),
            "--dry-run".to_string(),
            "--tarball".to_string(),
            "dist/ucc-1.0.0.tar.gz".to_string(),
        ])
        .unwrap();
        assert_eq!(parsed.version, "1.0.0");
        assert!(parsed.dry_run);
        assert_eq!(
            parsed.checksum,
            Some(ReleaseChecksumSource::Tarball(PathBuf::from(
                "dist/ucc-1.0.0.tar.gz"
            )))
        );

        let with_digest = parse_release_args(&[
            "1.0.0".to_string(),
            "--sha256".to_string(),
            SAMPLE_HASH_A.to_ascii_uppercase(),
        ])
        .unwrap();
        assert_eq!(
            with_digest.checksum,
            Some(ReleaseChecksumSource::Digest(SAMPLE_HASH_A.to_string()))
        );

        // Mutually exclusive flags are rejected.
        assert!(parse_release_args(&[
            "1.0.0".to_string(),
            "--tarball".to_string(),
            "a.tar.gz".to_string(),
            "--sha256".to_string(),
            SAMPLE_HASH_A.to_string(),
        ])
        .is_err());

        // Invalid digest is rejected.
        assert!(parse_release_args(&[
            "1.0.0".to_string(),
            "--sha256".to_string(),
            "not-a-hash".to_string(),
        ])
        .is_err());
    }

    #[test]
    fn rewrite_pkgbuild_single_line_handles_quoted_tokens_with_spaces() {
        let single_quoted = "pkgname=ucc-rusted\nsha256sums=('placeholder with spaces')\n";
        assert_eq!(
            rewrite_pkgbuild_sha256(single_quoted, SAMPLE_HASH_A).unwrap(),
            format!("pkgname=ucc-rusted\nsha256sums=('{SAMPLE_HASH_A}')\n")
        );

        let extra = "c".repeat(64);
        let with_extra = format!(
            "pkgname=ucc-rusted\nsha256sums=(\"REPLACE WITH SHA256\" '{extra}' 'keep spaces')\n"
        );
        assert_eq!(
            rewrite_pkgbuild_sha256(&with_extra, SAMPLE_HASH_A).unwrap(),
            format!("pkgname=ucc-rusted\nsha256sums=('{SAMPLE_HASH_A}' '{extra}' 'keep spaces')\n")
        );
    }

    #[test]
    fn rewrite_pkgbuild_single_line_handles_quoted_paren_trailing_comment_and_unclosed_quotes() {
        let with_quoted_paren_and_comment =
            "pkgname=ucc-rusted\nsha256sums=('placeholder)val') ; # trailing comment\n";
        assert_eq!(
            rewrite_pkgbuild_sha256(with_quoted_paren_and_comment, SAMPLE_HASH_A).unwrap(),
            format!("pkgname=ucc-rusted\nsha256sums=('{SAMPLE_HASH_A}') ; # trailing comment\n")
        );

        let unclosed_single = "pkgname=ucc-rusted\nsha256sums=('unclosed)\n";
        let err_single = rewrite_pkgbuild_sha256(unclosed_single, SAMPLE_HASH_A).unwrap_err();
        assert!(
            err_single.contains("Unterminated single-quoted"),
            "expected unclosed single-quote error, got: {err_single}"
        );

        let unclosed_double = "pkgname=ucc-rusted\nsha256sums=(\"unclosed)\n";
        let err_double = rewrite_pkgbuild_sha256(unclosed_double, SAMPLE_HASH_A).unwrap_err();
        assert!(
            err_double.contains("Unterminated double-quoted"),
            "expected unclosed double-quote error, got: {err_double}"
        );

        assert!(first_shell_token_span("'unclosed").is_err());
        assert!(first_shell_token_span("\"unclosed\\\"").is_err());
    }

    #[test]
    fn rewrite_pkgbuild_works_on_live_repo_pkgbuild() {
        for rel in [
            "../../PKGBUILD",
            "../../kernel/uwcc-rs/packaging/arch/PKGBUILD",
        ] {
            let pkgbuild_path = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
            let content = fs::read_to_string(&pkgbuild_path).unwrap();
            let updated = rewrite_pkgbuild_sha256(&content, SAMPLE_HASH_A).unwrap();
            assert_ne!(updated, content, "expected {rel} to be updated");
            assert!(
                updated.contains(&format!("_release_sha256='{SAMPLE_HASH_A}'")),
                "expected updated _release_sha256 in {rel}"
            );
        }
    }

    #[test]
    fn parse_release_args_rejects_duplicate_tarball_and_sha256_flags() {
        let dup_tarball = parse_release_args(&[
            "1.0.0".to_string(),
            "--tarball".to_string(),
            "a.tar.gz".to_string(),
            "--tarball".to_string(),
            "b.tar.gz".to_string(),
        ])
        .unwrap_err();
        assert!(
            dup_tarball.contains("Duplicate --tarball flag"),
            "expected duplicate --tarball error, got: {dup_tarball}"
        );

        let dup_sha256 = parse_release_args(&[
            "1.0.0".to_string(),
            "--sha256".to_string(),
            SAMPLE_HASH_A.to_string(),
            "--sha256".to_string(),
            SAMPLE_HASH_B.to_string(),
        ])
        .unwrap_err();
        assert!(
            dup_sha256.contains("Duplicate --sha256 flag"),
            "expected duplicate --sha256 error, got: {dup_sha256}"
        );
    }

    #[test]
    fn rewrite_pkgbuild_release_sha256_only_matches_col0_and_preserves_trailing_commands() {
        let content = concat!(
            "pkgname=ucc-rusted\n",
            "_release_sha256='SKIP'; export _release_sha256 # keep comment\n",
            "sha256sums=(\"${UCC_TARBALL_SHA256:-$_release_sha256}\")\n",
            "build() {\n",
            "  _release_sha256='local-value'\n",
            "}\n",
        );
        let updated = rewrite_pkgbuild_sha256(content, SAMPLE_HASH_A).unwrap();
        assert_eq!(
            updated,
            format!(
                "pkgname=ucc-rusted\n_release_sha256='{SAMPLE_HASH_A}'; export _release_sha256 # keep comment\nsha256sums=(\"${{UCC_TARBALL_SHA256:-$_release_sha256}}\")\nbuild() {{\n  _release_sha256='local-value'\n}}\n"
            )
        );

        let unquoted = "pkgname=ucc-rusted\n_release_sha256=SKIP; echo ok # note\nsha256sums=(\"$_release_sha256\")\n";
        assert_eq!(
            rewrite_pkgbuild_sha256(unquoted, SAMPLE_HASH_A).unwrap(),
            format!("pkgname=ucc-rusted\n_release_sha256='{SAMPLE_HASH_A}'; echo ok # note\nsha256sums=(\"$_release_sha256\")\n")
        );

        let unreferenced = "pkgname=ucc-rusted\n_release_sha256='SKIP'\nsha256sums=('SKIP')\n";
        let err = rewrite_pkgbuild_sha256(unreferenced, SAMPLE_HASH_A)
            .expect_err("unused _release_sha256 must fail closed");
        assert!(err.contains("no sha256sums=(...) entry references $_release_sha256"));
    }
    #[cfg(unix)]
    #[test]
    fn r3_001_update_pkgbuild_sha256_rejects_symlink_and_fifo_without_blocking() {
        use std::os::unix::fs::symlink;
        use std::time::{Duration, Instant};

        let tmp = tempfile::tempdir().unwrap();
        let real_pkg = tmp.path().join("PKGBUILD.real");
        let original = "pkgname=ucc\n_release_sha256=SKIP\nsha256sums=('SKIP')\n";
        fs::write(&real_pkg, original).unwrap();
        let sym_pkg = tmp.path().join("PKGBUILD");
        symlink(&real_pkg, &sym_pkg).unwrap();

        for dry_run in [true, false] {
            let err = update_pkgbuild_sha256(&sym_pkg, SAMPLE_HASH_A, dry_run)
                .expect_err("symlink PKGBUILD must be rejected");
            assert!(
                err.contains("Cannot read") || err.contains("symlink"),
                "unexpected symlink error: {err}"
            );
        }
        assert!(sym_pkg.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&real_pkg).unwrap(), original);

        let fifo_pkg = tmp.path().join("PKGBUILD.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo_pkg)
            .status()
            .expect("mkfifo should be available on unix");
        assert!(status.success(), "mkfifo failed");
        let start = Instant::now();
        for dry_run in [true, false] {
            let err = update_pkgbuild_sha256(&fifo_pkg, SAMPLE_HASH_A, dry_run)
                .expect_err("FIFO PKGBUILD must be rejected without blocking");
            assert!(err.contains("Cannot read"), "unexpected FIFO error: {err}");
        }
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "FIFO rejection took too long: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn round30_release_indented_comment_var_quoting_and_escaped_space() {
        // R5-P1-1: indented comment / whitespace line in fallback path must not panic.
        let pkgbuild = "pkgname=ucc\n    # indented comment\n    \nsha256sums=('SKIP')\n";
        let updated = rewrite_pkgbuild_sha256(pkgbuild, SAMPLE_HASH_A).unwrap();
        assert!(updated.contains(&format!("sha256sums=('{SAMPLE_HASH_A}')")));

        // R5-P2-1: single-quoted / prefix-collision / unterminated rejected; parameter expansion accepted.
        let single_quoted = "_release_sha256='SKIP'\nsha256sums=('$_release_sha256')\n";
        assert!(rewrite_pkgbuild_sha256(single_quoted, SAMPLE_HASH_A).is_err());

        let prefix_collision = "_release_sha256='SKIP'\nsha256sums=(\"$_release_sha256_alt\")\n";
        assert!(rewrite_pkgbuild_sha256(prefix_collision, SAMPLE_HASH_A).is_err());

        let unterminated = "_release_sha256='SKIP'\nsha256sums=(\n  \"$_release_sha256\"\n";
        assert!(rewrite_pkgbuild_sha256(unterminated, SAMPLE_HASH_A).is_err());

        let default_expansion =
            "_release_sha256='SKIP'\nsha256sums=(\"${_release_sha256:-SKIP}\")\n";
        let ok = rewrite_pkgbuild_sha256(default_expansion, SAMPLE_HASH_A).unwrap();
        assert!(ok.contains(&format!("_release_sha256='{SAMPLE_HASH_A}'")));

        // R5-P3-2: `#` after escaped space is not a comment.
        assert_eq!(strip_bash_comment(r"foo\ #bar"), r"foo\ #bar");
        assert_eq!(strip_bash_comment("foo #bar"), "foo ");
    }

    #[test]
    fn round31_unterminated_param_expansion_and_multiline_quoted_sha256sums() {
        assert!(!shell_expr_references_var(
            "${_release_sha256",
            "_release_sha256"
        ));
        assert!(!shell_expr_references_var(
            "${_release_sha256:-fallback",
            "_release_sha256"
        ));
        assert!(shell_expr_references_var(
            "${_release_sha256}",
            "_release_sha256"
        ));
        assert!(shell_expr_references_var(
            "${_release_sha256:-SKIP}",
            "_release_sha256"
        ));

        let multiline_quoted = vec![
            "sha256sums=(".to_string(),
            "  'line1)".to_string(),
            "  $_release_sha256'".to_string(),
            ")".to_string(),
        ];
        assert!(
            !sha256sums_references_release_var(&multiline_quoted),
            "single-quoted $_release_sha256 across lines must not be treated as a live reference"
        );

        // R5-P3-2: bare `{` inside `${...}` must not increment brace_depth.
        assert!(shell_expr_references_var(
            "${_release_sha256:-{x}",
            "_release_sha256"
        ));
        // R5-P3-3: `#` after escaped space in scan_bash_array_line is not a comment.
        let mut sq = false;
        let mut ansi_sq = false;
        let mut dq = false;
        let (out, closed) = scan_bash_array_line(
            r"foo\ #bar $_release_sha256)",
            &mut sq,
            &mut ansi_sq,
            &mut dq,
        );
        assert!(closed);
        assert!(out.contains("$_release_sha256"), "unexpected out: {out}");
    }
    #[test]
    fn round35_first_shell_token_span_escapes_control_ops_and_composite_quotes() {
        assert_eq!(
            first_shell_token_span(r"foo\ bar 'extra'").unwrap(),
            Some((0, 8))
        );
        assert_eq!(
            first_shell_token_span("SKIP&&export _release_sha256").unwrap(),
            Some((0, 4))
        );
        assert_eq!(
            first_shell_token_span("'SKIP''extra' next").unwrap(),
            Some((0, 13))
        );
        assert_eq!(
            first_shell_token_span("foo'bar baz' next").unwrap(),
            Some((0, 12))
        );

        let chained =
            "_release_sha256=SKIP&&export _release_sha256\nsha256sums=(\"$_release_sha256\")\n";
        let rewritten = rewrite_pkgbuild_sha256(chained, SAMPLE_HASH_A).unwrap();
        assert!(
            rewritten.contains(&format!(
                "_release_sha256='{SAMPLE_HASH_A}'&&export _release_sha256"
            )),
            "chained &&export must be preserved: {rewritten}"
        );
    }

    #[test]
    fn round37_rewrite_pkgbuild_sha256_preserves_indented_release_var() {
        let indented = "if [[ -z \"${UCC_SOURCE_DIR:-}\" ]]; then\n  _release_sha256='SKIP' # keep\n  sha256sums=(\"${UCC_TARBALL_SHA256:-$_release_sha256}\")\nfi\n";
        let rewritten = rewrite_pkgbuild_sha256(indented, SAMPLE_HASH_A).unwrap();
        assert!(
            rewritten.contains(&format!("  _release_sha256='{SAMPLE_HASH_A}' # keep")),
            "indented _release_sha256= must be rewritten preserving indent and comment: {rewritten}"
        );
    }

    #[test]
    fn round38_bash_brace_tracker_param_expansion_multiline_quote_and_function_body() {
        // R1-P2-1: bare `{` inside `${...}` and multiline quotes with `{` must not desync brace_depth.
        let tricky = concat!(
            "desc='line1 {\n",
            "line2'\n",
            "x=${foo:-{bar}\n",
            "_release_sha256='SKIP'\n",
            "sha256sums=(\"${UCC_TARBALL_SHA256:-$_release_sha256}\")\n",
        );
        let rewritten = rewrite_pkgbuild_sha256(tricky, SAMPLE_HASH_A).unwrap();
        assert!(rewritten.contains(&format!("_release_sha256='{SAMPLE_HASH_A}'")));

        // R1-P3-1: sha256sums=(...) inside a shell function body must be ignored.
        let in_func_ref = concat!(
            "_release_sha256='SKIP'\n",
            "prepare() {\n",
            "  sha256sums=(\"$_release_sha256\")\n",
            "}\n",
        );
        assert!(rewrite_pkgbuild_sha256(in_func_ref, SAMPLE_HASH_A).is_err());

        let in_func_fallback = concat!(
            "build() {\n",
            "  sha256sums=('SKIP')\n",
            "}\n",
            "sha256sums=('SKIP')\n",
        );
        let rewritten_fb = rewrite_pkgbuild_sha256(in_func_fallback, SAMPLE_HASH_A).unwrap();
        assert!(rewritten_fb.contains("  sha256sums=('SKIP')\n"));
        assert!(rewritten_fb.contains(&format!("\nsha256sums=('{SAMPLE_HASH_A}')\n")));
    }

    #[test]
    fn round49_double_quoted_param_expansion_with_single_quote() {
        let digest = "a".repeat(64);
        let input = concat!(
            "pkgdesc=\"${_prefix:-user's} tool\"\n",
            "_release_sha256=\"${UCC_RELEASE_SHA256:-0000000000000000000000000000000000000000000000000000000000000000}\"\n",
            "sha256sums=(\"${_prefix:-'}$_release_sha256\")\n",
        );
        let out = rewrite_pkgbuild_sha256(input, &digest)
            .expect("single quote inside double-quoted ${...} must not desync tracker");
        assert!(
            out.contains(&format!("_release_sha256='{digest}'")),
            "expected updated _release_sha256 in output:\n{out}"
        );
        assert!(
            out.contains("sha256sums=(\"${_prefix:-'}$_release_sha256\")"),
            "sha256sums referencing _release_sha256 after single quote in double-quoted ${{...}} must remain intact:\n{out}"
        );
        // Also cover direct `${_release_sha256:-'}` branch.
        let direct = concat!(
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"${_release_sha256:-'}\")\n",
        );
        let out_direct = rewrite_pkgbuild_sha256(direct, &digest)
            .expect("single quote inside double-quoted ${_release_sha256:-'} must match");
        assert!(out_direct.contains(&format!("_release_sha256='{digest}'")));
    }

    #[test]
    fn round50_nested_double_quotes_in_param_expansion() {
        let digest = "b".repeat(64);
        // 1. Nested double quotes containing `'` or `)` inside `"${var:-"..."}"`.
        let with_sq = concat!(
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"${UCC_TARBALL_SHA256:-\"'\"}$_release_sha256\")\n",
        );
        let out_sq = rewrite_pkgbuild_sha256(with_sq, &digest)
            .expect("nested double-quoted single quote inside ${...} must not desync");
        assert!(out_sq.contains(&format!("_release_sha256='{digest}'")));
        assert!(shell_expr_references_var(
            "\"${UCC_TARBALL_SHA256:-\"'\"}$_release_sha256\"",
            "_release_sha256"
        ));

        let with_paren = concat!(
            "_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n",
            "sha256sums=(\"${UCC_TARBALL_SHA256:-\")\"}$_release_sha256\")\n",
        );
        let out_paren = rewrite_pkgbuild_sha256(with_paren, &digest)
            .expect("nested double-quoted `)` inside ${...} must not prematurely close array");
        assert!(out_paren.contains(&format!("_release_sha256='{digest}'")));

        // 2. Fallback rewrite with nested `)` inside `"${_prefix:-")"}"`.
        let fallback = "sha256sums=(\"${_prefix:-\")\"}\")\n";
        let out_fb = rewrite_pkgbuild_sha256(fallback, &digest)
            .expect("find_unquoted_close_paren must ignore `)` inside nested double-quoted ${...}");
        assert_eq!(out_fb, format!("sha256sums=('{digest}')\n"));
    }

    #[test]
    fn round51_unquoted_and_nested_dq_param_expansions() {
        let digest = "c".repeat(64);
        // R1-51-P2-1: unquoted ${...} containing `)` or `;` or `#` must not prematurely close array/token/comment
        let unquoted_paren = "sha256sums=(${_prefix:-)})\n";
        let out_up = rewrite_pkgbuild_sha256(unquoted_paren, &digest)
            .expect("unquoted ${_prefix:-)} must not close sha256sums=(...) prematurely");
        assert_eq!(out_up, format!("sha256sums=('{digest}')\n"));

        let unquoted_semi = concat!(
            "_release_sha256=${_prefix:-a;b}\n",
            "sha256sums=(\"$_release_sha256\")\n",
        );
        let out_us = rewrite_pkgbuild_sha256(unquoted_semi, &digest)
            .expect("unquoted ${_prefix:-a;b} must be treated as a single token");
        assert!(out_us.contains(&format!("_release_sha256='{digest}'")));

        assert_eq!(
            strip_bash_comment("sha256sums=(${_prefix:- # keep}) # strip"),
            "sha256sums=(${_prefix:- # keep}) "
        );

        // R1-51-P3-1: nested ${...} inside double-quoted ${...} (p_dq == true)
        let nested_dq = "sha256sums=(\"${A:-\"${B:-\"}\"})\"}\")\n";
        let out_ndq = rewrite_pkgbuild_sha256(nested_dq, &digest)
            .expect("nested ${B:-\"}\"} inside double-quoted ${A:-...} must parse cleanly");
        assert_eq!(out_ndq, format!("sha256sums=('{digest}')\n"));

        // 3. strip_bash_comment preserves `#` inside `"${_prefix:-" # default"}"`.
        let comment_line = "_release_sha256=\"${_prefix:-\" # default\"}\" # real comment";
        assert_eq!(
            strip_bash_comment(comment_line).trim_end(),
            "_release_sha256=\"${_prefix:-\" # default\"}\""
        );
    }

    #[test]
    fn round53_ansi_c_single_quoted_strings_in_pkgbuild() {
        let digest = "b".repeat(64);
        // ANSI-C $'...' with escaped quote + `)` and `#` inside must not break lexing
        let pkgbuild = concat!(
            "pkgver=1.2.0\n",
            "note=$'it\\'s ) # not a comment'\n",
            "sha256sums=($'a\\'b' 'SKIP')\n",
        );
        let out = rewrite_pkgbuild_sha256(pkgbuild, &digest)
            .expect("ANSI-C $'...' with escaped single quote must parse cleanly");
        assert!(
            out.contains(&format!("sha256sums=('{digest}' 'SKIP')")),
            "unexpected rewrite: {out}"
        );
        assert_eq!(
            strip_bash_comment("x=$'a\\'#b' # real comment").trim_end(),
            "x=$'a\\'#b'"
        );
    }
}
