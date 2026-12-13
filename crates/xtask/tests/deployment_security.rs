// SPDX-License-Identifier: GPL-3.0-or-later

//! Reproduction tests for confirmed `xtask` / packaging / CI findings on commit `1d07126`:
//! - R14: `debian/changelog` top version must be monotonic above previous `0.3.0` for same-pkgname packages
//! - R15: `debian/control` must not require removed binary package `policykit-1` without `polkitd`
//! - R16: `crates/xtask/src/maintenance.rs` must use `ucc-rusted` and invoke `install-runtime`
//! - R17: `.github/workflows/release.yml` must verify git tag matches manifest version
//! - R23: `crates/xtask/tests/build_verification.rs` must check all 12 workspace members including `ucc-session-agent`

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::repo_root as workspace_root;

fn strip_inline_hash_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_sq = false;
    let mut in_dq = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_sq {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_sq = false;
            }
            i += 1;
            continue;
        }
        if in_dq {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_dq = false;
            }
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        // Preserve GitHub Actions expressions `${{ ... }}`.
        if b == b'$' && i + 2 < bytes.len() && bytes[i + 1] == b'{' && bytes[i + 2] == b'{' {
            if let Some(rel_close) = find_gh_expr_close(&line[i + 3..]) {
                i = i + 3 + rel_close + 2;
                continue;
            }
        }
        // Preserve shell parameter expansions `${...}` (e.g. `${GITHUB_REF_NAME#v}`, `${#arr[@]}`).
        if b == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
            let mut pdepth = 1usize;
            i += 2;
            while i < bytes.len() && pdepth > 0 {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'{' {
                    pdepth += 1;
                } else if bytes[i] == b'}' {
                    pdepth -= 1;
                }
                i += 1;
            }
            continue;
        }
        match b {
            // In YAML, a single-quoted scalar only starts after whitespace or a structural delimiter,
            // never immediately after an alphanumeric/word character (e.g. `user's`).
            b'\''
                if i == 0
                    || matches!(
                        bytes[i - 1],
                        b' ' | b'\t' | b':' | b'[' | b'{' | b',' | b'=' | b'(' | b';' | b'&' | b'|'
                    ) =>
            {
                in_sq = true;
            }
            b'"' => in_dq = true,
            b'#' if i == 0 || bytes[i - 1] == b' ' || bytes[i - 1] == b'\t' => {
                return &line[..i];
            }
            _ => {}
        }
        i += 1;
    }
    line
}

fn strip_shell_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_sq = false;
    let mut in_dq = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_sq {
            if b == b'\'' {
                in_sq = false;
            }
            i += 1;
            continue;
        }
        if in_dq {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_dq = false;
            }
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if b == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
            let mut pdepth = 1usize;
            i += 2;
            while i < bytes.len() && pdepth > 0 {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'{' {
                    pdepth += 1;
                } else if bytes[i] == b'}' {
                    pdepth -= 1;
                }
                i += 1;
            }
            continue;
        }
        match b {
            b'\'' => in_sq = true,
            b'"' => in_dq = true,
            b'#' if i == 0
                || matches!(
                    bytes[i - 1],
                    b' ' | b'\t' | b';' | b'&' | b'|' | b'(' | b')'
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

fn filter_hash_comment_lines(text: &str) -> String {
    text.lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .map(|line| strip_inline_hash_comment(line).trim_end())
        .collect::<Vec<_>>()
        .join("\n")
}

fn update_yaml_flow_depth(line: &str, flow_depth: &mut usize) {
    let clean = strip_inline_hash_comment(line);
    let bytes = clean.as_bytes();
    let mut in_sq = false;
    let mut in_dq = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_sq {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_sq = false;
            }
            i += 1;
            continue;
        }
        if in_dq {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_dq = false;
            }
            i += 1;
            continue;
        }
        if b == b'$' && i + 2 < bytes.len() && bytes[i + 1] == b'{' && bytes[i + 2] == b'{' {
            if let Some(rel_close) = find_gh_expr_close(&clean[i + 3..]) {
                i = i + 3 + rel_close + 2;
                continue;
            }
        }
        match b {
            b'\''
                if i == 0
                    || matches!(
                        bytes[i - 1],
                        b' ' | b'\t' | b':' | b'[' | b'{' | b',' | b'=' | b'(' | b';' | b'&' | b'|'
                    ) =>
            {
                in_sq = true;
            }
            b'"' => in_dq = true,
            b'{' | b'[' => *flow_depth += 1,
            b'}' | b']' => *flow_depth = flow_depth.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }
}

fn line_starts_yaml_block_scalar(no_comment: &str) -> bool {
    let trimmed = no_comment.trim();
    let body = trimmed
        .strip_prefix("- ")
        .map(str::trim_start)
        .unwrap_or(trimmed);
    if is_yaml_block_scalar_header(body) {
        return true;
    }
    if let Some((_, val)) = body.split_once(':') {
        return is_yaml_block_scalar_header(val);
    }
    false
}

fn push_flow_sequence_steps(flow_buf: &str, steps: &mut Vec<String>) {
    let trimmed = flow_buf.trim();
    if let Some(open) = trimmed.find('[') {
        if let Some(close) = trimmed.rfind(']') {
            if close > open {
                let inner = &trimmed[open + 1..close];
                for item in split_yaml_flow_pairs(inner) {
                    let t = item.trim();
                    if !t.is_empty() {
                        steps.push(t.to_string());
                    }
                }
            }
        }
    }
}

fn extract_yaml_job_steps(job_block: &str) -> Vec<String> {
    let mut steps = Vec::new();
    let mut job_header_indent: Option<usize> = None;
    let mut job_prop_indent: Option<usize> = None;
    let mut steps_indent: Option<usize> = None;
    let mut item_indent: Option<usize> = None;
    let mut current: Vec<&str> = Vec::new();
    let mut block_scalar_indent: Option<usize> = None;
    let mut flow_depth: usize = 0;
    let mut collecting_flow_steps = false;
    let mut flow_steps_buf = String::new();

    for line in job_block.lines() {
        let trimmed = line.trim();
        let indent = line.len() - line.trim_start_matches(' ').len();

        if collecting_flow_steps {
            let no_comment = strip_inline_hash_comment(trimmed).trim_end();
            if !no_comment.is_empty() {
                if !flow_steps_buf.is_empty() {
                    flow_steps_buf.push('\n');
                }
                flow_steps_buf.push_str(no_comment);
                update_yaml_flow_depth(no_comment, &mut flow_depth);
            }
            if flow_depth == 0 {
                push_flow_sequence_steps(&flow_steps_buf, &mut steps);
                break;
            }
            continue;
        }

        if let Some(bi) = block_scalar_indent {
            if !trimmed.is_empty() && indent <= bi {
                block_scalar_indent = None;
            } else {
                if steps_indent.is_some() && !current.is_empty() {
                    current.push(line);
                }
                continue;
            }
        }

        let no_comment = strip_inline_hash_comment(trimmed).trim_end();

        if flow_depth > 0 {
            if steps_indent.is_some() && !current.is_empty() {
                current.push(line);
            }
            if !no_comment.is_empty() {
                update_yaml_flow_depth(no_comment, &mut flow_depth);
            }
            continue;
        }

        if let Some(s_indent) = steps_indent {
            if no_comment.is_empty() {
                if !current.is_empty() {
                    current.push(line);
                }
                continue;
            }
            if item_indent.is_none() && no_comment.starts_with('[') {
                collecting_flow_steps = true;
                flow_steps_buf.push_str(no_comment);
                update_yaml_flow_depth(no_comment, &mut flow_depth);
                if flow_depth == 0 {
                    push_flow_sequence_steps(&flow_steps_buf, &mut steps);
                    break;
                }
                continue;
            }
            let is_seq_item = no_comment == "-" || no_comment.starts_with("- ");
            if indent < s_indent || (indent == s_indent && !is_seq_item) {
                break;
            }
            if let Some(i_indent) = item_indent {
                if indent == i_indent && is_seq_item {
                    if !current.is_empty() {
                        steps.push(current.join("\n"));
                        current.clear();
                    }
                    current.push(line);
                } else if !current.is_empty() {
                    current.push(line);
                }
            } else if is_seq_item {
                item_indent = Some(indent);
                current.push(line);
            }
            if line_starts_yaml_block_scalar(no_comment) {
                block_scalar_indent = Some(indent);
            } else {
                update_yaml_flow_depth(no_comment, &mut flow_depth);
            }
        } else {
            if no_comment.is_empty() {
                continue;
            }
            let Some(header_indent) = job_header_indent else {
                job_header_indent = Some(indent);
                continue;
            };
            if job_prop_indent.is_none() && indent > header_indent {
                job_prop_indent = Some(indent);
            }
            if job_prop_indent == Some(indent) {
                if let Some(after_steps) = no_comment.strip_prefix("steps:") {
                    let after_trim = after_steps.trim();
                    if after_trim.is_empty() {
                        steps_indent = Some(indent);
                    } else if after_trim.starts_with('[') {
                        collecting_flow_steps = true;
                        flow_steps_buf.push_str(after_trim);
                        update_yaml_flow_depth(after_trim, &mut flow_depth);
                        if flow_depth == 0 {
                            push_flow_sequence_steps(&flow_steps_buf, &mut steps);
                            break;
                        }
                    } else if after_steps.starts_with(' ') {
                        steps_indent = Some(indent);
                    }
                    continue;
                }
            }
            if line_starts_yaml_block_scalar(no_comment) {
                block_scalar_indent = Some(indent);
            } else {
                update_yaml_flow_depth(no_comment, &mut flow_depth);
            }
        }
    }

    if !current.is_empty() {
        steps.push(current.join("\n"));
    }
    steps
}

fn skip_yaml_anchor_bytes(bytes: &[u8], mut i: usize) -> usize {
    // Assumes bytes[i] is b'&' (anchor) or b'!' (tag, including `!<...>` verbatim tags).
    if i + 1 < bytes.len() && bytes[i] == b'!' && bytes[i + 1] == b'<' {
        i += 2;
        while i < bytes.len() && bytes[i] != b'>' {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'>' {
            i += 1;
        }
        return i;
    }
    i += 1;
    while i < bytes.len()
        && !bytes[i].is_ascii_whitespace()
        && !matches!(bytes[i], b'{' | b'}' | b'[' | b']' | b',')
    {
        i += 1;
    }
    i
}

fn split_yaml_flow_pairs(s: &str) -> Vec<&str> {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut in_dq = false;
    let mut in_sq = false;
    let mut at_scalar_start = true;
    let mut just_closed_quote = false;
    let mut brace_d = 0usize;
    let mut bracket_d = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_dq {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_dq = false;
                just_closed_quote = true;
            }
        } else if in_sq {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_sq = false;
                just_closed_quote = true;
            }
        } else {
            if b == b'$' && i + 2 < bytes.len() && bytes[i + 1] == b'{' && bytes[i + 2] == b'{' {
                if let Some(rel_close) = find_gh_expr_close(&s[i + 3..]) {
                    i = i + 3 + rel_close + 2;
                    at_scalar_start = false;
                    just_closed_quote = false;
                    continue;
                }
            }
            if at_scalar_start && (b == b'&' || b == b'!') {
                i = skip_yaml_anchor_bytes(bytes, i);
                just_closed_quote = false;
                continue;
            }
            match b {
                b'"' if at_scalar_start => {
                    in_dq = true;
                    at_scalar_start = false;
                    just_closed_quote = false;
                }
                b'\'' if at_scalar_start => {
                    in_sq = true;
                    at_scalar_start = false;
                    just_closed_quote = false;
                }
                b'{' => {
                    brace_d += 1;
                    at_scalar_start = true;
                    just_closed_quote = false;
                }
                b'}' => {
                    brace_d = brace_d.saturating_sub(1);
                    at_scalar_start = true;
                    just_closed_quote = false;
                }
                b'[' => {
                    bracket_d += 1;
                    at_scalar_start = true;
                    just_closed_quote = false;
                }
                b']' => {
                    bracket_d = bracket_d.saturating_sub(1);
                    at_scalar_start = true;
                    just_closed_quote = false;
                }
                b',' if brace_d == 0 && bracket_d == 0 => {
                    out.push(&s[start..i]);
                    start = i + 1;
                    at_scalar_start = true;
                    just_closed_quote = false;
                }
                b',' => {
                    at_scalar_start = true;
                    just_closed_quote = false;
                }
                b':' if just_closed_quote
                    || i + 1 == bytes.len()
                    || bytes[i + 1].is_ascii_whitespace() =>
                {
                    at_scalar_start = true;
                    just_closed_quote = false;
                }
                b' ' | b'\t' => {}
                _ => {
                    at_scalar_start = false;
                    just_closed_quote = false;
                }
            }
        }
        i += 1;
    }
    out.push(&s[start..]);
    out
}

/// Strips a YAML `#` comment outside single/double quotes (only at start of line or after whitespace).
fn strip_yaml_plain_scalar_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'$' && i + 2 < bytes.len() && bytes[i + 1] == b'{' && bytes[i + 2] == b'{' {
            if let Some(rel_close) = find_gh_expr_close(&line[i + 3..]) {
                i = i + 3 + rel_close + 2;
                continue;
            }
        }
        if b == b'#' && (i == 0 || bytes[i - 1] == b' ' || bytes[i - 1] == b'\t') {
            return &line[..i];
        }
        i += 1;
    }
    line
}

fn strip_yaml_comment(line: &str) -> &str {
    strip_yaml_comment_with_flow_depth(line, 0)
}

fn strip_yaml_comment_with_flow_depth(line: &str, initial_flow_depth: usize) -> &str {
    let bytes = line.as_bytes();
    let mut in_sq = false;
    let mut in_dq = false;
    let mut at_scalar_start = true;
    let mut just_closed_quote = false;
    let mut flow_depth = initial_flow_depth;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_sq {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_sq = false;
                just_closed_quote = true;
            }
            i += 1;
            continue;
        }
        if in_dq {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_dq = false;
                just_closed_quote = true;
            }
            i += 1;
            continue;
        }
        if b == b'$' && i + 2 < bytes.len() && bytes[i + 1] == b'{' && bytes[i + 2] == b'{' {
            if let Some(rel_close) = find_gh_expr_close(&line[i + 3..]) {
                i = i + 3 + rel_close + 2;
                at_scalar_start = false;
                just_closed_quote = false;
                continue;
            }
        }
        if at_scalar_start && (b == b'&' || b == b'!') {
            i = skip_yaml_anchor_bytes(bytes, i);
            just_closed_quote = false;
            continue;
        }
        match b {
            b'\'' if at_scalar_start => {
                in_sq = true;
                at_scalar_start = false;
                just_closed_quote = false;
            }
            b'"' if at_scalar_start => {
                in_dq = true;
                at_scalar_start = false;
                just_closed_quote = false;
            }
            b'#' if i == 0 || bytes[i - 1] == b' ' || bytes[i - 1] == b'\t' => {
                return &line[..i];
            }
            b'{' | b'[' if at_scalar_start || flow_depth > 0 => {
                flow_depth += 1;
                at_scalar_start = true;
                just_closed_quote = false;
            }
            b'}' | b']' if flow_depth > 0 => {
                flow_depth -= 1;
                at_scalar_start = true;
                just_closed_quote = true;
            }
            b',' if flow_depth > 0 => {
                at_scalar_start = true;
                just_closed_quote = false;
            }
            b'?' if at_scalar_start
                && (i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace()) =>
            {
                at_scalar_start = true;
                just_closed_quote = false;
            }
            b'-' if at_scalar_start
                && flow_depth == 0
                && (i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace()) =>
            {
                at_scalar_start = true;
                just_closed_quote = false;
            }
            b':' if just_closed_quote
                || i + 1 == bytes.len()
                || bytes[i + 1].is_ascii_whitespace() =>
            {
                at_scalar_start = true;
                just_closed_quote = false;
            }
            b' ' | b'\t' => {}
            _ => {
                at_scalar_start = false;
                just_closed_quote = false;
            }
        }
        i += 1;
    }
    line
}

fn is_yaml_block_scalar_header(val: &str) -> bool {
    let v = val.trim();
    let Some(rest) = v.strip_prefix('|').or_else(|| v.strip_prefix('>')) else {
        return false;
    };
    let rest = rest.trim_start_matches(['-', '+']);
    let rest = rest.trim_start_matches(|c: char| c.is_ascii_digit());
    let rest = rest.trim_start_matches(['-', '+']);
    rest.is_empty()
}

/// Extracts balanced top-level `{ ... }` YAML flow-mapping interiors outside quotes,
/// ignoring GitHub Actions `${{ ... }}` expressions.
fn extract_yaml_flow_map_interiors(s: &str) -> Vec<&str> {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut in_sq = false;
    let mut in_dq = false;
    let mut at_scalar_start = true;
    let mut just_closed_quote = false;
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_sq {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_sq = false;
                just_closed_quote = true;
            }
            i += 1;
            continue;
        }
        if in_dq {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_dq = false;
                just_closed_quote = true;
            }
            i += 1;
            continue;
        }
        if b == b'$' && i + 2 < bytes.len() && bytes[i + 1] == b'{' && bytes[i + 2] == b'{' {
            if let Some(rel_close) = find_gh_expr_close(&s[i + 3..]) {
                i = i + 3 + rel_close + 2;
                at_scalar_start = false;
                just_closed_quote = false;
                continue;
            }
        }
        if at_scalar_start && (b == b'&' || b == b'!') {
            i = skip_yaml_anchor_bytes(bytes, i);
            just_closed_quote = false;
            continue;
        }
        match b {
            b'\'' if at_scalar_start => {
                in_sq = true;
                at_scalar_start = false;
                just_closed_quote = false;
            }
            b'"' if at_scalar_start => {
                in_dq = true;
                at_scalar_start = false;
                just_closed_quote = false;
            }
            b'{' => {
                if depth == 0 {
                    start = i + 1;
                }
                depth += 1;
                at_scalar_start = true;
                just_closed_quote = false;
            }
            b'}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    out.push(&s[start..i]);
                }
                at_scalar_start = true;
                just_closed_quote = false;
            }
            b'[' | b']' | b',' => {
                at_scalar_start = true;
                just_closed_quote = false;
            }
            b':' if just_closed_quote
                || i + 1 == bytes.len()
                || bytes[i + 1].is_ascii_whitespace() =>
            {
                at_scalar_start = true;
                just_closed_quote = false;
            }
            b' ' | b'\t' => {}
            _ => {
                at_scalar_start = false;
                just_closed_quote = false;
            }
        }
        i += 1;
    }
    if depth > 0 && start <= s.len() {
        out.push(&s[start..]);
    }
    out
}

fn yaml_flow_brace_delta(s: &str) -> isize {
    let bytes = s.as_bytes();
    let mut in_sq = false;
    let mut in_dq = false;
    let mut at_scalar_start = true;
    let mut just_closed_quote = false;
    let mut delta = 0isize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_sq {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_sq = false;
                just_closed_quote = true;
            }
            i += 1;
            continue;
        }
        if in_dq {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_dq = false;
                just_closed_quote = true;
            }
            i += 1;
            continue;
        }
        if b == b'$' && i + 2 < bytes.len() && bytes[i + 1] == b'{' && bytes[i + 2] == b'{' {
            if let Some(rel_close) = find_gh_expr_close(&s[i + 3..]) {
                i = i + 3 + rel_close + 2;
                at_scalar_start = false;
                just_closed_quote = false;
                continue;
            }
        }
        if at_scalar_start && (b == b'&' || b == b'!') {
            i = skip_yaml_anchor_bytes(bytes, i);
            just_closed_quote = false;
            continue;
        }
        match b {
            b'\'' if at_scalar_start => {
                in_sq = true;
                at_scalar_start = false;
                just_closed_quote = false;
            }
            b'"' if at_scalar_start => {
                in_dq = true;
                at_scalar_start = false;
                just_closed_quote = false;
            }
            b'{' => {
                delta += 1;
                at_scalar_start = true;
                just_closed_quote = false;
            }
            b'}' => {
                delta -= 1;
                at_scalar_start = true;
                just_closed_quote = false;
            }
            b'[' | b']' | b',' => {
                at_scalar_start = true;
                just_closed_quote = false;
            }
            b':' if just_closed_quote
                || i + 1 == bytes.len()
                || bytes[i + 1].is_ascii_whitespace() =>
            {
                at_scalar_start = true;
                just_closed_quote = false;
            }
            b' ' | b'\t' => {}
            _ => {
                at_scalar_start = false;
                just_closed_quote = false;
            }
        }
        i += 1;
    }
    delta
}

fn strip_yaml_anchor(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        let bytes = s.as_bytes();
        if matches!(bytes.first(), Some(b'&' | b'!')) {
            let next = skip_yaml_anchor_bytes(bytes, 0);
            s = &s[next..];
        } else {
            return s;
        }
    }
}

fn yaml_key_value_split(s: &str) -> Option<(&str, &str)> {
    let trimmed = strip_yaml_anchor(s);
    let bytes = trimmed.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    if bytes[0] == b'"' || bytes[0] == b'\'' {
        let q = bytes[0];
        let mut i = 1usize;
        while i < bytes.len() {
            if q == b'"' && bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if q == b'\'' && bytes[i] == b'\'' && i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                i += 2;
                continue;
            }
            if bytes[i] == q {
                let rest = &trimmed[i + 1..];
                let ws_trimmed = rest.trim_start();
                if let Some(val) = ws_trimmed.strip_prefix(':') {
                    return Some((&trimmed[..=i], val));
                }
                return None;
            }
            i += 1;
        }
        return None;
    }
    for (i, &b) in bytes.iter().enumerate() {
        if b == b':' && (i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace()) {
            return Some((&trimmed[..i], &trimmed[i + 1..]));
        }
    }
    None
}

struct FlowRunScanner {
    depth: isize,
    quote: Option<u8>,
    in_gh_expr: bool,
    gh_expr_in_sq: bool,
    at_scalar_start: bool,
    just_closed_quote: bool,
    in_run: bool,
    run_depth: isize,
    run_start_line: usize,
    run_buf: String,
    token_buf: String,
}

impl FlowRunScanner {
    fn new() -> Self {
        Self {
            depth: 0,
            quote: None,
            in_gh_expr: false,
            gh_expr_in_sq: false,
            at_scalar_start: true,
            just_closed_quote: false,
            in_run: false,
            run_depth: 0,
            run_start_line: 0,
            run_buf: String::new(),
            token_buf: String::new(),
        }
    }

    fn is_active(&self) -> bool {
        self.depth > 0 || self.quote.is_some() || self.in_run || self.in_gh_expr
    }

    fn flush_run(&mut self, wf_name: &str) {
        if self.in_run {
            let decoded = decode_yaml_quoted_scalar(&self.run_buf);
            assert_no_secrets_in_run_expressions(wf_name, &decoded, self.run_start_line);
            self.run_buf.clear();
            self.in_run = false;
        }
    }

    fn feed_line(&mut self, wf_name: &str, raw_line: &str, line_num: usize) {
        if !self.is_active() {
            self.at_scalar_start = true;
            self.just_closed_quote = false;
            self.token_buf.clear();
        }
        if self.in_run {
            self.run_buf.push('\n');
        } else if self.depth > 0 || self.quote.is_some() {
            self.token_buf.push('\n');
        }
        let bytes = raw_line.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            if self.in_gh_expr {
                if self.gh_expr_in_sq {
                    if b == b'\'' {
                        if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                            if self.in_run {
                                self.run_buf.push_str("''");
                            } else {
                                self.token_buf.push_str("''");
                            }
                            i += 2;
                            continue;
                        }
                        self.gh_expr_in_sq = false;
                    }
                } else if b == b'\'' {
                    self.gh_expr_in_sq = true;
                } else if b == b'}' && i + 1 < bytes.len() && bytes[i + 1] == b'}' {
                    if self.in_run {
                        self.run_buf.push_str("}}");
                    } else {
                        self.token_buf.push_str("}}");
                    }
                    self.in_gh_expr = false;
                    self.at_scalar_start = false;
                    self.just_closed_quote = false;
                    i += 2;
                    continue;
                }
                let ch = raw_line[i..].chars().next().unwrap();
                if self.in_run {
                    self.run_buf.push(ch);
                } else {
                    self.token_buf.push(ch);
                }
                i += ch.len_utf8();
                continue;
            }
            if let Some(q) = self.quote {
                if q == b'"' && b == b'\\' && i + 1 < bytes.len() {
                    let ch_len = raw_line[i + 1..].chars().next().map_or(1, char::len_utf8);
                    let slice = &raw_line[i..i + 1 + ch_len];
                    if self.in_run {
                        self.run_buf.push_str(slice);
                    } else {
                        self.token_buf.push_str(slice);
                    }
                    i += 1 + ch_len;
                    continue;
                }
                if q == b'\'' && b == b'\'' && i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    if self.in_run {
                        self.run_buf.push_str("''");
                    } else {
                        self.token_buf.push_str("''");
                    }
                    i += 2;
                    continue;
                }
                let ch = raw_line[i..].chars().next().unwrap();
                if self.in_run {
                    self.run_buf.push(ch);
                } else {
                    self.token_buf.push(ch);
                }
                if b == q {
                    self.quote = None;
                    self.just_closed_quote = true;
                }
                i += ch.len_utf8();
                continue;
            }
            if b == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
                break;
            }
            if b == b'$' && i + 2 < bytes.len() && bytes[i + 1] == b'{' && bytes[i + 2] == b'{' {
                if let Some(rel_close) = find_gh_expr_close(&raw_line[i + 3..]) {
                    let end_i = i + 3 + rel_close + 2;
                    if self.in_run {
                        self.run_buf.push_str(&raw_line[i..end_i]);
                    } else {
                        self.token_buf.push_str(&raw_line[i..end_i]);
                    }
                    self.at_scalar_start = false;
                    self.just_closed_quote = false;
                    i = end_i;
                    continue;
                }
                if self.in_run {
                    self.run_buf.push_str("${{");
                } else {
                    self.token_buf.push_str("${{");
                }
                self.in_gh_expr = true;
                self.gh_expr_in_sq = false;
                self.at_scalar_start = false;
                self.just_closed_quote = false;
                i += 3;
                continue;
            }
            if self.at_scalar_start && (b == b'&' || b == b'!') {
                let next_i = skip_yaml_anchor_bytes(bytes, i);
                if self.in_run {
                    self.run_buf.push_str(&raw_line[i..next_i]);
                } else {
                    self.token_buf.push_str(&raw_line[i..next_i]);
                }
                self.just_closed_quote = false;
                i = next_i;
                continue;
            }
            if self.at_scalar_start && (b == b'"' || b == b'\'') {
                self.quote = Some(b);
                self.at_scalar_start = false;
                self.just_closed_quote = false;
                if self.in_run {
                    self.run_buf.push(b as char);
                } else {
                    self.token_buf.push(b as char);
                }
                i += 1;
                continue;
            }
            if self.depth == 0
                && self.at_scalar_start
                && b == b'-'
                && (i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace())
            {
                self.just_closed_quote = false;
                i += 1;
                continue;
            }
            if (b == b'{' || b == b'[') && (self.depth > 0 || self.at_scalar_start) {
                self.depth += 1;
                self.at_scalar_start = true;
                self.just_closed_quote = false;
                if self.in_run {
                    self.run_buf.push(b as char);
                } else {
                    self.token_buf.clear();
                }
                i += 1;
                continue;
            }
            if b == b'}' || b == b']' {
                if self.in_run {
                    if self.depth > self.run_depth {
                        self.depth -= 1;
                        self.run_buf.push(b as char);
                    } else {
                        self.flush_run(wf_name);
                        self.depth = (self.depth - 1).max(0);
                        self.token_buf.clear();
                    }
                } else {
                    self.depth = (self.depth - 1).max(0);
                    self.token_buf.clear();
                }
                self.at_scalar_start = true;
                self.just_closed_quote = true;
                i += 1;
                continue;
            }
            if b == b',' {
                if self.in_run && self.depth <= self.run_depth {
                    self.flush_run(wf_name);
                    self.token_buf.clear();
                } else if self.in_run {
                    self.run_buf.push(',');
                } else {
                    self.token_buf.clear();
                }
                self.at_scalar_start = true;
                self.just_closed_quote = false;
                i += 1;
                continue;
            }
            if b == b':' && (!self.in_run || self.depth > self.run_depth) {
                let is_sep = i + 1 == bytes.len()
                    || bytes[i + 1].is_ascii_whitespace()
                    || self.just_closed_quote
                    || (self.depth > 0 && matches!(bytes[i + 1], b',' | b']' | b'}' | b'[' | b'{'));
                if is_sep {
                    if self.in_run {
                        self.run_buf.push(':');
                    } else {
                        let tok_end = self.token_buf.trim_end();
                        let key = decode_yaml_quoted_scalar(
                            strip_yaml_anchor(strip_yaml_explicit_key_prefix(tok_end)).trim(),
                        );
                        if key == "run" && self.depth > 0 {
                            self.in_run = true;
                            self.run_depth = self.depth;
                            self.run_start_line = line_num;
                            self.run_buf.clear();
                        }
                        self.token_buf.clear();
                    }
                    self.at_scalar_start = true;
                    self.just_closed_quote = false;
                    i += 1;
                    continue;
                }
            }
            if b == b'?'
                && (!self.in_run || self.depth > self.run_depth)
                && self.at_scalar_start
                && (i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace())
            {
                if self.in_run {
                    self.run_buf.push('?');
                } else {
                    self.token_buf.push('?');
                }
                self.just_closed_quote = false;
                i += 1;
                continue;
            }
            let ch = raw_line[i..].chars().next().unwrap();
            if self.in_run {
                self.run_buf.push(ch);
            } else {
                self.token_buf.push(ch);
            }
            if !b.is_ascii_whitespace() {
                self.at_scalar_start = false;
                self.just_closed_quote = false;
            }
            i += ch.len_utf8();
        }
    }
}

fn advance_yaml_quote_state(s: &str, mut quote: Option<u8>) -> Option<u8> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let Some(q) = quote else {
            break;
        };
        let b = bytes[i];
        if q == b'"' && b == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if q == b'\'' && b == b'\'' && i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
            i += 2;
            continue;
        }
        if b == q {
            quote = None;
            break;
        }
        i += 1;
    }
    quote
}

fn unclosed_yaml_scalar_quote(val_trimmed: &str) -> Option<u8> {
    let first = *val_trimmed.as_bytes().first()?;
    if first == b'"' || first == b'\'' {
        advance_yaml_quote_state(&val_trimmed[1..], Some(first))
    } else {
        None
    }
}

fn decode_yaml_quoted_scalar(raw: &str) -> String {
    let trimmed = strip_yaml_anchor(raw).trim();
    if let Some(after_sq) = trimmed.strip_prefix('\'') {
        let inner = after_sq.strip_suffix('\'').unwrap_or(after_sq);
        return inner.replace("''", "'");
    }
    if let Some(after_dq) = trimmed.strip_prefix('"') {
        let inner = if let Some(without_last) = after_dq.strip_suffix('"') {
            let trailing_bs = without_last
                .bytes()
                .rev()
                .take_while(|&b| b == b'\\')
                .count();
            if trailing_bs % 2 == 0 {
                without_last
            } else {
                after_dq
            }
        } else {
            after_dq
        };
        let bytes = inner.as_bytes();
        let mut out = String::with_capacity(inner.len());
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                match bytes[i + 1] {
                    b'\n' => {
                        i += 2;
                        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                            i += 1;
                        }
                        continue;
                    }
                    b'\r' => {
                        i += 2;
                        if i < bytes.len() && bytes[i] == b'\n' {
                            i += 1;
                        }
                        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                            i += 1;
                        }
                        continue;
                    }
                    b'n' => {
                        out.push('\n');
                        i += 2;
                        continue;
                    }
                    b'r' => {
                        out.push('\r');
                        i += 2;
                        continue;
                    }
                    b't' => {
                        out.push('\t');
                        i += 2;
                        continue;
                    }
                    b'0' => {
                        out.push('\0');
                        i += 2;
                        continue;
                    }
                    b'\\' | b'"' | b'/' | b' ' => {
                        out.push(bytes[i + 1] as char);
                        i += 2;
                        continue;
                    }
                    b'x' if i + 4 <= bytes.len() => {
                        if let Ok(hex_s) = std::str::from_utf8(&bytes[i + 2..i + 4]) {
                            if let Ok(v) = u8::from_str_radix(hex_s, 16) {
                                out.push(v as char);
                                i += 4;
                                continue;
                            }
                        }
                    }
                    b'u' if i + 6 <= bytes.len() => {
                        if let Ok(hex_s) = std::str::from_utf8(&bytes[i + 2..i + 6]) {
                            if let Some(ch) =
                                u32::from_str_radix(hex_s, 16).ok().and_then(char::from_u32)
                            {
                                out.push(ch);
                                i += 6;
                                continue;
                            }
                        }
                    }
                    b'U' if i + 10 <= bytes.len() => {
                        if let Ok(hex_s) = std::str::from_utf8(&bytes[i + 2..i + 10]) {
                            if let Some(ch) =
                                u32::from_str_radix(hex_s, 16).ok().and_then(char::from_u32)
                            {
                                out.push(ch);
                                i += 10;
                                continue;
                            }
                        }
                    }
                    _ => {
                        let ch = inner[i + 1..].chars().next().unwrap();
                        out.push(ch);
                        i += 1 + ch.len_utf8();
                        continue;
                    }
                }
            }
            let ch = inner[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
        return out;
    }
    raw.to_string()
}

