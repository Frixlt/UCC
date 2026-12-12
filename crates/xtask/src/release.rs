// SPDX-License-Identifier: GPL-3.0-or-later

//! Release helpers for `xtask release`, including PKGBUILD `sha256sums` automation
//! and `bash -n` shell syntax validation.

use crate::sha256_reader;
use std::fs;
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

/// Strips a trailing `# ...` shell comment outside single/double quotes and backslash escapes.
pub fn strip_bash_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_sq = false;
    let mut in_dq = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_sq {
            if b == b'\'' {
                in_sq = false;
            }
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < bytes.len() {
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

fn find_close_paren(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut in_sq = false;
    let mut in_dq = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_sq {
            if b == b'\'' {
                in_sq = false;
            }
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < bytes.len() {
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
/// single-quoted strings and backslash escapes.
fn bash_slice_expands_var(slice: &str, var: &str) -> bool {
    let bytes = slice.as_bytes();
    let var_bytes = var.as_bytes();
    let mut in_sq = false;
    let mut in_dq = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_sq {
            if b == b'\'' {
                in_sq = false;
            }
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if b == b'"' {
            in_dq = !in_dq;
            i += 1;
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

    // Pass 1: check for top-level `_release_sha256=...` outside shell function bodies.
    let mut var_matches: Vec<(usize, usize, usize)> = Vec::new();
    let mut sha_refs_var = false;
    let mut in_func = false;
    let mut in_sha_array = false;
    for (idx, line) in lines.iter().enumerate() {
        if in_func {
            if is_top_level_func_end(line) {
                in_func = false;
            }
            continue;
        }
        if is_top_level_func_start(line) {
            in_func = true;
            continue;
        }
        let code = strip_bash_comment(line);
        if in_sha_array {
            let (slice, closed) = match find_close_paren(code) {
                Some(close_pos) => (&code[..close_pos], true),
                None => (code, false),
            };
            if bash_slice_expands_var(slice, "_release_sha256") {
                sha_refs_var = true;
            }
            if closed {
                in_sha_array = false;
            }
            continue;
        }
        for (seg_start, seg_end) in split_bash_statements(code) {
            let seg = &code[seg_start..seg_end];
            let trimmed_start = seg.trim_start();
            let trimmed = trimmed_start.trim_end();
            if trimmed_start.starts_with("_release_sha256=") {
                let leading_ws_len = seg.len() - trimmed_start.len();
                let (first_tok, _) = split_first_bash_token(trimmed_start);
                let replace_start = seg_start + leading_ws_len;
                let replace_end = replace_start + first_tok.len();
                var_matches.push((idx, replace_start, replace_end));
            } else if let Some(after_open) = trimmed.strip_prefix("sha256sums=(") {
                let (slice, closed) = match find_close_paren(after_open) {
                    Some(close_pos) => (&after_open[..close_pos], true),
                    None => (after_open, false),
                };
                if bash_slice_expands_var(slice, "_release_sha256") {
                    sha_refs_var = true;
                }
                in_sha_array = !closed;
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

    // Pass 2: fallback to direct non-empty `sha256sums=(...)` entry outside function bodies.
    let mut replaced_count = 0usize;
    let mut in_func = false;
    let mut i = 0;
    while i < lines.len() {
        if in_func {
            if is_top_level_func_end(&lines[i]) {
                in_func = false;
            }
            i += 1;
            continue;
        }
        if is_top_level_func_start(&lines[i]) {
            in_func = true;
            i += 1;
            continue;
        }
        let line_orig = lines[i].clone();
        let code = strip_bash_comment(&line_orig);
        let segments = split_bash_statements(code);
        let mut single_line_edits: Vec<(usize, usize, String)> = Vec::new();
        let mut multiline_open_end: Option<usize> = None;

        for (seg_start, seg_end) in segments {
            let seg = &code[seg_start..seg_end];
            let trimmed = seg.trim_start();
            if !trimmed.starts_with("sha256sums=(") {
                continue;
            }
            let stmt_start = seg_start + (seg.len() - trimmed.len());
            let open_end = stmt_start + "sha256sums=(".len();
            let after_open = &code[open_end..seg_end];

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
                break;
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
            // Also inspect any statements after the closing `)` on `end_j`.
            let end_orig = lines[end_j].clone();
            let end_code = strip_bash_comment(&end_orig);
            if let Some(close_pos) = find_close_paren(end_code) {
                let tail_offset = close_pos + 1;
                let tail_code = &end_code[tail_offset..];
                let mut tail_edits: Vec<(usize, usize, String)> = Vec::new();
                for (seg_start, seg_end) in split_bash_statements(tail_code) {
                    let seg = &tail_code[seg_start..seg_end];
                    let trimmed = seg.trim_start();
                    if !trimmed.starts_with("sha256sums=(") {
                        continue;
                    }
                    let stmt_start = tail_offset + seg_start + (seg.len() - trimmed.len());
                    let seg_open_end = stmt_start + "sha256sums=(".len();
                    let seg_after_open = &end_code[seg_open_end..tail_offset + seg_end];
                    if let Some(close_rel) = find_close_paren(seg_after_open) {
                        let inside = seg_after_open[..close_rel].trim();
                        if !inside.is_empty() {
                            let extra = split_first_bash_token(inside).1.trim();
                            let repl = if extra.is_empty() {
                                format!("'{normalized}'")
                            } else {
                                format!("'{normalized}' {extra}")
                            };
                            tail_edits.push((seg_open_end, seg_open_end + close_rel, repl));
                            replaced_count += 1;
                        }
                    }
                }
                for (start, end, repl) in tail_edits.into_iter().rev() {
                    lines[end_j].replace_range(start..end, &repl);
                }
            }
            i = end_j + 1;
            continue;
        }

        for (start, end, repl) in single_line_edits.into_iter().rev() {
            lines[i].replace_range(start..end, &repl);
        }
        i += 1;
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
/// unquoted `;` outside parentheses.
fn split_bash_statements(code: &str) -> Vec<(usize, usize)> {
    let bytes = code.as_bytes();
    let mut ranges = Vec::new();
    let mut seg_start = 0usize;
    let mut in_sq = false;
    let mut in_dq = false;
    let mut paren_depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_sq {
            if b == b'\'' {
                in_sq = false;
            }
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < bytes.len() {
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
        match b {
            b'\'' => in_sq = true,
            b'"' => in_dq = true,
            b'(' => paren_depth += 1,
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b';' if paren_depth == 0 => {
                ranges.push((seg_start, i));
                seg_start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    ranges.push((seg_start, bytes.len()));
    ranges
}

fn split_first_bash_token(s: &str) -> (&str, &str) {
    let bytes = s.as_bytes();
    let mut in_sq = false;
    let mut in_dq = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_sq {
            if b == b'\'' {
                in_sq = false;
            }
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < bytes.len() {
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
}
