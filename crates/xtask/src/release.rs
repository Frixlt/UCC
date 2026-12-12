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

/// Strips a trailing `# ...` shell comment outside single/ANSI-C/double quotes and backslash escapes.
pub fn strip_bash_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut in_sq = false;
    let mut in_ansi_sq = false;
    let mut in_dq = false;
    let mut i = 0;
    while i < len {
        let b = bytes[i];
        if in_sq {
            if b == b'\'' {
                in_sq = false;
            }
            i += 1;
            continue;
        }
        if in_ansi_sq {
            if b == b'\\' && i + 1 < len {
                i += 2;
                continue;
            }
            if b == b'\'' {
                in_ansi_sq = false;
            }
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < len {
            i += 2;
            continue;
        }
        if in_dq {
            if b == b'"' {
                in_dq = false;
            }
            i += 1;
            continue;
        }
        if b == b'$' && i + 1 < len && bytes[i + 1] == b'\'' {
            in_ansi_sq = true;
            i += 2;
            continue;
        }
        match b {
            b'\'' => in_sq = true,
            b'"' => in_dq = true,
            b'#' if i == 0
                || matches!(
                    bytes[i - 1],
                    b' ' | b'\t' | b'\r' | b'(' | b')' | b';' | b'&' | b'|' | b'<' | b'>'
                ) =>
            {
                return &line[..i];
            }
            _ => {}
        }
        i += 1;
    }
    line
}

/// Returns `true` if `line` starts a top-level shell function definition
/// (`name() {`, `function name() {`, or `function name {`).
pub fn is_top_level_func_start(line: &str) -> bool {
    let code = strip_bash_comment(line).trim_end();
    if line.starts_with(char::is_whitespace) || !code.ends_with('{') {
        return false;
    }
    let before_brace = &code[..code.len() - 1];
    let before = before_brace.trim_end();
    if before.ends_with("()") && before.len() > 2 {
        return true;
    }
    if before_brace.len() > before.len() {
        if let Some(rest) = before.strip_prefix("function") {
            if rest.starts_with(|c: char| c.is_ascii_whitespace()) {
                let name = rest.trim();
                return !name.is_empty()
                    && !name.chars().any(|c| {
                        c.is_whitespace() || matches!(c, ';' | '=' | '{' | '}' | '(' | ')')
                    });
            }
        }
    }
    false
}

/// Returns `true` if `line` closes a top-level shell function body (`}` at column 0,
/// optionally followed by whitespace and a `#` comment).
pub fn is_top_level_func_end(line: &str) -> bool {
    !line.starts_with(char::is_whitespace) && strip_bash_comment(line).trim_end() == "}"
}

/// Stateful shell manifest line tracker for PKGBUILD / kernel PKGBUILD / dkms.conf.
///
/// Tracks top-level function bodies (including multiline `func()\n{` openings),
/// multiline single/ANSI-C/double-quoted strings, arithmetic contexts (`$(( ... ))` / `(( ... ))`),
/// and heredocs (`<<EOF`, `<<'EOF'`, `<<-EOF`) so assignments inside strings, heredocs, or
/// functions are never misparsed or rewritten.
#[derive(Debug, Clone, Default)]
pub struct BashLineTracker {
    in_func: bool,
    pending_func_brace: bool,
    in_sq: bool,
    in_ansi_sq: bool,
    in_dq: bool,
    arith_paren_depths: Vec<usize>,
    pending_heredocs: Vec<(String, bool)>,
}

impl BashLineTracker {
    /// Creates a new [`BashLineTracker`] at top-level state.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn is_top_level_func_header_without_brace(line: &str) -> bool {
        if line.starts_with(char::is_whitespace) {
            return false;
        }
        let code = strip_bash_comment(line).trim_end();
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

