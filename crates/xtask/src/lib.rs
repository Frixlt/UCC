// SPDX-License-Identifier: GPL-3.0-or-later

//! Shared helpers for workspace `xtask` release and maintenance automation.

#![forbid(unsafe_code)]

pub mod arch_check;
pub mod maintenance;
pub mod phase3_check;
pub mod release;

use std::io;

struct Sha256 {
    h: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    fn new() -> Self {
        Self {
            h: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn compress_block(&mut self, chunk: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (slot, word) in w[..16].iter_mut().zip(chunk.as_chunks::<4>().0) {
            *slot = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let w15 = w[i - 15];
            let w2 = w[i - 2];
            let s0 = w15.rotate_right(7) ^ w15.rotate_right(18) ^ (w15 >> 3);
            let s1 = w2.rotate_right(17) ^ w2.rotate_right(19) ^ (w2 >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = self.h;
        for (&k, &word) in Self::K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k)
                .wrapping_add(word);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, val) in self.h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(val);
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress_block(&block);
                self.buf_len = 0;
            }
        }
        let (chunks, rem) = data.as_chunks::<64>();
        for block in chunks {
            self.compress_block(block);
        }
        if !rem.is_empty() {
            self.buf[..rem.len()].copy_from_slice(rem);
            self.buf_len = rem.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            self.compress_block(&block);
            self.buf[..56].fill(0);
        } else {
            self.buf[self.buf_len..56].fill(0);
        }
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress_block(&block);

        let mut hex = String::with_capacity(64);
        for word in self.h {
            use std::fmt::Write as _;
            let _ = write!(hex, "{word:08x}");
        }
        hex
    }
}

/// Pure-Rust SHA-256 hex digest (zero external dependencies, works offline everywhere).
pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize_hex()
}

/// Streams a reader in fixed-size chunks and returns `(bytes_read, lowercase_sha256_hex)`.
pub fn sha256_reader<R: io::Read>(mut reader: R) -> io::Result<(u64, String)> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    let total = hasher.total_len;
    Ok((total, hasher.finalize_hex()))
}

/// Strips an inline `# ...` TOML comment while respecting double- and single-quoted strings.
pub fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else if ch == '"' {
            in_double = true;
        } else if ch == '\'' {
            in_single = true;
        } else if ch == '#' {
            return &line[..idx];
        }
    }
    line
}