fn strip_yaml_explicit_key_prefix(s: &str) -> &str {
    let t = s.trim_start();
    if let Some(rest) = t.strip_prefix('?') {
        if rest.is_empty() || rest.as_bytes()[0].is_ascii_whitespace() {
            return rest.trim_start();
        }
    }
    t
}

fn assert_pinned_uses_value(wf_label: &str, line_num: usize, raw_val: &str, context_line: &str) {
    let v_clean = strip_yaml_anchor(raw_val).trim();
    assert!(
        !(v_clean.starts_with('|') || v_clean.starts_with('>')),
        "{wf_label}:{line_num} uses entry must not use a YAML block scalar: {context_line}"
    );
    assert!(
        !(v_clean.starts_with('{') || v_clean.starts_with('[')),
        "{wf_label}:{line_num} uses entry must not use a YAML flow container: {context_line}"
    );
    let trimmed_val = v_clean.trim();
    let spec_owned = if trimmed_val.starts_with('"') || trimmed_val.starts_with('\'') {
        let q = trimmed_val.as_bytes()[0] as char;
        assert!(
            trimmed_val.len() >= 2 && trimmed_val.ends_with(q),
            "{wf_label}:{line_num} unclosed quoted uses entry: {context_line}"
        );
        decode_yaml_quoted_scalar(trimmed_val)
    } else {
        trimmed_val.to_string()
    };
    let spec = spec_owned.trim();
    let Some((action, rev)) = spec.split_once('@') else {
        panic!("{wf_label}:{line_num} uses entry missing '@<sha>': {context_line}");
    };
    assert!(
        !action.is_empty()
            && !action.bytes().any(|b| {
                b.is_ascii_whitespace() || matches!(b, b'{' | b'}' | b'[' | b']' | b',' | b':')
            }),
        "{wf_label}:{line_num} invalid action name in uses entry: {spec}"
    );
    assert!(
        rev.len() == 40 && rev.bytes().all(|b| b.is_ascii_hexdigit()),
        "{wf_label}:{line_num} action must be pinned to a 40-char commit SHA, got: {spec}"
    );
}

struct FlowUsesScanner {
    depth: isize,
    quote: Option<u8>,
    in_gh_expr: bool,
    gh_expr_in_sq: bool,
    at_scalar_start: bool,
    just_closed_quote: bool,
    token_buf: String,
    in_uses: bool,
    uses_depth: isize,
    uses_buf: String,
    uses_start_line: usize,
}

impl FlowUsesScanner {
    fn new() -> Self {
        Self {
            depth: 0,
            quote: None,
            in_gh_expr: false,
            gh_expr_in_sq: false,
            at_scalar_start: true,
            just_closed_quote: false,
            token_buf: String::new(),
            in_uses: false,
            uses_depth: 0,
            uses_buf: String::new(),
            uses_start_line: 0,
        }
    }

    fn is_active(&self) -> bool {
        self.depth > 0 || self.quote.is_some() || self.in_uses || self.in_gh_expr
    }

    fn flush_uses(&mut self, wf_label: &str) {
        if self.in_uses {
            assert_pinned_uses_value(
                wf_label,
                self.uses_start_line,
                &self.uses_buf,
                &self.uses_buf,
            );
            self.uses_buf.clear();
            self.in_uses = false;
        }
    }

    fn feed_line(&mut self, wf_label: &str, raw_line: &str, line_num: usize) {
        if !self.is_active() {
            self.at_scalar_start = true;
            self.just_closed_quote = false;
            self.token_buf.clear();
        }
        if self.in_uses {
            self.uses_buf.push('\n');
        } else if self.depth > 0 || self.quote.is_some() {
            self.token_buf.push('\n');
        }
        let bytes = raw_line.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            if self.in_gh_expr {
                if self.gh_expr_in_sq {
                    if b == b'\'' {
                        if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                            if self.in_uses {
                                self.uses_buf.push_str("''");
                            } else {
                                self.token_buf.push_str("''");
                            }
                            i += 2;
                            continue;
                        }
                        self.gh_expr_in_sq = false;
                    }
                } else if b == b'\'' {
                    self.gh_expr_in_sq = true;
                } else if b == b'}' && i + 1 < bytes.len() && bytes[i + 1] == b'}' {
                    if self.in_uses {
                        self.uses_buf.push_str("}}");
                    } else {
                        self.token_buf.push_str("}}");
                    }
                    self.in_gh_expr = false;
                    self.at_scalar_start = false;
                    self.just_closed_quote = false;
                    i += 2;
                    continue;
                }
                let ch = raw_line[i..].chars().next().unwrap();
                if self.in_uses {
                    self.uses_buf.push(ch);
                } else {
                    self.token_buf.push(ch);
                }
                i += ch.len_utf8();
                continue;
            }
            if let Some(q) = self.quote {
                if q == b'"' && b == b'\\' && i + 1 < bytes.len() {
                    let next_ch = raw_line[i + 1..].chars().next().unwrap();
                    if self.in_uses {
                        self.uses_buf.push('\\');
                        self.uses_buf.push(next_ch);
                    } else {
                        self.token_buf.push('\\');
                        self.token_buf.push(next_ch);
                    }
                    i += 1 + next_ch.len_utf8();
                    continue;
                }
                if q == b'\'' && b == b'\'' && i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    if self.in_uses {
                        self.uses_buf.push_str("''");
                    } else {
                        self.token_buf.push_str("''");
                    }
                    i += 2;
                    continue;
                }
                let ch = raw_line[i..].chars().next().unwrap();
                if self.in_uses {
                    self.uses_buf.push(ch);
                } else {
                    self.token_buf.push(ch);
                }
                if b == q {
                    self.quote = None;
                    self.just_closed_quote = true;
                }
                i += ch.len_utf8();
                continue;
            }
            if b == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
                break;
            }
            if b == b'$' && i + 2 < bytes.len() && bytes[i + 1] == b'{' && bytes[i + 2] == b'{' {
                if let Some(rel_close) = find_gh_expr_close(&raw_line[i + 3..]) {
                    let end_i = i + 3 + rel_close + 2;
                    if self.in_uses {
                        self.uses_buf.push_str(&raw_line[i..end_i]);
                    } else {
                        self.token_buf.push_str(&raw_line[i..end_i]);
                    }
                    self.at_scalar_start = false;
                    self.just_closed_quote = false;
                    i = end_i;
                    continue;
                }
                if self.in_uses {
                    self.uses_buf.push_str("${{");
                } else {
                    self.token_buf.push_str("${{");
                }
                self.in_gh_expr = true;
                self.gh_expr_in_sq = false;
                self.at_scalar_start = false;
                self.just_closed_quote = false;
                i += 3;
                continue;
            }
            if self.at_scalar_start && (b == b'&' || b == b'!') {
                let next_i = skip_yaml_anchor_bytes(bytes, i);
                if self.in_uses {
                    self.uses_buf.push_str(&raw_line[i..next_i]);
                } else {
                    self.token_buf.push_str(&raw_line[i..next_i]);
                }
                self.just_closed_quote = false;
                i = next_i;
                continue;
            }
            if self.at_scalar_start && (b == b'"' || b == b'\'') {
                self.quote = Some(b);
                self.at_scalar_start = false;
                self.just_closed_quote = false;
                if self.in_uses {
                    self.uses_buf.push(b as char);
                } else {
                    self.token_buf.push(b as char);
                }
                i += 1;
                continue;
            }
            if self.depth == 0
                && self.at_scalar_start
                && b == b'-'
                && (i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace())
            {
                self.just_closed_quote = false;
                i += 1;
                continue;
            }
            if (b == b'{' || b == b'[') && (self.depth > 0 || self.at_scalar_start) {
                self.depth += 1;
                self.at_scalar_start = true;
                self.just_closed_quote = false;
                if self.in_uses {
                    self.uses_buf.push(b as char);
                } else {
                    self.token_buf.clear();
                }
                i += 1;
                continue;
            }
            if b == b'}' || b == b']' {
                if self.in_uses {
                    if self.depth > self.uses_depth {
                        self.depth -= 1;
                        self.uses_buf.push(b as char);
                    } else {
                        self.flush_uses(wf_label);
                        self.depth = (self.depth - 1).max(0);
                        self.token_buf.clear();
                    }
                } else {
                    self.depth = (self.depth - 1).max(0);
                    self.token_buf.clear();
                }
                self.at_scalar_start = true;
                self.just_closed_quote = true;
                i += 1;
                continue;
            }
            if b == b',' {
                if self.in_uses && self.depth <= self.uses_depth {
                    self.flush_uses(wf_label);
                    self.token_buf.clear();
                } else if self.in_uses {
                    self.uses_buf.push(',');
                } else {
                    self.token_buf.clear();
                }
                self.at_scalar_start = true;
                self.just_closed_quote = false;
                i += 1;
                continue;
            }
            if b == b':' && (!self.in_uses || self.depth > self.uses_depth) {
                let is_sep = i + 1 == bytes.len()
                    || bytes[i + 1].is_ascii_whitespace()
                    || self.just_closed_quote
                    || (self.depth > 0 && matches!(bytes[i + 1], b',' | b']' | b'}' | b'[' | b'{'));
                if is_sep {
                    if self.in_uses {
                        self.uses_buf.push(':');
                    } else {
                        let tok_end = self.token_buf.trim_end();
                        let key = decode_yaml_quoted_scalar(
                            strip_yaml_anchor(strip_yaml_explicit_key_prefix(tok_end)).trim(),
                        );
                        if key == "uses" && self.depth > 0 {
                            self.in_uses = true;
                            self.uses_depth = self.depth;
                            self.uses_start_line = line_num;
                            self.uses_buf.clear();
                        }
                        self.token_buf.clear();
                    }
                    self.at_scalar_start = true;
                    self.just_closed_quote = false;
                    i += 1;
                    continue;
                }
            }
            if b == b'?'
                && (!self.in_uses || self.depth > self.uses_depth)
                && self.at_scalar_start
                && (i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace())
            {
                if self.in_uses {
                    self.uses_buf.push('?');
                } else {
                    self.token_buf.push('?');
                }
                self.just_closed_quote = false;
                i += 1;
                continue;
            }
            let ch = raw_line[i..].chars().next().unwrap();
            if self.in_uses {
                self.uses_buf.push(ch);
            } else {
                self.token_buf.push(ch);
            }
            if !b.is_ascii_whitespace() {
                self.at_scalar_start = false;
                self.just_closed_quote = false;
            }
            i += ch.len_utf8();
        }
    }
}

fn truncate_after_closing_quote(line: &str, quote: u8) -> Option<&str> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if quote == b'"' {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                return Some(&line[..=i]);
            }
        } else if b == b'\'' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                i += 2;
                continue;
            }
            return Some(&line[..=i]);
        }
        i += 1;
    }
    None
}

#[derive(Clone)]
enum ExplicitKeyState {
    Empty,
    Plain(String),
    BlockScalar(String),
    Quoted { buf: String, quote: u8 },
}

impl ExplicitKeyState {
    fn from_rest(rest: &str) -> Self {
        let clean = strip_yaml_anchor(rest).trim();
        if clean.is_empty() {
            Self::Empty
        } else if clean.starts_with('|') || clean.starts_with('>') {
            Self::BlockScalar(String::new())
        } else if let Some(q) = unclosed_yaml_scalar_quote(clean) {
            let mut buf = String::from(clean);
            buf.push('\n');
            Self::Quoted { buf, quote: q }
        } else {
            Self::Plain(decode_yaml_quoted_scalar(clean))
        }
    }

    fn needs_continuation(&self) -> bool {
        !matches!(self, Self::Plain(_))
    }

    fn is_quoted_open(&self) -> bool {
        matches!(self, Self::Quoted { .. })
    }

    fn feed_continuation(&mut self, raw_line: &str) {
        match self {
            Self::Empty => {
                let clean = strip_yaml_comment(raw_line).trim_end();
                *self = Self::from_rest(clean);
            }
            Self::BlockScalar(buf) => {
                if !buf.is_empty() {
                    buf.push('\n');
                }
                buf.push_str(raw_line.trim());
            }
            Self::Quoted { buf, quote } => {
                if let Some(up_to_close) = truncate_after_closing_quote(raw_line, *quote) {
                    buf.push_str(up_to_close);
                    let decoded = decode_yaml_quoted_scalar(buf);
                    *self = Self::Plain(decoded);
                } else {
                    buf.push_str(raw_line);
                    buf.push('\n');
                }
            }
            Self::Plain(_) => {}
        }
    }

    fn finish(self) -> String {
        match self {
            Self::Empty => String::new(),
            Self::Plain(s) => s,
            Self::BlockScalar(s) => s.trim().to_string(),
            Self::Quoted { buf, .. } => decode_yaml_quoted_scalar(&buf),
        }
    }
}

fn is_yaml_doc_marker(trimmed: &str) -> bool {
    for marker in ["---", "..."] {
        if let Some(rest) = trimmed.strip_prefix(marker) {
            if rest.is_empty() || rest.as_bytes()[0].is_ascii_whitespace() {
                return true;
            }
        }
    }
    false
}

fn is_yaml_directive(trimmed: &str) -> bool {
    trimmed.starts_with('%')
}

fn is_yaml_compact_seq_start(s: &str) -> bool {
    s.strip_prefix('-')
        .is_some_and(|r| r.is_empty() || r.as_bytes()[0].is_ascii_whitespace())
}

fn is_yaml_explicit_key_start(s: &str) -> bool {
    s.strip_prefix('?')
        .is_some_and(|r| r.is_empty() || r.as_bytes()[0].is_ascii_whitespace())
}

fn assert_workflow_uses_pinned(wf_label: &str, content: &str) {
    let mut scalar_indent: Option<usize> = None;
    let mut pending_parent_col: Option<usize> = None;
    let mut non_uses_quote: Option<u8> = None;
    let mut pending_explicit_key: Option<(ExplicitKeyState, usize)> = None;
    let mut uses_awaiting_val: Option<(usize, usize)> = None;
    let mut flow = FlowUsesScanner::new();
    for (idx, line) in content.lines().enumerate() {
        let mut trimmed_start = line.trim_start();
        let mut indent = line.len() - trimmed_start.len();
        let uses_doc_marker = indent == 0 && is_yaml_doc_marker(trimmed_start);
        let uses_directive = indent == 0
            && is_yaml_directive(trimmed_start)
            && !flow.is_active()
            && non_uses_quote.is_none()
            && scalar_indent.is_none()
            && !pending_explicit_key
                .as_ref()
                .is_some_and(|(s, _)| s.is_quoted_open());
        if uses_doc_marker || uses_directive {
            if let Some((_, sl)) = uses_awaiting_val.take() {
                assert_pinned_uses_value(wf_label, sl, "", "");
            }
            if flow.is_active() {
                flow.flush_uses(wf_label);
                flow = FlowUsesScanner::new();
            }
            scalar_indent = None;
            pending_parent_col = None;
            non_uses_quote = None;
            pending_explicit_key = None;
            if let Some(rest) = trimmed_start.strip_prefix("---") {
                let after = rest.trim_start();
                if after.is_empty() || after.starts_with('#') {
                    continue;
                }
                trimmed_start = after;
                indent = line.len() - trimmed_start.len();
            } else {
                continue;
            }
        }
        if let Some(nq) = non_uses_quote {
            non_uses_quote = advance_yaml_quote_state(line, Some(nq));
            continue;
        }
        if let Some(si) = scalar_indent {
            if !trimmed_start.is_empty() && indent <= si {
                scalar_indent = None;
            } else {
                continue;
            }
        }
        if flow.is_active() {
            flow.feed_line(wf_label, line, idx + 1);
            continue;
        }
        if let Some((mut exp_state, exp_col)) = pending_explicit_key.take() {
            if exp_state.is_quoted_open() {
                exp_state.feed_continuation(line);
                pending_explicit_key = Some((exp_state, exp_col));
                continue;
            }
            pending_explicit_key = Some((exp_state, exp_col));
        }
        let mut trimmed = trimmed_start.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((ucol, start_line)) = uses_awaiting_val {
            if indent <= ucol {
                uses_awaiting_val = None;
                assert_pinned_uses_value(wf_label, start_line, "", "");
            } else {
                let val_clean =
                    strip_yaml_anchor(strip_yaml_comment(trimmed_start).trim_end()).trim();
                if val_clean.is_empty() {
                    continue;
                }
                uses_awaiting_val = None;
                assert_pinned_uses_value(wf_label, idx + 1, val_clean, trimmed);
                if !val_clean.starts_with('"') && !val_clean.starts_with('\'') {
                    scalar_indent = Some(ucol);
                }
                continue;
            }
        }
        if let Some(pc) = pending_parent_col {
            if indent <= pc {
                pending_parent_col = None;
            }
        }
        if let Some((mut exp_state, exp_col)) = pending_explicit_key.take() {
            if trimmed_start.starts_with(':')
                && trimmed_start[1..]
                    .chars()
                    .next()
                    .is_none_or(|c| c.is_whitespace())
                && indent == exp_col
            {
                let exp_key = exp_state.finish();
                let after_colon = trimmed_start[1..].trim_start();
                let raw_v = strip_yaml_comment(after_colon).trim_end();
                let v_clean = strip_yaml_anchor(raw_v).trim();
                if exp_key == "uses" {
                    pending_parent_col = None;
                    if v_clean.is_empty() {
                        uses_awaiting_val = Some((exp_col, idx + 1));
                    } else {
                        assert_pinned_uses_value(wf_label, idx + 1, v_clean, trimmed);
                    }
                    continue;
                } else if v_clean.starts_with('|') || v_clean.starts_with('>') {
                    pending_parent_col = None;
                    scalar_indent = Some(exp_col);
                    continue;
                } else if v_clean.starts_with('{') || v_clean.starts_with('[') {
                    pending_parent_col = None;
                    flow.feed_line(wf_label, after_colon, idx + 1);
                    continue;
                } else if let Some(q) = unclosed_yaml_scalar_quote(v_clean) {
                    pending_parent_col = None;
                    non_uses_quote = Some(q);
                    continue;
                } else if v_clean.is_empty() {
                    pending_parent_col = Some(exp_col);
                    continue;
                } else if !is_yaml_compact_seq_start(v_clean)
                    && !is_yaml_explicit_key_start(v_clean)
                    && yaml_key_value_split(v_clean).is_none()
                {
                    pending_parent_col = None;
                    scalar_indent = Some(exp_col);
                    continue;
                } else {
                    // Compact block sequence or mapping on the `:` line (e.g. `: - uses: ...` or `: ? uses`)
                    pending_parent_col = None;
                    trimmed_start = after_colon;
                    trimmed = trimmed_start.trim();
                    indent = line.len() - trimmed_start.len();
                }
            } else if exp_state.needs_continuation() && indent > exp_col {
                exp_state.feed_continuation(trimmed_start);
                pending_explicit_key = Some((exp_state, exp_col));
                continue;
            } else if indent > exp_col {
                pending_explicit_key = Some((exp_state, exp_col));
                continue;
            }
        }
        let mut without_dash_start = trimmed_start;
        let mut had_dash = false;
        let mut last_dash_col = indent;
        while is_yaml_compact_seq_start(without_dash_start) {
            had_dash = true;
            last_dash_col = line.len() - without_dash_start.len();
            without_dash_start = without_dash_start[1..].trim_start();
        }
        let key_col = line.len() - without_dash_start.len();
        let without_dash = strip_yaml_comment(without_dash_start).trim_end();
        let anchored = strip_yaml_anchor(without_dash);
        if let Some(exp_rest) = anchored
            .strip_prefix('?')
            .filter(|r| r.is_empty() || r.as_bytes()[0].is_ascii_whitespace())
            .map(str::trim_start)
        {
            pending_parent_col = None;
            pending_explicit_key = Some((ExplicitKeyState::from_rest(exp_rest), key_col));
            continue;
        }
        if anchored.starts_with('{') || anchored.starts_with('[') {
            pending_parent_col = None;
            flow.feed_line(wf_label, without_dash_start, idx + 1);
            continue;
        }
        let Some((raw_k, raw_v)) = yaml_key_value_split(anchored) else {
            if let Some(q) = unclosed_yaml_scalar_quote(anchored) {
                pending_parent_col = None;
                non_uses_quote = Some(q);
            } else if anchored.is_empty() {
                if had_dash {
                    pending_parent_col = Some(last_dash_col);
                }
            } else if !anchored.starts_with('"') && !anchored.starts_with('\'') {
                if had_dash {
                    pending_parent_col = None;
                    scalar_indent = Some(last_dash_col);
                } else if let Some(pc) = pending_parent_col.take() {
                    if indent > pc {
                        scalar_indent = Some(pc);
                    }
                } else {
                    scalar_indent = Some(indent);
                }
            } else {
                pending_parent_col = None;
            }
            continue;
        };
        let k_unquoted = decode_yaml_quoted_scalar(strip_yaml_anchor(raw_k).trim());
        let v_clean = strip_yaml_anchor(raw_v).trim();
        if k_unquoted == "uses" {
            pending_parent_col = None;
            if v_clean.is_empty() {
                uses_awaiting_val = Some((key_col, idx + 1));
            } else {
                assert_pinned_uses_value(wf_label, idx + 1, v_clean, trimmed);
            }
        } else if v_clean.starts_with('{') || v_clean.starts_with('[') {
            pending_parent_col = None;
            let raw_val_slice = yaml_key_value_split(without_dash_start)
                .map(|(_, v)| v)
                .unwrap_or(raw_v);
            flow.feed_line(wf_label, raw_val_slice, idx + 1);
        } else if v_clean.starts_with('|') || v_clean.starts_with('>') {
            pending_parent_col = None;
            scalar_indent = Some(key_col);
        } else if let Some(q) = unclosed_yaml_scalar_quote(v_clean) {
            pending_parent_col = None;
            non_uses_quote = Some(q);
        } else if v_clean.is_empty() {
            pending_parent_col = Some(key_col);
        } else if !v_clean.starts_with('"') && !v_clean.starts_with('\'') {
            pending_parent_col = None;
            scalar_indent = Some(key_col);
        } else {
            pending_parent_col = None;
        }
    }
    if let Some((_, sl)) = uses_awaiting_val.take() {
        assert_pinned_uses_value(wf_label, sl, "", "");
    }
    flow.flush_uses(wf_label);
}

fn assert_workflow_run_no_secrets(wf_name: &str, wf_raw: &str) {
    #[derive(Default)]
    struct RunFlowState {
        depth: usize,
        quote: Option<u8>,
        at_scalar_start: bool,
        just_closed_quote: bool,
        in_gh_expr: bool,
        gh_expr_in_sq: bool,
    }
    impl RunFlowState {
        fn new() -> Self {
            Self {
                depth: 0,
                quote: None,
                at_scalar_start: true,
                just_closed_quote: false,
                in_gh_expr: false,
                gh_expr_in_sq: false,
            }
        }
        fn reset(&mut self) {
            *self = Self::new();
        }
    }
    fn update_yaml_flow_depth<'a>(line: &'a str, st: &mut RunFlowState) -> &'a str {
        let bytes = line.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            if st.in_gh_expr {
                if st.gh_expr_in_sq {
                    if b == b'\'' {
                        if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                            i += 2;
                            continue;
                        }
                        st.gh_expr_in_sq = false;
                    }
                } else if b == b'\'' {
                    st.gh_expr_in_sq = true;
                } else if b == b'}' && i + 1 < bytes.len() && bytes[i + 1] == b'}' {
                    st.in_gh_expr = false;
                    st.at_scalar_start = false;
                    st.just_closed_quote = false;
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            if let Some(q) = st.quote {
                if q == b'"' && b == b'\\' {
                    i += 2;
                    continue;
                }
                if q == b'\'' && b == b'\'' && i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                if b == q {
                    st.quote = None;
                    st.at_scalar_start = false;
                    st.just_closed_quote = true;
                }
                i += 1;
                continue;
            }
            if b == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
                return &line[..i];
            }
            if b == b'$' && i + 2 < bytes.len() && bytes[i + 1] == b'{' && bytes[i + 2] == b'{' {
                st.in_gh_expr = true;
                st.gh_expr_in_sq = false;
                st.at_scalar_start = false;
                st.just_closed_quote = false;
                i += 3;
                continue;
            }
            if st.at_scalar_start && (b == b'&' || b == b'!') {
                i = skip_yaml_anchor_bytes(bytes, i);
                st.just_closed_quote = false;
                continue;
            }
            if st.at_scalar_start
                && b == b'?'
                && (i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace())
            {
                st.at_scalar_start = true;
                st.just_closed_quote = false;
                i += 1;
                continue;
            }
            if (b == b'"' || b == b'\'') && st.at_scalar_start {
                st.quote = Some(b);
                st.at_scalar_start = false;
                st.just_closed_quote = false;
            } else if b == b'[' || b == b'{' {
                st.depth += 1;
                st.at_scalar_start = true;
                st.just_closed_quote = false;
            } else if b == b']' || b == b'}' {
                st.depth = st.depth.saturating_sub(1);
                st.at_scalar_start = false;
                st.just_closed_quote = true;
            } else if b == b','
                || (b == b':'
                    && (st.just_closed_quote
                        || i + 1 == bytes.len()
                        || bytes[i + 1].is_ascii_whitespace()
                        || matches!(bytes[i + 1], b',' | b'[' | b']' | b'{' | b'}')))
            {
                st.at_scalar_start = true;
                st.just_closed_quote = false;
            } else if !b.is_ascii_whitespace() {
                st.at_scalar_start = false;
                st.just_closed_quote = false;
            }
            i += 1;
        }
        line
    }
    let mut run_indent: Option<usize> = None;
    let mut run_awaiting_val = false;
    let mut run_is_block_scalar = false;
    let mut run_flow = RunFlowState::new();
    let mut run_quote: Option<u8> = None;
    let mut scalar_indent: Option<usize> = None;
    let mut pending_parent_col: Option<usize> = None;
    let mut non_run_quote: Option<u8> = None;
    let mut run_buf = String::new();
    let mut run_start_line = 0usize;
    let mut pending_explicit_key: Option<(ExplicitKeyState, usize)> = None;
    let mut flow = FlowRunScanner::new();
    for (idx, line) in wf_raw.lines().enumerate() {
        let mut trimmed = line.trim_start();
        let mut indent = line.len() - trimmed.len();
        let run_doc_marker = indent == 0 && is_yaml_doc_marker(trimmed);
        let run_directive = indent == 0
            && is_yaml_directive(trimmed)
            && !flow.is_active()
            && run_quote.is_none()
            && run_indent.is_none()
            && non_run_quote.is_none()
            && scalar_indent.is_none()
            && !pending_explicit_key
                .as_ref()
                .is_some_and(|(s, _)| s.is_quoted_open());
        if run_doc_marker || run_directive {
            if run_quote.is_some() {
                let decoded = decode_yaml_quoted_scalar(&run_buf);
                assert_no_secrets_in_run_expressions(wf_name, &decoded, run_start_line);
                run_buf.clear();
                run_quote = None;
            }
            if run_indent.is_some() {
                assert_no_secrets_in_run_expressions(wf_name, &run_buf, run_start_line);
                run_buf.clear();
                run_indent = None;
                run_awaiting_val = false;
            }
            run_flow.reset();
            run_is_block_scalar = false;
            if flow.is_active() {
                flow.flush_run(wf_name);
                flow = FlowRunScanner::new();
            }
            scalar_indent = None;
            pending_parent_col = None;
            non_run_quote = None;
            pending_explicit_key = None;
            if let Some(rest) = trimmed.strip_prefix("---") {
                let after = rest.trim_start();
                if after.is_empty() || after.starts_with('#') {
                    continue;
                }
                trimmed = after;
                indent = line.len() - trimmed.len();
            } else {
                continue;
            }
        }
        if let Some(rq) = run_quote {
            run_quote = advance_yaml_quote_state(line, Some(rq));
            if run_quote.is_none() {
                let up_to_close = truncate_after_closing_quote(line, rq).unwrap_or(line);
                run_buf.push_str(up_to_close);
                let decoded = decode_yaml_quoted_scalar(&run_buf);
                assert_no_secrets_in_run_expressions(wf_name, &decoded, run_start_line);
                run_buf.clear();
            } else {
                run_buf.push_str(line);
                run_buf.push('\n');
            }
            continue;
        }
        if let Some(ri) = run_indent {
            if run_flow.depth > 0 {
                let flow_code = update_yaml_flow_depth(line, &mut run_flow);
                run_buf.push_str(flow_code);
                run_buf.push('\n');
                if run_flow.depth == 0 {
                    assert_no_secrets_in_run_expressions(wf_name, &run_buf, run_start_line);
                    run_buf.clear();
                    run_indent = None;
                    run_awaiting_val = false;
                    run_is_block_scalar = false;
                    run_flow.reset();
                }
                continue;
            }
            if run_awaiting_val && trimmed.starts_with('#') {
                continue;
            }
            if !trimmed.is_empty() && indent <= ri {
                assert_no_secrets_in_run_expressions(wf_name, &run_buf, run_start_line);
                run_buf.clear();
                run_indent = None;
                run_awaiting_val = false;
                run_is_block_scalar = false;
            } else {
                if run_awaiting_val && !trimmed.is_empty() {
                    let body_clean =
                        strip_yaml_anchor(strip_yaml_comment(trimmed).trim_end()).trim();
                    if body_clean.is_empty() {
                        continue;
                    }
                    run_awaiting_val = false;
                    if body_clean.starts_with('|') || body_clean.starts_with('>') {
                        run_is_block_scalar = true;
                        continue;
                    } else if body_clean.starts_with('[') || body_clean.starts_with('{') {
                        run_buf.push_str(body_clean);
                        run_buf.push('\n');
                        run_flow.reset();
                        update_yaml_flow_depth(body_clean, &mut run_flow);
                        if run_flow.depth == 0 {
                            assert_no_secrets_in_run_expressions(wf_name, &run_buf, run_start_line);
                            run_buf.clear();
                            run_indent = None;
                            run_flow.reset();
                        }
                        continue;
                    } else if let Some(q) = unclosed_yaml_scalar_quote(body_clean) {
                        run_quote = Some(q);
                        run_indent = None;
                        run_is_block_scalar = false;
                        run_buf.clear();
                        run_buf.push_str(body_clean);
                        run_buf.push('\n');
                        continue;
                    } else if body_clean.starts_with('"') || body_clean.starts_with('\'') {
                        let decoded = decode_yaml_quoted_scalar(body_clean);
                        assert_no_secrets_in_run_expressions(wf_name, &decoded, run_start_line);
                        run_buf.clear();
                        run_indent = None;
                        run_is_block_scalar = false;
                        continue;
                    } else {
                        run_is_block_scalar = false;
                    }
                }
                if run_is_block_scalar {
                    run_buf.push_str(line);
                } else {
                    run_buf.push_str(strip_yaml_plain_scalar_comment(line));
                }
                run_buf.push('\n');
                continue;
            }
        }
        if let Some(nq) = non_run_quote {
            non_run_quote = advance_yaml_quote_state(line, Some(nq));
            continue;
        }
        if let Some(si) = scalar_indent {
            if !trimmed.is_empty() && indent <= si {
                scalar_indent = None;
            } else {
                continue;
            }
        }
        if flow.is_active() {
            flow.feed_line(wf_name, line, idx + 1);
            continue;
        }
        if let Some((mut exp_state, exp_col)) = pending_explicit_key.take() {
            if exp_state.is_quoted_open() {
                exp_state.feed_continuation(line);
                pending_explicit_key = Some((exp_state, exp_col));
                continue;
            }
            pending_explicit_key = Some((exp_state, exp_col));
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(pc) = pending_parent_col {
            if indent <= pc {
                pending_parent_col = None;
            }
        }
        if let Some((mut exp_state, exp_col)) = pending_explicit_key.take() {
            if trimmed.starts_with(':')
                && trimmed[1..]
                    .chars()
                    .next()
                    .is_none_or(|c| c.is_whitespace())
                && indent == exp_col
            {
                let exp_key = exp_state.finish();
                let after_colon = trimmed[1..].trim_start();
                let raw_v = strip_yaml_comment(after_colon).trim_end();
                let v_clean = strip_yaml_anchor(raw_v).trim();
                if exp_key == "run" {
                    pending_parent_col = None;
                    if let Some(q) = unclosed_yaml_scalar_quote(v_clean) {
                        run_quote = Some(q);
                        run_start_line = idx + 1;
                        run_buf.clear();
                        run_buf.push_str(v_clean);
                        run_buf.push('\n');
                    } else if v_clean.starts_with('"') || v_clean.starts_with('\'') {
                        let decoded = decode_yaml_quoted_scalar(v_clean);
                        assert_no_secrets_in_run_expressions(wf_name, &decoded, idx + 1);
                    } else if v_clean.is_empty() {
                        run_indent = Some(exp_col);
                        run_awaiting_val = true;
                        run_is_block_scalar = false;
                        run_start_line = idx + 1;
                        run_buf.clear();
                    } else if v_clean.starts_with('|') || v_clean.starts_with('>') {
                        run_indent = Some(exp_col);
                        run_awaiting_val = false;
                        run_is_block_scalar = true;
                        run_start_line = idx + 1;
                        run_buf.clear();
                    } else if v_clean.starts_with('[') || v_clean.starts_with('{') {
                        run_start_line = idx + 1;
                        run_buf.clear();
                        run_buf.push_str(v_clean);
                        run_buf.push('\n');
                        run_flow.reset();
                        update_yaml_flow_depth(v_clean, &mut run_flow);
                        if run_flow.depth == 0 {
                            assert_no_secrets_in_run_expressions(wf_name, &run_buf, run_start_line);
                            run_buf.clear();
                            run_indent = None;
                            run_flow.reset();
                        } else {
                            run_indent = Some(exp_col);
                            run_awaiting_val = false;
                            run_is_block_scalar = false;
                        }
                    } else {
                        run_indent = Some(exp_col);
                        run_awaiting_val = false;
                        run_is_block_scalar = false;
                        run_start_line = idx + 1;
                        run_buf.clear();
                        run_buf.push_str(v_clean);
                        run_buf.push('\n');
                    }
                    continue;
                } else if v_clean.starts_with('|') || v_clean.starts_with('>') {
                    pending_parent_col = None;
                    scalar_indent = Some(exp_col);
                    continue;
                } else if v_clean.starts_with('{') || v_clean.starts_with('[') {
                    pending_parent_col = None;
                    flow.feed_line(wf_name, after_colon, idx + 1);
                    continue;
                } else if let Some(q) = unclosed_yaml_scalar_quote(v_clean) {
                    pending_parent_col = None;
                    non_run_quote = Some(q);
                    continue;
                } else if v_clean.is_empty() {
                    pending_parent_col = Some(exp_col);
                    continue;
                } else if !is_yaml_compact_seq_start(v_clean)
                    && !is_yaml_explicit_key_start(v_clean)
                    && yaml_key_value_split(v_clean).is_none()
                {
                    pending_parent_col = None;
                    scalar_indent = Some(exp_col);
                    continue;
                } else {
                    // Compact block sequence or mapping on the `:` line (e.g. `: - run: ...` or `: ? run`)
                    pending_parent_col = None;
                    trimmed = after_colon;
                    indent = line.len() - trimmed.len();
                }
            } else if exp_state.needs_continuation() && indent > exp_col {
                exp_state.feed_continuation(trimmed);
                pending_explicit_key = Some((exp_state, exp_col));
                continue;
            } else if indent > exp_col {
                pending_explicit_key = Some((exp_state, exp_col));
                continue;
            }
        }
        let mut without_dash_start = trimmed;
        let mut had_dash = false;
        let mut last_dash_col = indent;
        while is_yaml_compact_seq_start(without_dash_start) {
            had_dash = true;
            last_dash_col = line.len() - without_dash_start.len();
            without_dash_start = without_dash_start[1..].trim_start();
        }
        let run_col = line.len() - without_dash_start.len();
        let without_dash_clean = strip_yaml_comment(without_dash_start).trim_end();
        let anchored = strip_yaml_anchor(without_dash_clean);
        if let Some(exp_rest) = anchored
            .strip_prefix('?')
            .filter(|r| r.is_empty() || r.as_bytes()[0].is_ascii_whitespace())
            .map(str::trim_start)
        {
            pending_parent_col = None;
            pending_explicit_key = Some((ExplicitKeyState::from_rest(exp_rest), run_col));
            continue;
        }
        let kv = if !anchored.starts_with('{') && !anchored.starts_with('[') {
            yaml_key_value_split(anchored)
        } else {
            None
        };
        let is_direct_run_key = kv
            .is_some_and(|(k, _)| decode_yaml_quoted_scalar(strip_yaml_anchor(k).trim()) == "run");
        let starts_non_run_block_scalar = !is_direct_run_key
            && kv.is_some_and(|(_, v)| {
                let vt = strip_yaml_anchor(v);
                vt.starts_with('|') || vt.starts_with('>')
            });
        let starts_flow_container = anchored.starts_with('{')
            || anchored.starts_with('[')
            || kv.is_some_and(|(_, v)| {
                let vt = strip_yaml_anchor(v);
                vt.starts_with('{') || vt.starts_with('[')
            });
        if is_direct_run_key {
            pending_parent_col = None;
            let v_clean = kv.map(|(_, v)| strip_yaml_anchor(v).trim()).unwrap_or("");
            if let Some(q) = unclosed_yaml_scalar_quote(v_clean) {
                run_quote = Some(q);
                run_start_line = idx + 1;
                run_buf.clear();
                run_buf.push_str(v_clean);
                run_buf.push('\n');
            } else if v_clean.starts_with('"') || v_clean.starts_with('\'') {
                let decoded = decode_yaml_quoted_scalar(v_clean);
                assert_no_secrets_in_run_expressions(wf_name, &decoded, idx + 1);
            } else if v_clean.is_empty() {
                run_indent = Some(run_col);
                run_awaiting_val = true;
                run_is_block_scalar = false;
                run_start_line = idx + 1;
                run_buf.clear();
            } else if v_clean.starts_with('|') || v_clean.starts_with('>') {
                run_indent = Some(run_col);
                run_awaiting_val = false;
                run_is_block_scalar = true;
                run_start_line = idx + 1;
                run_buf.clear();
            } else if v_clean.starts_with('[') || v_clean.starts_with('{') {
                run_start_line = idx + 1;
                run_buf.clear();
                run_buf.push_str(v_clean);
                run_buf.push('\n');
                run_flow.reset();
                update_yaml_flow_depth(v_clean, &mut run_flow);
                if run_flow.depth == 0 {
                    assert_no_secrets_in_run_expressions(wf_name, &run_buf, run_start_line);
                    run_buf.clear();
                    run_indent = None;
                    run_flow.reset();
                } else {
                    run_indent = Some(run_col);
                    run_awaiting_val = false;
                    run_is_block_scalar = false;
                }
            } else {
                run_indent = Some(run_col);
                run_awaiting_val = false;
                run_is_block_scalar = false;
                run_start_line = idx + 1;
                run_buf.clear();
                run_buf.push_str(v_clean);
                run_buf.push('\n');
            }
        } else if starts_non_run_block_scalar {
            pending_parent_col = None;
            scalar_indent = Some(run_col);
        } else if starts_flow_container {
            pending_parent_col = None;
            let flow_slice = if anchored.starts_with('{') || anchored.starts_with('[') {
                without_dash_start
            } else {
                yaml_key_value_split(without_dash_start)
                    .map(|(_, v)| v)
                    .unwrap_or(without_dash_start)
            };
            flow.feed_line(wf_name, flow_slice, idx + 1);
        } else if let Some((_, v)) = kv {
            let vt = strip_yaml_anchor(v).trim();
            if let Some(q) = unclosed_yaml_scalar_quote(vt) {
                pending_parent_col = None;
                non_run_quote = Some(q);
            } else if vt.is_empty() {
                pending_parent_col = Some(run_col);
            } else if !vt.starts_with('"') && !vt.starts_with('\'') {
                pending_parent_col = None;
                scalar_indent = Some(run_col);
            } else {
                pending_parent_col = None;
            }
        } else if let Some(q) = unclosed_yaml_scalar_quote(anchored) {
            pending_parent_col = None;
            non_run_quote = Some(q);
        } else if anchored.is_empty() {
            if had_dash {
                pending_parent_col = Some(last_dash_col);
            }
        } else if !anchored.starts_with('"') && !anchored.starts_with('\'') {
            if had_dash {
                pending_parent_col = None;
                scalar_indent = Some(last_dash_col);
            } else if let Some(pc) = pending_parent_col.take() {
                if indent > pc {
                    scalar_indent = Some(pc);
                }
            } else {
                scalar_indent = Some(indent);
            }
        } else {
            pending_parent_col = None;
        }
    }
    flow.flush_run(wf_name);
    if run_quote.is_some() {
        let decoded = decode_yaml_quoted_scalar(&run_buf);
        assert_no_secrets_in_run_expressions(wf_name, &decoded, run_start_line);
    } else if run_indent.is_some() {
        assert_no_secrets_in_run_expressions(wf_name, &run_buf, run_start_line);
    }
}