    /// Returns `true` if a `{ ...` group starting at index 0 of `code` (already comment-stripped
    /// and trimmed) is closed on the same line by a genuine closing `}` outside quotes and
    /// `${...}` parameter expansions.
    fn brace_group_closes_on_line(code: &str) -> bool {
        let bytes = code.as_bytes();
        let len = bytes.len();
        if len == 0 || bytes[0] != b'{' {
            return false;
        }
        let mut brace_depth = 1usize;
        let mut param_depth = 0usize;
        let mut in_sq = false;
        let mut in_ansi_sq = false;
        let mut in_dq = false;
        let mut i = 1usize;
        while i < len {
            let b = bytes[i];
            if in_sq {
                if b == b'\'' {
                    in_sq = false;
                }
                i += 1;
                continue;
            }
            if in_ansi_sq {
                if b == b'\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if b == b'\'' {
                    in_ansi_sq = false;
                }
                i += 1;
                continue;
            }
            if b == b'\\' && i + 1 < len {
                i += 2;
                continue;
            }
            if in_dq {
                if b == b'"' {
                    in_dq = false;
                }
                i += 1;
                continue;
            }
            if b == b'$' && i + 1 < len && bytes[i + 1] == b'\'' {
                in_ansi_sq = true;
                i += 2;
                continue;
            }
            if b == b'$' && i + 1 < len && bytes[i + 1] == b'{' {
                param_depth += 1;
                i += 2;
                continue;
            }
            if param_depth > 0 {
                match b {
                    b'\'' => in_sq = true,
                    b'"' => in_dq = true,
                    b'}' => param_depth -= 1,
                    _ => {}
                }
                i += 1;
                continue;
            }
            match b {
                b'\'' => in_sq = true,
                b'"' => in_dq = true,
                b'{' => {
                    let prev_ok = matches!(bytes[i - 1], b' ' | b'\t' | b';' | b'&' | b'|' | b'{');
                    let next_ok = i + 1 == len || matches!(bytes[i + 1], b' ' | b'\t');
                    if prev_ok && next_ok {
                        brace_depth += 1;
                    }
                }
                b'}' => {
                    // In Bash, a closing `}` on the same line as `{` must be preceded by a
                    // command terminator (`;` or `&`, or a nested `}`) with optional spaces/tabs,
                    // and not glued to a following word character.
                    let mut k = i;
                    while k > 0 && matches!(bytes[k - 1], b' ' | b'\t') {
                        k -= 1;
                    }
                    let prev_delim = k > 0 && matches!(bytes[k - 1], b';' | b'&' | b'}');
                    let next_delim = i + 1 == len
                        || matches!(
                            bytes[i + 1],
                            b' ' | b'\t' | b';' | b'&' | b'|' | b'<' | b'>' | b')'
                        );
                    if prev_delim && next_delim {
                        brace_depth = brace_depth.saturating_sub(1);
                        if brace_depth == 0 {
                            return true;
                        }
                    }
                }
                _ => {}
            }
            i += 1;
        }
        brace_depth == 0 && !in_sq && !in_ansi_sq && !in_dq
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

    fn scan_quotes_and_heredocs(&mut self, line: &str) {
        let bytes = line.as_bytes();
        let len = bytes.len();
        let mut i = 0usize;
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
            if b == b'\\' && i + 1 < len {
                i += 2;
                continue;
            }
            if self.in_dq {
                if b == b'"' {
                    self.in_dq = false;
                }
                i += 1;
                continue;
            }
            // ANSI-C single-quoted string `$'...'`
            if b == b'$' && i + 1 < len && bytes[i + 1] == b'\'' {
                self.in_ansi_sq = true;
                i += 2;
                continue;
            }
            // Arithmetic expansion `$(( ... ))`
            if b == b'$' && i + 2 < len && bytes[i + 1] == b'(' && bytes[i + 2] == b'(' {
                self.arith_paren_depths.push(0);
                i += 3;
                continue;
            }
            // Arithmetic compound command `(( ... ))`
            if b == b'('
                && i + 1 < len
                && bytes[i + 1] == b'('
                && self.arith_paren_depths.is_empty()
            {
                self.arith_paren_depths.push(0);
                i += 2;
                continue;
            }
            if let Some(inner_depth) = self.arith_paren_depths.last_mut() {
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
                            self.arith_paren_depths.pop();
                            i += 2;
                        } else {
                            i += 1;
                        }
                    }
                    _ => {
                        i += 1;
                    }
                }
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
                b'#' if i == 0
                    || matches!(
                        bytes[i - 1],
                        b' ' | b'\t' | b'\r' | b'(' | b')' | b';' | b'&' | b'|' | b'<' | b'>'
                    )
                    || (bytes[i - 1] == b'{' && (i < 2 || bytes[i - 2] != b'$')) =>
                {
                    break;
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
    }

    /// Classifies whether `line` is a top-level shell statement eligible for assignment
    /// parsing/rewriting, and advances stateful multiline tracking for subsequent lines.
    pub fn is_top_level_statement_and_advance(&mut self, line: &str) -> bool {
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
            return false;
        }

        if self.in_sq || self.in_ansi_sq || self.in_dq {
            self.scan_quotes_and_heredocs(line);
            return false;
        }