/// Verifies that `<workspace_root>/Cargo.toml` declares a workspace `rust-version >= 1.89`,
/// discovers every member listed in `[workspace] members = [...]`, and confirms each member's
/// `Cargo.toml` inherits `rust-version.workspace = true`.
///
/// Returns `((major, minor), discovered_members)` on success.
pub fn verify_workspace_msrv_and_members(
    workspace_root: &std::path::Path,
    label: &str,
) -> Result<((u32, u32), Vec<String>), String> {
    let root_cargo = std::fs::read_to_string(workspace_root.join("Cargo.toml"))
        .map_err(|e| format!("{label} Cargo.toml must exist: {e}"))?;

    let mut section = "";
    let mut ver_str: Option<String> = None;
    let mut found_members = false;
    let mut in_members = false;
    let mut members_closed = false;
    let mut members_buf = String::new();

    for raw_line in root_cargo.lines() {
        let code = strip_toml_comment(raw_line).trim();
        if code.is_empty() {
            continue;
        }
        if in_members {
            if let Some(close_idx) = code.find(']') {
                members_buf.push_str(&code[..close_idx]);
                in_members = false;
                members_closed = true;
            } else {
                members_buf.push_str(code);
                members_buf.push('\n');
            }
            continue;
        }
        if code.starts_with('[') {
            section = code;
            continue;
        }
        if section == "[workspace.package]" && ver_str.is_none() {
            if let Some(rest) = code.strip_prefix("rust-version") {
                let rest = rest.trim_start();
                if let Some(val_part) = rest.strip_prefix('=') {
                    let val = val_part.trim();
                    let unquoted = val
                        .strip_prefix('"')
                        .and_then(|s| s.strip_suffix('"'))
                        .ok_or_else(|| format!("{label} rust-version must be a quoted string"))?;
                    ver_str = Some(unquoted.to_string());
                }
            }
        } else if section == "[workspace]" && !found_members {
            if let Some(rest) = code.strip_prefix("members") {
                let rest = rest.trim_start();
                if let Some(after_eq) = rest.strip_prefix('=') {
                    let after_eq = after_eq.trim_start();
                    if let Some(after_bracket) = after_eq.strip_prefix('[') {
                        found_members = true;
                        in_members = true;
                        if let Some(close_idx) = after_bracket.find(']') {
                            members_buf.push_str(&after_bracket[..close_idx]);
                            in_members = false;
                            members_closed = true;
                        } else {
                            members_buf.push_str(after_bracket);
                            members_buf.push('\n');
                        }
                    }
                }
            }
        }
    }

    let ver_str = ver_str.ok_or_else(|| {
        format!("{label} Cargo.toml [workspace.package] must declare rust-version")
    })?;
    let mut parts = ver_str.split('.');
    let major: u32 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    let minor: u32 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    if (major, minor) < (1, 89) {
        return Err(format!(
            "{label} workspace rust-version ({ver_str}) must be at least 1.89 for dependencies"
        ));
    }

    if !found_members {
        return Err(format!(
            "{label} Cargo.toml must define [workspace] members = [...]"
        ));
    }
    if !members_closed {
        return Err(format!(
            "{label} closing bracket for workspace members missing"
        ));
    }
    let mut members = Vec::new();
    for item in members_buf.split(',') {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed =
            if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
                (!inner.is_empty() && !inner.contains('"')).then(|| inner.to_string())
            } else if let Some(inner) = trimmed
                .strip_prefix('\'')
                .and_then(|s| s.strip_suffix('\''))
            {
                (!inner.is_empty() && !inner.contains('\'')).then(|| inner.to_string())
            } else {
                None
            };
        match parsed {
            Some(member) => members.push(member),
            None => {
                return Err(format!(
                    "{label} unrecognized workspace member entry in members = [...]: {trimmed}"
                ));
            }
        }
    }
    if members.is_empty() {
        return Err(format!(
            "{label} workspace members = [...] must list workspace crates"
        ));
    }

    for unquoted in &members {
        let manifest = workspace_root.join(unquoted).join("Cargo.toml");
        let content = std::fs::read_to_string(&manifest)
            .map_err(|e| format!("Failed to read {}: {e}", manifest.display()))?;
        if !content
            .lines()
            .map(|l| strip_toml_comment(l).trim())
            .any(|l| l == "rust-version.workspace = true")
        {
            return Err(format!(
                "{} must inherit rust-version.workspace = true",
                manifest.display()
            ));
        }
    }

    Ok(((major, minor), members))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_workspace_msrv_tracks_sections_comments_and_single_line_members() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("crates/a")).unwrap();
        std::fs::create_dir_all(root.join("crates/b")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            concat!(
                "# rust-version = \"1.50\"\n",
                "[package]\n",
                "rust-version = \"1.70\"\n",
                "[workspace]\n",
                "# members = [\"crates/ignored\"]\n",
                "members = [\"crates/a\", \"crates/b\"] # inline\n",
                "[workspace.package]\n",
                "rust-version = \"1.91\" # msrv\n",
            ),
        )
        .unwrap();
        std::fs::write(
            root.join("crates/a/Cargo.toml"),
            "[package]\nname = \"a\"\nrust-version.workspace = true\n",
        )
        .unwrap();
        std::fs::write(
            root.join("crates/b/Cargo.toml"),
            "[package]\nname = \"b\"\nrust-version.workspace = true # inherited\n",
        )
        .unwrap();

        let (msrv, members) = verify_workspace_msrv_and_members(root, "test").unwrap();
        assert_eq!(msrv, (1, 91));
        assert_eq!(members, vec!["crates/a", "crates/b"]);
    }

    #[test]
    fn verify_workspace_msrv_accepts_single_quotes_and_rejects_malformed_members() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("crates/a")).unwrap();
        std::fs::create_dir_all(root.join("crates/b")).unwrap();
        std::fs::write(
            root.join("crates/a/Cargo.toml"),
            "[package]\nname = \"a\"\nrust-version.workspace = true\n",
        )
        .unwrap();
        std::fs::write(
            root.join("crates/b/Cargo.toml"),
            "[package]\nname = \"b\"\nrust-version.workspace = true\n",
        )
        .unwrap();

        std::fs::write(
            root.join("Cargo.toml"),
            concat!(
                "[workspace]\n",
                "members = [\"crates/a\", 'crates/b',]\n",
                "[workspace.package]\n",
                "rust-version = \"1.91\"\n",
            ),
        )
        .unwrap();
        let (_, members) = verify_workspace_msrv_and_members(root, "single-quote").unwrap();
        assert_eq!(members, vec!["crates/a", "crates/b"]);

        std::fs::write(
            root.join("Cargo.toml"),
            concat!(
                "[workspace]\n",
                "members = [\"crates/a\", crates/b]\n",
                "[workspace.package]\n",
                "rust-version = \"1.91\"\n",
            ),
        )
        .unwrap();
        let err = verify_workspace_msrv_and_members(root, "malformed").unwrap_err();
        assert!(
            err.contains("unrecognized workspace member entry") && err.contains("crates/b"),
            "unexpected error: {err}"
        );
    }
}