fn extract_yaml_job<'a>(workflow: &'a str, job_name: &str) -> &'a str {
    let mut offset = 0usize;
    let mut in_jobs = false;
    let mut job_indent: Option<usize> = None;
    let mut job_start: Option<usize> = None;
    let mut block_scalar_indent: Option<usize> = None;
    let exact_key = format!("{job_name}:");
    let inline_prefix = format!("{job_name}: ");
    for raw_line in workflow.split_inclusive('\n') {
        let line_no_nl = raw_line.trim_end_matches(['\r', '\n']);
        let trimmed_start = line_no_nl.trim_start();
        let indent = line_no_nl.len() - trimmed_start.len();
        if let Some(bi) = block_scalar_indent {
            if !trimmed_start.is_empty() && indent <= bi {
                block_scalar_indent = None;
            } else {
                offset += raw_line.len();
                continue;
            }
        }
        let no_comment = strip_yaml_comment(trimmed_start).trim_end();
        if let Some(js) = job_start {
            if !no_comment.is_empty() && indent <= job_indent.unwrap_or(2) {
                return &workflow[js..offset];
            }
        } else if indent == 0 && !no_comment.is_empty() {
            in_jobs = no_comment == "jobs:";
            job_indent = None;
        } else if in_jobs && !no_comment.is_empty() {
            let expected_indent = *job_indent.get_or_insert(indent);
            if indent == expected_indent
                && (no_comment == exact_key || no_comment.starts_with(&inline_prefix))
            {
                job_start = Some(offset);
            }
        }
        if let Some((_, val)) = no_comment.split_once(':') {
            if is_yaml_block_scalar_header(val) {
                block_scalar_indent = Some(indent);
            }
        }
        offset += raw_line.len();
    }
    let start = job_start.unwrap_or_else(|| panic!("workflow missing job `{job_name}:`"));
    &workflow[start..]
}

fn find_gh_expr_close(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut in_sq = false;
    while i < bytes.len() {
        if in_sq {
            if bytes[i] == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_sq = false;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'\'' {
            in_sq = true;
            i += 1;
            continue;
        }
        if bytes[i] == b'}' && i + 1 < bytes.len() && bytes[i + 1] == b'}' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn gh_expr_references_secrets(expr: &str) -> bool {
    let bytes = expr.as_bytes();
    let mut i = 0usize;
    let mut in_sq = false;
    while i < bytes.len() {
        if in_sq {
            if bytes[i] == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_sq = false;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'\'' {
            in_sq = true;
            i += 1;
            continue;
        }
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'-')
            {
                i += 1;
            }
            let ident = &expr[start..i];
            if ident.eq_ignore_ascii_case("secrets") {
                let mut prev = start;
                while prev > 0 && bytes[prev - 1].is_ascii_whitespace() {
                    prev -= 1;
                }
                if prev == 0 || bytes[prev - 1] != b'.' {
                    return true;
                }
            } else if ident.eq_ignore_ascii_case("github") {
                let mut prev = start;
                while prev > 0 && bytes[prev - 1].is_ascii_whitespace() {
                    prev -= 1;
                }
                if prev == 0 || bytes[prev - 1] != b'.' {
                    let mut next = i;
                    while next < bytes.len() && bytes[next].is_ascii_whitespace() {
                        next += 1;
                    }
                    if next < bytes.len() && bytes[next] == b'.' {
                        next += 1;
                        while next < bytes.len() && bytes[next].is_ascii_whitespace() {
                            next += 1;
                        }
                        if next < bytes.len() && bytes[next] == b'*' {
                            return true;
                        }
                        let prop_start = next;
                        while next < bytes.len()
                            && (bytes[next].is_ascii_alphanumeric()
                                || bytes[next] == b'_'
                                || bytes[next] == b'-')
                        {
                            next += 1;
                        }
                        if expr[prop_start..next].eq_ignore_ascii_case("token") {
                            return true;
                        }
                    } else if next < bytes.len() && bytes[next] == b'[' {
                        next += 1;
                        while next < bytes.len() && bytes[next].is_ascii_whitespace() {
                            next += 1;
                        }
                        if next < bytes.len() && bytes[next] == b'\'' {
                            next += 1;
                            let mut key_buf = String::new();
                            let mut closed = false;
                            while next < bytes.len() {
                                if bytes[next] == b'\'' {
                                    if next + 1 < bytes.len() && bytes[next + 1] == b'\'' {
                                        key_buf.push('\'');
                                        next += 2;
                                        continue;
                                    }
                                    next += 1;
                                    closed = true;
                                    break;
                                }
                                let ch = expr[next..].chars().next().unwrap();
                                key_buf.push(ch);
                                next += ch.len_utf8();
                            }
                            if closed {
                                while next < bytes.len() && bytes[next].is_ascii_whitespace() {
                                    next += 1;
                                }
                                if next < bytes.len() && bytes[next] == b']' {
                                    if key_buf.eq_ignore_ascii_case("token") {
                                        return true;
                                    }
                                    continue;
                                }
                            }
                        }
                        // Fail closed on `*`, dynamic/computed keys (`github[('token')]`,
                        // `github[format(...)]`, `github['a' && 'token']`), or malformed brackets.
                        return true;
                    } else {
                        // Whole-object `github` reference (e.g. `toJSON(github)`) exposes `github.token`.
                        return true;
                    }
                }
            }
            continue;
        }
        i += 1;
    }
    false
}

fn assert_no_secrets_in_run_expressions(workflow_name: &str, line: &str, line_no: usize) {
    let mut rest = line;
    while let Some(start) = rest.find("${{") {
        let after_open = &rest[start + 3..];
        let (expr, next) = match find_gh_expr_close(after_open) {
            Some(end) => (&after_open[..end], &after_open[end + 2..]),
            None => (after_open, ""),
        };
        assert!(
            !gh_expr_references_secrets(expr),
            "{workflow_name}:{line_no} must pass secrets via env:, not inside run: expression '${{{{ {expr} }}}}'"
        );
        rest = next;
    }
}

fn assert_text_has_no_secrets(text: &str) {
    // (a) Inspect all GitHub Actions `${{ ... }}` expressions via `find_gh_expr_close`
    // and `gh_expr_references_secrets`.
    let mut rest = text;
    while let Some(start) = rest.find("${{") {
        let after_open = &rest[start + 3..];
        let (expr, next) = match find_gh_expr_close(after_open) {
            Some(end) => (&after_open[..end], &after_open[end + 2..]),
            None => (after_open, ""),
        };
        assert!(
            !gh_expr_references_secrets(expr),
            "job must not reference secrets in GitHub Actions expression '${{{{ {expr} }}}}'"
        );
        rest = next;
    }

    // (b) Case-insensitively forbid `arch_repo_gpg_key` and `arch_repo_gpg_passphrase`.
    let lower = text.to_ascii_lowercase();
    for forbidden in ["arch_repo_gpg_key", "arch_repo_gpg_passphrase"] {
        assert!(
            !lower.contains(forbidden),
            "job must not reference `{forbidden}` (case-insensitive)"
        );
    }
}

fn detect_yaml_block_scalar_start(no_comment_line: &str) -> Option<usize> {
    let mut cur = no_comment_line.trim_start_matches([' ', '\t']);
    let mut last_indicator_col: Option<usize> = None;
    loop {
        let is_indicator = matches!(cur.as_bytes().first(), Some(b'-' | b'?' | b':'))
            && (cur.len() == 1 || cur.as_bytes()[1].is_ascii_whitespace());
        if !is_indicator {
            break;
        }
        last_indicator_col = Some(no_comment_line.len() - cur.len());
        cur = cur[1..].trim_start_matches([' ', '\t']);
    }
    let body_col = no_comment_line.len() - cur.len();
    let body = cur.trim_end();
    if is_yaml_block_scalar_header(strip_yaml_anchor(body)) {
        return Some(last_indicator_col.unwrap_or(body_col));
    }
    if let Some((_, val)) = yaml_key_value_split(body) {
        if is_yaml_block_scalar_header(strip_yaml_anchor(val)) {
            return Some(body_col);
        }
    }
    None
}

fn trim_flow_value_tail(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut in_sq = false;
    let mut in_dq = false;
    let mut at_scalar_start = true;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_sq {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_sq = false;
            }
            i += 1;
            continue;
        }
        if in_dq {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_dq = false;
            }
            i += 1;
            continue;
        }
        if b == b'$' && i + 2 < bytes.len() && bytes[i + 1] == b'{' && bytes[i + 2] == b'{' {
            if let Some(rel_close) = find_gh_expr_close(&s[i + 3..]) {
                i = i + 3 + rel_close + 2;
                at_scalar_start = false;
                continue;
            }
        }
        if at_scalar_start && (b == b'&' || b == b'!') {
            i = skip_yaml_anchor_bytes(bytes, i);
            continue;
        }
        match b {
            b'\'' if at_scalar_start => {
                in_sq = true;
                at_scalar_start = false;
            }
            b'"' if at_scalar_start => {
                in_dq = true;
                at_scalar_start = false;
            }
            b',' | b'}' | b']' => return s[..i].trim(),
            b' ' | b'\t' => {}
            _ => at_scalar_start = false,
        }
        i += 1;
    }
    s.trim()
}

fn split_yaml_flow_segments(s: &str) -> (Vec<&str>, bool) {
    let bytes = s.as_bytes();
    let mut segments = Vec::new();
    let mut in_sq = false;
    let mut in_dq = false;
    let mut at_scalar_start = true;
    let mut just_closed_quote = false;
    let mut start = 0usize;
    let mut ended_with_delim = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_sq {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_sq = false;
                just_closed_quote = true;
            }
            i += 1;
            continue;
        }
        if in_dq {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_dq = false;
                just_closed_quote = true;
            }
            i += 1;
            continue;
        }
        if b == b'$' && i + 2 < bytes.len() && bytes[i + 1] == b'{' && bytes[i + 2] == b'{' {
            if let Some(rel_close) = find_gh_expr_close(&s[i + 3..]) {
                i = i + 3 + rel_close + 2;
                at_scalar_start = false;
                just_closed_quote = false;
                continue;
            }
        }
        if at_scalar_start && (b == b'&' || b == b'!') {
            i = skip_yaml_anchor_bytes(bytes, i);
            just_closed_quote = false;
            continue;
        }
        match b {
            b'\'' if at_scalar_start => {
                in_sq = true;
                at_scalar_start = false;
                just_closed_quote = false;
            }
            b'"' if at_scalar_start => {
                in_dq = true;
                at_scalar_start = false;
                just_closed_quote = false;
            }
            b',' | b'{' | b'}' | b'[' | b']' => {
                let seg = s[start..i].trim();
                if !seg.is_empty() {
                    segments.push(seg);
                }
                ended_with_delim = matches!(b, b',' | b'}' | b']');
                start = i + 1;
                at_scalar_start = true;
                just_closed_quote = false;
            }
            b'?' if at_scalar_start
                && (i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace()) =>
            {
                at_scalar_start = true;
                just_closed_quote = false;
            }
            b'-' if at_scalar_start
                && (i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace()) =>
            {
                at_scalar_start = true;
                just_closed_quote = false;
            }
            b':' if just_closed_quote
                || i + 1 == bytes.len()
                || bytes[i + 1].is_ascii_whitespace() =>
            {
                at_scalar_start = true;
                just_closed_quote = false;
            }
            b' ' | b'\t' => {}
            _ => {
                at_scalar_start = false;
                just_closed_quote = false;
            }
        }
        i += 1;
    }
    let tail = s[start..].trim();
    if !tail.is_empty() {
        segments.push(tail);
        ended_with_delim = false;
    }
    (segments, ended_with_delim)
}

fn update_yaml_flow_depth_strict(clean: &str, flow_depth: &mut usize) {
    let bytes = clean.as_bytes();
    let mut in_sq = false;
    let mut in_dq = false;
    let mut at_scalar_start = true;
    let mut just_closed_quote = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_sq {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_sq = false;
                just_closed_quote = true;
            }
            i += 1;
            continue;
        }
        if in_dq {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_dq = false;
                just_closed_quote = true;
            }
            i += 1;
            continue;
        }
        if b == b'$' && i + 2 < bytes.len() && bytes[i + 1] == b'{' && bytes[i + 2] == b'{' {
            if let Some(rel_close) = find_gh_expr_close(&clean[i + 3..]) {
                i = i + 3 + rel_close + 2;
                at_scalar_start = false;
                just_closed_quote = false;
                continue;
            }
        }
        if at_scalar_start && (b == b'&' || b == b'!') {
            i = skip_yaml_anchor_bytes(bytes, i);
            just_closed_quote = false;
            continue;
        }
        match b {
            b'\'' if at_scalar_start => {
                in_sq = true;
                at_scalar_start = false;
                just_closed_quote = false;
            }
            b'"' if at_scalar_start => {
                in_dq = true;
                at_scalar_start = false;
                just_closed_quote = false;
            }
            b'{' | b'[' if at_scalar_start || *flow_depth > 0 => {
                *flow_depth += 1;
                at_scalar_start = true;
                just_closed_quote = false;
            }
            b'}' | b']' if *flow_depth > 0 => {
                *flow_depth -= 1;
                at_scalar_start = true;
                just_closed_quote = true;
            }
            b',' if *flow_depth > 0 => {
                at_scalar_start = true;
                just_closed_quote = false;
            }
            b'?' if at_scalar_start
                && (i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace()) =>
            {
                at_scalar_start = true;
                just_closed_quote = false;
            }
            b'-' if at_scalar_start
                && *flow_depth == 0
                && (i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace()) =>
            {
                at_scalar_start = true;
                just_closed_quote = false;
            }
            b':' if just_closed_quote
                || i + 1 == bytes.len()
                || bytes[i + 1].is_ascii_whitespace() =>
            {
                at_scalar_start = true;
                just_closed_quote = false;
            }
            b' ' | b'\t' => {}
            _ => {
                at_scalar_start = false;
                just_closed_quote = false;
            }
        }
        i += 1;
    }
}

#[allow(clippy::too_many_arguments)]
fn check_secrets_value_spec(
    raw_val: &str,
    indent: usize,
    in_flow: bool,
    context_line: &str,
    pending_secrets_indent: &mut Option<usize>,
    pending_secrets_is_block: &mut bool,
    pending_secrets_in_flow: &mut bool,
    pending_secrets_quote: &mut Option<(String, u8)>,
) {
    let val = strip_yaml_anchor(raw_val).trim();
    if val.is_empty() {
        *pending_secrets_indent = Some(indent);
        *pending_secrets_is_block = false;
        *pending_secrets_in_flow = in_flow;
    } else if !in_flow && is_yaml_block_scalar_header(val) {
        *pending_secrets_indent = Some(indent);
        *pending_secrets_is_block = true;
        *pending_secrets_in_flow = false;
    } else if let Some(q) = unclosed_yaml_scalar_quote(val) {
        let mut buf = String::from(val);
        buf.push('\n');
        *pending_secrets_quote = Some((buf, q));
    } else {
        let decoded = decode_yaml_quoted_scalar(val);
        if decoded.trim().eq_ignore_ascii_case("inherit") {
            panic!("job must not inherit workflow secrets (`secrets: inherit`): `{context_line}`");
        }
    }
}

fn find_unclosed_yaml_line_quote(line: &str, initial_flow_depth: usize) -> Option<u8> {
    let bytes = line.as_bytes();
    let mut in_sq = false;
    let mut in_dq = false;
    let mut at_scalar_start = true;
    let mut just_closed_quote = false;
    let mut flow_depth = initial_flow_depth;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_sq {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_sq = false;
                just_closed_quote = true;
            }
            i += 1;
            continue;
        }
        if in_dq {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_dq = false;
                just_closed_quote = true;
            }
            i += 1;
            continue;
        }
        if b == b'$' && i + 2 < bytes.len() && bytes[i + 1] == b'{' && bytes[i + 2] == b'{' {
            if let Some(rel_close) = find_gh_expr_close(&line[i + 3..]) {
                i = i + 3 + rel_close + 2;
                at_scalar_start = false;
                just_closed_quote = false;
                continue;
            }
        }
        if at_scalar_start && (b == b'&' || b == b'!') {
            i = skip_yaml_anchor_bytes(bytes, i);
            just_closed_quote = false;
            continue;
        }
        match b {
            b'\'' if at_scalar_start => {
                in_sq = true;
                at_scalar_start = false;
                just_closed_quote = false;
            }
            b'"' if at_scalar_start => {
                in_dq = true;
                at_scalar_start = false;
                just_closed_quote = false;
            }
            b'#' if i == 0 || bytes[i - 1] == b' ' || bytes[i - 1] == b'\t' => {
                break;
            }
            b'{' | b'[' if at_scalar_start || flow_depth > 0 => {
                flow_depth += 1;
                at_scalar_start = true;
                just_closed_quote = false;
            }
            b'}' | b']' if flow_depth > 0 => {
                flow_depth -= 1;
                at_scalar_start = true;
                just_closed_quote = true;
            }
            b',' if flow_depth > 0 => {
                at_scalar_start = true;
                just_closed_quote = false;
            }
            b'?' if at_scalar_start
                && (i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace()) =>
            {
                at_scalar_start = true;
                just_closed_quote = false;
            }
            b'-' if at_scalar_start
                && flow_depth == 0
                && (i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace()) =>
            {
                at_scalar_start = true;
                just_closed_quote = false;
            }
            b':' if just_closed_quote
                || i + 1 == bytes.len()
                || bytes[i + 1].is_ascii_whitespace() =>
            {
                at_scalar_start = true;
                just_closed_quote = false;
            }
            b' ' | b'\t' => {}
            _ => {
                at_scalar_start = false;
                just_closed_quote = false;
            }
        }
        i += 1;
    }
    if in_dq {
        Some(b'"')
    } else if in_sq {
        Some(b'\'')
    } else {
        None
    }
}