        if self.in_func {
            if is_top_level_func_end(line) {
                self.in_func = false;
                return false;
            }
            self.scan_quotes_and_heredocs(line);
            return false;
        }

        if self.pending_func_brace {
            let code = strip_bash_comment(line).trim();
            if code.is_empty() {
                return false;
            }
            self.pending_func_brace = false;
            if code.starts_with('{') {
                if !Self::brace_group_closes_on_line(code) {
                    self.in_func = true;
                }
                self.scan_quotes_and_heredocs(line);
                return false;
            }
        }

        if is_top_level_func_start(line) {
            self.in_func = true;
            return false;
        }

        if Self::is_top_level_func_header_without_brace(line) {
            self.pending_func_brace = true;
            return false;
        }

        self.scan_quotes_and_heredocs(line);
        true
    }
}

fn find_close_paren(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut in_sq = false;
    let mut in_ansi_sq = false;
    let mut in_dq = false;
    let mut i = 0;
    while i < len {
        let b = bytes[i];
        if in_sq {
            if b == b'\'' {
                in_sq = false;
            }
            i += 1;
            continue;
        }
        if in_ansi_sq {
            if b == b'\\' && i + 1 < len {
                i += 2;
                continue;
            }
            if b == b'\'' {
                in_ansi_sq = false;
            }
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < len {
            i += 2;
            continue;
        }
        if in_dq {
            if b == b'"' {
                in_dq = false;
            }
            i += 1;
            continue;
        }
        if b == b'$' && i + 1 < len && bytes[i + 1] == b'\'' {
            in_ansi_sq = true;
            i += 2;
            continue;
        }
        match b {
            b'\'' => in_sq = true,
            b'"' => in_dq = true,
            b')' => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}

/// Returns `true` if `slice` expands Bash variable `var` as `$var` or `${var...}` outside
/// single-quoted strings, ANSI-C single-quoted strings, and backslash escapes.
fn bash_slice_expands_var(slice: &str, var: &str) -> bool {
    let bytes = slice.as_bytes();
    let len = bytes.len();
    let var_bytes = var.as_bytes();
    let mut in_sq = false;
    let mut in_ansi_sq = false;
    let mut in_dq = false;
    let mut i = 0;
    while i < len {
        let b = bytes[i];
        if in_sq {
            if b == b'\'' {
                in_sq = false;
            }
            i += 1;
            continue;
        }
        if in_ansi_sq {
            if b == b'\\' && i + 1 < len {
                i += 2;
                continue;
            }
            if b == b'\'' {
                in_ansi_sq = false;
            }
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < len {
            i += 2;
            continue;
        }
        if b == b'"' {
            in_dq = !in_dq;
            i += 1;
            continue;
        }
        if !in_dq && b == b'$' && i + 1 < len && bytes[i + 1] == b'\'' {
            in_ansi_sq = true;
            i += 2;
            continue;
        }
        if !in_dq && b == b'\'' {
            in_sq = true;
            i += 1;
            continue;
        }
        if b == b'$' {
            let after_dollar = &bytes[i + 1..];
            if after_dollar.starts_with(var_bytes) {
                let next = after_dollar.get(var_bytes.len()).copied();
                if !next.is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_') {
                    return true;
                }
            } else if let Some(after_brace) = after_dollar.strip_prefix(b"{") {
                if after_brace.starts_with(var_bytes)
                    && matches!(
                        after_brace.get(var_bytes.len()).copied(),
                        Some(b'}' | b':' | b'-' | b'+' | b'?' | b'=')
                    )
                {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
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
    let mut in_sha_array = false;
    for (idx, line) in lines.iter().enumerate() {
        if !in_sha_array {
            if !tracker.is_top_level_statement_and_advance(line) {
                continue;
            }
        } else {
            tracker.scan_quotes_and_heredocs(line);
        }
        let code = strip_bash_comment(line);
        let mut col_offset = 0usize;
        if in_sha_array {
            match find_close_paren(code) {
                Some(close_pos) => {
                    if bash_slice_expands_var(&code[..close_pos], "_release_sha256") {
                        sha_refs_var = true;
                    }
                    in_sha_array = false;
                    col_offset = close_pos + 1;
                }
                None => {
                    if bash_slice_expands_var(code, "_release_sha256") {
                        sha_refs_var = true;
                    }
                    continue;
                }
            }
        }
        let remainder = &code[col_offset..];
        for (seg_start, seg_end) in split_bash_statements(remainder) {
            let seg = &remainder[seg_start..seg_end];
            for (tok_start, tok_end) in iter_leading_bash_assignments(seg) {
                let tok = &seg[tok_start..tok_end];
                if tok.starts_with("_release_sha256=") {
                    let abs_start = col_offset + seg_start + tok_start;
                    let abs_end = col_offset + seg_start + tok_end;
                    var_matches.push((idx, abs_start, abs_end));
                } else if let Some(after_open) = tok.strip_prefix("sha256sums=(") {
                    let (slice, closed) = match find_close_paren(after_open) {
                        Some(close_pos) => (&after_open[..close_pos], true),
                        None => (after_open, false),
                    };
                    if bash_slice_expands_var(slice, "_release_sha256") {
                        sha_refs_var = true;
                    }
                    if !closed {
                        in_sha_array = true;
                        break;
                    }
                }
            }
            if in_sha_array {
                break;
            }
        }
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
    while i < lines.len() {
        if col_offset == 0 && !tracker.is_top_level_statement_and_advance(&lines[i]) {
            i += 1;
            continue;
        }
        let line_orig = lines[i].clone();
        let code = strip_bash_comment(&line_orig);
        let remainder = &code[col_offset..];
        let segments = split_bash_statements(remainder);
        let mut single_line_edits: Vec<(usize, usize, String)> = Vec::new();
        let mut multiline_open_end: Option<usize> = None;

        'segs: for (seg_start, seg_end) in segments {
            let seg = &remainder[seg_start..seg_end];
            for (tok_start, tok_end) in iter_leading_bash_assignments(seg) {
                let tok = &seg[tok_start..tok_end];
                if !tok.starts_with("sha256sums=(") {
                    continue;
                }
                let stmt_start = col_offset + seg_start + tok_start;
                let open_end = stmt_start + "sha256sums=(".len();
                let tok_abs_end = col_offset + seg_start + tok_end;
                let after_open = &code[open_end..tok_abs_end];

                if let Some(close_rel) = find_close_paren(after_open) {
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
                    multiline_open_end = Some(open_end);
                    break 'segs;
                }
            }
        }

        if let Some(open_end) = multiline_open_end {
            let after_open = &code[open_end..];
            // Multi-line sha256sums=( ... )
            let mut end_idx = None;
            let mut first_entry_line = None;
            if !after_open.trim().is_empty() {
                first_entry_line = Some(i);
            }
            for (j, line_j) in lines.iter().enumerate().skip(i + 1) {
                let cj = strip_bash_comment(line_j);
                if first_entry_line.is_none()
                    && !cj.trim().is_empty()
                    && !cj.trim().starts_with(')')
                {
                    first_entry_line = Some(j);
                }
                if find_close_paren(cj).is_some() {
                    end_idx = Some(j);
                    break;
                }
            }
            let Some(end_j) = end_idx else {
                return Err("Unterminated sha256sums=(...) array in PKGBUILD".to_string());
            };
            for line_j in &lines[(i + 1)..=end_j] {
                tracker.scan_quotes_and_heredocs(line_j);
            }
            if let Some(entry_idx) = first_entry_line {
                if entry_idx == i {
                    let prefix = &line_orig[..open_end];
                    let comment = &line_orig[code.len()..];
                    let ws_before_comment = &code[code.trim_end().len()..];
                    let extra = split_first_bash_token(after_open.trim()).1.trim();
                    lines[i] = if extra.is_empty() {
                        format!("{prefix}'{normalized}'{ws_before_comment}{comment}")
                    } else {
                        format!("{prefix}'{normalized}' {extra}{ws_before_comment}{comment}")
                    };
                } else if entry_idx == end_j {
                    let orig = &lines[entry_idx];
                    let c = strip_bash_comment(orig);
                    let entry_indent_len = orig.len() - orig.trim_start().len();
                    let entry_indent = &orig[..entry_indent_len];
                    let close_pos = find_close_paren(c).unwrap_or(c.len());
                    let before_close = c[..close_pos].trim();
                    let tail = &orig[close_pos..];
                    let extra = split_first_bash_token(before_close).1.trim();
                    lines[entry_idx] = if extra.is_empty() {
                        format!("{entry_indent}'{normalized}'{tail}")
                    } else {
                        format!("{entry_indent}'{normalized}' {extra}{tail}")
                    };
                } else {
                    let orig = &lines[entry_idx];
                    let c = strip_bash_comment(orig);
                    let comment = &orig[c.len()..];
                    let entry_indent_len = orig.len() - orig.trim_start().len();
                    let entry_indent = &orig[..entry_indent_len];
                    let ws_before_comment = &c[c.trim_end().len()..];
                    let extra = split_first_bash_token(c.trim()).1.trim();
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
            let end_code = strip_bash_comment(&lines[end_j]);
            if let Some(close_pos) = find_close_paren(end_code) {
                let next_offset = close_pos + 1;
                if next_offset < end_code.len() {
                    i = end_j;
                    col_offset = next_offset;
                    continue;
                }
            }
            i = end_j + 1;
            col_offset = 0;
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
fn split_bash_statements(code: &str) -> Vec<(usize, usize)> {
    let bytes = code.as_bytes();
    let len = bytes.len();
    let mut ranges = Vec::new();
    let mut seg_start = 0usize;
    let mut in_sq = false;
    let mut in_ansi_sq = false;
    let mut in_dq = false;
    let mut paren_depth = 0usize;
    let mut i = 0;
    while i < len {
        let b = bytes[i];
        if in_sq {
            if b == b'\'' {
                in_sq = false;
            }
            i += 1;
            continue;
        }
        if in_ansi_sq {
            if b == b'\\' && i + 1 < len {
                i += 2;
                continue;
            }
            if b == b'\'' {
                in_ansi_sq = false;
            }
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < len {
            i += 2;
            continue;
        }
        if in_dq {
            if b == b'"' {
                in_dq = false;
            }
            i += 1;
            continue;
        }
        if b == b'$' && i + 1 < len && bytes[i + 1] == b'\'' {
            in_ansi_sq = true;
            i += 2;
            continue;
        }
        match b {
            b'\'' => in_sq = true,
            b'"' => in_dq = true,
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
    bytes.get(i) == Some(&b'=')
}

fn scan_bash_word_end(s: &str, start: usize) -> usize {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut i = start;
    let mut in_sq = false;
    let mut in_ansi_sq = false;
    let mut in_dq = false;
    let mut paren_depth = 0usize;
    while i < len {
        let b = bytes[i];
        if in_sq {
            if b == b'\'' {
                in_sq = false;
            }
            i += 1;
            continue;
        }
        if in_ansi_sq {
            if b == b'\\' && i + 1 < len {
                i += 2;
                continue;
            }
            if b == b'\'' {
                in_ansi_sq = false;
            }
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < len {
            i += 2;
            continue;
        }
        if in_dq {
            if b == b'"' {
                in_dq = false;
            }
            i += 1;
            continue;
        }
        if b == b'$' && i + 1 < len && bytes[i + 1] == b'\'' {
            in_ansi_sq = true;
            i += 2;
            continue;
        }
        match b {
            b'\'' => in_sq = true,
            b'"' => in_dq = true,
            b'(' => paren_depth += 1,
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b' ' | b'\t' | b'\r' | b'\n' if paren_depth == 0 => return i,
            _ => {}
        }
        i += 1;
    }
    len
}

/// Iterates leading `NAME=VALUE` assignment tokens in a simple Bash command segment `seg`,
/// stopping at the first non-assignment word.
fn iter_leading_bash_assignments(seg: &str) -> Vec<(usize, usize)> {
    let bytes = seg.as_bytes();
    let len = bytes.len();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < len {
        while i < len && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
        }
        if i >= len {
            break;
        }
        let tok_end = scan_bash_word_end(seg, i);
        let tok = &seg[i..tok_end];
        if !is_bash_assignment_token(tok) {
            break;
        }
        out.push((i, tok_end));
        i = tok_end;
    }
    out
}

fn split_first_bash_token(s: &str) -> (&str, &str) {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut in_sq = false;
    let mut in_ansi_sq = false;
    let mut in_dq = false;
    let mut i = 0;
    while i < len {
        let b = bytes[i];
        if in_sq {
            if b == b'\'' {
                in_sq = false;
            }
            i += 1;
            continue;
        }
        if in_ansi_sq {
            if b == b'\\' && i + 1 < len {
                i += 2;
                continue;
            }
            if b == b'\'' {
                in_ansi_sq = false;
            }
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < len {
            i += 2;
            continue;
        }
        if in_dq {
            if b == b'"' {
                in_dq = false;
            }
            i += 1;
            continue;
        }
        if b == b'$' && i + 1 < len && bytes[i + 1] == b'\'' {
            in_ansi_sq = true;
            i += 2;
            continue;
        }
        match b {
            b'\'' => in_sq = true,
            b'"' => in_dq = true,
            b' ' | b'\t' | b'&' | b'|' | b';' => return (&s[..i], &s[i..]),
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
}