fn check_yaml_segments_for_secrets_inherit(segments: &[&str], context_line: &str) {
    for segment in segments {
        let segment = strip_yaml_explicit_key_prefix(segment);
        if let Some((raw_key, raw_val)) =
            yaml_key_value_split(segment).or_else(|| segment.split_once(':'))
        {
            let key = decode_yaml_quoted_scalar(strip_yaml_anchor(raw_key).trim());
            let val = decode_yaml_quoted_scalar(strip_yaml_anchor(raw_val).trim());
            if key.trim().eq_ignore_ascii_case("secrets")
                && val.trim().eq_ignore_ascii_case("inherit")
            {
                panic!(
                    "job must not inherit workflow secrets (`secrets: inherit`): `{context_line}`"
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn check_last_flow_segment(
    last_seg: &str,
    indent: usize,
    flow_depth: usize,
    context_line: &str,
    pending_secrets_indent: &mut Option<usize>,
    pending_secrets_is_block: &mut bool,
    pending_secrets_in_flow: &mut bool,
    pending_secrets_quote: &mut Option<(String, u8)>,
    pending_explicit_key: &mut Option<(ExplicitKeyState, usize)>,
) -> bool {
    let stripped = strip_yaml_explicit_key_prefix(last_seg);
    if flow_depth > 0
        && is_yaml_explicit_key_start(last_seg)
        && yaml_key_value_split(stripped).is_none()
    {
        *pending_explicit_key = Some((ExplicitKeyState::from_rest(stripped), indent));
        return false;
    }
    if let Some((raw_key, raw_val)) =
        yaml_key_value_split(stripped).or_else(|| stripped.split_once(':'))
    {
        let key = decode_yaml_quoted_scalar(strip_yaml_anchor(raw_key).trim());
        if key.trim().eq_ignore_ascii_case("secrets") {
            check_secrets_value_spec(
                raw_val,
                indent,
                flow_depth > 0,
                context_line,
                pending_secrets_indent,
                pending_secrets_is_block,
                pending_secrets_in_flow,
                pending_secrets_quote,
            );
            return true;
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn handle_explicit_key_colon_value(
    exp_key: &str,
    exp_col: usize,
    after_colon: &str,
    flow_line_clean: &str,
    indent: usize,
    flow_depth: &mut usize,
    pending_secrets_indent: &mut Option<usize>,
    pending_secrets_is_block: &mut bool,
    pending_secrets_in_flow: &mut bool,
    pending_secrets_quote: &mut Option<(String, u8)>,
    pending_explicit_key: &mut Option<(ExplicitKeyState, usize)>,
    other_block_scalar_indent: &mut Option<usize>,
    other_open_quote: &mut Option<u8>,
) {
    let raw_v_full = strip_yaml_comment_with_flow_depth(after_colon, *flow_depth).trim_end();
    let raw_v = if *flow_depth > 0 {
        trim_flow_value_tail(raw_v_full)
    } else {
        raw_v_full
    };
    let had_flow_delim = *flow_depth > 0 && raw_v.len() < raw_v_full.len();
    let flow_depth_before = *flow_depth;
    update_yaml_flow_depth_strict(raw_v_full, flow_depth);
    let mut handled_secrets_pending = false;
    if exp_key.trim().eq_ignore_ascii_case("secrets") && (!had_flow_delim || !raw_v.is_empty()) {
        check_secrets_value_spec(
            raw_v,
            exp_col,
            *flow_depth > 0,
            flow_line_clean,
            pending_secrets_indent,
            pending_secrets_is_block,
            pending_secrets_in_flow,
            pending_secrets_quote,
        );
        handled_secrets_pending =
            pending_secrets_indent.is_some() || pending_secrets_quote.is_some();
    }
    if had_flow_delim {
        let (segments, ended_with_delim) = split_yaml_flow_segments(raw_v_full);
        check_yaml_segments_for_secrets_inherit(&segments, flow_line_clean);
        if !ended_with_delim {
            if let Some(last_seg) = segments.last() {
                if check_last_flow_segment(
                    last_seg,
                    indent,
                    *flow_depth,
                    flow_line_clean,
                    pending_secrets_indent,
                    pending_secrets_is_block,
                    pending_secrets_in_flow,
                    pending_secrets_quote,
                    pending_explicit_key,
                ) {
                    handled_secrets_pending = true;
                }
            }
        }
    }
    if !handled_secrets_pending
        && *flow_depth == 0
        && !exp_key.trim().eq_ignore_ascii_case("secrets")
        && is_yaml_block_scalar_header(strip_yaml_anchor(raw_v))
    {
        *other_block_scalar_indent = Some(exp_col);
    }
    if pending_secrets_quote.is_none()
        && other_block_scalar_indent.is_none()
        && !pending_explicit_key
            .as_ref()
            .is_some_and(|(s, _)| s.is_quoted_open())
    {
        *other_open_quote = find_unclosed_yaml_line_quote(after_colon, flow_depth_before);
    }
}

#[allow(clippy::too_many_arguments)]
fn process_after_closing_quote(
    after_close_raw: &str,
    indent: usize,
    flow_depth: &mut usize,
    pending_secrets_indent: &mut Option<usize>,
    pending_secrets_is_block: &mut bool,
    pending_secrets_in_flow: &mut bool,
    pending_secrets_quote: &mut Option<(String, u8)>,
    pending_explicit_key: &mut Option<(ExplicitKeyState, usize)>,
    other_block_scalar_indent: &mut Option<usize>,
    other_open_quote: &mut Option<u8>,
) {
    let after_close_no_comment = strip_yaml_comment_with_flow_depth(after_close_raw, *flow_depth);
    let after_close_clean = after_close_no_comment.trim();
    if after_close_clean.is_empty() {
        return;
    }
    let flow_depth_before = *flow_depth;
    let (segments, ended_with_delim) = split_yaml_flow_segments(after_close_clean);
    check_yaml_segments_for_secrets_inherit(&segments, after_close_clean);
    update_yaml_flow_depth_strict(after_close_clean, flow_depth);

    let mut handled_secrets_pending = false;
    if !ended_with_delim {
        if let Some(last_seg) = segments.last() {
            handled_secrets_pending = check_last_flow_segment(
                last_seg,
                indent,
                *flow_depth,
                after_close_clean,
                pending_secrets_indent,
                pending_secrets_is_block,
                pending_secrets_in_flow,
                pending_secrets_quote,
                pending_explicit_key,
            );
        }
    }

    if !handled_secrets_pending && *flow_depth == 0 {
        if let Some(bi) = detect_yaml_block_scalar_start(after_close_no_comment) {
            *other_block_scalar_indent = Some(bi);
        }
    }
    if pending_secrets_quote.is_none()
        && other_block_scalar_indent.is_none()
        && !pending_explicit_key
            .as_ref()
            .is_some_and(|(s, _)| s.is_quoted_open())
    {
        *other_open_quote = find_unclosed_yaml_line_quote(after_close_raw, flow_depth_before);
    }
}

fn assert_job_has_no_secrets(job_block: &str) {
    // Parts (a) & (b): strip `#` comments ONLY outside YAML block scalars and
    // outside quoted scalars, while also decoding every YAML single- and double-quoted
    // scalar (including multiline `\`-continued and `''`-escaped scalars) via
    // `decode_yaml_quoted_scalar`.
    let mut effective_text = String::with_capacity(job_block.len());
    let mut block_scalar_indent: Option<usize> = None;
    let mut open_quote: Option<u8> = None;
    let mut quote_buf = String::new();
    let mut scan_flow_depth = 0usize;

    for line in job_block.lines() {
        let trimmed_start = line.trim_start_matches([' ', '\t']);
        let indent = line.len() - trimmed_start.len();
        if let Some(bi) = block_scalar_indent {
            if !trimmed_start.is_empty() && indent <= bi {
                block_scalar_indent = None;
            } else {
                effective_text.push_str(line);
                effective_text.push('\n');
                continue;
            }
        }

        let started_in_quote = open_quote.is_some();
        let bytes = line.as_bytes();
        let mut at_scalar_start = true;
        let mut just_closed_quote = false;
        let mut line_end = bytes.len();
        let mut i = 0usize;

        while i < bytes.len() {
            let b = bytes[i];
            if open_quote == Some(b'\'') {
                if b == b'\'' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                        quote_buf.push_str("''");
                        i += 2;
                        continue;
                    }
                    quote_buf.push('\'');
                    let decoded = decode_yaml_quoted_scalar(&quote_buf);
                    assert_text_has_no_secrets(&decoded);
                    quote_buf.clear();
                    open_quote = None;
                    just_closed_quote = true;
                    i += 1;
                    continue;
                }
                let ch = line[i..].chars().next().unwrap();
                quote_buf.push(ch);
                i += ch.len_utf8();
                continue;
            }
            if open_quote == Some(b'"') {
                if b == b'\\' && i + 1 < bytes.len() {
                    let next_ch = line[i + 1..].chars().next().unwrap();
                    let step = 1 + next_ch.len_utf8();
                    quote_buf.push_str(&line[i..i + step]);
                    i += step;
                    continue;
                }
                if b == b'"' {
                    quote_buf.push('"');
                    let decoded = decode_yaml_quoted_scalar(&quote_buf);
                    assert_text_has_no_secrets(&decoded);
                    quote_buf.clear();
                    open_quote = None;
                    just_closed_quote = true;
                    i += 1;
                    continue;
                }
                let ch = line[i..].chars().next().unwrap();
                quote_buf.push(ch);
                i += ch.len_utf8();
                continue;
            }
            if b == b'$' && i + 2 < bytes.len() && bytes[i + 1] == b'{' && bytes[i + 2] == b'{' {
                if let Some(rel_close) = find_gh_expr_close(&line[i + 3..]) {
                    i = i + 3 + rel_close + 2;
                    at_scalar_start = false;
                    just_closed_quote = false;
                    continue;
                }
            }
            if at_scalar_start && (b == b'&' || b == b'!') {
                i = skip_yaml_anchor_bytes(bytes, i);
                just_closed_quote = false;
                continue;
            }
            match b {
                b'\'' if at_scalar_start => {
                    open_quote = Some(b'\'');
                    quote_buf.clear();
                    quote_buf.push('\'');
                    at_scalar_start = false;
                    just_closed_quote = false;
                }
                b'"' if at_scalar_start => {
                    open_quote = Some(b'"');
                    quote_buf.clear();
                    quote_buf.push('"');
                    at_scalar_start = false;
                    just_closed_quote = false;
                }
                b'#' if i == 0 || bytes[i - 1] == b' ' || bytes[i - 1] == b'\t' => {
                    line_end = i;
                    break;
                }
                b'{' | b'[' if at_scalar_start || scan_flow_depth > 0 => {
                    scan_flow_depth += 1;
                    at_scalar_start = true;
                    just_closed_quote = false;
                }
                b'}' | b']' if scan_flow_depth > 0 => {
                    scan_flow_depth -= 1;
                    at_scalar_start = true;
                    just_closed_quote = true;
                }
                b',' if scan_flow_depth > 0 => {
                    at_scalar_start = true;
                    just_closed_quote = false;
                }
                b'?' if at_scalar_start
                    && (i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace()) =>
                {
                    at_scalar_start = true;
                    just_closed_quote = false;
                }
                b'-' if at_scalar_start
                    && scan_flow_depth == 0
                    && (i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace()) =>
                {
                    at_scalar_start = true;
                    just_closed_quote = false;
                }
                b':' if just_closed_quote
                    || (at_scalar_start && scan_flow_depth > 0)
                    || i + 1 == bytes.len()
                    || bytes[i + 1].is_ascii_whitespace() =>
                {
                    at_scalar_start = true;
                    just_closed_quote = false;
                }
                b' ' | b'\t' => {}
                _ => {
                    at_scalar_start = false;
                    just_closed_quote = false;
                }
            }
            i += 1;
        }

        if open_quote.is_some() {
            quote_buf.push('\n');
        }
        let effective_line = &line[..line_end];
        effective_text.push_str(effective_line);
        effective_text.push('\n');

        if !started_in_quote && open_quote.is_none() && scan_flow_depth == 0 {
            if let Some(bi) = detect_yaml_block_scalar_start(effective_line) {
                block_scalar_indent = Some(bi);
            }
        }
    }

    if open_quote.is_some() && !quote_buf.is_empty() {
        let decoded = decode_yaml_quoted_scalar(&quote_buf);
        assert_text_has_no_secrets(&decoded);
    }

    assert_text_has_no_secrets(&effective_text);

    // (c) Forbid `secrets: inherit` (ignoring case and whitespace), including
    // multiline YAML scalars, block scalars (`|`, `>`, `>-`, ...), YAML tags/anchors
    // (`!!str`, `&anchor`, including on separate lines), double-quoted escape sequences
    // and `\`-continued multiline quoted scalars, explicit `?` keys across lines,
    // and multiline `secrets:` values inside flow mappings.
    let mut pending_secrets_indent: Option<usize> = None;
    let mut pending_secrets_is_block = false;
    let mut pending_secrets_in_flow = false;
    let mut pending_secrets_quote: Option<(String, u8)> = None;
    let mut pending_explicit_key: Option<(ExplicitKeyState, usize)> = None;
    let mut other_block_scalar_indent: Option<usize> = None;
    let mut other_open_quote: Option<u8> = None;
    let mut flow_depth = 0usize;

    for line in job_block.lines() {
        if let Some((mut buf, q)) = pending_secrets_quote.take() {
            if let Some(up_to_close) = truncate_after_closing_quote(line, q) {
                buf.push_str(up_to_close);
                let decoded = decode_yaml_quoted_scalar(&buf);
                if decoded.trim().eq_ignore_ascii_case("inherit") {
                    panic!(
                        "job must not inherit workflow secrets (`secrets: inherit`): `{decoded}`"
                    );
                }
                let after_close_raw = &line[up_to_close.len()..];
                let trimmed_start = line.trim_start_matches([' ', '\t']);
                let indent = line.len() - trimmed_start.len();
                process_after_closing_quote(
                    after_close_raw,
                    indent,
                    &mut flow_depth,
                    &mut pending_secrets_indent,
                    &mut pending_secrets_is_block,
                    &mut pending_secrets_in_flow,
                    &mut pending_secrets_quote,
                    &mut pending_explicit_key,
                    &mut other_block_scalar_indent,
                    &mut other_open_quote,
                );
            } else {
                buf.push_str(line);
                buf.push('\n');
                pending_secrets_quote = Some((buf, q));
            }
            continue;
        }

        if let Some(q) = other_open_quote {
            if let Some(up_to_close) = truncate_after_closing_quote(line, q) {
                other_open_quote = None;
                let after_close_raw = &line[up_to_close.len()..];
                let trimmed_start = line.trim_start_matches([' ', '\t']);
                let indent = line.len() - trimmed_start.len();
                process_after_closing_quote(
                    after_close_raw,
                    indent,
                    &mut flow_depth,
                    &mut pending_secrets_indent,
                    &mut pending_secrets_is_block,
                    &mut pending_secrets_in_flow,
                    &mut pending_secrets_quote,
                    &mut pending_explicit_key,
                    &mut other_block_scalar_indent,
                    &mut other_open_quote,
                );
            }
            continue;
        }

        let trimmed_start = line.trim_start_matches([' ', '\t']);
        let indent = line.len() - trimmed_start.len();

        if let Some(bi) = other_block_scalar_indent {
            if !trimmed_start.is_empty() && indent <= bi {
                other_block_scalar_indent = None;
            } else {
                continue;
            }
        }

        match pending_explicit_key.take() {
            Some((ExplicitKeyState::Quoted { mut buf, quote }, exp_col)) => {
                if flow_depth > 0 {
                    if let Some(up_to_close) = truncate_after_closing_quote(trimmed_start, quote) {
                        buf.push_str(up_to_close);
                        let exp_key = decode_yaml_quoted_scalar(&buf);
                        let after_close_raw = &trimmed_start[up_to_close.len()..];
                        let after_close_trimmed = after_close_raw.trim_start();
                        if let Some(colon_rest) = after_close_trimmed.strip_prefix(':') {
                            let after_colon = colon_rest.trim_start();
                            let after_close_no_comment =
                                strip_yaml_comment_with_flow_depth(after_close_raw, flow_depth);
                            let after_close_clean = after_close_no_comment.trim();
                            handle_explicit_key_colon_value(
                                &exp_key,
                                exp_col,
                                after_colon,
                                after_close_clean,
                                indent,
                                &mut flow_depth,
                                &mut pending_secrets_indent,
                                &mut pending_secrets_is_block,
                                &mut pending_secrets_in_flow,
                                &mut pending_secrets_quote,
                                &mut pending_explicit_key,
                                &mut other_block_scalar_indent,
                                &mut other_open_quote,
                            );
                        } else {
                            let after_close_no_comment =
                                strip_yaml_comment_with_flow_depth(after_close_raw, flow_depth);
                            let after_close_clean = after_close_no_comment.trim();
                            let had_flow_delim = trim_flow_value_tail(after_close_clean).len()
                                < after_close_clean.len();
                            if !after_close_clean.is_empty() {
                                process_after_closing_quote(
                                    after_close_raw,
                                    indent,
                                    &mut flow_depth,
                                    &mut pending_secrets_indent,
                                    &mut pending_secrets_is_block,
                                    &mut pending_secrets_in_flow,
                                    &mut pending_secrets_quote,
                                    &mut pending_explicit_key,
                                    &mut other_block_scalar_indent,
                                    &mut other_open_quote,
                                );
                            }
                            if !had_flow_delim && pending_explicit_key.is_none() {
                                pending_explicit_key =
                                    Some((ExplicitKeyState::Plain(exp_key), exp_col));
                            }
                        }
                    } else {
                        buf.push_str(trimmed_start);
                        buf.push('\n');
                        pending_explicit_key =
                            Some((ExplicitKeyState::Quoted { buf, quote }, exp_col));
                    }
                } else {
                    let mut quoted = ExplicitKeyState::Quoted { buf, quote };
                    quoted.feed_continuation(trimmed_start);
                    pending_explicit_key = Some((quoted, exp_col));
                }
                continue;
            }
            other => {
                pending_explicit_key = other;
            }
        }

        let no_comment_full = strip_yaml_comment_with_flow_depth(line, flow_depth);
        let clean = no_comment_full.trim();
        if clean.is_empty() {
            continue;
        }

        if let Some(pending_indent) = pending_secrets_indent {
            if !pending_secrets_in_flow && indent <= pending_indent {
                pending_secrets_indent = None;
                pending_secrets_is_block = false;
                pending_secrets_in_flow = false;
            } else {
                let val_part = if pending_secrets_in_flow {
                    trim_flow_value_tail(clean)
                } else {
                    clean
                };
                let had_flow_delim = pending_secrets_in_flow && val_part.len() < clean.len();
                let val_clean = strip_yaml_anchor(val_part).trim();
                if val_clean.is_empty() {
                    if had_flow_delim {
                        pending_secrets_indent = None;
                        pending_secrets_is_block = false;
                        pending_secrets_in_flow = false;
                    } else {
                        update_yaml_flow_depth_strict(clean, &mut flow_depth);
                        continue;
                    }
                } else {
                    if !pending_secrets_is_block {
                        if !pending_secrets_in_flow && is_yaml_block_scalar_header(val_clean) {
                            pending_secrets_is_block = true;
                            continue;
                        }
                        if let Some(q) = unclosed_yaml_scalar_quote(val_clean) {
                            let mut buf = String::from(val_clean);
                            buf.push('\n');
                            pending_secrets_quote = Some((buf, q));
                            pending_secrets_indent = None;
                            pending_secrets_is_block = false;
                            pending_secrets_in_flow = false;
                            continue;
                        }
                    }
                    let decoded = decode_yaml_quoted_scalar(val_clean);
                    if decoded.trim().eq_ignore_ascii_case("inherit") {
                        panic!(
                            "job must not inherit workflow secrets (`secrets: inherit`): `{clean}`"
                        );
                    }
                    if pending_secrets_is_block {
                        continue;
                    }
                    pending_secrets_indent = None;
                    pending_secrets_in_flow = false;
                    if !had_flow_delim {
                        let flow_depth_before = flow_depth;
                        update_yaml_flow_depth_strict(clean, &mut flow_depth);
                        if flow_depth == 0 {
                            if let Some(bi) = detect_yaml_block_scalar_start(no_comment_full) {
                                other_block_scalar_indent = Some(bi);
                            }
                        }
                        if other_block_scalar_indent.is_none() {
                            other_open_quote =
                                find_unclosed_yaml_line_quote(line, flow_depth_before);
                        }
                        continue;
                    }
                }
            }
        }

        if let Some((mut exp_state, exp_col)) = pending_explicit_key.take() {
            let line_is_flow_entry = flow_depth > 0
                && (trim_flow_value_tail(clean).len() < clean.len()
                    || yaml_key_value_split(clean).is_some());
            if !exp_state.is_quoted_open()
                && trimmed_start.starts_with(':')
                && (flow_depth > 0
                    || trimmed_start[1..]
                        .chars()
                        .next()
                        .is_none_or(|c| c.is_whitespace()))
                && (indent == exp_col || flow_depth > 0)
            {
                let exp_key = exp_state.finish();
                let after_colon = trimmed_start[1..].trim_start();
                handle_explicit_key_colon_value(
                    &exp_key,
                    exp_col,
                    after_colon,
                    clean,
                    indent,
                    &mut flow_depth,
                    &mut pending_secrets_indent,
                    &mut pending_secrets_is_block,
                    &mut pending_secrets_in_flow,
                    &mut pending_secrets_quote,
                    &mut pending_explicit_key,
                    &mut other_block_scalar_indent,
                    &mut other_open_quote,
                );
                continue;
            } else if exp_state.needs_continuation()
                && (indent > exp_col
                    || (flow_depth > 0
                        && matches!(exp_state, ExplicitKeyState::Empty)
                        && !line_is_flow_entry))
            {
                if !(flow_depth > 0
                    && matches!(exp_state, ExplicitKeyState::Empty)
                    && line_is_flow_entry)
                {
                    exp_state.feed_continuation(trimmed_start);
                    pending_explicit_key = Some((exp_state, exp_col));
                    continue;
                }
            } else if indent > exp_col && !line_is_flow_entry {
                pending_explicit_key = Some((exp_state, exp_col));
                continue;
            }
        }

        let mut without_dash = trimmed_start;
        while is_yaml_compact_seq_start(without_dash) {
            without_dash = without_dash[1..].trim_start_matches([' ', '\t']);
        }
        let key_col = line.len() - without_dash.len();
        let anchored = strip_yaml_anchor(
            strip_yaml_comment_with_flow_depth(without_dash, flow_depth).trim_end(),
        );
        if let Some(exp_rest) = anchored
            .strip_prefix('?')
            .filter(|r| r.is_empty() || r.as_bytes()[0].is_ascii_whitespace())
            .map(str::trim_start)
            .filter(|exp_rest| {
                let exp_body = strip_yaml_anchor(exp_rest);
                yaml_key_value_split(exp_rest).is_none()
                    && (flow_depth == 0
                        || (trim_flow_value_tail(exp_rest).len() == exp_rest.len()
                            && !exp_body.contains(':')))
            })
        {
            pending_explicit_key = Some((ExplicitKeyState::from_rest(exp_rest), key_col));
            continue;
        }

        let flow_depth_before = flow_depth;
        let (segments, ended_with_delim) = split_yaml_flow_segments(clean);
        check_yaml_segments_for_secrets_inherit(&segments, clean);

        update_yaml_flow_depth_strict(clean, &mut flow_depth);

        let mut handled_secrets_pending = false;
        if !ended_with_delim {
            if let Some(last_seg) = segments.last() {
                handled_secrets_pending = check_last_flow_segment(
                    last_seg,
                    indent,
                    flow_depth,
                    clean,
                    &mut pending_secrets_indent,
                    &mut pending_secrets_is_block,
                    &mut pending_secrets_in_flow,
                    &mut pending_secrets_quote,
                    &mut pending_explicit_key,
                );
            }
        }

        if !handled_secrets_pending && flow_depth == 0 {
            if let Some(bi) = detect_yaml_block_scalar_start(no_comment_full) {
                other_block_scalar_indent = Some(bi);
            }
        }

        if pending_secrets_quote.is_none()
            && other_block_scalar_indent.is_none()
            && !pending_explicit_key
                .as_ref()
                .is_some_and(|(s, _)| s.is_quoted_open())
        {
            other_open_quote = find_unclosed_yaml_line_quote(line, flow_depth_before);
        }
    }

    if let Some((buf, _)) = pending_secrets_quote {
        let decoded = decode_yaml_quoted_scalar(&buf);
        if decoded.trim().eq_ignore_ascii_case("inherit") {
            panic!("job must not inherit workflow secrets (`secrets: inherit`): `{decoded}`");
        }
    }
}

fn parse_semver_triple(raw: &str) -> (u64, u64, u64) {
    let base = raw
        .split(|c| ['-', '+', '~'].contains(&c))
        .next()
        .unwrap_or(raw);
    let parts: Vec<&str> = base.split('.').collect();
    assert!(
        parts.len() >= 2 && parts.len() <= 3,
        "invalid semver version `{raw}` (expected major.minor[.patch])"
    );
    let major = parts[0]
        .parse::<u64>()
        .unwrap_or_else(|e| panic!("invalid semver major in `{raw}`: {e}"));
    let minor = parts[1]
        .parse::<u64>()
        .unwrap_or_else(|e| panic!("invalid semver minor in `{raw}`: {e}"));
    let patch = match parts.get(2) {
        Some(p) => {
            assert!(
                !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()),
                "invalid semver patch in `{raw}`: unexpected non-digit suffix in `{p}`"
            );
            p.parse::<u64>()
                .unwrap_or_else(|e| panic!("invalid semver patch in `{raw}`: {e}"))
        }
        None => 0,
    };
    (major, minor, patch)
}

/// R14: `debian/changelog` top version for package `ucc` must be strictly greater than the
/// previous released `0.3.0` (or carry an Epoch) so normal apt upgrades select the new package.
#[test]
fn r14_version_is_monotonic_above_0_3_0_for_same_pkgname_packages() {
    let changelog_path = workspace_root().join("debian/changelog");
    let changelog = fs::read_to_string(&changelog_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", changelog_path.display()));

    let first_line = changelog
        .lines()
        .find(|l| !l.trim().is_empty())
        .expect("debian/changelog must not be empty");
    let start = first_line
        .find('(')
        .expect("debian/changelog header must contain '('");
    let end = first_line[start + 1..]
        .find(')')
        .expect("debian/changelog header must contain ')'");
    let raw_version = &first_line[start + 1..start + 1 + end];

    let (epoch, version_part) = match raw_version.split_once(':') {
        Some((ep, rest)) => (
            ep.parse::<u64>()
                .unwrap_or_else(|e| panic!("debian/changelog invalid epoch `{ep}`: {e}")),
            rest,
        ),
        None => (0, raw_version),
    };
    let parsed = parse_semver_triple(version_part);
    assert!(
        epoch > 0 || parsed > (0, 3, 0),
        "R14: debian/changelog top version '{raw_version}' is not monotonic above previous 0.3.0 for same-pkgname package `ucc`"
    );

    let pkgbuild = fs::read_to_string(workspace_root().join("PKGBUILD")).expect("read PKGBUILD");
    let mut pb_epoch_raw: Option<String> = None;
    let mut pb_ver_raw: Option<String> = None;
    let mut pb_brace_depth = 0usize;
    for l in pkgbuild.lines() {
        let clean = strip_shell_comment(l);
        let trimmed = clean.trim();
        if pb_brace_depth == 0 {
            if let Some(v) = trimmed.strip_prefix("epoch=") {
                pb_epoch_raw = Some(v.trim().trim_matches(|c| c == '\'' || c == '"').to_string());
            } else if let Some(v) = trimmed.strip_prefix("pkgver=") {
                pb_ver_raw = Some(v.trim().trim_matches(|c| c == '\'' || c == '"').to_string());
            }
        }
        let b = trimmed.as_bytes();
        let mut bi = 0usize;
        let mut in_sq = false;
        let mut in_dq = false;
        while bi < b.len() {
            if in_sq {
                if b[bi] == b'\'' {
                    in_sq = false;
                }
                bi += 1;
                continue;
            }
            if in_dq {
                if b[bi] == b'\\' && bi + 1 < b.len() {
                    bi += 2;
                    continue;
                }
                if b[bi] == b'"' {
                    in_dq = false;
                }
                bi += 1;
                continue;
            }
            match b[bi] {
                b'\\' if bi + 1 < b.len() => {
                    bi += 2;
                    continue;
                }
                b'\'' => in_sq = true,
                b'"' => in_dq = true,
                b'$' if bi + 1 < b.len() && b[bi + 1] == b'{' => {
                    // Skip parameter expansion `${...}` without altering function brace depth.
                    let mut pdepth = 1usize;
                    bi += 2;
                    while bi < b.len() && pdepth > 0 {
                        if b[bi] == b'{' {
                            pdepth += 1;
                        } else if b[bi] == b'}' {
                            pdepth -= 1;
                        }
                        bi += 1;
                    }
                    continue;
                }
                b'{' => pb_brace_depth += 1,
                b'}' => pb_brace_depth = pb_brace_depth.saturating_sub(1),
                _ => {}
            }
            bi += 1;
        }
    }
    let pb_epoch: u64 = match pb_epoch_raw.as_deref() {
        Some(v) if !v.is_empty() => v
            .parse()
            .unwrap_or_else(|e| panic!("PKGBUILD invalid epoch `{v}`: {e}")),
        _ => 0,
    };
    let pb_ver = pb_ver_raw.expect("PKGBUILD missing top-level pkgver=");
    assert!(
        pb_epoch > 0 || parse_semver_triple(&pb_ver) > (0, 3, 0),
        "R14: PKGBUILD epoch={pb_epoch} pkgver={pb_ver} is not monotonic above 0.3.0"
    );

    let spec = fs::read_to_string(workspace_root().join("ucc.spec")).expect("read ucc.spec");
    let spec_header_lines: Vec<&str> = spec
        .lines()
        .take_while(|l| {
            let t = l.trim_start();
            let first_word = t.split_whitespace().next().unwrap_or("");
            !matches!(
                first_word,
                "%description"
                    | "%prep"
                    | "%build"
                    | "%install"
                    | "%check"
                    | "%files"
                    | "%changelog"
                    | "%package"
                    | "%pre"
                    | "%post"
                    | "%preun"
                    | "%postun"
                    | "%pretrans"
                    | "%posttrans"
                    | "%clean"
            ) && !first_word.starts_with("%trigger")
        })
        .collect();
    let mut spec_epoch_raw: Option<String> = None;
    let mut spec_ver_raw: Option<String> = None;
    for l in &spec_header_lines {
        let trimmed = l.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim();
            if key.eq_ignore_ascii_case("epoch") {
                spec_epoch_raw = Some(v.trim().to_string());
            } else if key.eq_ignore_ascii_case("version") {
                spec_ver_raw = Some(v.trim().to_string());
            }
        }
    }
    let spec_epoch: u64 = match spec_epoch_raw.as_deref() {
        Some(v) if !v.is_empty() => v
            .parse()
            .unwrap_or_else(|e| panic!("ucc.spec invalid Epoch `{v}`: {e}")),
        _ => 0,
    };
    let spec_ver = spec_ver_raw.expect("ucc.spec preamble missing Version:");
    assert!(
        spec_epoch > 0 || parse_semver_triple(&spec_ver) > (0, 3, 0),
        "R14: ucc.spec Epoch={spec_epoch} Version={spec_ver} is not monotonic above 0.3.0"
    );
}

/// R15: `debian/control` must depend on `polkitd | policykit-1` or `polkitd`, not bare
/// `policykit-1` (which was removed as a binary package in Debian 13 / trixie).
#[test]
fn r15_debian_control_does_not_require_removed_policykit_1_only() {
    let control_path = workspace_root().join("debian/control");
    let control = fs::read_to_string(&control_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", control_path.display()));

    let pkg_stanza = control
        .split("\n\n")
        .find(|stanza| stanza.lines().any(|line| line.trim() == "Package: ucc"))
        .expect("debian/control must contain a `Package: ucc` binary stanza");

    let mut depends_value = String::new();
    let mut in_depends = false;
    for line in pkg_stanza.lines() {
        if let Some(rest) = line.strip_prefix("Depends:") {
            in_depends = true;
            depends_value.push_str(rest.trim());
        } else if in_depends && line.starts_with('#') {
            continue;
        } else if in_depends && (line.starts_with(' ') || line.starts_with('\t')) {
            depends_value.push(' ');
            depends_value.push_str(line.trim());
        } else if in_depends {
            break;
        }
    }
    assert!(
        !depends_value.is_empty(),
        "R15: `Package: ucc` stanza in debian/control must declare a non-empty Depends: field"
    );

    fn extract_deb_pkg(alt: &str) -> &str {
        alt.trim()
            .split([' ', '\t', '(', ':', '['])
            .next()
            .unwrap_or("")
    }
    let dep_items: Vec<&str> = depends_value
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .collect();
    let has_polkitd = dep_items.iter().any(|item| {
        item.split('|')
            .map(extract_deb_pkg)
            .any(|pkg| pkg == "polkitd")
    });
    assert!(
        has_polkitd,
        "R15: `Package: ucc` Depends must include `polkitd`, got: {depends_value}"
    );
    for item in &dep_items {
        let alts: Vec<&str> = item.split('|').map(extract_deb_pkg).collect();
        if alts.contains(&"policykit-1") {
            assert!(
                alts.contains(&"polkitd"),
                "R15: `Package: ucc` Depends must not require bare `policykit-1` without `polkitd |`: {item}"
            );
        }
    }
}

fn cfg_meta_has_test(meta: &syn::meta::ParseNestedMeta<'_>) -> syn::Result<bool> {
    if meta.path.is_ident("test") {
        return Ok(true);
    }
    if meta.path.is_ident("not") {
        if meta.input.peek(syn::token::Paren) {
            let _ = meta.input.parse::<proc_macro2::Group>()?;
        }
        return Ok(false);
    }
    if meta.path.is_ident("all") {
        let mut any_test = false;
        meta.parse_nested_meta(|nested| {
            if cfg_meta_has_test(&nested)? {
                any_test = true;
            }
            Ok(())
        })?;
        return Ok(any_test);
    }
    if meta.path.is_ident("any") {
        let mut saw_any = false;
        let mut all_test = true;
        meta.parse_nested_meta(|nested| {
            saw_any = true;
            if !cfg_meta_has_test(&nested)? {
                all_test = false;
            }
            Ok(())
        })?;
        return Ok(saw_any && all_test);
    }
    if meta.input.peek(syn::Token![=]) {
        let _ = meta.value()?.parse::<syn::Expr>()?;
    } else if meta.input.peek(syn::token::Paren) {
        let _ = meta.input.parse::<proc_macro2::Group>()?;
    }
    Ok(false)
}

fn has_cfg_test_attr(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if !attr.path().is_ident("cfg") {
            return false;
        }
        let mut is_test = false;
        let _ = attr.parse_nested_meta(|meta| {
            if cfg_meta_has_test(&meta)? {
                is_test = true;
            }
            Ok(())
        });
        is_test
    })
}

fn find_prepare_deployment_block(items: &[syn::Item]) -> Option<&syn::Block> {
    for item in items {
        match item {
            syn::Item::Fn(item_fn) => {
                if has_cfg_test_attr(&item_fn.attrs) {
                    continue;
                }
                if item_fn.sig.ident == "prepare_deployment" {
                    return Some(&item_fn.block);
                }
            }
            syn::Item::Impl(item_impl) => {
                if has_cfg_test_attr(&item_impl.attrs) {
                    continue;
                }
                for impl_item in &item_impl.items {
                    if let syn::ImplItem::Fn(method) = impl_item {
                        if has_cfg_test_attr(&method.attrs) {
                            continue;
                        }
                        if method.sig.ident == "prepare_deployment" {
                            return Some(&method.block);
                        }
                    }
                }
            }
            syn::Item::Mod(item_mod) => {
                if has_cfg_test_attr(&item_mod.attrs) {
                    continue;
                }
                if let Some((_, mod_items)) = &item_mod.content {
                    if let Some(block) = find_prepare_deployment_block(mod_items) {
                        return Some(block);
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn item_attrs(item: &syn::Item) -> Option<&[syn::Attribute]> {
    match item {
        syn::Item::Const(i) => Some(&i.attrs),
        syn::Item::Enum(i) => Some(&i.attrs),
        syn::Item::ExternCrate(i) => Some(&i.attrs),
        syn::Item::Fn(i) => Some(&i.attrs),
        syn::Item::ForeignMod(i) => Some(&i.attrs),
        syn::Item::Impl(i) => Some(&i.attrs),
        syn::Item::Macro(i) => Some(&i.attrs),
        syn::Item::Mod(i) => Some(&i.attrs),
        syn::Item::Static(i) => Some(&i.attrs),
        syn::Item::Struct(i) => Some(&i.attrs),
        syn::Item::Trait(i) => Some(&i.attrs),
        syn::Item::TraitAlias(i) => Some(&i.attrs),
        syn::Item::Type(i) => Some(&i.attrs),
        syn::Item::Union(i) => Some(&i.attrs),
        syn::Item::Use(i) => Some(&i.attrs),
        _ => None,
    }
}

fn expr_attrs(expr: &syn::Expr) -> Option<&[syn::Attribute]> {
    match expr {
        syn::Expr::Array(e) => Some(&e.attrs),
        syn::Expr::Assign(e) => Some(&e.attrs),
        syn::Expr::Async(e) => Some(&e.attrs),
        syn::Expr::Await(e) => Some(&e.attrs),
        syn::Expr::Binary(e) => Some(&e.attrs),
        syn::Expr::Block(e) => Some(&e.attrs),
        syn::Expr::Break(e) => Some(&e.attrs),
        syn::Expr::Call(e) => Some(&e.attrs),
        syn::Expr::Cast(e) => Some(&e.attrs),
        syn::Expr::Closure(e) => Some(&e.attrs),
        syn::Expr::Const(e) => Some(&e.attrs),
        syn::Expr::Continue(e) => Some(&e.attrs),
        syn::Expr::Field(e) => Some(&e.attrs),
        syn::Expr::ForLoop(e) => Some(&e.attrs),
        syn::Expr::Group(e) => Some(&e.attrs),
        syn::Expr::If(e) => Some(&e.attrs),
        syn::Expr::Index(e) => Some(&e.attrs),
        syn::Expr::Infer(e) => Some(&e.attrs),
        syn::Expr::Let(e) => Some(&e.attrs),
        syn::Expr::Lit(e) => Some(&e.attrs),
        syn::Expr::Loop(e) => Some(&e.attrs),
        syn::Expr::Macro(e) => Some(&e.attrs),
        syn::Expr::Match(e) => Some(&e.attrs),
        syn::Expr::MethodCall(e) => Some(&e.attrs),
        syn::Expr::Paren(e) => Some(&e.attrs),
        syn::Expr::Path(e) => Some(&e.attrs),
        syn::Expr::Range(e) => Some(&e.attrs),
        syn::Expr::Reference(e) => Some(&e.attrs),
        syn::Expr::Repeat(e) => Some(&e.attrs),
        syn::Expr::Return(e) => Some(&e.attrs),
        syn::Expr::Struct(e) => Some(&e.attrs),
        syn::Expr::Try(e) => Some(&e.attrs),
        syn::Expr::TryBlock(e) => Some(&e.attrs),
        syn::Expr::Tuple(e) => Some(&e.attrs),
        syn::Expr::Unary(e) => Some(&e.attrs),
        syn::Expr::Unsafe(e) => Some(&e.attrs),
        syn::Expr::While(e) => Some(&e.attrs),
        syn::Expr::Yield(e) => Some(&e.attrs),
        _ => None,
    }
}

fn scan_macro_tokens_for_install_runtime_str(tokens: proc_macro2::TokenStream) -> bool {
    for tt in tokens {
        match tt {
            proc_macro2::TokenTree::Group(g) => {
                if scan_macro_tokens_for_install_runtime_str(g.stream()) {
                    return true;
                }
            }
            proc_macro2::TokenTree::Literal(lit) => {
                if let Ok(s) =
                    syn::parse2::<syn::LitStr>(proc_macro2::TokenTree::Literal(lit).into())
                {
                    if s.value() == "install-runtime" {
                        return true;
                    }
                }
            }
            proc_macro2::TokenTree::Ident(_) | proc_macro2::TokenTree::Punct(_) => {}
        }
    }
    false
}

fn expr_arg_contains_install_runtime_str(expr: &syn::Expr) -> bool {
    struct ArgStrFinder {
        found: bool,
    }

    impl<'ast> syn::visit::Visit<'ast> for ArgStrFinder {
        fn visit_attribute(&mut self, _attr: &'ast syn::Attribute) {}

        fn visit_item(&mut self, item: &'ast syn::Item) {
            if item_attrs(item).is_some_and(has_cfg_test_attr) {
                return;
            }
            syn::visit::visit_item(self, item);
        }

        fn visit_stmt(&mut self, stmt: &'ast syn::Stmt) {
            match stmt {
                syn::Stmt::Local(local) if has_cfg_test_attr(&local.attrs) => return,
                syn::Stmt::Macro(mac) if has_cfg_test_attr(&mac.attrs) => return,
                _ => {}
            }
            syn::visit::visit_stmt(self, stmt);
        }

        fn visit_expr(&mut self, expr: &'ast syn::Expr) {
            if expr_attrs(expr).is_some_and(has_cfg_test_attr) {
                return;
            }
            syn::visit::visit_expr(self, expr);
        }

        fn visit_lit_str(&mut self, lit: &'ast syn::LitStr) {
            if lit.value() == "install-runtime" {
                self.found = true;
            }
        }

        fn visit_macro(&mut self, mac: &'ast syn::Macro) {
            if scan_macro_tokens_for_install_runtime_str(mac.tokens.clone()) {
                self.found = true;
            }
        }
    }

    let mut finder = ArgStrFinder { found: false };
    syn::visit::visit_expr(&mut finder, expr);
    finder.found
}

fn block_invokes_install_runtime(block: &syn::Block) -> bool {
    struct InstallRuntimeVisitor {
        found: bool,
    }

    impl<'ast> syn::visit::Visit<'ast> for InstallRuntimeVisitor {
        fn visit_attribute(&mut self, _attr: &'ast syn::Attribute) {
            // Skip attributes (including doc comments `/// ...` desugared as `#[doc = ...]`).
        }

        fn visit_item(&mut self, item: &'ast syn::Item) {
            if item_attrs(item).is_some_and(has_cfg_test_attr) {
                return;
            }
            syn::visit::visit_item(self, item);
        }

        fn visit_stmt(&mut self, stmt: &'ast syn::Stmt) {
            match stmt {
                syn::Stmt::Local(local) if has_cfg_test_attr(&local.attrs) => return,
                syn::Stmt::Macro(mac) if has_cfg_test_attr(&mac.attrs) => return,
                _ => {}
            }
            syn::visit::visit_stmt(self, stmt);
        }

        fn visit_expr(&mut self, expr: &'ast syn::Expr) {
            if expr_attrs(expr).is_some_and(has_cfg_test_attr) {
                return;
            }
            syn::visit::visit_expr(self, expr);
        }

        fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
            if has_cfg_test_attr(&call.attrs) {
                return;
            }
            if let syn::Expr::Path(expr_path) = &*call.func {
                if let Some(seg) = expr_path.path.segments.last() {
                    if seg.ident == "install_runtime"
                        || (matches!(
                            seg.ident.to_string().as_str(),
                            "run_checked" | "run" | "run_with_env" | "arg" | "args"
                        ) && call.args.iter().any(expr_arg_contains_install_runtime_str))
                    {
                        self.found = true;
                    }
                }
            }
            syn::visit::visit_expr_call(self, call);
        }

        fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
            if has_cfg_test_attr(&call.attrs) {
                return;
            }
            if call.method == "install_runtime"
                || (matches!(
                    call.method.to_string().as_str(),
                    "run_checked" | "run" | "run_with_env" | "arg" | "args"
                ) && call.args.iter().any(expr_arg_contains_install_runtime_str))
            {
                self.found = true;
            }
            syn::visit::visit_expr_method_call(self, call);
        }
    }

    let mut visitor = InstallRuntimeVisitor { found: false };
    syn::visit::visit_block(&mut visitor, block);
    visitor.found
}

fn prepare_deployment_ast_invokes_install_runtime(source: &str) -> bool {
    let parsed = syn::parse_file(source)
        .unwrap_or_else(|e| panic!("R16: failed to parse maintenance.rs with syn: {e}"));
    let block = find_prepare_deployment_block(&parsed.items)
        .expect("R16: maintenance.rs must define `prepare_deployment` outside #[cfg(test)]");
    block_invokes_install_runtime(block)
}

/// R16: `crates/xtask/src/maintenance.rs` must use `ucc-rusted` (not legacy `frixit-control-center`)
/// and invoke `install-runtime` when staging the deployment bundle.
#[test]
fn r16_maintenance_prepare_deployment_uses_ucc_rusted_and_install_runtime() {
    assert_ne!(
        xtask::maintenance::PACKAGE_NAME,
        "frixit-control-center",
        "R16: maintenance::PACKAGE_NAME must not hardcode legacy 'frixit-control-center'"
    );
    assert_eq!(
        xtask::maintenance::PACKAGE_NAME,
        "ucc-rusted",
        "R16: maintenance::PACKAGE_NAME should match active package name 'ucc-rusted'"
    );

    let maint_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/maintenance.rs");
    let raw = fs::read_to_string(&maint_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", maint_path.display()));
    assert!(
        prepare_deployment_ast_invokes_install_runtime(&raw),
        "R16: maintenance.rs prepare_deployment() AST body must invoke install-runtime for Rust binaries"
    );
}

/// R17: `.github/workflows/release.yml` triggers on `v*.*.*` tags and must validate that the
/// pushed git tag matches the manifest version in `Cargo.toml`.
#[test]
fn r17_release_workflow_verifies_git_tag_matches_manifest_version() {
    let workflow_path = workspace_root().join(".github/workflows/release.yml");
    let workflow = filter_hash_comment_lines(
        &fs::read_to_string(&workflow_path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", workflow_path.display())),
    );

    let verify_block = extract_yaml_job(&workflow, "verify");
    let dist_only = extract_yaml_job(&workflow, "dist");

    let verify_steps = extract_yaml_job_steps(verify_block);
    let tag_step = verify_steps
        .iter()
        .find(|step| {
            step.lines().any(|line| {
                let t = line.trim().trim_start_matches('-').trim();
                t.strip_prefix("name:").is_some_and(|v| {
                    v.trim().trim_matches(|c| c == '\'' || c == '"')
                        == "Verify release tag matches manifest version"
                })
            })
        })
        .expect(
            "R17: release.yml verify job must define step 'Verify release tag matches manifest version'",
        );

    assert!(
        tag_step.contains("if: github.ref_type == 'tag'"),
        "R17: 'Verify release tag matches manifest version' step must guard on if: github.ref_type == 'tag'"
    );
    assert!(
        tag_step.contains("GITHUB_REF_NAME"),
        "R17: 'Verify release tag matches manifest version' step must read GITHUB_REF_NAME"
    );
    assert!(
        tag_step.contains("Cargo.toml")
            && (tag_step.contains("workspace\\.package")
                || tag_step.contains("[workspace.package]")),
        "R17: 'Verify release tag matches manifest version' step must read [workspace.package] from Cargo.toml"
    );
    assert!(
        tag_step.contains("!=") && tag_step.contains("exit 1"),
        "R17: 'Verify release tag matches manifest version' step must perform a real `!=` comparison and exit 1 on mismatch"
    );
    assert!(
        dist_only.contains("needs: [verify]") || dist_only.contains("needs: verify"),
        "R17: release.yml dist job must gate artifact upload on verify via needs: [verify]"
    );
    assert!(
        verify_block.contains("fetch-depth: 0"),
        "release.yml verify job must fetch full git history (fetch-depth: 0) for release-gate commit ancestry verification"
    );
    assert!(
        dist_only.contains("fetch-depth: 0"),
        "release.yml dist job must fetch full git history (fetch-depth: 0) for candidate-manifest GA git-ancestry verification"
    );
    let publish_only = extract_yaml_job(&workflow, "publish");
    let arch_packages_only = extract_yaml_job(&workflow, "arch-packages");
    let publish_arch_repo_only = extract_yaml_job(&workflow, "publish-arch-repo");
    assert!(
        publish_only.contains("fetch-depth: 0"),
        "release.yml publish job must fetch full git history (fetch-depth: 0) for pre-publish GA git-ancestry verification"
    );
    assert!(
        !arch_packages_only.contains("fetch-depth: 0"),
        "release.yml arch-packages job should stay shallow"
    );
    assert!(
        publish_arch_repo_only.contains("fetch-depth: 0"),
        "release.yml publish-arch-repo job must fetch full git history (fetch-depth: 0) for UCC-20 GA git-ancestry verification"
    );
    let win_check = filter_hash_comment_lines(
        &fs::read_to_string(workspace_root().join(".github/workflows/windows-check.yml"))
            .expect("read windows-check.yml"),
    );
    assert!(
        !win_check.contains("gcc-mingw-w64"),
        "windows-check.yml should not install unused gcc-mingw-w64 for cargo check"
    );
}

/// R23: `crates/xtask/tests/build_verification.rs` must verify `rust-version.workspace = true`
/// across all 12 workspace members declared in root `Cargo.toml`, including `ucc-session-agent`.
#[test]
fn r23_build_verification_checks_all_workspace_members_including_session_agent() {
    let root = workspace_root();
    let root_cargo = fs::read_to_string(root.join("Cargo.toml")).expect("read root Cargo.toml");

    // Extract workspace members from `[workspace] members = [...]` via `toml_edit`.
    let root_doc = toml_edit::Document::parse(root_cargo.as_str())
        .expect("root Cargo.toml must be valid TOML");
    let members_arr = root_doc
        .get("workspace")
        .and_then(|w| w.as_table_like())
        .and_then(|w| w.get("members"))
        .and_then(|m| m.as_array())
        .expect("root Cargo.toml must define [workspace] members = [...]");
    let workspace_members: Vec<String> = members_arr
        .iter()
        .filter_map(|item| item.as_str())
        .map(|s| s.trim_start_matches("crates/").to_string())
        .collect();

    assert_eq!(
        workspace_members.len(),
        12,
        "expected 12 workspace members in root Cargo.toml, got {workspace_members:?}"
    );

    fn has_active_test_invoking_fn(source: &str, target_fn: &str) -> bool {
        fn has_test_attr(attrs: &[syn::Attribute]) -> bool {
            attrs.iter().any(|attr| {
                let path = attr.path();
                path.is_ident("test")
                    || (path.segments.len() >= 2
                        && path.segments.last().is_some_and(|s| s.ident == "test"))
            })
        }

        fn has_ignore_attr(attrs: &[syn::Attribute]) -> bool {
            attrs.iter().any(|attr| attr.path().is_ident("ignore"))
        }

        struct CallFinder<'a> {
            target_fn: &'a str,
            found: bool,
        }

        impl<'ast> syn::visit::Visit<'ast> for CallFinder<'_> {
            fn visit_item(&mut self, _item: &'ast syn::Item) {
                // Do not treat unused nested item definitions as active test calls.
            }

            fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
                if self.found {
                    return;
                }
                if let syn::Expr::Path(expr_path) = &*call.func {
                    if expr_path
                        .path
                        .segments
                        .last()
                        .is_some_and(|seg| seg.ident == self.target_fn)
                    {
                        self.found = true;
                        return;
                    }
                }
                syn::visit::visit_expr_call(self, call);
            }
        }

        fn scan_items(items: &[syn::Item], target_fn: &str) -> bool {
            for item in items {
                match item {
                    syn::Item::Fn(item_fn) => {
                        if has_test_attr(&item_fn.attrs) && !has_ignore_attr(&item_fn.attrs) {
                            let mut finder = CallFinder {
                                target_fn,
                                found: false,
                            };
                            syn::visit::visit_block(&mut finder, &item_fn.block);
                            if finder.found {
                                return true;
                            }
                        }
                    }
                    syn::Item::Mod(item_mod) => {
                        if let Some((_, sub_items)) = &item_mod.content {
                            if scan_items(sub_items, target_fn) {
                                return true;
                            }
                        }
                    }
                    _ => {}
                }
            }
            false
        }

        let parsed = syn::parse_file(source).expect("build_verification source must be valid Rust");
        scan_items(&parsed.items, target_fn)
    }

    let bv_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/build_verification.rs");
    let bv_raw = fs::read_to_string(&bv_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", bv_path.display()));
    assert!(
        has_active_test_invoking_fn(&bv_raw, "verify_workspace_msrv_and_members"),
        "R23: build_verification.rs must invoke the shared verify_workspace_msrv_and_members helper in an active #[test] without #[ignore]"
    );
    assert!(
        !has_active_test_invoking_fn(
            "#[test]\nfn commented_only() { /* verify_workspace_msrv_and_members */ }\n",
            "verify_workspace_msrv_and_members"
        ),
        "R23: block-commented verify_workspace_msrv_and_members must not satisfy AST check"
    );
    assert!(
        !has_active_test_invoking_fn(
            "#[test]\n#[ignore]\nfn ignored_test() { xtask::verify_workspace_msrv_and_members(root, \"Root\"); }\n",
            "verify_workspace_msrv_and_members"
        ),
        "R23: #[test] #[ignore] function must not satisfy active test AST check"
    );
    assert!(
        !has_active_test_invoking_fn(
            "#[test]\n#[ignore = \"temporarily disabled\"]\nfn ignored_with_reason() { xtask::verify_workspace_msrv_and_members(root, \"Root\"); }\n",
            "verify_workspace_msrv_and_members"
        ),
        "R23: #[test] #[ignore = \"...\"] function must not satisfy active test AST check"
    );

    // Exercise the real discovery helper against the live workspace and confirm all 12 members
    // (including `ucc-session-agent`) are discovered and verified.
    let (_msrv, discovered) = xtask::verify_workspace_msrv_and_members(&root, "Root")
        .expect("R23: live workspace MSRV and member verification must pass");
    let discovered_names: Vec<String> = discovered
        .iter()
        .map(|m| m.trim_start_matches("crates/").to_string())
        .collect();
    assert_eq!(
        discovered_names, workspace_members,
        "R23: helper must discover every member declared in root Cargo.toml"
    );
    assert!(
        discovered_names.iter().any(|m| m == "ucc-session-agent"),
        "R23: discovered workspace members must include ucc-session-agent"
    );

    // Negative fixture: omitting `rust-version.workspace = true` in `ucc-session-agent` must fail.
    let neg_tmp = tempfile::tempdir().expect("create negative fixture tempdir");
    fs::write(
        neg_tmp.path().join("Cargo.toml"),
        concat!(
            "[workspace]\n",
            "members = [\n",
            "    \"crates/ucc-session-agent\",\n",
            "]\n\n",
            "[workspace.package]\n",
            "rust-version = \"1.89\"\n",
        ),
    )
    .expect("write negative workspace Cargo.toml");
    let neg_member_dir = neg_tmp.path().join("crates/ucc-session-agent");
    fs::create_dir_all(&neg_member_dir).expect("mkdir negative member");
    fs::write(
        neg_member_dir.join("Cargo.toml"),
        "[package]\nname = \"ucc-session-agent\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("write negative member Cargo.toml");
    let neg_err = xtask::verify_workspace_msrv_and_members(neg_tmp.path(), "Negative")
        .expect_err("R23: helper must reject member missing rust-version.workspace = true");
    assert!(
        neg_err.contains("ucc-session-agent") && neg_err.contains("rust-version.workspace = true"),
        "R23: unexpected error for missing rust-version.workspace: {neg_err}"
    );
}

/// CI MSRV job must override `rust-toolchain.toml` via `RUSTUP_TOOLCHAIN`,
/// and all GitHub Actions `uses:` references across `.github/workflows/*.yml` must be SHA-pinned.
#[test]
fn ci_workflows_pin_actions_by_sha_and_enforce_real_msrv_toolchain() {
    let workflows_dir = workspace_root().join(".github/workflows");
    let build_yml = filter_hash_comment_lines(
        &fs::read_to_string(workflows_dir.join("build.yml"))
            .expect("read .github/workflows/build.yml"),
    );
    let cargo_toml =
        fs::read_to_string(workspace_root().join("Cargo.toml")).expect("read Cargo.toml");
    let cargo_doc =
        toml_edit::Document::parse(cargo_toml.as_str()).expect("Cargo.toml must be valid TOML");
    let msrv = cargo_doc
        .get("workspace")
        .and_then(|w| w.as_table_like())
        .and_then(|w| w.get("package"))
        .and_then(|p| p.as_table_like())
        .and_then(|p| p.get("rust-version"))
        .and_then(|v| v.as_str())
        .expect("Cargo.toml [workspace.package] missing rust-version")
        .to_string();
    let msrv_job = extract_yaml_job(&build_yml, "rust-msrv");
    let expected_patch0 = format!("{msrv}.0");
    let has_msrv_toolchain = msrv_job.lines().any(|l| {
        let trimmed = strip_yaml_comment(l).trim();
        let Some((k, v)) = trimmed.split_once(':') else {
            return false;
        };
        if k.trim().trim_matches(|c| c == '"' || c == '\'') != "RUSTUP_TOOLCHAIN" {
            return false;
        }
        let val = v.trim().trim_matches(|c| c == '"' || c == '\'');
        val == msrv || (msrv.matches('.').count() == 1 && val == expected_patch0)
    });
    assert!(
        has_msrv_toolchain,
        ".github/workflows/build.yml rust-msrv job must set RUSTUP_TOOLCHAIN matching Cargo.toml [workspace.package] rust-version `{msrv}`"
    );
    assert!(
        !build_yml.contains("neon/docker-images/plasma:unstable"),
        ".github/workflows/build.yml must not use unstable KDE Neon apt repo container"
    );
    assert!(
        build_yml.contains("Acquire::Retries=5"),
        ".github/workflows/build.yml apt-get install must configure Acquire::Retries=5"
    );

    for entry in fs::read_dir(&workflows_dir).expect("read .github/workflows") {
        let path = entry.unwrap().path();
        if !matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("yml" | "yaml")
        ) {
            continue;
        }
        let content = fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
        assert_workflow_uses_pinned(&path.display().to_string(), &content);
    }
}

#[test]
fn release_workflow_runs_release_tests_and_automates_pkgbuild_sha256() {
    let workflow_path = workspace_root().join(".github/workflows/release.yml");
    let workflow = filter_hash_comment_lines(
        &fs::read_to_string(&workflow_path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", workflow_path.display())),
    );

    let header_end = workflow
        .find("\njobs:\n")
        .expect("release.yml must define top-level jobs:");
    assert!(
        workflow[..header_end].contains("permissions:\n  contents: read"),
        "release.yml must keep least-privilege top-level permissions: contents: read"
    );

    let verify_block = extract_yaml_job(&workflow, "verify");
    let dist_block = extract_yaml_job(&workflow, "dist");
    let publish_block = extract_yaml_job(&workflow, "publish");

    assert!(
        verify_block.contains("cargo test --workspace --release --locked"),
        "release.yml verify job must execute workspace tests in --release mode"
    );
    assert!(
        dist_block.contains("xtask release \"$VERSION\" --sha256 \"$SHA256\"")
            && dist_block.contains("dist/PKGBUILD"),
        "release.yml dist job must stamp PKGBUILD with the tarball sha256 and upload dist/PKGBUILD"
    );
    assert!(
        (publish_block.contains("needs: [dist]") || publish_block.contains("needs: [dist,"))
            && publish_block.contains("if: github.ref_type == 'tag'"),
        "release.yml publish job must require dist in needs and trigger only on tags"
    );
    assert!(
        publish_block.contains("contents: write") && publish_block.contains("pull-requests: write"),
        "release.yml publish job must scope write permissions narrowly to the publish job"
    );
    assert!(
        publish_block.contains("gh release")
            && publish_block.contains("release-assets/PKGBUILD")
            && publish_block.contains("gh pr create"),
        "release.yml publish job must publish PKGBUILD to GitHub Release and open/update main sync PR"
    );
}

#[test]
fn release_workflow_builds_and_publishes_arch_pacman_repo_to_pages() {
    let root = workspace_root();
    let script_path = root.join("scripts/build_arch_repo.sh");
    let script = filter_hash_comment_lines(
        &fs::read_to_string(&script_path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", script_path.display())),
    );
    assert!(
        script.contains("repo-add")
            && script.contains("ucc-rusted.db")
            && script.contains("uwcc-dkms")
            && script.contains("verify_expected_packages")
            && script.contains(".PKGINFO")
            && script.contains("verify_pacman_db_contents")
            && script.contains("%SHA256SUM%")
            && script.contains("base_name//:/_")
            && script.contains("check_gui_ldd.sh"),
        "scripts/build_arch_repo.sh must build ucc-rusted/uwcc-dkms, sanitize epoch colons, check GUI ldd, verify .PKGINFO/DB contents, and materialize ucc-rusted.db"
    );

    let workflow_path = root.join(".github/workflows/release.yml");
    let raw_workflow = fs::read_to_string(&workflow_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", workflow_path.display()));
    let workflow = filter_hash_comment_lines(&raw_workflow);

    let verify_block = extract_yaml_job(&workflow, "verify");
    let arch_block = extract_yaml_job(&workflow, "arch-packages");
    let raw_arch_block = extract_yaml_job(&raw_workflow, "arch-packages");
    let pages_block = extract_yaml_job(&workflow, "publish-arch-repo");

    assert!(
        verify_block.contains("bash -n scripts/build_arch_repo.sh")
            && verify_block.contains("shellcheck -s bash -S warning scripts/build_arch_repo.sh"),
        "release.yml verify job must syntax-check and shellcheck scripts/build_arch_repo.sh"
    );
    assert!(
        arch_block.contains("needs: [dist]")
            && arch_block.contains("archlinux:base-devel")
            && arch_block.contains("scripts/build_arch_repo.sh")
            && arch_block.contains("--mode build-only")
            && arch_block.contains("packages_sha256")
            && arch_block.contains("arch-packages-unsigned"),
        "release.yml arch-packages job must depend on dist, export packages_sha256, and build unsigned packages via --mode build-only"
    );
    assert_job_has_no_secrets(raw_arch_block);
    assert!(
        pages_block.contains("group: arch-pacman-pages")
            && pages_block.contains("cancel-in-progress: false")
            && pages_block.contains("github.event_name == 'push' && github.ref_type == 'tag'")
            && pages_block.contains("needs.arch-packages.outputs.packages_sha256")
            && pages_block.contains("--network=none")
            && pages_block.contains("--mode sign-packages")
            && pages_block.contains("--mode index-db")
            && pages_block.contains("--mode finalize-signed")
            && pages_block.contains("--key-base-url")
            && pages_block.contains("Cache-Control: no-cache")
            && pages_block.contains("?nocache=")
            && pages_block.contains("dpkg --compare-versions")
            && pages_block.contains("deploy_pages")
            && pages_block.contains("KEY_FINGERPRINT.txt")
            && !pages_block.contains("--allow-unsigned")
            && pages_block.contains("pages: write")
            && pages_block.contains("id-token: write")
            && pages_block.contains("actions/configure-pages@")
            && pages_block.contains("actions/upload-pages-artifact@")
            && pages_block.contains("actions/deploy-pages@"),
        "release.yml publish-arch-repo job must enforce trigger/concurrency/provenance/cache-busted freshness, host signing, offline db indexing, and gated Pages deploy"
    );
    let release_upload_pos = pages_block
        .find("gh release upload")
        .expect("publish-arch-repo must upload binary assets to GitHub Release");
    let freshness_pos = pages_block
        .find("Enforce Pages channel freshness")
        .expect("publish-arch-repo must check Pages channel freshness");
    let deploy_pages_pos = pages_block
        .find("actions/deploy-pages@")
        .expect("publish-arch-repo must deploy to GitHub Pages");
    assert!(
        release_upload_pos < freshness_pos && freshness_pos < deploy_pages_pos,
        "release.yml publish-arch-repo must upload release assets before the freshness check and Pages deployment"
    );

    let workflows_dir = workspace_root().join(".github/workflows");
    let mut workflow_files: Vec<PathBuf> = fs::read_dir(&workflows_dir)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", workflows_dir.display()))
        .map(|entry| entry.expect("workflow dir entry").path())
        .filter(|path| {
            path.extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("yml") || ext.eq_ignore_ascii_case("yaml")
                })
        })
        .collect();
    workflow_files.sort();
    assert!(
        !workflow_files.is_empty(),
        "expected at least one workflow file under {}",
        workflows_dir.display()
    );

    for wf_path in workflow_files {
        let wf_name = wf_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("workflow.yml");
        let wf_raw = fs::read_to_string(&wf_path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", wf_path.display()));
        assert_workflow_run_no_secrets(wf_name, &wf_raw);
    }
}

/// Issue #53: `release.yml` must route `verify` via `--mode auto --release-version` so v1.2 RC
/// staging runs K-1 design verification while final GA tags remain gated by release-gate, and
/// prerelease tags must stay isolated from production Pages and `main` PKGBUILD sync.
#[test]
fn issue53_release_workflow_routes_rc_staging_and_protects_ga_and_pages_channels() {
    let workflow_path = workspace_root().join(".github/workflows/release.yml");
    let workflow = filter_hash_comment_lines(
        &fs::read_to_string(&workflow_path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", workflow_path.display())),
    );

    let verify_block = extract_yaml_job(&workflow, "verify");
    let publish_block = extract_yaml_job(&workflow, "publish");
    let pages_block = extract_yaml_job(&workflow, "publish-arch-repo");

    assert!(
        verify_block.contains(
            r#"scripts/check_arch_docs.py --repo-root . --mode auto --release-version "$VERSION""#,
        ),
        "verify job must route release-gate vs prerelease staging via check_arch_docs.py --mode auto --release-version"
    );
    assert!(
        publish_block.contains("extra+=(--prerelease)"),
        "publish job must mark prerelease tags with --prerelease on GitHub Releases"
    );
    assert!(
        publish_block.contains(
            "if [[ \"$VERSION\" == *-* ]]; then\n            echo \"Skipping main PKGBUILD sync for prerelease ${VERSION}\"\n            exit 0\n          fi"
        ),
        "publish job must skip syncing main PKGBUILD on prerelease tags with exit 0"
    );
    assert!(
        pages_block.contains(
            "if [[ \"$VERSION\" == *-* ]]; then\n            echo \"::notice::Skipping Pages deploy for prerelease ${VERSION} (GitHub Release assets remain updated)\"\n            echo \"deploy_pages=false\" >> \"$GITHUB_OUTPUT\"\n            exit 0\n          fi"
        ) && pages_block.matches("if: steps.freshness.outputs.deploy_pages == 'true'").count() >= 3,
        "publish-arch-repo job must prevent prerelease tags from deploying to production Pages"
    );
}

/// A4-RC-004: CI must build and stage `ucc-session-agent` on the exact same SHA alongside
/// `interop_daemon` and `ucc-import-check`, pass `-DUCC_SESSION_AGENT_BIN=` to CMake, and
/// `tests/CMakeLists.txt` must normalize, validate, and stage it via an OUTPUT/DEPENDS custom
/// target (`stage_ucc_session_agent`) or fail with FATAL_ERROR under `UCC_STRICT_TEST_DEPS`
/// when missing.
#[test]
fn a4_rc_004_ci_and_cmake_enforce_mandatory_session_agent_prerequisite() {
    let root = workspace_root();

    let build_yml = filter_hash_comment_lines(
        &fs::read_to_string(root.join(".github/workflows/build.yml"))
            .expect("read .github/workflows/build.yml"),
    );

    let fixtures_block = extract_yaml_job(&build_yml, "rust-interop-fixtures");
    let build_block = extract_yaml_job(&build_yml, "build");

    assert!(
        fixtures_block.contains("-p ucc-session-agent --bin ucc-session-agent"),
        "rust-interop-fixtures must build `-p ucc-session-agent --bin ucc-session-agent` on the same SHA"
    );
    assert!(
        fixtures_block.contains("cp target/debug/ucc-session-agent ci-interop/ucc-session-agent"),
        "rust-interop-fixtures must stage target/debug/ucc-session-agent into ci-interop/ucc-session-agent"
    );
    assert!(
        fixtures_block.contains("test -x ci-interop/ucc-session-agent"),
        "rust-interop-fixtures must verify ci-interop/ucc-session-agent is executable via test -x"
    );

    assert!(
        build_block.contains(
            "chmod +x ci-interop/interop_daemon ci-interop/ucc-import-check ci-interop/ucc-session-agent"
        ),
        "build job must chmod +x all three CI interop prerequisites including ucc-session-agent"
    );
    assert!(
        build_block.contains(r#"test -x "ci-interop/$bin""#),
        "build job must fail fast with test -x if any CI prerequisite binary is missing or non-executable"
    );
    assert!(
        build_block
            .matches(r#"-DUCC_SESSION_AGENT_BIN="$GITHUB_WORKSPACE/ci-interop/ucc-session-agent""#)
            .count()
            >= 3,
        r#"build job must pass -DUCC_SESSION_AGENT_BIN="$GITHUB_WORKSPACE/ci-interop/ucc-session-agent" to all CMake test configure steps"#
    );
    assert!(
        build_block
            .contains(r#"UCC_SESSION_AGENT_BIN="$GITHUB_WORKSPACE/ci-interop/ucc-session-agent""#)
            && build_block.contains("UCC_REQUIRE_SESSION_AGENT_TEST=1"),
        "build job CTest step must export UCC_SESSION_AGENT_BIN and UCC_REQUIRE_SESSION_AGENT_TEST=1"
    );

    let tests_cmake = filter_hash_comment_lines(
        &fs::read_to_string(root.join("tests/CMakeLists.txt")).expect("read tests/CMakeLists.txt"),
    );

    assert!(
        tests_cmake.contains("set(UCC_SESSION_AGENT_BIN"),
        "tests/CMakeLists.txt must define UCC_SESSION_AGENT_BIN cache variable"
    );
    assert!(
        tests_cmake.contains(
            r#"cmake_path(ABSOLUTE_PATH UCC_SESSION_AGENT_BIN BASE_DIRECTORY "${CMAKE_SOURCE_DIR}" NORMALIZE OUTPUT_VARIABLE _ucc_session_agent_bin)"#
        ) && tests_cmake.contains(r#"NOT EXISTS "${_ucc_session_agent_bin}""#)
            && tests_cmake.contains(r#"COMMAND test -x "${_ucc_session_agent_bin}""#),
        "tests/CMakeLists.txt must normalize UCC_SESSION_AGENT_BIN with cmake_path(ABSOLUTE_PATH ...) and validate ${{_ucc_session_agent_bin}}"
    );
    assert!(
        tests_cmake.contains(r#"if(NOT _ucc_agent_exec_rc STREQUAL "0")"#)
            && !tests_cmake.contains("if(NOT _ucc_agent_exec_rc EQUAL 0)"),
        "tests/CMakeLists.txt must compare _ucc_agent_exec_rc with STREQUAL \"0\" so spawn errors do not coerce to 0"
    );
    assert!(
        !tests_cmake.contains("add_custom_command(TARGET test_gui_audit POST_BUILD")
            && tests_cmake.contains(
                r#"set(_ucc_staged_session_agent "${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/ucc-session-agent")"#
            )
            && tests_cmake.contains(r#"OUTPUT "${_ucc_staged_session_agent}""#)
            && tests_cmake.contains(r#"DEPENDS "${_ucc_session_agent_bin}""#)
            && tests_cmake.contains(
                r#"add_custom_target(stage_ucc_session_agent DEPENDS "${_ucc_staged_session_agent}")"#
            )
            && tests_cmake.contains("add_dependencies(test_gui_audit stage_ucc_session_agent)"),
        "tests/CMakeLists.txt must stage ${{_ucc_session_agent_bin}} via an OUTPUT/DEPENDS custom command attached through stage_ucc_session_agent"
    );
    assert!(
        tests_cmake.contains("elseif(UCC_STRICT_TEST_DEPS)")
            && tests_cmake.contains(
                r#"message(FATAL_ERROR "UCC_STRICT_TEST_DEPS=ON requires -DUCC_SESSION_AGENT_BIN=<path>"#
            ),
        "tests/CMakeLists.txt must fail with FATAL_ERROR under UCC_STRICT_TEST_DEPS when UCC_SESSION_AGENT_BIN is missing"
    );
}

#[test]
fn r17_release_workflow_enforces_trust_floor_and_sidecar_integrity() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let rel = filter_hash_comment_lines(
        &std::fs::read_to_string(root.join(".github/workflows/release.yml")).unwrap(),
    );

    let arch_repo_section = extract_yaml_job(&rel, "publish-arch-repo");
    let gate_pos = arch_repo_section
        .find("--require-external-trust-floor")
        .expect(
            "publish-arch-repo must enforce --require-external-trust-floor before Arch signing",
        );
    let sign_pos = arch_repo_section
        .find("Sign Arch packages on protected ubuntu-24.04 host")
        .expect("publish-arch-repo must define Arch signing step");
    assert!(
        gate_pos < sign_pos,
        "UCC-20 trust floor gate must run before ARCH_REPO_GPG_KEY signing"
    );

    let pub_block = extract_yaml_job(&rel, "publish");
    assert!(
        pub_block.contains("actual_sidecar != expected_line")
            && pub_block.contains("Promoted sidecar")
            && pub_block.contains("raise SystemExit("),
        "publish job must compare .sha256 sidecar contents against expected manifest digest and fail closed"
    );
    let pub_steps = extract_yaml_job_steps(pub_block);
    let sync_step = pub_steps
        .iter()
        .find(|s| s.contains("Sync PKGBUILD _release_sha256 on main via PR"))
        .expect("publish job must define Sync PKGBUILD step");
    assert!(
        sync_step.contains("release-assets/candidate-manifest.json")
            && !sync_step.contains(".tar.gz.sha256"),
        "Sync PKGBUILD must extract SHA256 from verified release-assets/candidate-manifest.json, never from .tar.gz.sha256"
    );
}

#[test]
fn r10_001_release_workflow_wires_out_of_band_evidence_dir_and_export_ignore() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let gitattributes = std::fs::read_to_string(root.join(".gitattributes")).unwrap();
    assert!(
        gitattributes
            .lines()
            .any(|l| l.trim() == "evidence/ export-ignore"),
        ".gitattributes must exclude evidence/ from git archive to avoid SHA-256 circularity"
    );
    let rel = filter_hash_comment_lines(
        &std::fs::read_to_string(root.join(".github/workflows/release.yml")).unwrap(),
    );
    let verify_block = extract_yaml_job(&rel, "verify");
    let dist_block = extract_yaml_job(&rel, "dist");
    let pub_block = extract_yaml_job(&rel, "publish");
    let arch_block = extract_yaml_job(&rel, "publish-arch-repo");
    assert!(
        verify_block.contains("evidence-v${VERSION}") && verify_block.contains("--evidence-dir"),
        "verify must download out-of-band evidence-v${{VERSION}} and pass --evidence-dir (R7-001/R10-01)"
    );
    for (job_name, block) in [
        ("verify", verify_block),
        ("dist", dist_block),
        ("publish", pub_block),
        ("publish-arch-repo", arch_block),
    ] {
        let mut job_checked_invocations = 0usize;
        for step in extract_yaml_job_steps(block) {
            let defines_extra_ev = step.contains("EXTRA_GATE_FLAGS=(")
                && step
                    .lines()
                    .any(|l| l.contains("EXTRA_GATE_FLAGS=") && l.contains("--evidence-dir"));
            let mut joined_lines: Vec<String> = Vec::new();
            let mut acc = String::new();
            for l in step.lines() {
                let t = l.trim_end();
                if let Some(prefix) = t.strip_suffix('\\') {
                    acc.push_str(prefix);
                    acc.push(' ');
                } else {
                    acc.push_str(t);
                    joined_lines.push(std::mem::take(&mut acc));
                }
            }
            if !acc.is_empty() {
                joined_lines.push(acc);
            }
            let mut checked_invocations = 0usize;
            for cmd in joined_lines {
                if cmd.contains("scripts/check_arch_docs.py") {
                    checked_invocations += 1;
                    assert!(
                        cmd.contains("--evidence-dir")
                            || (cmd.contains("EXTRA_GATE_FLAGS") && defines_extra_ev),
                        "job `{job_name}` check_arch_docs.py invocation must pass --evidence-dir in same step: {cmd}"
                    );
                }
            }
            if step.contains("scripts/check_arch_docs.py") {
                assert!(
                    checked_invocations > 0,
                    "job `{job_name}` step mentioned check_arch_docs.py but no invocation was checked"
                );
            }
            job_checked_invocations += checked_invocations;
        }
        assert!(
            job_checked_invocations > 0,
            "job `{job_name}` must have at least one checked scripts/check_arch_docs.py invocation in its steps"
        );
        assert!(
            block.contains("scripts/check_arch_docs.py"),
            "job `{job_name}` must invoke scripts/check_arch_docs.py"
        );
    }
    assert!(
        dist_block.contains("--evidence-dir")
            && !dist_block.contains("--require-payload-coverage")
            && dist_block.contains("from_oob"),
        "dist stages candidate artifacts and must pass --evidence-dir with strict from_oob selection (R10-03)"
    );
    assert!(
        pub_block.contains("--evidence-dir") && pub_block.contains("--require-payload-coverage"),
        "publish must enforce --require-payload-coverage with out-of-band --evidence-dir"
    );
    assert!(
        arch_block.contains("--evidence-dir") && arch_block.contains("--require-payload-coverage"),
        "publish-arch-repo must enforce --require-payload-coverage with out-of-band --evidence-dir"
    );
}

fn panic_payload_msg(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string panic payload>".to_string()
    }
}

fn assert_run_secret_panics<F: FnOnce() + std::panic::UnwindSafe>(f: F, ctx: &str) {
    let err = std::panic::catch_unwind(f).expect_err(ctx);
    let msg = panic_payload_msg(err.as_ref());
    assert!(
        msg.contains("must pass secrets via env:"),
        "{ctx}: unexpected panic message (not a secret-expression rejection): {msg}"
    );
}

fn assert_uses_pin_panics<F: FnOnce() + std::panic::UnwindSafe>(f: F, ctx: &str) {
    let err = std::panic::catch_unwind(f).expect_err(ctx);
    let msg = panic_payload_msg(err.as_ref());
    assert!(
        msg.contains("40-char commit SHA")
            || msg.contains("missing '@<sha>'")
            || msg.contains("YAML block scalar")
            || msg.contains("YAML flow container")
            || msg.contains("invalid action name in uses entry")
            || msg.contains("unclosed quoted uses"),
        "{ctx}: unexpected panic message (not a uses-pinning rejection): {msg}"
    );
}

#[test]
fn round35_yaml_flow_json_compat_gh_expr_and_anchored_quoted_keys() {
    // R7-P1-1: JSON-style `"key":"value"` without space after `:` must preserve `#`, `}`, `,` inside quotes.
    let json_line = r#"- {"name":"step # 1","uses":"actions/checkout@v4"}"#;
    assert_eq!(strip_yaml_comment(json_line), json_line);
    let interiors =
        extract_yaml_flow_map_interiors(r#"- {"name":"a}b","uses":"actions/checkout@v4"}"#);
    assert_eq!(
        interiors,
        vec![r#""name":"a}b","uses":"actions/checkout@v4""#]
    );
    let pairs = split_yaml_flow_pairs(r#""name":"a,b","uses":"actions/checkout@v4""#);
    assert_eq!(
        pairs,
        vec![r#""name":"a,b""#, r#""uses":"actions/checkout@v4""#]
    );
    assert_eq!(
        yaml_flow_brace_delta(r#"- {"name":"a}b","uses":"actions/checkout@v4"}"#),
        0
    );

    // R7-P1-2: `${{ ... }}` containing `'{'` or `'}'` must not corrupt split_yaml_flow_pairs or FlowRunScanner.
    let gh_pairs = split_yaml_flow_pairs("if: ${{ github.ref == '{' }}, uses: actions/checkout@v4");
    assert_eq!(
        gh_pairs,
        vec!["if: ${{ github.ref == '{' }}", " uses: actions/checkout@v4"]
    );
    let mut scanner = FlowRunScanner::new();
    assert_run_secret_panics(
        std::panic::AssertUnwindSafe(|| {
            scanner.feed_line(
                "test.yml",
                "- { if: ${{ github.ref == '}' }}, run: echo ${{ secrets.TOKEN }} }",
                1,
            );
            scanner.flush_run("test.yml");
        }),
        "FlowRunScanner must still detect secrets.TOKEN after a gh expr containing a closing brace",
    );

    // R7-P2-1: Anchored quoted key without whitespace after `:` must still split cleanly.
    assert_eq!(
        yaml_key_value_split(r#"&k "uses":actions/checkout@v4"#),
        Some((r#""uses""#, "actions/checkout@v4"))
    );

    // R36 R7-P1-1: strip_yaml_comment must not truncate `${{ ... ' #' ... }}` expressions.
    let gh_hash = "run: echo ${{ contains(github.ref, ' #') }} ${{ secrets.TOKEN }}";
    assert_eq!(strip_yaml_comment(gh_hash), gh_hash);
    assert_eq!(
        strip_yaml_comment("run: echo ${{ ' #' }} # trailing comment"),
        "run: echo ${{ ' #' }} "
    );

    // R36 R7-P2-1: Unquoted plain scalar ending in `'` followed by `:` without space must not act as key separator.
    let mut scanner2 = FlowRunScanner::new();
    scanner2.feed_line("test.yml", "- { name: run':echo ${{ secrets.TOKEN }} }", 1);
    scanner2.flush_run("test.yml");
}

#[test]
fn round37_workflow_scanners_multiline_quotes_flow_uses_and_github_token() {
    // R7-P1-1: Multi-line quoted run: scalar with continuation indent <= run_col must still be scanned.
    let quoted_run = "    - run: \"echo\n${{ secrets.API_TOKEN }}\"\n";
    assert_run_secret_panics(
        || assert_workflow_run_no_secrets("test.yml", quoted_run),
        "multi-line quoted run: scalar with dedented continuation must catch secrets",
    );

    // R7-P1-2: Multi-line quoted value in flow mapping before unpinned uses: must still catch uses:.
    let flow_uses = "    - { name: \"hello\n\", uses: actions/checkout@v4 }\n";
    assert_uses_pin_panics(
        || assert_workflow_uses_pinned("test.yml", flow_uses),
        "FlowUsesScanner must persist quote state across lines and catch unpinned uses:",
    );

    // R7-P2-1: github.token and github['token'] (case-insensitive) must be treated as secrets.
    assert!(gh_expr_references_secrets("github.token"));
    assert!(gh_expr_references_secrets("GITHUB.TOKEN"));
    assert!(gh_expr_references_secrets("github['token']"));
    assert!(gh_expr_references_secrets("github[ 'Token' ]"));
    assert!(!gh_expr_references_secrets("github.actor"));
    assert!(!gh_expr_references_secrets("foo.github.token"));

    // R7-P3-1: Multi-line quoted non-target scalar containing `uses:` or `run:` must not false-positive.
    let benign_uses = "    - name: \"Document how\n  uses: foo/bar works\"\n";
    assert_workflow_uses_pinned("test.yml", benign_uses);
    let benign_run = "    - name: \"Document how\n  run: echo ${{ secrets.TOKEN }} works\"\n";
    assert_workflow_run_no_secrets("test.yml", benign_run);
}

#[test]
fn round38_yaml_quoted_run_decoding_next_line_scalars_and_unclosed_uses() {
    // R7-P1-1: next-line quoted run scalar with dedented continuation containing secrets.
    let next_line_run = "steps:\n  - run:\n      \"echo\n${{ secrets.API_TOKEN }}\"\n";
    assert_run_secret_panics(
        || assert_workflow_run_no_secrets("t.yml", next_line_run),
        "next-line quoted run scalar with dedented secret must fail",
    );

    // R7-P1-2: YAML single-quoted '' escape and double-quoted \u0073 / line-continuation escapes.
    let sq_escaped = "steps:\n  - run: 'echo ${{ github[''token''] }}'\n";
    assert_run_secret_panics(
        || assert_workflow_run_no_secrets("t.yml", sq_escaped),
        "single-quoted github[''token''] must be decoded and rejected",
    );
    let dq_unicode = "steps:\n  - run: \"echo ${{ \\u0073ecrets.API_TOKEN }}\"\n";
    assert_run_secret_panics(
        || assert_workflow_run_no_secrets("t.yml", dq_unicode),
        "double-quoted \\u0073ecrets must be decoded and rejected",
    );
    let dq_cont = "steps:\n  - run: \"echo ${{ sec\\\n      rets.API_TOKEN }}\"\n";
    assert_run_secret_panics(
        || assert_workflow_run_no_secrets("t.yml", dq_cont),
        "double-quoted line-continuation sec\\<nl>rets must be decoded and rejected",
    );

    // R7-P2-1: next-line quoted non-target scalar must not cause false positives.
    let safe_next_line = concat!(
        "steps:\n",
        "  - name:\n",
        "      \"Document how\n",
        "      uses: foo/bar\n",
        "      run: echo ${{ secrets.FAKE }}\"\n",
        "    uses: actions/checkout@0123456789abcdef0123456789abcdef01234567\n",
    );
    assert_workflow_uses_pinned("t.yml", safe_next_line);
    assert_workflow_run_no_secrets("t.yml", safe_next_line);

    // R7-P3-1: unclosed quote on uses entry must fail closed even if first token ends with @40-hex.
    let unclosed_uses =
        "steps:\n  - uses: \"actions/checkout@0123456789abcdef0123456789abcdef01234567\n";
    assert_uses_pin_panics(
        || assert_workflow_uses_pinned("t.yml", unclosed_uses),
        "unclosed quoted uses entry must fail closed",
    );
}

#[test]
fn round39_yaml_anchored_run_comments_and_escaped_keys() {
    // R7-P1-1: Anchored quoted run scalars (flow & next-line block)
    for wf in [
        "steps:\n  - { run: &r 'echo ${{ github[''token''] }}' }\n",
        "steps:\n  - { run: &r2 \"echo ${{ \\u0073ecrets.API_TOKEN }}\" }\n",
        "steps:\n  - run:\n      &r3 \"echo\n      ${{ \\u0073ecrets.API_TOKEN }}\"\n",
    ] {
        assert_run_secret_panics(
            || assert_workflow_run_no_secrets("r39-anchor", wf),
            &format!("anchored quoted run must be rejected: {wf}"),
        );
    }

    // R7-P1-2: Comment line between `run:` and next-line scalar (indented & column 0)
    for wf in [
        "steps:\n  - run:\n      # note\n      \"echo\n${{ secrets.API_TOKEN }}\"\n",
        "steps:\n  - run:\n      # note\n      \"echo ${{ \\u0073ecrets.API_TOKEN }}\"\n",
        "steps:\n  - run:\n# note\n      \"echo ${{ secrets.API_TOKEN }}\"\n",
    ] {
        assert_run_secret_panics(
            || assert_workflow_run_no_secrets("r39-comment", wf),
            &format!("comment before next-line run must be rejected: {wf}"),
        );
    }

    // R7-P2-1: Escaped double-quoted "uses" / "run" mapping keys (block & flow)
    for wf in [
        "steps:\n  - \"\\u0075ses\": actions/checkout@v4\n",
        "steps:\n  - { \"\\u0075ses\": actions/checkout@v4 }\n",
    ] {
        assert_uses_pin_panics(
            || assert_workflow_uses_pinned("r39-key-uses", wf),
            &format!("escaped uses key must be rejected: {wf}"),
        );
    }
    for wf in [
        "steps:\n  - \"\\u0072un\": echo ${{ secrets.API_TOKEN }}\n",
        "steps:\n  - { \"\\u0072un\": \"echo ${{ secrets.API_TOKEN }}\" }\n",
    ] {
        assert_run_secret_panics(
            || assert_workflow_run_no_secrets("r39-key-run", wf),
            &format!("escaped run key must be rejected: {wf}"),
        );
    }
}

#[test]
fn round41_yaml_tag_comments_multiline_tag_and_dynamic_github_bracket() {
    // R7-P1-1: YAML node tags before quoted scalars containing ` # `
    assert_run_secret_panics(
        || {
            assert_workflow_run_no_secrets(
                "tag-comment.yml",
                r#"steps:
  - run: !!str "echo ' # ' && echo ${{ secrets.API_TOKEN }}"
"#,
            );
        },
        "tagged quoted run with # must reject secrets",
    );
    assert_uses_pin_panics(
        || {
            assert_workflow_uses_pinned(
                "tag-comment-desync.yml",
                r#"steps:
  - name: !!str "a # b"
    uses: actions/checkout@v4
"#,
            );
        },
        "tagged quoted name with # must not desync uses check",
    );
    assert_run_secret_panics(
        || {
            assert_workflow_run_no_secrets(
                "tag-comment-desync-run.yml",
                r#"steps:
  - name: !!str "a # b"
    run: echo ${{ secrets.API_TOKEN }}
"#,
            );
        },
        "tagged quoted name with # must not desync run check",
    );

    // R7-P2-1: dynamic / parenthesized / boolean-chained `github[...]` bracket indexing
    assert!(gh_expr_references_secrets("github[('token')]"));
    assert!(gh_expr_references_secrets(
        "github[format('{0}{1}', 'to', 'ken')]"
    ));
    assert!(gh_expr_references_secrets("github['a' && 'token']"));
    assert!(!gh_expr_references_secrets("github['sha']"));
    assert!(!gh_expr_references_secrets("github.sha"));

    // R7-P2-2: standalone next-line `&anchor` / `!!str` under `run:`
    assert_run_secret_panics(
        || {
            assert_workflow_run_no_secrets(
                "multiline-tag-escape.yml",
                r#"steps:
  - run:
      !!str
      "echo ${{ \u0073ecrets.API_TOKEN }}"
"#,
            );
        },
        "standalone next-line !!str tag before escaped secret must be rejected",
    );
    assert_run_secret_panics(
        || {
            assert_workflow_run_no_secrets(
                "multiline-anchor-dedent.yml",
                r#"steps:
  - run:
      &a
      "echo
${{ secrets.API_TOKEN }}"
"#,
            );
        },
        "standalone next-line &a anchor before dedented secret must be rejected",
    );
}

#[test]
fn round40_github_whole_context_and_yaml_node_tags() {
    // R7-P2-1: Whole-object `github` serialization and wildcard dereferencing
    for wf in [
        "steps:\n  - run: echo '${{ toJSON(github) }}'\n",
        "steps:\n  - run: echo '${{ join(github.*, \" \") }}'\n",
        "steps:\n  - run: echo '${{ join(github[*], \" \") }}'\n",
    ] {
        assert_run_secret_panics(
            || assert_workflow_run_no_secrets("r40-github", wf),
            &format!("whole-object github must be rejected: {wf}"),
        );
    }
    // Benign property access on `github` must still pass
    assert_workflow_run_no_secrets(
        "r40-github-ok",
        "steps:\n  - run: echo '${{ github.sha }}'\n",
    );

    // R7-P2-2: YAML node tags (`!!str`, `!!map`, `!<...>`, combined with `&anchor`)
    for wf in [
        "steps:\n  - !!str uses: actions/checkout@v4\n",
        "steps:\n  - !!map { uses: actions/checkout@v4 }\n",
        "steps:\n  - !<tag:yaml.org,2002:str> uses: &a !!str actions/checkout@v4\n",
    ] {
        assert_uses_pin_panics(
            || assert_workflow_uses_pinned("r40-tag-uses", wf),
            &format!("tagged unpinned uses must be rejected: {wf}"),
        );
    }
    for wf in [
        "steps:\n  - !!str run: echo ${{ secrets.API_TOKEN }}\n",
        "steps:\n  - run: !!str \"echo ${{ \\u0073ecrets.API_TOKEN }}\"\n",
        "steps:\n  - { !!str run: echo ${{ secrets.API_TOKEN }} }\n",
        "steps:\n  - &a !<tag:yaml.org,2002:str> run: &b !!str \"echo ${{ \\u0073ecrets.API_TOKEN }}\"\n",
    ] {
        assert_run_secret_panics(
            || assert_workflow_run_no_secrets("r40-tag-run", wf),
            &format!("tagged secret run must be rejected: {wf}"),
        );
    }
}

#[test]
fn round42_uses_quoted_escape_and_block_trailing_delims_rejected() {
    // R7-P2-1: YAML escape sequences inside double-quoted `uses:` values must be decoded
    // before `@<sha>` validation (block and flow forms).
    for wf in [
        "steps:\n  - uses: \"actions/checkout\\u0040v4@0123456789abcdef0123456789abcdef01234567\"\n",
        "steps:\n  - uses: \"actions/checkout\\x40v4@0123456789abcdef0123456789abcdef01234567\"\n",
        "steps:\n  - uses: \"actions/checkout\\U00000040v4@0123456789abcdef0123456789abcdef01234567\"\n",
        "steps:\n  - { uses: \"actions/checkout\\u0040v4@0123456789abcdef0123456789abcdef01234567\" }\n",
    ] {
        assert_uses_pin_panics(
            || assert_workflow_uses_pinned("r42-escaped-uses", wf),
            &format!("escaped mutable uses ref must be rejected: {wf}"),
        );
    }
    // Valid double-quoted pinned `uses:` still passes
    assert_workflow_uses_pinned(
        "r42-quoted-ok",
        "steps:\n  - uses: \"actions/checkout@0123456789abcdef0123456789abcdef01234567\"\n",
    );

    // R7-P2-2: Block-style `uses:` must not strip trailing `,`, `}`, or `]`
    for wf in [
        "steps:\n  - uses: actions/checkout@0123456789abcdef0123456789abcdef01234567,\n",
        "steps:\n  - uses: actions/checkout@0123456789abcdef0123456789abcdef01234567}\n",
        "steps:\n  - uses: actions/checkout@0123456789abcdef0123456789abcdef01234567]\n",
        "steps:\n  - uses: actions/checkout@0123456789abcdef0123456789abcdef01234567 trailing\n",
    ] {
        assert_uses_pin_panics(
            || assert_workflow_uses_pinned("r42-block-delim", wf),
            &format!("block uses with trailing char/token must be rejected: {wf}"),
        );
    }
}

#[test]
fn round43_yaml_explicit_keys_and_flow_uses_line_continuation() {
    // R7-P2-1: Explicit YAML mapping keys (`? uses` / `? run`) in both block and flow forms.
    for wf in [
        "steps:\n  - ? uses\n    : actions/checkout@v4\n",
        "steps:\n  - ?\n      uses\n    : actions/checkout@v4\n",
        "steps:\n  - ? \"uses\"\n    : actions/checkout@v4\n",
        "steps:\n  - ? !!str uses\n    : actions/checkout@v4\n",
        "steps:\n  - { ? uses: actions/checkout@v4 }\n",
        "steps:\n  - { ? \"uses\": actions/checkout@v4 }\n",
    ] {
        assert_uses_pin_panics(
            || assert_workflow_uses_pinned("r43-exp-uses", wf),
            &format!("explicit-key unpinned uses must be rejected: {wf}"),
        );
    }
    assert_workflow_uses_pinned(
        "r43-exp-uses-ok",
        "steps:\n  - ? uses\n    : actions/checkout@0123456789abcdef0123456789abcdef01234567\n",
    );

    for wf in [
        "steps:\n  - ? run\n    : echo ${{ secrets.API_TOKEN }}\n",
        "steps:\n  - ?\n      run\n    : echo ${{ secrets.API_TOKEN }}\n",
        "steps:\n  - ? run\n    : |\n      echo ${{ secrets.API_TOKEN }}\n",
        "steps:\n  - ? \"run\"\n    : \"echo ${{ \\u0073ecrets.API_TOKEN }}\"\n",
        "steps:\n  - { ? run: echo ${{ secrets.API_TOKEN }} }\n",
        "steps:\n  - { ? \"run\": echo ${{ secrets.API_TOKEN }} }\n",
    ] {
        assert_run_secret_panics(
            || assert_workflow_run_no_secrets("r43-exp-run", wf),
            &format!("explicit-key secret run must be rejected: {wf}"),
        );
    }
    assert_workflow_run_no_secrets("r43-exp-run-ok", "steps:\n  - ? run\n    : echo safe\n");

    // R7-P3-1: FlowUsesScanner must preserve line boundaries so a `#` comment on a
    // continuation line cannot swallow the `uses` value on the next line.
    assert_uses_pin_panics(
        || {
            assert_workflow_uses_pinned(
                "r43-flow-uses-comment",
                "steps:\n  - { uses: # inline comment\n      actions/checkout@v4 }\n",
            )
        },
        "unpinned flow uses after comment newline must be rejected",
    );
    assert_workflow_uses_pinned(
        "r43-flow-uses-comment-ok",
        "steps:\n  - { uses: # inline comment\n      actions/checkout@0123456789abcdef0123456789abcdef01234567 }\n",
    );
}

#[test]
fn round44_yaml_explicit_key_edge_cases_flow_compact_and_multiline() {
    // R7-P2-1: Flow `?` at scalar start preserves quote/brace/comment tracking
    for wf in [
        "steps:\n  - { ? \"a}b\": 1, uses: actions/checkout@v4 }\n",
        "steps:\n  - { ? \"uses\":actions/checkout@v4 }\n",
        // R7-P2-2: Compact block sequence on explicit value `:` line
        "jobs:\n  build:\n    ? steps\n    : - uses: actions/checkout@v4\n",
        // R7-P2-3: Multi-line double-quoted explicit key in flow mapping
        "steps:\n  - { ? \"u\\\n      ses\": actions/checkout@v4 }\n",
        // R7-P3-1: Block explicit key with block scalar (`? |-`) or multiline quote
        "steps:\n  - ? |-\n      uses\n    : actions/checkout@v4\n",
        "steps:\n  - ? \"u\\\n      ses\"\n    : actions/checkout@v4\n",
    ] {
        assert_uses_pin_panics(
            || assert_workflow_uses_pinned("r44-exp-uses", wf),
            &format!("unpinned uses bypass must be rejected: {wf}"),
        );
    }

    for wf in [
        "steps:\n  - { ? \"a}b\": 1, run: \"echo ${{ secrets.API_TOKEN }}\" }\n",
        "steps:\n  - { ? \"run\":\"echo ${{ secrets.API_TOKEN }}\" }\n",
        "jobs:\n  build:\n    ? steps\n    : - run: echo ${{ secrets.API_TOKEN }}\n",
        "steps:\n  - { ? \"r\\\n      un\": \"echo ${{ secrets.API_TOKEN }}\" }\n",
        "steps:\n  - {\n      ?\nrun: \"echo ${{ secrets.API_TOKEN }}\"\n    }\n",
        "steps:\n  - ? |-\n      run\n    : echo ${{ secrets.API_TOKEN }}\n",
        "steps:\n  - ? \"r\\\n      un\"\n    : echo ${{ secrets.API_TOKEN }}\n",
    ] {
        assert_run_secret_panics(
            || assert_workflow_run_no_secrets("r44-exp-run", wf),
            &format!("secret run bypass must be rejected: {wf}"),
        );
    }
}

#[test]
fn round45_yaml_explicit_quoted_key_precedence_dedent_and_trailing_comment() {
    // R7-45-P2-1 (a): `: "` at exp_col inside open quoted key must not swallow subsequent steps
    let colon_inside_uses =
        "steps:\n  - ? \"foo\n    : \"\n    : 1\n    uses: actions/checkout@v4\n";
    assert_uses_pin_panics(
        || assert_workflow_uses_pinned("r45-colon-uses", colon_inside_uses),
        "unpinned uses after quoted key containing colon-quote must be caught",
    );

    let colon_inside_run =
        "steps:\n  - ? \"foo\n    : \"\n    : 1\n    run: echo ${{ secrets.API_TOKEN }}\n";
    assert_run_secret_panics(
        || assert_workflow_run_no_secrets("r45-colon-run", colon_inside_run),
        "secret in run after quoted key containing colon-quote must be caught",
    );

    // R7-45-P2-1 (b): dedented continuation line (`indent <= exp_col`) inside quoted key
    let dedent_uses = "steps:\n  - ? \"u\\\nses\"\n    : actions/checkout@v4\n";
    assert_uses_pin_panics(
        || assert_workflow_uses_pinned("r45-dedent-uses", dedent_uses),
        "dedented quoted explicit key for uses must be caught",
    );
    let dedent_run = "steps:\n  - ? \"r\\\nun\"\n    : echo ${{ secrets.API_TOKEN }}\n";
    assert_run_secret_panics(
        || assert_workflow_run_no_secrets("r45-dedent-run", dedent_run),
        "dedented quoted explicit key for run must be caught",
    );

    // R7-45-P2-1 (c): continuation line starting with `#` closes quoted key
    let hash_close_uses =
        "steps:\n  - ? \"foo\n    # bar\"\n    : 1\n    uses: actions/checkout@v4\n";
    assert_uses_pin_panics(
        || assert_workflow_uses_pinned("r45-hash-uses", hash_close_uses),
        "quoted key closing on hash-prefixed continuation line must not swallow uses",
    );

    // R7-45-P2-2: trailing `# comment` after closing quote on continuation line
    let comment_uses = "steps:\n  - ? \"u\\\n      ses\" # comment\n    : actions/checkout@v4\n";
    assert_uses_pin_panics(
        || assert_workflow_uses_pinned("r45-comment-uses", comment_uses),
        "trailing comment after closing quote in explicit uses key must be caught",
    );
    let comment_run =
        "steps:\n  - ? \"r\\\n      un\" # comment\n    : echo ${{ secrets.API_TOKEN }}\n";
    assert_run_secret_panics(
        || assert_workflow_run_no_secrets("r45-comment-run", comment_run),
        "trailing comment after closing quote in explicit run key must be caught",
    );
}

#[test]
fn round46_yaml_multiline_plain_scalar_and_explicit_plain_key_continuations() {
    // R7-46-P2-1: multiline plain scalar continuation starting with quote/flow/explicit indicator
    for (label, wf) in [
        (
            "r46-plain-quote-uses",
            "steps:\n  - name: hello\n      \"world\n    uses: actions/checkout@v4\n",
        ),
        (
            "r46-plain-flow-uses",
            "steps:\n  - name: hello\n      {\"world\n    uses: actions/checkout@v4\n",
        ),
        (
            "r46-plain-exp-uses",
            "steps:\n  - name: hello\n      ? \"world\n    uses: actions/checkout@v4\n",
        ),
        (
            "r46-nextline-plain-uses",
            "steps:\n  - name:\n      hello\n      \"world\n    uses: actions/checkout@v4\n",
        ),
        // R7-46-P2-2: explicit plain key continuation starting with quote/flow indicator
        (
            "r46-exp-plain-quote-uses",
            "steps:\n  - ? foo\n      \"bar\n    : 1\n    uses: actions/checkout@v4\n",
        ),
        (
            "r46-exp-plain-flow-uses",
            "steps:\n  - ? foo\n      {\"bar\n    : 1\n    uses: actions/checkout@v4\n",
        ),
    ] {
        assert_uses_pin_panics(
            || assert_workflow_uses_pinned(label, wf),
            &format!("{label}: unpinned uses after plain continuation must be caught"),
        );
    }

    for (label, wf) in [
        (
            "r46-plain-quote-run",
            "steps:\n  - name: hello\n      'world\n    run: echo ${{ secrets.API_TOKEN }}\n",
        ),
        (
            "r46-plain-flow-run",
            "steps:\n  - name: hello\n      ['world\n    run: echo ${{ secrets.API_TOKEN }}\n",
        ),
        (
            "r46-nextline-plain-run",
            "steps:\n  - name:\n      hello\n      'world\n    run: echo ${{ secrets.API_TOKEN }}\n",
        ),
        (
            "r46-exp-plain-quote-run",
            "steps:\n  - ? foo\n      'bar\n    : 1\n    run: echo ${{ secrets.API_TOKEN }}\n",
        ),
    ] {
        assert_run_secret_panics(
            || assert_workflow_run_no_secrets(label, wf),
            &format!("{label}: secret in run after plain continuation must be caught"),
        );
    }
}

#[test]
fn round47_yaml_doc_markers_explicit_dash_scalars_and_dedented_nextline_plain() {
    // R7-47-P1-1: YAML document markers (`---`, `...`) and directives (`%YAML`, `%TAG`) at col 0
    for (label, wf) in [
        (
            "r47-doc-start-uses",
            "---\nsteps:\n  - uses: actions/checkout@v4\n",
        ),
        (
            "r47-directive-uses",
            "%YAML 1.2\n%TAG ! tag:example.com,2000:app/\n---\nsteps:\n  - uses: actions/checkout@v4\n",
        ),
        (
            "r47-doc-end-uses",
            "name: first\n...\n---\nsteps:\n  - uses: actions/checkout@v4\n",
        ),
        // R7-47-P2-1: explicit key with negative number / dash-prefixed scalar `: -1` / `: -foo`
        (
            "r47-exp-neg-num-uses",
            "steps:\n  - ? offset\n    : -1\n    uses: actions/checkout@v4\n",
        ),
        (
            "r47-exp-dash-word-uses",
            "steps:\n  - ? flag\n    : -foo\n    uses: actions/checkout@v4\n",
        ),
        // R7-47-P2-2: compact sequence `: - hello` followed by sibling `- uses:`
        (
            "r47-exp-compact-seq-uses",
            "steps:\n  ? items\n  : - hello\n    - uses: actions/checkout@v4\n",
        ),
        // R7-47-P2-3: next-line plain scalar where key_col < cont_indent < first_line_indent
        (
            "r47-nextline-dedent-uses",
            "steps:\n  - name:\n        hello\n      \"world\n    uses: actions/checkout@v4\n",
        ),
    ] {
        assert_uses_pin_panics(
            || assert_workflow_uses_pinned(label, wf),
            &format!("{label}: unpinned uses must be caught"),
        );
    }

    for (label, wf) in [
        (
            "r47-doc-start-run",
            "---\nsteps:\n  - run: echo ${{ secrets.API_TOKEN }}\n",
        ),
        (
            "r47-directive-run",
            "%YAML 1.2\n---\nsteps:\n  - run: echo ${{ secrets.API_TOKEN }}\n",
        ),
        (
            "r47-doc-end-run",
            "name: first\n...\n---\nsteps:\n  - run: echo ${{ secrets.API_TOKEN }}\n",
        ),
        (
            "r47-exp-neg-num-run",
            "steps:\n  - ? offset\n    : -1\n    run: echo ${{ secrets.API_TOKEN }}\n",
        ),
        (
            "r47-exp-dash-word-run",
            "steps:\n  - ? flag\n    : -foo\n    run: echo ${{ secrets.API_TOKEN }}\n",
        ),
        (
            "r47-exp-compact-seq-run",
            "steps:\n  ? items\n  : - hello\n    - run: echo ${{ secrets.API_TOKEN }}\n",
        ),
        (
            "r47-nextline-dedent-run",
            "steps:\n  - name:\n        hello\n      'world\n    run: echo ${{ secrets.API_TOKEN }}\n",
        ),
    ] {
        assert_run_secret_panics(
            || assert_workflow_run_no_secrets(label, wf),
            &format!("{label}: secret in run must be caught"),
        );
    }
}

#[test]
fn round48_yaml_col0_percent_and_nested_explicit_key_regression() {
    // R7-48-P1-1: column-0 `%` inside multiline quoted/flow/run scalars must NOT reset scanner state,
    // and `---#` / `...#` without whitespace are NOT YAML document markers.
    for (label, wf) in [
        (
            "r48-percent-in-flow-uses",
            "steps:\n  - { k: \"hello\n%not_a_directive\",\n    uses: actions/checkout@v4\n  }\n",
        ),
        (
            "r48-percent-in-quoted-scalar-uses",
            "steps:\n  - name: \"\n%not_a_directive\n    \"\n    uses: actions/checkout@v4\n",
        ),
        (
            "r48-dash-hash-not-doc-marker-uses",
            "steps:\n  - name: \"\n---#not_marker\n    uses: actions/checkout@v4\n    \"\n",
        ),
        // R7-48-P2-1: nested explicit key `: ? uses`
        (
            "r48-nested-explicit-key-uses",
            "steps:\n  - ? step\n    : ? uses\n      : actions/checkout@v4\n",
        ),
    ] {
        let should_fail = label != "r48-dash-hash-not-doc-marker-uses";
        if should_fail {
            assert_uses_pin_panics(
                || assert_workflow_uses_pinned(label, wf),
                &format!("{label}: unpinned uses must be caught"),
            );
        } else {
            assert_workflow_uses_pinned(label, wf);
        }
    }

    for (label, wf) in [
        (
            "r48-percent-in-quoted-run",
            "steps:\n  - run: \"\n%not_a_directive\n    echo ${{ secrets.API_TOKEN }}\"\n",
        ),
        (
            "r48-percent-in-flow-run",
            "steps:\n  - { k: \"hello\n%not_a_directive\",\n    run: echo ${{ secrets.API_TOKEN }}\n  }\n",
        ),
        (
            "r48-dash-hash-in-quoted-non-run",
            "steps:\n  - name: \"\n---#not_marker\n    run: echo ${{ secrets.API_TOKEN }}\n    \"\n",
        ),
        // R7-48-P2-1: nested explicit key `: ? run`
        (
            "r48-nested-explicit-key-run",
            "steps:\n  - ? step\n    : ? run\n      : echo ${{ secrets.API_TOKEN }}\n",
        ),
    ] {
        let should_fail = label != "r48-dash-hash-in-quoted-non-run";
        if should_fail {
            assert_run_secret_panics(
                || assert_workflow_run_no_secrets(label, wf),
                &format!("{label}: secret in run must be caught"),
            );
        } else {
            assert_workflow_run_no_secrets(label, wf);
        }
    }
}

#[test]
fn round50_multiline_gh_expr_in_flow_mapping_cannot_bypass_scanners() {
    let uses_wf = concat!(
        "steps:\n",
        "  - {\n",
        "      if: ${{\n",
        "        github.ref == '}'\n",
        "      }}\n",
        "    }\n",
        "  - uses: actions/checkout@v4\n",
    );
    assert_uses_pin_panics(
        || assert_workflow_uses_pinned("r50-multiline-gh-uses", uses_wf),
        "multiline ${{ ... }} with '}' in flow mapping must not bypass uses pinning",
    );

    let run_wf = concat!(
        "steps:\n",
        "  - {\n",
        "      if: ${{\n",
        "        github.ref == '}'\n",
        "      }}\n",
        "    }\n",
        "  - run: echo ${{ secrets.API_TOKEN }}\n",
    );
    assert_run_secret_panics(
        || assert_workflow_run_no_secrets("r50-multiline-gh-run", run_wf),
        "multiline ${{ ... }} with '}' in flow mapping must not bypass run secret check",
    );
}

#[test]
fn round51_yaml_plain_key_brace_trailing_run_comment_and_next_line_uses() {
    // R7-51-P1-1: block-context plain key containing `{` with flow value must not leave flow.depth == 1
    let brace_key_uses = "a{b: [1]\nsteps:\n  - uses: actions/checkout@v4\n";
    assert_uses_pin_panics(
        || assert_workflow_uses_pinned("r51-brace-key-uses", brace_key_uses),
        "block plain key `a{b: [1]` must not disable uses pinning for rest of file",
    );
    let brace_key_run = "a{b: [1]\nsteps:\n  - run: echo ${{ secrets.API_TOKEN }}\n";
    assert_run_secret_panics(
        || assert_workflow_run_no_secrets("r51-brace-key-run", brace_key_run),
        "block plain key `a{b: [1]` must not disable run secret check for rest of file",
    );

    // R7-51-P3-1: trailing YAML comment `# ${{ secrets.* }}` on plain run and closing quoted run must not FP
    let trailing_comments_ok = concat!(
        "steps:\n",
        "  - run: echo ok # ${{ secrets.NOT_EXECUTED }}\n",
        "  - run: \"echo line1\n",
        "      echo line2\" # ${{ secrets.ALSO_COMMENT }}\n",
    );
    assert_workflow_run_no_secrets("r51-trailing-comments-ok", trailing_comments_ok);

    // R7-51-P3-2: valid SHA-pinned next-line `uses:` scalar must be accepted, unpinned rejected
    let next_line_uses_ok = concat!(
        "steps:\n",
        "  - uses:\n",
        "      actions/checkout@0123456789abcdef0123456789abcdef01234567\n",
    );
    assert_workflow_uses_pinned("r51-next-line-uses-ok", next_line_uses_ok);

    let next_line_uses_bad = concat!("steps:\n", "  - uses:\n", "      actions/checkout@v4\n",);
    assert_uses_pin_panics(
        || assert_workflow_uses_pinned("r51-next-line-uses-bad", next_line_uses_bad),
        "unpinned next-line uses scalar must still be rejected",
    );
}

#[test]
fn round52_yaml_uses_next_line_tag_and_flow_container_rejection() {
    // R7-52-P3-1: next-line YAML tag/anchor before unpinned uses scalar must NOT clear uses_awaiting_val
    let next_line_tag_bad = concat!(
        "steps:\n",
        "  - uses:\n",
        "      !!str\n",
        "      actions/checkout@v4\n",
    );
    assert_uses_pin_panics(
        || assert_workflow_uses_pinned("r52-next-line-tag-bad", next_line_tag_bad),
        "next-line YAML tag before unpinned uses scalar must fail closed",
    );

    let next_line_anchor_ok = concat!(
        "steps:\n",
        "  - uses:\n",
        "      &act_ref\n",
        "      actions/checkout@0123456789abcdef0123456789abcdef01234567\n",
    );
    assert_workflow_uses_pinned("r52-next-line-anchor-ok", next_line_anchor_ok);

    // R7-52-P3-2: flow container as next-line or explicit-key uses value must fail closed
    let next_line_flow_seq = concat!("steps:\n", "  - uses:\n", "      [actions/checkout@v4]\n");
    assert_uses_pin_panics(
        || assert_workflow_uses_pinned("r52-next-line-flow-seq", next_line_flow_seq),
        "next-line flow sequence as uses value must fail closed",
    );

    let explicit_key_flow_map = concat!(
        "steps:\n",
        "  - ? uses\n",
        "    : { a: actions/checkout@v4 }\n",
    );
    assert_uses_pin_panics(
        || assert_workflow_uses_pinned("r52-explicit-key-flow-map", explicit_key_flow_map),
        "explicit-key flow mapping as uses value must fail closed",
    );
}

#[test]
fn round53_flow_colon_before_flow_punct_and_invalid_uses_prefix() {
    // R7-53-P3-1: flow containers or invalid prefix before `@<40-hex>` must fail closed
    let flow_container_with_sha =
        "steps:\n  - uses: { a: actions/checkout@0123456789abcdef0123456789abcdef01234567 }\n";
    assert_uses_pin_panics(
        || assert_workflow_uses_pinned("r53-flow-map-with-sha", flow_container_with_sha),
        "flow mapping containing @40-hex must fail closed",
    );

    let seq_with_sha =
        "steps:\n  - uses: [actions/checkout@0123456789abcdef0123456789abcdef01234567]\n";
    assert_uses_pin_panics(
        || assert_workflow_uses_pinned("r53-flow-seq-with-sha", seq_with_sha),
        "flow sequence containing @40-hex must fail closed",
    );

    let empty_prefix = "steps:\n  - uses: @0123456789abcdef0123456789abcdef01234567\n";
    assert_uses_pin_panics(
        || assert_workflow_uses_pinned("r53-empty-uses-prefix", empty_prefix),
        "empty action prefix before @40-hex must fail closed",
    );

    // R7-53-P3-2: flow mapping `uses:[...]` and `run:{...}` without space after `:`
    let compact_flow_uses = "steps:\n  - {uses:[actions/checkout@v4]}\n";
    assert_uses_pin_panics(
        || assert_workflow_uses_pinned("r53-compact-flow-uses", compact_flow_uses),
        "compact flow `uses:[...]` without space after colon must fail closed",
    );

    let mut flow_scanner = FlowRunScanner::new();
    assert_run_secret_panics(
        std::panic::AssertUnwindSafe(|| {
            flow_scanner.feed_line(
                "r53-compact-flow-run.yml",
                "  - {run:[echo hi, ${{ secrets.TOKEN }}]}",
                1,
            );
            flow_scanner.flush_run("r53-compact-flow-run.yml");
        }),
        "compact flow `run:[...]` without space after colon must be scanned for secrets",
    );
}

#[test]
fn round54_nested_compact_seq_multiline_flow_run_and_action_name_chars() {
    // R7-54-P3-1: nested compact sequences `- - uses:` / `- - { ... }` / `- - run:`
    assert_uses_pin_panics(
        || {
            assert_workflow_uses_pinned(
                "r54-nested-dash-uses",
                "steps:\n  - - uses: actions/checkout@v4\n",
            )
        },
        "nested compact seq `- - uses:` must fail closed",
    );
    assert_uses_pin_panics(
        || {
            assert_workflow_uses_pinned(
                "r54-nested-dash-flow",
                "steps:\n  - - { uses: actions/checkout@v4 }\n",
            )
        },
        "nested compact seq `- - { uses: ... }` must fail closed",
    );
    assert_run_secret_panics(
        || {
            assert_workflow_run_no_secrets(
                "r54-nested-dash-run",
                "steps:\n  - - run: echo ${{ secrets.API_TOKEN }}\n",
            )
        },
        "nested compact seq `- - run:` must catch secrets",
    );

    // R7-54-P3-2: block-context `run:` with multi-line flow container and dedented continuation
    let dedented_flow_run = "steps:\n  - run: [echo hi,\n  '${{ secrets.API_TOKEN }}']\n";
    assert_run_secret_panics(
        || assert_workflow_run_no_secrets("r54-dedented-flow-run", dedented_flow_run),
        "dedented continuation in block-context flow run must catch secrets",
    );

    // R8-54-P2-3: verify exact panic reason on valid @40-hex suffix with forbidden action-name chars
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let bad_space_action = format!("steps:\n  - uses: \"a b@{sha}\"\n");
    let err = std::panic::catch_unwind(|| {
        assert_workflow_uses_pinned("r54-bad-action-space", &bad_space_action)
    })
    .expect_err("space in action name with valid @40-hex must panic");
    let msg = err
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| err.downcast_ref::<&str>().copied())
        .unwrap_or("");
    assert!(
        msg.contains("invalid action name in uses entry"),
        "expected invalid action name panic, got: {msg}"
    );

    let bad_brace_action = format!("steps:\n  - uses: {{a}}@{sha}\n");
    let err2 = std::panic::catch_unwind(|| {
        assert_workflow_uses_pinned("r54-bad-action-brace", &bad_brace_action)
    })
    .expect_err("flow-container prefix with valid @40-hex must panic");
    let msg2 = err2
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| err2.downcast_ref::<&str>().copied())
        .unwrap_or("");
    assert!(
        msg2.contains("YAML flow container"),
        "expected YAML flow container panic, got: {msg2}"
    );
}

#[test]
fn round55_yaml_nested_compact_seq_flow_quotes_comments_and_doc_reset() {
    // R7-55-P3-1: nested compact sequence plain scalar must use innermost `-` column
    let nested_uses = "\
foo:
  - - plain scalar
    - uses: actions/checkout@v4
";
    assert_uses_pin_panics(
        || assert_workflow_uses_pinned("r55-nested-uses.yml", nested_uses),
        "R7-55-P3-1: unpinned uses after nested compact seq plain scalar must be caught",
    );

    let nested_run = "\
foo:
  - - plain scalar
    - run: echo ${{ secrets.API_TOKEN }}
";
    assert_run_secret_panics(
        || assert_workflow_run_no_secrets("r55-nested-run.yml", nested_run),
        "R7-55-P3-1: secret in run after nested compact seq plain scalar must be caught",
    );

    // R7-55-P3-2: mid-scalar apostrophe in flow `run:` must NOT toggle quote mode (FN & FP)
    let flow_fn = "\
steps:
  - run: [echo don't, [echo foo's],
    '${{ secrets.API_TOKEN }}']
";
    assert_run_secret_panics(
        || assert_workflow_run_no_secrets("r55-flow-fn.yml", flow_fn),
        "R7-55-P3-2: mid-scalar apostrophe must not hide secret on line 2 of flow run",
    );

    let flow_fp = "\
steps:
  - run: [echo don't]
  - env:
      TOKEN: ${{ secrets.API_TOKEN }}
    run: echo \"$TOKEN\"
";
    assert_workflow_run_no_secrets("r55-flow-fp.yml", flow_fp);

    // R7-55-P3-3: YAML `#` comment inside multi-line flow `run:` must NOT FP
    let flow_comment = "\
steps:
  - run: [
      echo hi # do not use ${{ secrets.API_TOKEN }}
    ]
";
    assert_workflow_run_no_secrets("r55-flow-comment.yml", flow_comment);

    // R7-55-P3-4: document marker `---` must reset flow state so next doc does NOT FP
    let doc_reset = "\
steps:
  - run: [
      echo hi
---
steps:
  - run: echo ok
  - env:
      TOKEN: ${{ secrets.API_TOKEN }}
";
    assert_workflow_run_no_secrets("r55-doc-reset.yml", doc_reset);
}

#[test]
fn round56_yaml_flow_colon_anchor_multiline_regressions() {
    // R7-56-P3-1: `:` inside plain scalar (`echo a:'b`) must NOT set at_scalar_start (FN & FP)
    let colon_fn = "\
steps:
  - run: [echo a:'b, ']',
      '${{ secrets.API_TOKEN }}']
";
    assert_run_secret_panics(
        || assert_workflow_run_no_secrets("r56-colon-fn.yml", colon_fn),
        "R7-56-P3-1: mid-scalar colon+quote must not hide secret on next line",
    );
    let colon_fp = "\
steps:
  - run: [echo a:'b]
  - env:
      TOKEN: ${{ secrets.API_TOKEN }}
    run: echo \"$TOKEN\"
";
    assert_workflow_run_no_secrets("r56-colon-fp.yml", colon_fp);

    // R7-56-P3-2: YAML anchors (`&a`) and tags (`!!str`) before quoted scalar in flow `run:`
    let anchor_fn = "\
steps:
  - run: [
      &a ']',
      '${{ secrets.API_TOKEN }}'
    ]
";
    assert_run_secret_panics(
        || assert_workflow_run_no_secrets("r56-anchor-fn.yml", anchor_fn),
        "R7-56-P3-2: anchor before quoted `]` must not close flow run early",
    );
    let tag_fn = "\
steps:
  - run: [
      !!str ']',
      '${{ secrets.API_TOKEN }}'
    ]
";
    assert_run_secret_panics(
        || assert_workflow_run_no_secrets("r56-tag-fn.yml", tag_fn),
        "R7-56-P3-2: tag before quoted `]` must not close flow run early",
    );

    // R7-56-P3-3: multi-line plain scalar continuation starting with quote must NOT enter quote mode
    let ml_fn = "\
steps:
  - run: [
      echo hello
      'world, ']',
      '${{ secrets.API_TOKEN }}'
    ]
";
    assert_run_secret_panics(
        || assert_workflow_run_no_secrets("r56-ml-fn.yml", ml_fn),
        "R7-56-P3-3: multi-line plain scalar continuation quote must not hide secret",
    );
    let ml_fp = "\
steps:
  - run: [
      echo hello
      'world
    ]
  - env:
      TOKEN: ${{ secrets.API_TOKEN }}
    run: echo \"$TOKEN\"
";
    assert_workflow_run_no_secrets("r56-ml-fp.yml", ml_fp);
}

#[test]
fn round57_yaml_flow_and_plain_run_regressions() {
    // R7-57-P3-1: explicit `?` key indicator inside flow-style `run:` must keep `at_scalar_start = true`
    let explicit_q_flow = r#"
jobs:
  j:
    steps:
      - run:
          {
            ? "a}b":
              echo "${{ secrets.EXPLICIT_Q_LEAK }}"
          }
"#;
    assert_run_secret_panics(
        || assert_workflow_run_no_secrets("r57_explicit_q.yml", explicit_q_flow),
        "R7-57-P3-1: explicit `?` key with `}` inside quotes must not exit flow early",
    );

    // R7-57-P3-2 / R7-58-P2-1: discriminative multi-line `${{ ... }}` inside flow-style `run:`
    // (no comma before `'`, and `}}}}` would drop depth 3->0 without in_gh_expr/gh_expr_in_sq).
    let multiline_gh_expr = r#"
jobs:
  j:
    steps:
      - run:
          [
            ${{
              format('x}}}}y')
            }},
            "echo ${{ secrets.MULTILINE_EXPR_LEAK }}"
          ]
"#;
    assert_run_secret_panics(
        || assert_workflow_run_no_secrets("r57_multiline_gh.yml", multiline_gh_expr),
        "R7-57-P3-2: multi-line `${{ ... }}` in flow run must not prematurely close flow",
    );

    // R7-57-P3-3: multi-line plain `run:` continuation line starting with `'` must NOT open a YAML quote
    // and swallow a trailing `# ${{ secrets.COMMENT_ONLY }}` comment!
    let plain_cont_quote = r#"
jobs:
  j:
    steps:
      - run: echo hello
          'world # ${{ secrets.COMMENT_ONLY_SAFE }}
"#;
    assert_workflow_run_no_secrets("r57_plain_cont.yml", plain_cont_quote);

    // R7-57-OBS-1: `just_closed_quote` persisted across newline before `:` in flow-style `run:`
    let cross_line_colon = r#"
jobs:
  j:
    steps:
      - run:
          {
            "key"
            :"val}x",
            "leak": "${{ secrets.CROSS_LINE_COLON_LEAK }}"
          }
"#;
    assert_run_secret_panics(
        || assert_workflow_run_no_secrets("r57_cross_line_colon.yml", cross_line_colon),
        "R7-57-OBS-1: quote closed on previous line before `:val` must keep at_scalar_start=true",
    );

    // R8 OBS-1: control pair — safe unclosed flow `run:` passes, secret unclosed flow `run:` panics
    let safe_unclosed_flow = "jobs:\n  j:\n    steps:\n      - run: [\n          echo ok\n";
    assert_workflow_run_no_secrets("r57_safe_unclosed.yml", safe_unclosed_flow);
    let leak_unclosed_flow =
        "jobs:\n  j:\n    steps:\n      - run: [\n          echo ${{ secrets.UNCLOSED_LEAK }}\n";
    assert_run_secret_panics(
        || assert_workflow_run_no_secrets("r57_leak_unclosed.yml", leak_unclosed_flow),
        "R8 OBS-1: unclosed flow run with secret must be caught at EOF",
    );
}

#[test]
fn round58_yaml_plain_scalar_and_flow_json_key_regressions() {
    // R7-58-P3-1: comma/brace inside plain `run:` scalar or continuation must NOT trigger YAML quote mode
    let plain_comma_quote_cont = r#"
jobs:
  j:
    steps:
      - run: echo hello
          a, 'world # ${{ secrets.COMMENT_ONLY_SAFE }}
"#;
    assert_workflow_run_no_secrets("r58_plain_comma_cont.yml", plain_comma_quote_cont);

    let plain_comma_quote_first = r#"
jobs:
  j:
    steps:
      - run: echo a, 'world # ${{ secrets.COMMENT_ONLY_SAFE }}
"#;
    assert_workflow_run_no_secrets("r58_plain_comma_first.yml", plain_comma_quote_first);

    // R7-58-P3-2: YAML 1.2 JSON-like flow collection keys with adjacent `:` (`{a}:"b}c"`)
    let run_flow_json_key = r#"
jobs:
  j:
    steps:
      - run:
          {
            {a}:"b}c",
            "leak": "${{ secrets.FLOW_KEY_LEAK }}"
          }
"#;
    assert_run_secret_panics(
        || assert_workflow_run_no_secrets("r58_run_flow_json_key.yml", run_flow_json_key),
        "R7-58-P3-2: `{a}:\"b}c\"` in flow run must not exit flow early",
    );

    let step_flow_json_key = r#"
jobs:
  j:
    steps:
      - { {a}:"b}c", run: "echo ${{ secrets.FLOW_KEY_LEAK }}" }
"#;
    assert_run_secret_panics(
        || assert_workflow_run_no_secrets("r58_step_flow_json_key.yml", step_flow_json_key),
        "R7-58-P3-2: `{a}:\"b}c\"` in step flow mapping must not exit flow early",
    );
}

#[test]
fn round59_yaml_nested_flow_run_colon_and_explicit_q_regressions() {
    // R7-59-P3-1: nested flow-mapping `run:` values with `:`, JSON-like `{a}:`, and explicit `?`
    // must keep quote tracking active so `}}` inside strings cannot close `in_run` early.
    let nested_normal = r#"
jobs:
  j:
    steps:
      - { run: { a: "b}}c", x: "${{ secrets.FLOW_RUN_NESTED_LEAK }}" } }
"#;
    assert_run_secret_panics(
        || assert_workflow_run_no_secrets("r59-normal.yml", nested_normal),
        "nested flow-mapping run: with normal key",
    );

    let nested_json_key = r#"
jobs:
  j:
    steps:
      - { run: { {a}:"b}}c", x: "${{ secrets.FLOW_RUN_JSON_KEY_LEAK }}" } }
"#;
    assert_run_secret_panics(
        || assert_workflow_run_no_secrets("r59-json.yml", nested_json_key),
        "nested flow-mapping run: with JSON-like key",
    );

    let nested_explicit_q = r#"
jobs:
  j:
    steps:
      - { run: { ? "a}}b": "c", x: "${{ secrets.FLOW_RUN_EXPLICIT_Q_LEAK }}" } }
"#;
    assert_run_secret_panics(
        || assert_workflow_run_no_secrets("r59-q.yml", nested_explicit_q),
        "nested flow-mapping run: with explicit ? key",
    );
}

#[test]
fn round60_yaml_flow_uses_nested_and_cross_line_reset_regressions() {
    // R8-60-P3-2: FlowUsesScanner nested flow-mapping `:` / JSON-key / `?` regression
    let nested_uses_normal = r#"
jobs:
  j:
    steps:
      - { uses: { a: "b}}c", x: "actions/checkout@v4" } }
"#;
    assert_uses_pin_panics(
        || assert_workflow_uses_pinned("r60-uses-normal.yml", nested_uses_normal),
        "nested flow-mapping uses: with normal key",
    );

    let nested_uses_json_key = r#"
jobs:
  j:
    steps:
      - { uses: { {a}:"b}}c", x: "actions/checkout@v4" } }
"#;
    assert_uses_pin_panics(
        || assert_workflow_uses_pinned("r60-uses-json.yml", nested_uses_json_key),
        "nested flow-mapping uses: with JSON-like key",
    );

    let nested_uses_explicit_q = r#"
jobs:
  j:
    steps:
      - { uses: { ? "a}}b": "c", x: "actions/checkout@v4" } }
"#;
    assert_uses_pin_panics(
        || assert_workflow_uses_pinned("r60-uses-q.yml", nested_uses_explicit_q),
        "nested flow-mapping uses: with explicit ? key",
    );

    // R7-60-P3-1: stale scalar/quote state from a previous non-active line must not leak
    let cross_line_run = r#"
jobs:
  j:
    steps:
      - [a]: bar
      - { run: "echo ${{ secrets.CROSS_LINE_LEAK }}" }
"#;
    assert_run_secret_panics(
        || assert_workflow_run_no_secrets("r60-cross-line-run.yml", cross_line_run),
        "cross-line FlowRunScanner state reset",
    );

    let cross_line_uses = r#"
jobs:
  j:
    steps:
      - { a: 1 }: "bar"
      - { uses: "actions/checkout@v4" }
"#;
    assert_uses_pin_panics(
        || assert_workflow_uses_pinned("r60-cross-line-uses.yml", cross_line_uses),
        "cross-line FlowUsesScanner state reset",
    );
}

#[test]
fn r9_02_and_r9_03_helper_regressions() {
    // R9-02: parse_semver_triple accepts valid semver/Debian forms and rejects trailing non-digits.
    assert_eq!(parse_semver_triple("1.2.0"), (1, 2, 0));
    assert_eq!(parse_semver_triple("1.2.0-rc1"), (1, 2, 0));
    assert_eq!(parse_semver_triple("1.2.0~beta1"), (1, 2, 0));
    assert_eq!(parse_semver_triple("1.2"), (1, 2, 0));
    assert!(
        std::panic::catch_unwind(|| parse_semver_triple("1.2.3garbage")).is_err(),
        "parse_semver_triple must reject non-digit patch suffix"
    );

    // R9-02: strip_shell_comment handles quotes, `${var#pat}`, and inline `#` comments.
    assert_eq!(
        strip_shell_comment("pkgver=1.2.0 # inline comment").trim(),
        "pkgver=1.2.0"
    );
    assert_eq!(
        strip_shell_comment("val=\"${GITHUB_REF_NAME#v}\" # keep expansion").trim(),
        "val=\"${GITHUB_REF_NAME#v}\""
    );
    assert_eq!(
        strip_shell_comment("desc='foo # not comment' # real comment").trim(),
        "desc='foo # not comment'"
    );

    // R9-03: filter_hash_comment_lines strips inline `#` comments outside quotes.
    let yaml_with_inline = concat!(
        "  # full comment\n",
        "  uses: actions/checkout@abc # v4\n",
        "  run: echo \"keep # inside quotes\" # drop trailing\n",
        "  run: EXPECTED=\"${GITHUB_REF_NAME#v}\" # drop trailing\n",
    );
    let filtered = filter_hash_comment_lines(yaml_with_inline);
    assert!(!filtered.contains("full comment"), "{filtered}");
    assert!(!filtered.contains("# v4"), "{filtered}");
    assert!(!filtered.contains("drop trailing"), "{filtered}");
    assert!(filtered.contains("keep # inside quotes"), "{filtered}");
    assert!(filtered.contains("${GITHUB_REF_NAME#v}"), "{filtered}");

    // R9-03: extract_yaml_job_steps parses arbitrary YAML list indentation (4-space & 6-space).
    let job_4_spaces = concat!(
        "  verify:\n",
        "    steps:\n",
        "    - name: Step One\n",
        "      run: echo 1\n",
        "    - name: Step Two\n",
        "      run: echo 2\n",
    );
    let steps4 = extract_yaml_job_steps(job_4_spaces);
    assert_eq!(
        steps4.len(),
        2,
        "expected 2 steps for 4-space list: {steps4:?}"
    );
    assert!(steps4[0].contains("Step One") && steps4[1].contains("Step Two"));

    let job_8_spaces = concat!(
        "  verify:\n",
        "    steps:\n",
        "        - name: Step A\n",
        "          run: echo A\n",
        "        - name: Step B\n",
        "          run: echo B\n",
    );
    let steps8 = extract_yaml_job_steps(job_8_spaces);
    assert_eq!(
        steps8.len(),
        2,
        "expected 2 steps for 8-space list: {steps8:?}"
    );
    assert!(steps8[0].contains("Step A") && steps8[1].contains("Step B"));

    // R9-04: mid-word apostrophes like `user's` must not start a single-quoted scalar.
    assert_eq!(
        strip_inline_hash_comment("  name: Check user's config # trailing comment").trim_end(),
        "  name: Check user's config"
    );
    assert_eq!(
        strip_inline_hash_comment("  name: 'it''s # kept' # trailing comment").trim_end(),
        "  name: 'it''s # kept'"
    );

    // R9-03: extract_yaml_job_steps tracks block scalars and flow collections.
    let job_with_block_and_flow = concat!(
        "  verify:\n",
        "    env:\n",
        "      NOTE: |\n",
        "        steps:\n",
        "        - name: Fake Step Inside Block Scalar\n",
        "    steps:\n",
        "      - name: Real Step 1\n",
        "        run: |\n",
        "          echo ok\n",
        "          - not-a-step\n",
        "      - name: Real Step 2\n",
        "        with: {\n",
        "          a: 1,\n",
        "          b: 2\n",
        "        }\n",
    );
    let steps_bf = extract_yaml_job_steps(job_with_block_and_flow);
    assert_eq!(
        steps_bf.len(),
        2,
        "block scalar and multi-line flow map must not split steps: {steps_bf:?}"
    );
    assert!(steps_bf[0].contains("Real Step 1") && steps_bf[0].contains("- not-a-step"));
    assert!(steps_bf[1].contains("Real Step 2") && steps_bf[1].contains("b: 2"));

    let job_flow_steps = concat!(
        "  verify:\n",
        "    steps: [{ name: Flow A, run: echo a }, { name: Flow B, run: echo b }]\n",
    );
    let steps_flow = extract_yaml_job_steps(job_flow_steps);
    assert_eq!(
        steps_flow.len(),
        2,
        "flow sequence steps must be extracted: {steps_flow:?}"
    );
    assert!(steps_flow[0].contains("Flow A") && steps_flow[1].contains("Flow B"));

    // R9-03: nested `env: steps: "3"` must not shadow job-level `steps:`.
    let job_with_env_steps = concat!(
        "  verify:\n",
        "    env:\n",
        "      steps: \"3\"\n",
        "    steps:\n",
        "      - name: real\n",
        "        run: echo real\n",
    );
    let steps_env = extract_yaml_job_steps(job_with_env_steps);
    assert_eq!(
        steps_env.len(),
        1,
        "nested env.steps must not shadow job-level steps: {steps_env:?}"
    );
    assert!(steps_env[0].contains("name: real"), "{steps_env:?}");

    // R9-02: AST inspection ignores comments, doc comments, and unrelated functions.
    let fake_maint = r#"
        pub fn prepare_deployment() {
            // install-runtime in line comment
            /* install_runtime in block comment */
            /// install-runtime in doc comment
            let _x = 1;
        }
        pub fn other_fn() {
            let _ = "install-runtime";
        }
    "#;
    assert!(
        !prepare_deployment_ast_invokes_install_runtime(fake_maint),
        "R9-02: comments and other functions must not satisfy prepare_deployment AST check"
    );

    // R9-03: negative regressions for unused string literal, local variable, nested #[cfg(test)],
    // and #[cfg(all(test, unix))] prepare_deployment before empty prod prepare_deployment.
    for (label, src) in [
        (
            "unused string literal",
            r#"pub fn prepare_deployment() { let _ = "install-runtime"; }"#,
        ),
        (
            "local variable named install_runtime",
            r#"pub fn prepare_deployment() { let install_runtime = false; let _ = install_runtime; }"#,
        ),
        (
            "nested #[cfg(test)] fn calling install_runtime",
            r#"pub fn prepare_deployment() { #[cfg(test)] fn t() { install_runtime(); } }"#,
        ),
        (
            "#[cfg(all(test, unix))] prepare_deployment before empty prod prepare_deployment",
            r#"
                #[cfg(all(test, unix))]
                fn prepare_deployment() { install_runtime(); }
                fn prepare_deployment() {}
            "#,
        ),
        (
            r#"Err(format!("install-runtime skipped"))"#,
            r#"pub fn prepare_deployment() { let _ = Err::<(), _>(format!("install-runtime skipped")); }"#,
        ),
        (
            r#"String::from("install-runtime")"#,
            r#"pub fn prepare_deployment() { let _ = String::from("install-runtime"); }"#,
        ),
    ] {
        assert!(
            !prepare_deployment_ast_invokes_install_runtime(src),
            "R9-03: {label} must return false"
        );
    }
}

#[test]
fn assert_job_has_no_secrets_rejects_case_bracket_tojson_and_inherit() {
    let clean_job = r#"
  arch-packages:
    runs-on: ubuntu-24.04
    outputs:
      packages_sha256: ${{ steps.build.outputs.packages_sha256 }}
    steps:
      - run: echo "clean build"
"#;
    assert_job_has_no_secrets(clean_job);

    let fixtures = [
        (
            "SECRETS.arch_repo_gpg_key",
            "  job:\n    env:\n      KEY: ${{ SECRETS.arch_repo_gpg_key }}\n",
        ),
        (
            "secrets['ARCH_REPO_GPG_KEY']",
            "  job:\n    env:\n      KEY: ${{ secrets['ARCH_REPO_GPG_KEY'] }}\n",
        ),
        (
            "toJSON(secrets)",
            "  job:\n    env:\n      DUMP: ${{ toJSON(secrets) }}\n",
        ),
        (
            "secrets: inherit",
            "  job:\n    uses: ./.github/workflows/reusable.yml\n    secrets: inherit\n",
        ),
        (
            "SECRETS :  INHERIT",
            "  job:\n    uses: ./.github/workflows/reusable.yml\n    SECRETS :  INHERIT\n",
        ),
        (
            "arch_repo_gpg_passphrase (mixed case)",
            "  job:\n    env:\n      PASS: $Arch_Repo_Gpg_Passphrase\n",
        ),
        (
            "secrets:\\n      inherit",
            "  job:\n    uses: ./.github/workflows/reusable.yml\n    secrets:\n      inherit\n",
        ),
        (
            "secrets: >-\\n      inherit",
            "  job:\n    uses: ./.github/workflows/reusable.yml\n    secrets: >-\n      inherit\n",
        ),
        (
            "secrets: |\\n      INHERIT",
            "  job:\n    uses: ./.github/workflows/reusable.yml\n    secrets: |\n      INHERIT\n",
        ),
    ];

    for (label, fixture) in fixtures {
        let err = std::panic::catch_unwind(|| assert_job_has_no_secrets(fixture))
            .expect_err(&format!("assert_job_has_no_secrets must reject `{label}`"));
        let msg = panic_payload_msg(err.as_ref());
        assert!(
            msg.contains("job must not reference") || msg.contains("secrets: inherit"),
            "assert_job_has_no_secrets must reject `{label}`: unexpected panic message: {msg}"
        );
    }
}

#[test]
fn r9_01_assert_job_has_no_secrets_rejects_yaml_tags_anchors_and_escapes() {
    let fixtures = [
        (
            "secrets: !!str inherit",
            "  job:\n    uses: ./.github/workflows/reusable.yml\n    secrets: !!str inherit\n",
        ),
        (
            "secrets: &s inherit",
            "  job:\n    uses: ./.github/workflows/reusable.yml\n    secrets: &s inherit\n",
        ),
        (
            "secrets: \"\\u0069nherit\"",
            "  job:\n    uses: ./.github/workflows/reusable.yml\n    secrets: \"\\u0069nherit\"\n",
        ),
        (
            "\"secrets\": !!str inherit",
            "  job:\n    uses: ./.github/workflows/reusable.yml\n    \"secrets\": !!str inherit\n",
        ),
        (
            "\"\\u0073ecrets\": \"\\u0069nherit\"",
            "  job:\n    uses: ./.github/workflows/reusable.yml\n    \"\\u0073ecrets\": \"\\u0069nherit\"\n",
        ),
        (
            "secrets: !!str\n      inherit",
            "  job:\n    uses: ./.github/workflows/reusable.yml\n    secrets: !!str\n      inherit\n",
        ),
        (
            "secrets: &s >-\n      inherit",
            "  job:\n    uses: ./.github/workflows/reusable.yml\n    secrets: &s >-\n      inherit\n",
        ),
        (
            "secrets:\n      \"\\u0069nherit\"",
            "  job:\n    uses: ./.github/workflows/reusable.yml\n    secrets:\n      \"\\u0069nherit\"\n",
        ),
    ];

    for (label, fixture) in fixtures {
        let err = std::panic::catch_unwind(|| assert_job_has_no_secrets(fixture))
            .expect_err(&format!("assert_job_has_no_secrets must reject `{label}`"));
        let msg = panic_payload_msg(err.as_ref());
        assert!(
            msg.contains("secrets: inherit"),
            "assert_job_has_no_secrets must reject `{label}`: unexpected panic message: {msg}"
        );
    }
}

#[test]
fn r9_01_block_scalar_hash_lines_are_checked_and_outer_comments_are_ignored() {
    let clean_with_comments = r#"
  # ${{ secrets.FOO }}
  # arch_repo_gpg_key
  # secrets: inherit
  arch-packages:
    runs-on: ubuntu-24.04 # ${{ secrets.BAR }}
    steps:
      - name: Build # arch_repo_gpg_passphrase
        run: |
          # normal shell comment without secrets
          echo "clean build"
      # ${{ secrets.AFTER_BLOCK }}
      - run: echo "done" # secrets: inherit
"#;
    assert_job_has_no_secrets(clean_with_comments);

    let fixtures = [
        (
            "block scalar | with # ${{ secrets.ARCH_REPO_GPG_KEY }}",
            "  arch-packages:\n    steps:\n      - run: |\n          # ${{ secrets.ARCH_REPO_GPG_KEY }}\n          echo ok\n",
        ),
        (
            "block scalar >- with # ${{ secrets.API_KEY }}",
            "  arch-packages:\n    steps:\n      - run: >-\n          # ${{ secrets.API_KEY }}\n",
        ),
        (
            "block scalar |2 with # arch_repo_gpg_passphrase",
            "  arch-packages:\n    steps:\n      - run: |2\n          # arch_repo_gpg_passphrase\n",
        ),
        (
            "anchored block scalar &s |- with # ${{ secrets.TOKEN }}",
            "  arch-packages:\n    steps:\n      - run: &s |-\n          # ${{ secrets.TOKEN }}\n",
        ),
    ];

    for (label, fixture) in fixtures {
        let err = std::panic::catch_unwind(|| assert_job_has_no_secrets(fixture))
            .expect_err(&format!("assert_job_has_no_secrets must reject `{label}`"));
        let msg = panic_payload_msg(err.as_ref());
        assert!(
            msg.contains("job must not reference"),
            "assert_job_has_no_secrets must reject `{label}`: unexpected panic message: {msg}"
        );
    }
}

#[test]
fn r9_02_assert_job_has_no_secrets_rejects_double_quoted_escapes_and_line_continuations() {
    let fixtures = [
        (
            "K1: \\u0024{{ secrets.GITHUB_TOKEN }}",
            "  job:\n    env:\n      K1: \"\\u0024{{ secrets.GITHUB_TOKEN }}\"\n",
        ),
        (
            "K2: ${{ \\u0073ecrets.API_KEY }}",
            "  job:\n    env:\n      K2: \"${{ \\u0073ecrets.API_KEY }}\"\n",
        ),
        (
            "K3: multiline \\ continuation splitting secrets",
            "  job:\n    env:\n      K3: \"${{ sec\\\n        rets.API_KEY }}\"\n",
        ),
        (
            "K4: arch_repo_\\u0067pg_key",
            "  job:\n    env:\n      K4: \"arch_repo_\\u0067pg_key\"\n",
        ),
        (
            "K5: arch_repo_gpg_\\u0070assphrase",
            "  job:\n    env:\n      K5: \"arch_repo_gpg_\\u0070assphrase\"\n",
        ),
    ];

    for (label, fixture) in fixtures {
        let err = std::panic::catch_unwind(|| assert_job_has_no_secrets(fixture))
            .expect_err(&format!("assert_job_has_no_secrets must reject `{label}`"));
        let msg = panic_payload_msg(err.as_ref());
        assert!(
            msg.contains("job must not reference"),
            "assert_job_has_no_secrets must reject `{label}`: unexpected panic message: {msg}"
        );
    }
}

#[test]
fn r9_03_assert_job_has_no_secrets_rejects_explicit_key_multiline_quote_tag_and_flow_inherit() {
    let fixtures = [
        (
            "explicit key ? secrets on two lines",
            "  job:\n    uses: ./.github/workflows/reusable.yml\n    ? secrets\n    : inherit\n",
        ),
        (
            "explicit key ? multiline quoted secrets",
            "  job:\n    uses: ./.github/workflows/reusable.yml\n    ? \"sec\\\n      rets\"\n    : inherit\n",
        ),
        (
            "multiline double-quoted scalar with \\ continuation",
            "  job:\n    uses: ./.github/workflows/reusable.yml\n    secrets: \"inh\\\n      erit\"\n",
        ),
        (
            "multiline double-quoted scalar on continuation line",
            "  job:\n    uses: ./.github/workflows/reusable.yml\n    secrets:\n      \"inh\\\n      erit\"\n",
        ),
        (
            "tag !!str on separate line before inherit",
            "  job:\n    uses: ./.github/workflows/reusable.yml\n    secrets:\n      !!str\n      inherit\n",
        ),
        (
            "anchor &a on separate line before inherit",
            "  job:\n    uses: ./.github/workflows/reusable.yml\n    secrets:\n      &a\n      inherit\n",
        ),
        (
            "multiline secrets: inherit inside standalone flow mapping",
            "  job:\n    {\n      secrets:\n        inherit }\n",
        ),
        (
            "multiline secrets: inherit after comma in flow mapping",
            "  job: { uses: ./x.yml, secrets:\n    inherit }\n",
        ),
        (
            "multiline secrets: inherit at same indent in flow mapping",
            "  job: { uses: ./x.yml, secrets:\n  inherit }\n",
        ),
    ];

    for (label, fixture) in fixtures {
        let err = std::panic::catch_unwind(|| assert_job_has_no_secrets(fixture))
            .expect_err(&format!("assert_job_has_no_secrets must reject `{label}`"));
        let msg = panic_payload_msg(err.as_ref());
        assert!(
            msg.contains("secrets: inherit"),
            "assert_job_has_no_secrets must reject `{label}`: unexpected panic message: {msg}"
        );
    }
}

#[test]
fn r11_r9_01_assert_job_has_no_secrets_rejects_single_quoted_escaped_expressions() {
    let clean_sq = r#"
  job:
    env:
      SAFE: '${{ ''}}'' && github.ref }}'
      FMT: '${{ format(''{0}}}'', github.sha) }}'
"#;
    assert_job_has_no_secrets(clean_sq);

    let fixtures = [
        (
            "single-quoted ''}}'' && secrets.API_KEY",
            "  job:\n    env:\n      KEY: '${{ ''}}'' && secrets.API_KEY }}'\n",
        ),
        (
            "single-quoted format(''{0}}}'', secrets.API_KEY)",
            "  job:\n    env:\n      KEY: '${{ format(''{0}}}'', secrets.API_KEY) }}'\n",
        ),
        (
            "multiline single-quoted scalar with '' escape and secrets.API_KEY",
            "  job:\n    env:\n      KEY: '${{ ''}}''\n        && secrets.API_KEY }}'\n",
        ),
        (
            "unclosed single-quoted scalar at EOF with '' escape and secrets.API_KEY",
            "  job:\n    env:\n      KEY: '${{ ''}}'' && secrets.API_KEY }}\n",
        ),
    ];

    for (label, fixture) in fixtures {
        let err = std::panic::catch_unwind(|| assert_job_has_no_secrets(fixture))
            .expect_err(&format!("assert_job_has_no_secrets must reject `{label}`"));
        let msg = panic_payload_msg(err.as_ref());
        assert!(
            msg.contains("job must not reference"),
            "assert_job_has_no_secrets must reject `{label}`: unexpected panic message: {msg}"
        );
    }
}

#[test]
fn r11_r9_02_assert_job_has_no_secrets_rejects_flow_map_explicit_entry() {
    let clean_flow_explicit = r#"
  job: {
    uses: ./x.yml,
    ? name : clean-job
  }
"#;
    assert_job_has_no_secrets(clean_flow_explicit);

    let fixtures = [
        (
            "single-line ? secrets : inherit inside flow mapping",
            "  job: {\n    uses: ./x.yml,\n    ? secrets : inherit\n  }\n",
        ),
        (
            "single-line ? \"secrets\": inherit with trailing comma in flow mapping",
            "  job: {\n    uses: ./x.yml,\n    ? \"secrets\": inherit,\n    name: ok\n  }\n",
        ),
        (
            "single-line ? secrets: inherit closing flow mapping on same line",
            "  job: {\n    uses: ./x.yml,\n    ? secrets: inherit }\n",
        ),
    ];

    for (label, fixture) in fixtures {
        let err = std::panic::catch_unwind(|| assert_job_has_no_secrets(fixture))
            .expect_err(&format!("assert_job_has_no_secrets must reject `{label}`"));
        let msg = panic_payload_msg(err.as_ref());
        assert!(
            msg.contains("secrets: inherit"),
            "assert_job_has_no_secrets must reject `{label}`: unexpected panic message: {msg}"
        );
    }
}

#[test]
fn r11_r9_03_assert_job_has_no_secrets_tracks_other_open_quotes() {
    let clean_multiline_quotes = r#"
  job:
    name: Don't break plain apostrophes
    A: "hello
      run: |
      "
    uses: ./x.yml
"#;
    assert_job_has_no_secrets(clean_multiline_quotes);

    let fixtures = [
        (
            "block context: run: | inside multiline double-quoted scalar before secrets: inherit",
            "  job:\n    A: \"hello\n      run: |\n      \"\n    uses: ./x.yml\n    secrets: inherit\n",
        ),
        (
            "block context: run: | inside multiline single-quoted scalar with '' escape",
            "  job:\n    A: 'hello\n      run: |\n      ''still inside\n      '\n    uses: ./x.yml\n    secrets: inherit\n",
        ),
        (
            "flow context: closing double quote followed by , secrets: inherit",
            "  job: {\n    name: \"hello\n      \", secrets: inherit\n  }\n",
        ),
        (
            "flow context: escaped \\\" before closing double quote and , secrets: inherit",
            "  job: {\n    name: \"hello\n      \\\" still inside \", secrets: inherit\n  }\n",
        ),
        (
            "flow context: escaped '' before closing single quote and , secrets: inherit",
            "  job: {\n    name: 'hello\n      '' still inside ', secrets: inherit\n  }\n",
        ),
    ];

    for (label, fixture) in fixtures {
        let err = std::panic::catch_unwind(|| assert_job_has_no_secrets(fixture))
            .expect_err(&format!("assert_job_has_no_secrets must reject `{label}`"));
        let msg = panic_payload_msg(err.as_ref());
        assert!(
            msg.contains("secrets: inherit"),
            "assert_job_has_no_secrets must reject `{label}`: unexpected panic message: {msg}"
        );
    }
}

#[test]
fn r12_r9_01_strip_yaml_comment_tracks_flow_depth_for_multiline_flow_mappings() {
    assert_eq!(
        strip_yaml_comment_with_flow_depth(r#"  a: 1, "b # c": 2, secrets: inherit"#, 1),
        r#"  a: 1, "b # c": 2, secrets: inherit"#
    );
    assert_eq!(
        strip_yaml_comment_with_flow_depth(r#", "a # b": 1, secrets: inherit # trailing"#, 1),
        r#", "a # b": 1, secrets: inherit "#
    );

    let clean_multiline_flow = r#"
  job: {
    uses: ./x.yml,
    a: 1, "b # c": 2
  }
"#;
    assert_job_has_no_secrets(clean_multiline_flow);

    let fixtures = [
        (
            "multiline flow mapping with quoted key containing ` #` after `,` before secrets: inherit",
            "  job: {\n    uses: ./x.yml,\n    a: 1, \"b # c\": 2, secrets: inherit\n  }\n",
        ),
        (
            "multiline flow mapping with single-quoted value containing ` #` after `,` before secrets: inherit",
            "  job: {\n    uses: ./x.yml,\n    a: 1, 'b # c': 'v # 2', secrets: inherit\n  }\n",
        ),
        (
            "multiline flow mapping closing quote followed by `, \"a # b\": 1, secrets: inherit`",
            "  job: {\n    name: \"hello\n    \", \"a # b\": 1, secrets: inherit\n  }\n",
        ),
        (
            "multiline flow mapping closing secrets quote followed by `, \"a # b\": 1, secrets: inherit`",
            "  job: {\n    secrets: \"foo\n    \", \"a # b\": 1, secrets: inherit\n  }\n",
        ),
    ];

    for (label, fixture) in fixtures {
        let err = std::panic::catch_unwind(|| assert_job_has_no_secrets(fixture))
            .expect_err(&format!("assert_job_has_no_secrets must reject `{label}`"));
        let msg = panic_payload_msg(err.as_ref());
        assert!(
            msg.contains("secrets: inherit"),
            "assert_job_has_no_secrets must reject `{label}`: unexpected panic message: {msg}"
        );
    }
}

#[test]
fn r12_r9_02_assert_job_has_no_secrets_scans_flow_tails_and_nested_secrets_quotes() {
    let clean_cases = [
        "  job: {\n    ? name\n    : clean-job, uses: ./x.yml\n  }\n",
        "  job: {\n    secrets: \"foo\n      \", name: clean-job\n  }\n",
        "  job:\n    secrets:\n      nested: \"hello\nrun: |\n  \"\n    uses: ./x.yml\n",
    ];
    for fixture in clean_cases {
        assert_job_has_no_secrets(fixture);
    }

    let fixtures = [
        (
            "pending_explicit_key flow tail: `? name\\n: clean-job, secrets: inherit`",
            "  job: {\n    uses: ./x.yml,\n    ? name\n    : clean-job, secrets: inherit\n  }\n",
        ),
        (
            "pending_explicit_key flow tail with unclosed quote hiding run: | before secrets: inherit",
            "  job: {\n    ? name\n    : clean-job, note: \"hello\nrun: |\n  \"\n  , secrets: inherit\n  }\n",
        ),
        (
            "pending_secrets_quote close flow tail: `secrets: \"foo\\n  \", secrets: inherit`",
            "  job: {\n    uses: ./x.yml,\n    secrets: \"foo\n      \", secrets: inherit\n  }\n",
        ),
        (
            "pending_secrets_quote close flow tail opening another quote before secrets: inherit",
            "  job: {\n    secrets: \"foo\n      \", note: \"bar\nrun: |\n  \", secrets: inherit\n  }\n",
        ),
        (
            "pending_secrets_indent nested unclosed quote before `run: |` and `secrets: inherit`",
            "  job:\n    uses: ./x.yml\n    secrets:\n      nested: \"hello\nrun: |\n  \"\n    secrets: inherit\n",
        ),
        (
            "top-level pending_secrets_indent nested unclosed quote before `run: |` and indented `secrets: inherit`",
            "secrets:\n  nested: \"hello\nrun: |\n  \"\n  secrets: inherit\n",
        ),
    ];

    for (label, fixture) in fixtures {
        let err = std::panic::catch_unwind(|| assert_job_has_no_secrets(fixture))
            .expect_err(&format!("assert_job_has_no_secrets must reject `{label}`"));
        let msg = panic_payload_msg(err.as_ref());
        assert!(
            msg.contains("secrets: inherit"),
            "assert_job_has_no_secrets must reject `{label}`: unexpected panic message: {msg}"
        );
    }
}

#[test]
fn r12_r9_03_assert_job_has_no_secrets_strips_explicit_key_before_verbatim_tag_split() {
    let clean_verbatim_tag = r#"
  job:
    uses: ./x.yml
    ? !<tag:yaml.org,2002:str> "name":"clean-job"
"#;
    assert_job_has_no_secrets(clean_verbatim_tag);

    let fixtures = [
        (
            "block style: `? !<tag:yaml.org,2002:str> \"secrets\":\"inherit\"`",
            "  job:\n    uses: ./.github/workflows/reusable.yml\n    ? !<tag:yaml.org,2002:str> \"secrets\":\"inherit\"\n",
        ),
        (
            "block style two-line: `? !<tag:yaml.org,2002:str> \"secrets\"\\n: \"inherit\"`",
            "  job:\n    uses: ./.github/workflows/reusable.yml\n    ? !<tag:yaml.org,2002:str> \"secrets\"\n    : \"inherit\"\n",
        ),
        (
            "flow style: `{ uses: ./x.yml, ? !<tag:yaml.org,2002:str> \"secrets\":\"inherit\" }`",
            "  job: { uses: ./x.yml, ? !<tag:yaml.org,2002:str> \"secrets\":\"inherit\" }\n",
        ),
        (
            "flow style multiline after closing quote: `? !<tag:yaml.org,2002:str> \"secrets\":\"inh\\\\n  erit\"`",
            "  job: {\n    name: \"ok\n    \", ? !<tag:yaml.org,2002:str> \"secrets\":\"inh\\\n      erit\"\n  }\n",
        ),
    ];

    for (label, fixture) in fixtures {
        let err = std::panic::catch_unwind(|| assert_job_has_no_secrets(fixture))
            .expect_err(&format!("assert_job_has_no_secrets must reject `{label}`"));
        let msg = panic_payload_msg(err.as_ref());
        assert!(
            msg.contains("secrets: inherit"),
            "assert_job_has_no_secrets must reject `{label}`: unexpected panic message: {msg}"
        );
    }
}

#[test]
fn r13_r9_01_assert_job_has_no_secrets_handles_flow_explicit_key_continuations() {
    let clean_cases = [
        "  job: {\n    uses: ./x.yml,\n    ? \"na\\\n    me\": clean-job\n  }\n",
        "  job: {\n    uses: ./x.yml,\n    ? \"foo\n      bar\", name: clean-job\n  }\n",
        "  job: {\n    uses: ./x.yml,\n    ? \"foo\"\n      , name: clean-job\n  }\n",
        "  job: {\n    uses: ./x.yml,\n    ?\n      name: clean-job\n  }\n",
    ];
    for fixture in clean_cases {
        assert_job_has_no_secrets(fixture);
    }

    let fixtures = [
        (
            "multiline quoted explicit key closing into `: inherit` in flow mapping",
            "  job: {\n    uses: ./x.yml,\n    ? \"sec\\\n    rets\": inherit\n  }\n",
        ),
        (
            "multiline quoted explicit key closing into `, secrets: inherit` in flow mapping",
            "  job: {\n    uses: ./x.yml,\n    ? \"foo\n      bar\", secrets: inherit\n  }\n",
        ),
        (
            "indented `, secrets: inherit` after explicit key in flow mapping",
            "  job: {\n    uses: ./x.yml,\n    ? \"foo\"\n      , secrets: inherit\n  }\n",
        ),
        (
            "standalone `?` followed by indented `secrets: inherit` in flow mapping",
            "  job: {\n    uses: ./x.yml,\n    ?\n      secrets: inherit\n  }\n",
        ),
    ];

    for (label, fixture) in fixtures {
        let err = std::panic::catch_unwind(|| assert_job_has_no_secrets(fixture))
            .expect_err(&format!("assert_job_has_no_secrets must reject `{label}`"));
        let msg = panic_payload_msg(err.as_ref());
        assert!(
            msg.contains("secrets: inherit"),
            "assert_job_has_no_secrets must reject `{label}`: unexpected panic message: {msg}"
        );
    }
}

#[test]
fn r13_r9_02_assert_job_has_no_secrets_handles_flow_explicit_key_tags_and_tight_colon() {
    let clean_cases = [
        "  job: {\n    uses: ./x.yml,\n    ? !<tag:yaml.org,2002:str> \"name\"\n    : clean-job\n  }\n",
        "  job: {\n    uses: ./x.yml,\n    ? \"name\"\n    :\"clean-job\"\n  }\n",
    ];
    for fixture in clean_cases {
        assert_job_has_no_secrets(fixture);
    }

    let fixtures = [
        (
            "two-line verbatim-tagged explicit key in flow mapping: `? !<tag:yaml.org,2002:str> \"secrets\"\\n: inherit`",
            "  job: {\n    uses: ./x.yml,\n    ? !<tag:yaml.org,2002:str> \"secrets\"\n    : inherit\n  }\n",
        ),
        (
            "two-line explicit key with no space after `:` in flow mapping: `? \"secrets\"\\n:\"inherit\"`",
            "  job: {\n    uses: ./x.yml,\n    ? \"secrets\"\n    :\"inherit\"\n  }\n",
        ),
    ];

    for (label, fixture) in fixtures {
        let err = std::panic::catch_unwind(|| assert_job_has_no_secrets(fixture))
            .expect_err(&format!("assert_job_has_no_secrets must reject `{label}`"));
        let msg = panic_payload_msg(err.as_ref());
        assert!(
            msg.contains("secrets: inherit"),
            "assert_job_has_no_secrets must reject `{label}`: unexpected panic message: {msg}"
        );
    }
}

#[test]
fn r13_r9_03_assert_job_has_no_secrets_tracks_trailing_flow_explicit_keys() {
    let clean_cases = [
        "  job: {\n    uses: ./x.yml, ? name\n    : clean-job\n  }\n",
        "  job: {\n    name: \"hello\n    \", ? note\n    : ok\n  }\n",
        "  job: {\n    uses: ./x.yml,\n    ? name\n    : ok, ? note\n    : fine\n  }\n",
    ];
    for fixture in clean_cases {
        assert_job_has_no_secrets(fixture);
    }

    let fixtures = [
        (
            "main loop trailing explicit key: `uses: ./x.yml, ? secrets\\n: inherit`",
            "  job: {\n    uses: ./x.yml, ? secrets\n    : inherit\n  }\n",
        ),
        (
            "after closing quote trailing explicit key: `name: \"hello\\n\", ? secrets\\n: inherit`",
            "  job: {\n    name: \"hello\n    \", ? secrets\n    : inherit\n  }\n",
        ),
        (
            "explicit key flow tail trailing explicit key: `? name\\n: ok, ? secrets\\n: inherit`",
            "  job: {\n    uses: ./x.yml,\n    ? name\n    : ok, ? secrets\n    : inherit\n  }\n",
        ),
    ];

    for (label, fixture) in fixtures {
        let err = std::panic::catch_unwind(|| assert_job_has_no_secrets(fixture))
            .expect_err(&format!("assert_job_has_no_secrets must reject `{label}`"));
        let msg = panic_payload_msg(err.as_ref());
        assert!(
            msg.contains("secrets: inherit"),
            "assert_job_has_no_secrets must reject `{label}`: unexpected panic message: {msg}"
        );
    }
}

#[test]
fn r14_r9_01_assert_job_has_no_secrets_preserves_hash_lines_in_quoted_explicit_keys() {
    let clean_cases = [
        "  job: {\n    uses: ./x.yml,\n    ? \"foo\n    # bar\", name: clean-job\n  }\n",
        "  job:\n    uses: ./x.yml\n    ? \"foo\n      # bar\"\n    name: clean-job\n",
    ];
    for fixture in clean_cases {
        assert_job_has_no_secrets(fixture);
    }

    let fixtures = [
        (
            "flow multiline quoted explicit key with `#` continuation line before `secrets: inherit`",
            "  job: {\n    uses: ./x.yml,\n    ? \"foo\n    # bar\", secrets: inherit\n  }\n",
        ),
        (
            "block multiline quoted explicit key with `#` continuation line before `secrets: inherit`",
            "  job:\n    uses: ./x.yml\n    ? \"foo\n      # bar\"\n    secrets: inherit\n",
        ),
    ];

    for (label, fixture) in fixtures {
        let err = std::panic::catch_unwind(|| assert_job_has_no_secrets(fixture))
            .expect_err(&format!("assert_job_has_no_secrets must reject `{label}`"));
        let msg = panic_payload_msg(err.as_ref());
        assert!(
            msg.contains("secrets: inherit"),
            "assert_job_has_no_secrets must reject `{label}`: unexpected panic message: {msg}"
        );
    }
}

#[test]
fn r14_r9_02_assert_job_has_no_secrets_handles_tight_colon_quoted_values_in_flow() {
    let clean_cases = [
        "  job: {\n    uses: ./x.yml,\n    ? \"name\"\n    :\"val}\", ? note\n    : ok\n  }\n",
        "  job: {\n    uses: ./x.yml,\n    ? \"name\"\n    :\"foo # safe\"\n  }\n",
    ];
    for fixture in clean_cases {
        assert_job_has_no_secrets(fixture);
    }

    let flow_depth_fixture =
        "  job: {\n    uses: ./x.yml,\n    ? \"name\"\n    :\"val}\", ? secrets\n    : inherit\n  }\n";
    let err = std::panic::catch_unwind(|| assert_job_has_no_secrets(flow_depth_fixture))
        .expect_err(
            "assert_job_has_no_secrets must reject tight `:\"val}\"` before `? secrets\n: inherit`",
        );
    let msg = panic_payload_msg(err.as_ref());
    assert!(
        msg.contains("secrets: inherit"),
        "unexpected panic message for tight `:\"val}}\"` flow depth regression: {msg}"
    );

    let hash_secret_fixture =
        "  job: {\n    uses: ./x.yml,\n    ? \"name\"\n    :\"foo # ${{ secrets.FOO }}\"\n  }\n";
    let err = std::panic::catch_unwind(|| assert_job_has_no_secrets(hash_secret_fixture))
        .expect_err("assert_job_has_no_secrets must reject tight `:\"foo # ${{ secrets.FOO }}\"`");
    let msg = panic_payload_msg(err.as_ref());
    assert!(
        msg.contains("must not reference secrets"),
        "unexpected panic message for tight `:\"foo # ${{ secrets.FOO }}\"` regression: {msg}"
    );
}

#[test]
fn r14_r9_03_assert_job_has_no_secrets_handles_same_indent_flow_explicit_key_continuation() {
    let clean_cases = [
        "  job: {\n    uses: ./x.yml,\n    ?\n    name\n    : clean-job\n  }\n",
        "  job: {\n    uses: ./x.yml, ?\n    name\n    : clean-job\n  }\n",
    ];
    for fixture in clean_cases {
        assert_job_has_no_secrets(fixture);
    }

    let fixtures = [
        (
            "standalone `?` followed at equal indent by `secrets\n: inherit` in flow mapping",
            "  job: {\n    uses: ./x.yml,\n    ?\n    secrets\n    : inherit\n  }\n",
        ),
        (
            "trailing `uses: ./x.yml, ?` followed at equal indent by `secrets\n: inherit` in flow mapping",
            "  job: {\n    uses: ./x.yml, ?\n    secrets\n    : inherit\n  }\n",
        ),
    ];

    for (label, fixture) in fixtures {
        let err = std::panic::catch_unwind(|| assert_job_has_no_secrets(fixture))
            .expect_err(&format!("assert_job_has_no_secrets must reject `{label}`"));
        let msg = panic_payload_msg(err.as_ref());
        assert!(
            msg.contains("secrets: inherit"),
            "assert_job_has_no_secrets must reject `{label}`: unexpected panic message: {msg}"
        );
    }
}

#[test]
fn r16_r9_01_assert_job_has_no_secrets_detects_explicit_key_block_scalars() {
    assert_job_has_no_secrets("? |\n  # benign comment-like text\n: ok");

    let fixtures = [
        (
            "explicit key block scalar `? |` with `# ${{ secrets.ARCH_REPO_GPG_KEY }}`",
            "? |\n  # ${{ secrets.ARCH_REPO_GPG_KEY }}\n: ok",
        ),
        (
            "sequence explicit key block scalar `- ? |` with `# ${{ secrets.FOO }}`",
            "- ? |\n    # ${{ secrets.FOO }}\n  : ok",
        ),
        (
            "explicit key chomped block scalar `? |-` with `# ${{ secrets.FOO }}`",
            "? |-\n  # ${{ secrets.FOO }}\n: ok",
        ),
        (
            "explicit key folded block scalar `? >` with `# ${{ secrets.FOO }}`",
            "? >\n  # ${{ secrets.FOO }}\n: ok",
        ),
        (
            "explicit key tagged block scalar `? !!str |` with `# ${{ secrets.FOO }}`",
            "? !!str |\n  # ${{ secrets.FOO }}\n: ok",
        ),
        (
            "explicit key mapping block scalar `? key: |` with `# ${{ secrets.FOO }}`",
            "? key: |\n    # ${{ secrets.FOO }}\n: ok",
        ),
    ];

    for (label, fixture) in fixtures {
        let err = std::panic::catch_unwind(|| assert_job_has_no_secrets(fixture))
            .expect_err(&format!("assert_job_has_no_secrets must reject `{label}`"));
        let msg = panic_payload_msg(err.as_ref());
        assert!(
            msg.contains("must not reference secrets"),
            "assert_job_has_no_secrets must reject `{label}`: unexpected panic message: {msg}"
        );
    }
}

#[test]
fn r17_r9_01_02_compact_indicator_block_scalars() {
    assert_job_has_no_secrets("- ? |\n    benign\n  : ok\n  # ${{ secrets.FOO }}");

    let inherit_err = std::panic::catch_unwind(|| {
        assert_job_has_no_secrets("- ? key: |\n      benign\n  : ok\n  secrets: inherit");
    })
    .expect_err("assert_job_has_no_secrets must reject `secrets: inherit` after `- ? key: |`");
    let inherit_msg = panic_payload_msg(inherit_err.as_ref());
    assert!(
        inherit_msg.contains("secrets: inherit"),
        "assert_job_has_no_secrets must reject `- ? key: |` followed by `secrets: inherit`: unexpected panic message: {inherit_msg}"
    );

    let secret_fixtures = [
        (
            "explicit value mapping block scalar `: key: |` with `# ${{ secrets.FOO }}`",
            "? foo\n: key: |\n    # ${{ secrets.FOO }}",
        ),
        (
            "explicit value compact sequence block scalar `: - |` with `# ${{ secrets.FOO }}`",
            "? foo\n: - |\n    # ${{ secrets.FOO }}",
        ),
        (
            "explicit key compact sequence block scalar `? - |` with `# ${{ secrets.FOO }}`",
            "? - |\n    # ${{ secrets.FOO }}\n: ok",
        ),
    ];

    for (label, fixture) in secret_fixtures {
        let err = std::panic::catch_unwind(|| assert_job_has_no_secrets(fixture))
            .expect_err(&format!("assert_job_has_no_secrets must reject `{label}`"));
        let msg = panic_payload_msg(err.as_ref());
        assert!(
            msg.contains("must not reference secrets"),
            "assert_job_has_no_secrets must reject `{label}`: unexpected panic message: {msg}"
        );
    }
}
