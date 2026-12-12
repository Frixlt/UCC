// SPDX-License-Identifier: GPL-3.0-or-later

//! Shared helpers for workspace `xtask` release and maintenance automation.

#![forbid(unsafe_code)]

pub mod arch_check;
pub mod maintenance;
pub mod phase3_check;
pub mod release;

use std::ffi::OsString;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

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

#[cfg(unix)]
pub const fn o_nofollow_flag() -> i32 {
    libc::O_NOFOLLOW
}

#[cfg(unix)]
pub const fn o_nonblock_flag() -> i32 {
    libc::O_NONBLOCK
}

/// Generates a unique sibling temporary path in the same directory as `path`.
pub fn unique_temp_path(path: &Path) -> PathBuf {
    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut name = OsString::from(".");
    if let Some(file_name) = path.file_name() {
        name.push(file_name);
    } else {
        name.push("ucc");
    }
    name.push(format!(".tmp.{}.{seq}", std::process::id()));
    path.with_file_name(name)
}

/// Opens an existing regular file with `O_NONBLOCK` (on Unix) so FIFOs cannot hang the caller,
/// and verifies `metadata().is_file()`.
pub fn open_regular_file_nonblock(path: &Path) -> io::Result<(fs::File, fs::Metadata)> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(o_nonblock_flag());
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("not a regular file: {}", path.display()),
        ));
    }
    Ok((file, meta))
}

/// Opens an existing regular file with `O_NOFOLLOW | O_NONBLOCK` (on Unix) so symlinks and
/// FIFOs cannot cause TOCTOU races or hangs, and verifies `metadata().is_file()`.
pub fn open_regular_file_nofollow(path: &Path) -> io::Result<(fs::File, fs::Metadata)> {
    #[cfg(not(unix))]
    {
        let lmeta = fs::symlink_metadata(path)?;
        if lmeta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("symlink is forbidden: {}", path.display()),
            ));
        }
    }
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(o_nofollow_flag() | o_nonblock_flag());
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("not a regular file: {}", path.display()),
        ));
    }
    Ok((file, meta))
}

/// Maximum regular text file size (32 MiB) accepted by [`read_regular_to_string_nofollow`].
pub const MAX_REGULAR_TEXT_BYTES: u64 = 32 * 1024 * 1024;

/// Opens an existing regular file with `O_NOFOLLOW | O_NONBLOCK` (on Unix) so symlinks and
/// FIFOs cannot cause TOCTOU races or hangs, verifies `metadata().is_file()` and a
/// `MAX_REGULAR_TEXT_BYTES` upper bound, and reads it into a UTF-8 `String`.
pub fn read_regular_to_string_nofollow(path: &Path) -> io::Result<String> {
    let (file, meta) = open_regular_file_nofollow(path)?;
    if meta.len() > MAX_REGULAR_TEXT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "regular file exceeds {} byte limit ({} bytes): {}",
                MAX_REGULAR_TEXT_BYTES,
                meta.len(),
                path.display()
            ),
        ));
    }
    let mut bytes = Vec::with_capacity(meta.len().min(64 * 1024) as usize);
    io::Read::read_to_end(
        &mut io::Read::take(file, MAX_REGULAR_TEXT_BYTES + 1),
        &mut bytes,
    )?;
    if bytes.len() as u64 > MAX_REGULAR_TEXT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "regular file grew past {} byte limit during read: {}",
                MAX_REGULAR_TEXT_BYTES,
                path.display()
            ),
        ));
    }
    String::from_utf8(bytes).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

/// Reads an optional existing regular file with `O_NOFOLLOW | O_NONBLOCK` (on Unix) up to
/// `max_bytes`. Returns `Ok(None)` strictly when the file does not exist (`NotFound`), and
/// fails closed on symlinks, non-regular files (FIFOs/directories), permission errors, or
/// files exceeding `max_bytes`.
pub fn read_optional_regular_bytes_nofollow(
    path: &Path,
    max_bytes: u64,
) -> io::Result<Option<Vec<u8>>> {
    let (file, meta) = match open_regular_file_nofollow(path) {
        Ok(pair) => pair,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if meta.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "regular file exceeds {} byte limit ({} bytes): {}",
                max_bytes,
                meta.len(),
                path.display()
            ),
        ));
    }
    let mut bytes = Vec::with_capacity(meta.len().min(64 * 1024) as usize);
    io::Read::read_to_end(
        &mut io::Read::take(file, max_bytes.saturating_add(1)),
        &mut bytes,
    )?;
    if bytes.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "regular file grew past {} byte limit during read: {}",
                max_bytes,
                path.display()
            ),
        ));
    }
    Ok(Some(bytes))
}

/// Creates a unique sibling temporary file via `create_new(true)` (+ `O_NOFOLLOW` on Unix),
/// retrying with a fresh suffix on `ErrorKind::AlreadyExists`.
pub fn create_unique_temp_file(path: &Path, mode: u32) -> io::Result<(PathBuf, fs::File)> {
    const MAX_ATTEMPTS: usize = 64;
    #[cfg(not(unix))]
    let _ = mode;
    for attempt in 0..MAX_ATTEMPTS {
        let tmp = unique_temp_path(path);
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(mode).custom_flags(o_nofollow_flag());
        }
        match opts.open(&tmp) {
            Ok(file) => return Ok((tmp, file)),
            Err(err)
                if err.kind() == io::ErrorKind::AlreadyExists && attempt + 1 < MAX_ATTEMPTS =>
            {
                continue;
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!("loop returns on final attempt")
}

/// Atomically writes a file via a sibling temporary file (`create_new(true)` + `O_NOFOLLOW`),
/// preserving existing permissions (unless `mode` is explicitly provided), calling `sync_all()`
/// and setting permissions before `fs::rename`, and removing the temporary file on error.
pub fn atomic_write_with<F, T>(path: &Path, mode: Option<u32>, write_fn: F) -> io::Result<T>
where
    F: FnOnce(&mut fs::File) -> io::Result<T>,
{
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }

    #[cfg(unix)]
    let effective_mode: u32 = {
        use std::os::unix::fs::PermissionsExt;
        match mode {
            Some(m) => m & 0o777,
            None => fs::symlink_metadata(path)
                .ok()
                .filter(|m| !m.file_type().is_symlink())
                .map(|m| m.permissions().mode() & 0o777)
                .unwrap_or(0o644),
        }
    };
    #[cfg(not(unix))]
    let effective_mode: u32 = {
        let _ = mode;
        0o644
    };

    struct TempFileGuard(Option<PathBuf>);
    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            if let Some(p) = self.0.take() {
                let _ = fs::remove_file(p);
            }
        }
    }

    // Declare `guard` before `file` so on unwind `file` drops/closes before `guard` removes `tmp`
    // (required on Windows to avoid ERROR_SHARING_VIOLATION).
    let mut guard = TempFileGuard(None);
    let (tmp, mut file) = create_unique_temp_file(path, effective_mode)?;
    guard.0 = Some(tmp.clone());
    let result = (|| -> io::Result<T> {
        let out = write_fn(&mut file)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(effective_mode))?;
        }
        file.sync_all()?;
        Ok(out)
    })();
    drop(file);
    let out = result?;
    fs::rename(&tmp, path)?;
    guard.0 = None;
    sync_parent_dir(path)?;
    Ok(out)
}

/// Flushes the parent directory of `path` on Unix after an atomic rename so directory entries are
/// durable across crashes. Ignores `EINVAL` (`InvalidInput`) and `EROFS` (`ReadOnlyFilesystem`)
/// for virtual filesystems that do not support directory `fsync`.
pub fn sync_parent_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let dir = fs::File::open(parent)?;
        if let Err(err) = dir.sync_all() {
            if !matches!(
                err.kind(),
                io::ErrorKind::InvalidInput | io::ErrorKind::ReadOnlyFilesystem
            ) {
                return Err(err);
            }
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Atomically writes `data` to `path` via [`atomic_write_with`].
pub fn atomic_write_bytes(path: &Path, data: &[u8], mode: Option<u32>) -> io::Result<()> {
    atomic_write_with(path, mode, |file| file.write_all(data))
}

/// Atomically creates or replaces a symlink at `link` pointing to `target` via a unique sibling
/// temporary symlink (retrying up to 64 times on `ErrorKind::AlreadyExists`) and `fs::rename`.
#[cfg(unix)]
pub fn atomic_symlink(target: impl AsRef<Path>, link: &Path) -> io::Result<()> {
    const MAX_ATTEMPTS: usize = 64;
    if let Some(parent) = link.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let target = target.as_ref();
    for attempt in 0..MAX_ATTEMPTS {
        let tmp = unique_temp_path(link);
        match std::os::unix::fs::symlink(target, &tmp) {
            Ok(()) => {
                if let Err(err) = fs::rename(&tmp, link) {
                    let _ = fs::remove_file(&tmp);
                    return Err(err);
                }
                sync_parent_dir(link)?;
                return Ok(());
            }
            Err(err)
                if err.kind() == io::ErrorKind::AlreadyExists && attempt + 1 < MAX_ATTEMPTS =>
            {
                continue;
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!("loop returns on final attempt")
}

/// Parsed version metadata from `CMakeLists.txt`'s `project(... VERSION ...)` and
/// `set(UCC_PRERELEASE ...)` declarations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CmakeVersionInfo {
    /// Version value immediately following `VERSION` inside `project(...)`.
    pub base: String,
    /// Byte span `(start, end)` of `base` in the source string (inner slice if quoted).
    pub base_span: (usize, usize),
    /// Byte index of the closing `)` of the `project(...)` call.
    pub project_close_paren: usize,
    /// Optional non-empty prerelease string from `set(UCC_PRERELEASE ...)`.
    pub prerelease: Option<String>,
    /// Optional byte span `(start, end_exclusive)` of the `set(UCC_PRERELEASE ...)` call.
    pub prerelease_stmt_span: Option<(usize, usize)>,
}

struct CmakeToken<'a> {
    raw: &'a str,
    inner_span: (usize, usize),
    is_quoted: bool,
}

struct CmakeBracket {
    inner_start: usize,
    inner_end: usize,
    next_pos: usize,
    closed: bool,
}

/// Matches a CMake bracket block (`[[...]]`, `[=[...]=]`, ...) starting at `start`.
///
/// Returns `None` if `bytes[start..]` does not begin with `[=*[`.
fn scan_cmake_bracket(bytes: &[u8], start: usize) -> Option<CmakeBracket> {
    let len = bytes.len();
    if start >= len || bytes[start] != b'[' {
        return None;
    }
    let mut eq_count = 0usize;
    let mut j = start + 1;
    while j < len && bytes[j] == b'=' {
        eq_count += 1;
        j += 1;
    }
    if j >= len || bytes[j] != b'[' {
        return None;
    }
    let inner_start = j + 1;
    let mut i = inner_start;
    while i < len {
        if bytes[i] == b']' {
            let mut k = i + 1;
            let mut matched_eq = 0usize;
            while k < len && matched_eq < eq_count && bytes[k] == b'=' {
                matched_eq += 1;
                k += 1;
            }
            if matched_eq == eq_count && k < len && bytes[k] == b']' {
                return Some(CmakeBracket {
                    inner_start,
                    inner_end: i,
                    next_pos: k + 1,
                    closed: true,
                });
            }
        }
        i += 1;
    }
    Some(CmakeBracket {
        inner_start,
        inner_end: len,
        next_pos: len,
        closed: false,
    })
}

/// Advances `i` past a CMake line (`# ...`) or bracket (`#[[...]]`, `#[=[...]=]`) comment.
fn skip_cmake_comment(bytes: &[u8], mut i: usize) -> usize {
    let len = bytes.len();
    debug_assert!(i < len && bytes[i] == b'#');
    i += 1;
    if let Some(bracket) = scan_cmake_bracket(bytes, i) {
        return bracket.next_pos;
    }
    while i < len && bytes[i] != b'\n' {
        i += 1;
    }
    i
}

/// Shared CMake lexer for `project(... VERSION ...)` and `set(UCC_PRERELEASE ...)`.
///
/// Properly tracks double-quoted strings (`"` and `\"` / `\\` escapes), bracket arguments
/// (`[[...]]` / `[=[...]=]`), `#` line and `#[[...]]` / `#[=[...]=]` bracket comments outside
/// quotes, nested parentheses depth, and multi-line arguments such as `VERSION\n  1.2.0`.
pub fn scan_cmake_version(content: &str) -> Result<CmakeVersionInfo, String> {
    let bytes = content.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    let mut base: Option<(String, (usize, usize))> = None;
    let mut project_close_paren: Option<usize> = None;
    let mut prerelease: Option<String> = None;
    let mut prerelease_stmt_span: Option<(usize, usize)> = None;

    while i < len {
        // Skip whitespace and `# ...` comments outside commands.
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if bytes[i] == b'#' {
            i = skip_cmake_comment(bytes, i);
            continue;
        }
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let cmd_start = i;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let cmd_name = &content[cmd_start..i];
            while i < len && (bytes[i] == b' ' || bytes[i] == b'\t') {
                i += 1;
            }
            if i < len && bytes[i] == b'(' {
                i += 1; // consume '('
                let mut depth = 1usize;
                let mut tokens: Vec<CmakeToken<'_>> = Vec::new();
                let mut close_idx: Option<usize> = None;

                while i < len && depth > 0 {
                    let b = bytes[i];
                    if b.is_ascii_whitespace() {
                        i += 1;
                        continue;
                    }
                    if b == b'#' {
                        i = skip_cmake_comment(bytes, i);
                        continue;
                    }
                    if b == b'(' {
                        depth += 1;
                        i += 1;
                        continue;
                    }
                    if b == b')' {
                        depth -= 1;
                        if depth == 0 {
                            close_idx = Some(i);
                        }
                        i += 1;
                        continue;
                    }
                    if b == b'"' {
                        let inner_start = i + 1;
                        i += 1;
                        let mut escaped = false;
                        let mut closed = false;
                        while i < len {
                            let c = bytes[i];
                            if escaped {
                                escaped = false;
                                i += 1;
                            } else if c == b'\\' {
                                escaped = true;
                                i += 1;
                            } else if c == b'"' {
                                let inner_end = i;
                                i += 1;
                                closed = true;
                                if depth == 1 {
                                    tokens.push(CmakeToken {
                                        raw: &content[inner_start..inner_end],
                                        inner_span: (inner_start, inner_end),
                                        is_quoted: true,
                                    });
                                }
                                break;
                            } else {
                                i += 1;
                            }
                        }
                        if !closed {
                            break;
                        }
                        continue;
                    }
                    if b == b'[' {
                        if let Some(bracket) = scan_cmake_bracket(bytes, i) {
                            i = bracket.next_pos;
                            if !bracket.closed {
                                break;
                            }
                            if depth == 1 {
                                tokens.push(CmakeToken {
                                    raw: &content[bracket.inner_start..bracket.inner_end],
                                    inner_span: (bracket.inner_start, bracket.inner_end),
                                    is_quoted: true,
                                });
                            }
                            continue;
                        }
                    }
                    // Unquoted argument token.
                    let tok_start = i;
                    let mut escaped = false;
                    while i < len {
                        let c = bytes[i];
                        if escaped {
                            escaped = false;
                            i += 1;
                        } else if c == b'\\' {
                            escaped = true;
                            i += 1;
                        } else if c.is_ascii_whitespace()
                            || c == b'#'
                            || c == b'('
                            || c == b')'
                            || c == b'"'
                        {
                            break;
                        } else {
                            i += 1;
                        }
                    }
                    let tok_end = i;
                    if depth == 1 && tok_start < tok_end {
                        tokens.push(CmakeToken {
                            raw: &content[tok_start..tok_end],
                            inner_span: (tok_start, tok_end),
                            is_quoted: false,
                        });
                    }
                }

                let Some(close_paren) = close_idx else {
                    continue;
                };

                if base.is_none() && cmd_name.eq_ignore_ascii_case("project") {
                    for pair in tokens.windows(2) {
                        if !pair[0].is_quoted && pair[0].raw == "VERSION" {
                            let trimmed = pair[1].raw.trim();
                            if !trimmed.is_empty() {
                                base = Some((trimmed.to_string(), pair[1].inner_span));
                                project_close_paren = Some(close_paren);
                                break;
                            }
                        }
                    }
                } else if prerelease_stmt_span.is_none() && cmd_name.eq_ignore_ascii_case("set") {
                    if let Some(first) = tokens.first() {
                        if !first.is_quoted && first.raw == "UCC_PRERELEASE" {
                            prerelease_stmt_span = Some((cmd_start, close_paren + 1));
                            if let Some(val_tok) = tokens.get(1) {
                                let val = val_tok.raw.trim();
                                if !val.is_empty() {
                                    prerelease = Some(val.to_string());
                                }
                            }
                        }
                    }
                }
                continue;
            }
            continue;
        }
        i += 1;
    }

    let (base, base_span) =
        base.ok_or_else(|| "Missing project(ucc VERSION ...) in CMakeLists.txt".to_string())?;
    let project_close_paren = project_close_paren
        .ok_or_else(|| "Missing closing ')' for project(...) in CMakeLists.txt".to_string())?;

    Ok(CmakeVersionInfo {
        base,
        base_span,
        project_close_paren,
        prerelease,
        prerelease_stmt_span,
    })
}

/// Strips an inline `# ...` TOML comment while respecting single- and triple-quoted strings.
pub fn strip_toml_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if let Some(next_i) = skip_toml_string(line, i) {
            i = next_i;
            continue;
        }
        if bytes[i] == b'#' {
            return &line[..i];
        }
        i += 1;
    }
    line
}

/// Stateful TOML line scanner that tracks `"""..."""` and `'''...'''` multiline
/// strings across lines and strips `# ...` comments outside strings.
#[derive(Default, Debug, Clone)]
pub struct TomlLineScanner {
    in_ml_dq: bool,
    in_ml_sq: bool,
}

impl TomlLineScanner {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Processes a single TOML line, returning only the active TOML code outside
    /// multiline-string bodies and comments.
    pub fn strip_line(&mut self, line: &str) -> String {
        let bytes = line.as_bytes();
        let len = bytes.len();
        let mut out = String::with_capacity(len);
        let mut i = 0usize;
        let mut in_dq = false;
        let mut in_sq = false;
        let mut ml_open_pos: Option<usize> = None;

        while i < len {
            if self.in_ml_dq {
                if bytes[i] == b'\\' && i + 1 < len {
                    let next_ch = line[i + 1..].chars().next().unwrap_or('\0');
                    i += 1 + next_ch.len_utf8();
                    continue;
                }
                if i + 2 < len && bytes[i] == b'"' && bytes[i + 1] == b'"' && bytes[i + 2] == b'"' {
                    i += 3;
                    // Consume up to 2 extra quotes belonging to the closing delimiter.
                    let mut extra = 0usize;
                    while extra < 2 && i < len && bytes[i] == b'"' {
                        i += 1;
                        extra += 1;
                    }
                    self.in_ml_dq = false;
                    if let Some(open_pos) = ml_open_pos.take() {
                        out.push_str(&line[open_pos..i]);
                    } else {
                        out.push_str("\"\"");
                    }
                    continue;
                }
                let ch = line[i..].chars().next().unwrap_or('\0');
                i += ch.len_utf8();
                continue;
            }
            if self.in_ml_sq {
                if i + 2 < len
                    && bytes[i] == b'\''
                    && bytes[i + 1] == b'\''
                    && bytes[i + 2] == b'\''
                {
                    i += 3;
                    let mut extra = 0usize;
                    while extra < 2 && i < len && bytes[i] == b'\'' {
                        i += 1;
                        extra += 1;
                    }
                    self.in_ml_sq = false;
                    if let Some(open_pos) = ml_open_pos.take() {
                        out.push_str(&line[open_pos..i]);
                    } else {
                        out.push_str("''");
                    }
                    continue;
                }
                let ch = line[i..].chars().next().unwrap_or('\0');
                i += ch.len_utf8();
                continue;
            }
            if in_dq {
                let start = i;
                if bytes[i] == b'\\' && i + 1 < len {
                    let next_ch = line[i + 1..].chars().next().unwrap_or('\0');
                    i += 1 + next_ch.len_utf8();
                    out.push_str(&line[start..i]);
                    continue;
                }
                let ch = line[i..].chars().next().unwrap_or('\0');
                let ch_len = ch.len_utf8();
                out.push(ch);
                i += ch_len;
                if ch == '"' {
                    in_dq = false;
                }
                continue;
            }
            if in_sq {
                let ch = line[i..].chars().next().unwrap_or('\0');
                let ch_len = ch.len_utf8();
                out.push(ch);
                i += ch_len;
                if ch == '\'' {
                    in_sq = false;
                }
                continue;
            }
            if bytes[i] == b'#' {
                break;
            }
            if i + 2 < len && bytes[i] == b'"' && bytes[i + 1] == b'"' && bytes[i + 2] == b'"' {
                self.in_ml_dq = true;
                ml_open_pos = Some(i);
                i += 3;
                continue;
            }
            if i + 2 < len && bytes[i] == b'\'' && bytes[i + 1] == b'\'' && bytes[i + 2] == b'\'' {
                self.in_ml_sq = true;
                ml_open_pos = Some(i);
                i += 3;
                continue;
            }
            if bytes[i] == b'"' {
                in_dq = true;
                out.push('"');
                i += 1;
                continue;
            }
            if bytes[i] == b'\'' {
                in_sq = true;
                out.push('\'');
                i += 1;
                continue;
            }
            let ch = line[i..].chars().next().unwrap_or('\0');
            out.push(ch);
            i += ch.len_utf8();
        }
        out
    }

    #[must_use]
    pub fn in_multiline_string(&self) -> bool {
        self.in_ml_dq || self.in_ml_sq
    }
}

/// Splits a dotted TOML key path (e.g. `workspace . "package"` or `"rust-version".workspace`)
/// into unquoted segment names.
pub fn split_toml_key_path(raw: &str) -> Vec<String> {
    let mut segs = Vec::new();
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b'.') {
            i += 1;
        }
        if i >= len {
            break;
        }
        if bytes[i] == b'"' {
            i += 1;
            let mut seg = String::new();
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    let next_ch = raw[i + 1..].chars().next().unwrap_or('\0');
                    seg.push(next_ch);
                    i += 1 + next_ch.len_utf8();
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    let ch = raw[i..].chars().next().unwrap_or('\0');
                    seg.push(ch);
                    i += ch.len_utf8();
                }
            }
            segs.push(seg);
        } else if bytes[i] == b'\'' {
            i += 1;
            let start = i;
            while i < len && bytes[i] != b'\'' {
                i += 1;
            }
            segs.push(raw[start..i].to_string());
            if i < len {
                i += 1;
            }
        } else {
            let start = i;
            while i < len && bytes[i] != b'.' && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            segs.push(raw[start..i].to_string());
        }
    }
    segs
}

/// Parses a standard TOML `[table.header]` (or `[[array.of.tables]]`) line into
/// normalized key segments, tolerating arbitrary whitespace around brackets and dots.
pub fn parse_toml_table_header(trimmed: &str) -> Option<(Vec<String>, bool)> {
    if let Some(inner) = trimmed
        .strip_prefix("[[")
        .and_then(|s| s.strip_suffix("]]"))
    {
        let segs = split_toml_key_path(inner);
        return (!segs.is_empty()).then_some((segs, true));
    }
    if let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        let segs = split_toml_key_path(inner);
        return (!segs.is_empty()).then_some((segs, false));
    }
    None
}

fn skip_toml_string(s: &str, i: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let len = bytes.len();
    if i >= len {
        return None;
    }
    if i + 2 < len && bytes[i] == b'"' && bytes[i + 1] == b'"' && bytes[i + 2] == b'"' {
        let mut j = i + 3;
        while j < len {
            if bytes[j] == b'\\' && j + 1 < len {
                let next_ch = s[j + 1..].chars().next().unwrap_or('\0');
                j += 1 + next_ch.len_utf8();
                continue;
            }
            if j + 2 < len && bytes[j] == b'"' && bytes[j + 1] == b'"' && bytes[j + 2] == b'"' {
                j += 3;
                let mut extra = 0usize;
                while extra < 2 && j < len && bytes[j] == b'"' {
                    j += 1;
                    extra += 1;
                }
                return Some(j);
            }
            let ch = s[j..].chars().next().unwrap_or('\0');
            j += ch.len_utf8();
        }
        return Some(len);
    }
    if i + 2 < len && bytes[i] == b'\'' && bytes[i + 1] == b'\'' && bytes[i + 2] == b'\'' {
        let mut j = i + 3;
        while j < len {
            if j + 2 < len && bytes[j] == b'\'' && bytes[j + 1] == b'\'' && bytes[j + 2] == b'\'' {
                j += 3;
                let mut extra = 0usize;
                while extra < 2 && j < len && bytes[j] == b'\'' {
                    j += 1;
                    extra += 1;
                }
                return Some(j);
            }
            let ch = s[j..].chars().next().unwrap_or('\0');
            j += ch.len_utf8();
        }
        return Some(len);
    }
    if bytes[i] == b'"' {
        let mut j = i + 1;
        while j < len {
            if bytes[j] == b'\\' && j + 1 < len {
                let next_ch = s[j + 1..].chars().next().unwrap_or('\0');
                j += 1 + next_ch.len_utf8();
                continue;
            }
            if bytes[j] == b'"' {
                return Some(j + 1);
            }
            let ch = s[j..].chars().next().unwrap_or('\0');
            j += ch.len_utf8();
        }
        return Some(len);
    }
    if bytes[i] == b'\'' {
        let mut j = i + 1;
        while j < len {
            if bytes[j] == b'\'' {
                return Some(j + 1);
            }
            let ch = s[j..].chars().next().unwrap_or('\0');
            j += ch.len_utf8();
        }
        return Some(len);
    }
    None
}

fn toml_bracket_brace_deltas(s: &str) -> (isize, isize) {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut b_delta = 0isize;
    let mut brace_delta = 0isize;
    while i < bytes.len() {
        if let Some(next_i) = skip_toml_string(s, i) {
            i = next_i;
            continue;
        }
        match bytes[i] {
            b'[' => b_delta += 1,
            b']' => b_delta -= 1,
            b'{' => brace_delta += 1,
            b'}' => brace_delta -= 1,
            _ => {}
        }
        i += 1;
    }
    (b_delta, brace_delta)
}

fn split_once_eq_outside_quotes(s: &str) -> Option<(&str, &str)> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if let Some(next_i) = skip_toml_string(s, i) {
            i = next_i;
            continue;
        }
        if bytes[i] == b'=' {
            return Some((&s[..i], &s[i + 1..]));
        }
        i += 1;
    }
    None
}

#[cfg(test)]
fn glob_match_segment(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn expand_workspace_member_glob(
    workspace_root: &std::path::Path,
    pattern: &str,
    label: &str,
) -> Result<Vec<String>, String> {
    let parts: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let mut dirs: Vec<std::path::PathBuf> = Vec::new();
    crate::arch_check::expand_workspace_member_pattern(workspace_root, &parts, &mut dirs)
        .map_err(|e| format!("{label} failed to expand workspace member glob `{pattern}`: {e}"))?;
    let mut matched: Vec<String> = Vec::new();
    for dir in dirs {
        let rel = dir.strip_prefix(workspace_root).map_err(|_| {
            format!(
                "{label} workspace member glob `{pattern}` escaped workspace root: {}",
                dir.display()
            )
        })?;
        let rel_str = rel
            .components()
            .filter_map(|c| match c {
                std::path::Component::Normal(s) => s.to_str(),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("/");
        if !rel_str.is_empty() && !matched.contains(&rel_str) {
            matched.push(rel_str);
        }
    }
    matched.sort();
    if matched.is_empty() {
        return Err(format!(
            "{label} workspace member glob `{pattern}` matched no crates"
        ));
    }
    Ok(matched)
}

/// Verifies that `<workspace_root>/Cargo.toml` declares a workspace `rust-version >= 1.89`,
/// discovers every member listed in `[workspace] members = [...]`, and confirms each member's
/// `Cargo.toml` inherits `rust-version.workspace = true` inside `[package]`.
///
/// Returns `((major, minor, patch), discovered_members)` on success (defaulting `patch` to `0`
/// when omitted).
pub type MsrvVersion = (u32, u32, u32);

fn find_closing_bracket_outside_quotes(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if let Some(next_i) = skip_toml_string(s, i) {
            i = next_i;
            continue;
        }
        if bytes[i] == b']' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn split_commas_outside_quotes(s: &str) -> Vec<&str> {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if let Some(next_i) = skip_toml_string(s, i) {
            i = next_i;
            continue;
        }
        if bytes[i] == b',' {
            out.push(&s[start..i]);
            start = i + 1;
        }
        i += 1;
    }
    out.push(&s[start..]);
    out
}

pub fn verify_workspace_msrv_and_members(
    workspace_root: &std::path::Path,
    label: &str,
) -> Result<(MsrvVersion, Vec<String>), String> {
    let root_cargo = read_regular_to_string_nofollow(&workspace_root.join("Cargo.toml"))
        .map_err(|e| format!("{label} Cargo.toml must exist: {e}"))?;

    let mut scanner = TomlLineScanner::new();
    let mut section: Vec<String> = Vec::new();
    let mut ver_str: Option<String> = None;
    let mut found_members = false;
    let mut in_members = false;
    let mut members_closed = false;
    let mut members_buf = String::new();
    let mut found_exclude = false;
    let mut in_exclude = false;
    let mut exclude_closed = false;
    let mut exclude_buf = String::new();
    let mut open_brackets = 0isize;
    let mut open_braces = 0isize;

    for raw_line in root_cargo.lines() {
        let stripped = scanner.strip_line(raw_line);
        let code = stripped.trim();
        if code.is_empty() {
            continue;
        }
        if in_members {
            if let Some(close_idx) = find_closing_bracket_outside_quotes(code) {
                members_buf.push_str(&code[..close_idx]);
                in_members = false;
                members_closed = true;
            } else {
                members_buf.push_str(code);
                members_buf.push('\n');
            }
            continue;
        }
        if in_exclude {
            if let Some(close_idx) = find_closing_bracket_outside_quotes(code) {
                exclude_buf.push_str(&code[..close_idx]);
                in_exclude = false;
                exclude_closed = true;
            } else {
                exclude_buf.push_str(code);
                exclude_buf.push('\n');
            }
            continue;
        }
        if open_brackets > 0 || open_braces > 0 {
            let (bd, brd) = toml_bracket_brace_deltas(code);
            open_brackets = (open_brackets + bd).max(0);
            open_braces = (open_braces + brd).max(0);
            continue;
        }
        if code.starts_with('[') && code.ends_with(']') {
            section = parse_toml_table_header(code)
                .map(|(hdr_segs, _)| hdr_segs)
                .unwrap_or_else(|| vec!["[invalid]".to_string()]);
            continue;
        }
        let (bd, brd) = toml_bracket_brace_deltas(code);
        if let Some((raw_k, raw_v)) = split_once_eq_outside_quotes(code) {
            let k_segs = split_toml_key_path(raw_k);
            if k_segs.is_empty() {
                open_brackets = (open_brackets + bd).max(0);
                open_braces = (open_braces + brd).max(0);
                continue;
            }
            let mut full_segs = section.clone();
            full_segs.extend(k_segs);
            let seg_refs: Vec<&str> = full_segs.iter().map(String::as_str).collect();
            let val = raw_v.trim();
            if seg_refs.as_slice() == ["workspace", "package", "rust-version"] && ver_str.is_none()
            {
                let unquoted =
                    if let Some(inner) = val.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
                        (!inner.is_empty() && !inner.contains('"')).then_some(inner)
                    } else if let Some(inner) =
                        val.strip_prefix('\'').and_then(|s| s.strip_suffix('\''))
                    {
                        (!inner.is_empty() && !inner.contains('\'')).then_some(inner)
                    } else {
                        None
                    }
                    .ok_or_else(|| format!("{label} rust-version must be a quoted string"))?;
                ver_str = Some(unquoted.to_string());
                continue;
            }
            if seg_refs.as_slice() == ["workspace", "members"] && !found_members {
                if let Some(after_bracket) = val.strip_prefix('[') {
                    found_members = true;
                    in_members = true;
                    if let Some(close_idx) = find_closing_bracket_outside_quotes(after_bracket) {
                        members_buf.push_str(&after_bracket[..close_idx]);
                        in_members = false;
                        members_closed = true;
                    } else {
                        members_buf.push_str(after_bracket);
                        members_buf.push('\n');
                    }
                    continue;
                }
            }
            if seg_refs.as_slice() == ["workspace", "exclude"] && !found_exclude {
                if let Some(after_bracket) = val.strip_prefix('[') {
                    found_exclude = true;
                    in_exclude = true;
                    if let Some(close_idx) = find_closing_bracket_outside_quotes(after_bracket) {
                        exclude_buf.push_str(&after_bracket[..close_idx]);
                        in_exclude = false;
                        exclude_closed = true;
                    } else {
                        exclude_buf.push_str(after_bracket);
                        exclude_buf.push('\n');
                    }
                    continue;
                }
                return Err(format!(
                    "{label} Cargo.toml [workspace] exclude must be an array ([...])"
                ));
            }
        }
        open_brackets = bd.max(0);
        open_braces = brd.max(0);
    }

    let ver_str = ver_str.ok_or_else(|| {
        format!("{label} Cargo.toml [workspace.package] must declare rust-version")
    })?;
    let parts: Vec<&str> = ver_str.split('.').collect();
    if !(2..=3).contains(&parts.len()) {
        return Err(format!(
            "{label} workspace rust-version ({ver_str}) is not a valid MSRV (expected MAJOR.MINOR[.PATCH])"
        ));
    }
    let parse_msrv_part = |part: &str, name: &str| -> Result<u32, String> {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!(
                "{label} workspace rust-version ({ver_str}) has invalid {name} version"
            ));
        }
        part.parse::<u32>().map_err(|_| {
            format!("{label} workspace rust-version ({ver_str}) has invalid {name} version")
        })
    };
    let major = parse_msrv_part(parts[0], "major")?;
    let minor = parse_msrv_part(parts[1], "minor")?;
    let patch = match parts.get(2) {
        Some(p) => parse_msrv_part(p, "patch")?,
        None => 0,
    };
    if (major, minor, patch) < (1, 89, 0) {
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
    let mut raw_members = Vec::new();
    for item in split_commas_outside_quotes(&members_buf) {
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
            Some(member) => raw_members.push(member),
            None => {
                return Err(format!(
                    "{label} unrecognized workspace member entry in members = [...]: {trimmed}"
                ));
            }
        }
    }
    if raw_members.is_empty() {
        return Err(format!(
            "{label} workspace members = [...] must list workspace crates"
        ));
    }

    let mut excluded_dirs: Vec<std::path::PathBuf> = Vec::new();
    if found_exclude {
        if !exclude_closed {
            return Err(format!(
                "{label} closing bracket for workspace exclude missing"
            ));
        }
        for item in split_commas_outside_quotes(&exclude_buf) {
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
            let Some(ex_entry) = parsed else {
                return Err(format!(
                    "{label} unrecognized workspace exclude entry in exclude = [...]: {trimmed}"
                ));
            };
            let rel = std::path::Path::new(&ex_entry);
            if ex_entry.is_empty()
                || rel.is_absolute()
                || rel.components().any(|c| {
                    matches!(
                        c,
                        std::path::Component::ParentDir
                            | std::path::Component::RootDir
                            | std::path::Component::Prefix(_)
                    )
                })
            {
                return Err(format!(
                    "{label} workspace exclude path must be relative inside workspace: {ex_entry}"
                ));
            }
            if ex_entry.contains('*') || ex_entry.contains('?') || ex_entry.contains('[') {
                let segments: Vec<&str> = ex_entry
                    .split('/')
                    .filter(|seg| !seg.is_empty() && *seg != ".")
                    .collect();
                crate::arch_check::expand_workspace_exclude_pattern(
                    workspace_root,
                    &segments,
                    &mut excluded_dirs,
                )?;
            } else {
                let mut ex_path = workspace_root.to_path_buf();
                for comp in rel.components() {
                    if let std::path::Component::Normal(seg) = comp {
                        ex_path.push(seg);
                    }
                }
                excluded_dirs.push(ex_path);
            }
        }
    }

    let mut members = Vec::new();
    let mut seen_members = std::collections::BTreeSet::new();
    for entry in &raw_members {
        let rel = std::path::Path::new(entry);
        if entry.is_empty()
            || rel.is_absolute()
            || rel.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::ParentDir
                        | std::path::Component::RootDir
                        | std::path::Component::Prefix(_)
                )
            })
        {
            return Err(format!(
                "{label} workspace member path must be relative inside workspace: {entry}"
            ));
        }
        if entry.contains('*') || entry.contains('?') || entry.contains('[') {
            for expanded in expand_workspace_member_glob(workspace_root, entry, label)? {
                let member_path = workspace_root.join(&expanded);
                let is_excluded = excluded_dirs
                    .iter()
                    .any(|ex| member_path == *ex || member_path.starts_with(ex));
                if !is_excluded && seen_members.insert(expanded.clone()) {
                    members.push(expanded);
                }
            }
        } else {
            let norm_parts: Vec<String> = rel
                .components()
                .filter_map(|c| match c {
                    std::path::Component::Normal(seg) => Some(seg.to_string_lossy().into_owned()),
                    _ => None,
                })
                .collect();
            let normalized = if norm_parts.is_empty() {
                ".".to_string()
            } else {
                norm_parts.join("/")
            };
            if seen_members.insert(normalized.clone()) {
                members.push(normalized);
            }
        }
    }
    if members.is_empty() {
        return Err(format!(
            "{label} workspace members = [...] resolved to zero crates after applying exclude"
        ));
    }

    for unquoted in &members {
        let rel = std::path::Path::new(unquoted);
        let mut walk = workspace_root.to_path_buf();
        for comp in rel.components() {
            if let std::path::Component::Normal(seg) = comp {
                walk.push(seg);
                let meta = std::fs::symlink_metadata(&walk).map_err(|e| {
                    format!(
                        "{label} failed to inspect workspace member path {}: {e}",
                        walk.display()
                    )
                })?;
                if meta.file_type().is_symlink() {
                    return Err(format!(
                        "{label} refuses symlinked workspace member directory component: {}",
                        walk.display()
                    ));
                }
            }
        }
        let manifest = walk.join("Cargo.toml");
        let content = read_regular_to_string_nofollow(&manifest)
            .map_err(|e| format!("Failed to read {}: {e}", manifest.display()))?;
        let mut m_scanner = TomlLineScanner::new();
        let mut m_section: Vec<String> = Vec::new();
        let mut inherits_msrv = false;
        let mut pending_stmt = String::new();
        let mut m_brackets = 0isize;
        let mut m_braces = 0isize;

        let check_member_stmt = |stmt: &str, m_section: &[String]| -> bool {
            if let Some((raw_k, raw_v)) = split_once_eq_outside_quotes(stmt) {
                let k_segs = split_toml_key_path(raw_k);
                if k_segs.is_empty() {
                    return false;
                }
                let mut full_segs = m_section.to_vec();
                full_segs.extend(k_segs);
                let seg_refs: Vec<&str> = full_segs.iter().map(String::as_str).collect();
                let v = raw_v.trim();
                if seg_refs.as_slice() == ["package", "rust-version", "workspace"] && v == "true" {
                    return true;
                }
                if seg_refs.as_slice() == ["package", "rust-version"] {
                    if let Some(inner) = v.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                        return split_commas_outside_quotes(inner).into_iter().any(|kv| {
                            split_once_eq_outside_quotes(kv).is_some_and(|(ek, ev)| {
                                let k_segs = split_toml_key_path(ek);
                                k_segs.len() == 1 && k_segs[0] == "workspace" && ev.trim() == "true"
                            })
                        });
                    }
                }
            }
            false
        };

        for raw_line in content.lines() {
            let stripped = m_scanner.strip_line(raw_line);
            let code = stripped.trim();
            if code.is_empty() {
                continue;
            }
            if m_brackets > 0 || m_braces > 0 {
                pending_stmt.push(' ');
                pending_stmt.push_str(code);
                let (bd, brd) = toml_bracket_brace_deltas(code);
                m_brackets += bd;
                m_braces += brd;
                if m_brackets <= 0 && m_braces <= 0 {
                    if check_member_stmt(&pending_stmt, &m_section) {
                        inherits_msrv = true;
                        break;
                    }
                    pending_stmt.clear();
                    m_brackets = 0;
                    m_braces = 0;
                }
                continue;
            }
            if code.starts_with('[') && code.ends_with(']') {
                m_section = parse_toml_table_header(code)
                    .map(|(hdr_segs, _)| hdr_segs)
                    .unwrap_or_else(|| vec!["[invalid]".to_string()]);
                continue;
            }
            let (bd, brd) = toml_bracket_brace_deltas(code);
            if bd > 0 || brd > 0 {
                pending_stmt = code.to_string();
                m_brackets = bd;
                m_braces = brd;
                continue;
            }
            if check_member_stmt(code, &m_section) {
                inherits_msrv = true;
                break;
            }
        }
        if !inherits_msrv {
            return Err(format!(
                "{} must inherit rust-version.workspace = true in [package]",
                manifest.display()
            ));
        }
    }

    Ok(((major, minor, patch), members))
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
            "[package]\nname = \"b\"\nrust-version.workspace=true # inherited without spaces\n",
        )
        .unwrap();

        let (msrv, members) = verify_workspace_msrv_and_members(root, "test").unwrap();
        assert_eq!(msrv, (1, 91, 0));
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
                "rust-version = '1.91.2'\n",
            ),
        )
        .unwrap();
        let (msrv, members) = verify_workspace_msrv_and_members(root, "single-quote").unwrap();
        assert_eq!(msrv, (1, 91, 2));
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

    #[test]
    fn round57_verify_workspace_msrv_rejects_signed_components() {
        let tmp = tempfile::TempDir::new().unwrap();
        let manifest = tmp.path().join("Cargo.toml");
        std::fs::create_dir_all(tmp.path().join("crates/a")).unwrap();
        std::fs::write(
            tmp.path().join("crates/a/Cargo.toml"),
            "[package]\nname = \"a\"\nversion = \"1.2.0\"\nrust-version.workspace = true\n",
        )
        .unwrap();
        std::fs::write(
            &manifest,
            "[workspace]\nmembers = [\"crates/a\"]\n[workspace.package]\nrust-version = \"+1.+89.+0\"\n",
        )
        .unwrap();
        let err = verify_workspace_msrv_and_members(tmp.path(), "root")
            .expect_err("signed MSRV components must be rejected");
        assert!(
            err.contains("invalid major version"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn verify_workspace_msrv_rejects_invalid_msrv_and_wrong_section_inheritance() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("crates/a")).unwrap();
        std::fs::write(
            root.join("crates/a/Cargo.toml"),
            "[package]\nname = \"a\"\nrust-version.workspace = true\n",
        )
        .unwrap();

        for bad_ver in ["abc", "1", "1.91.bad", "1.91.0.1"] {
            std::fs::write(
                root.join("Cargo.toml"),
                format!(
                    "[workspace]\nmembers = [\"crates/a\"]\n[workspace.package]\nrust-version = \"{bad_ver}\"\n"
                ),
            )
            .unwrap();
            assert!(
                verify_workspace_msrv_and_members(root, "bad-msrv").is_err(),
                "expected error for invalid MSRV '{bad_ver}'"
            );
        }

        // Valid MSRV, but member places rust-version.workspace = true under [package.metadata].
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/a\"]\n[workspace.package]\nrust-version = \"1.91\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join("crates/a/Cargo.toml"),
            concat!(
                "[package]\nname = \"a\"\n",
                "[package.metadata]\nrust-version.workspace = true\n",
            ),
        )
        .unwrap();
        let err = verify_workspace_msrv_and_members(root, "wrong-section").unwrap_err();
        assert!(
            err.contains("rust-version.workspace = true"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn scan_cmake_version_handles_quoted_parens_escapes_multiline_and_unquoted_prerelease() {
        let cmake = concat!(
            "# project(fake VERSION 9.9.9)\n",
            "project(ucc\n",
            "  DESCRIPTION \"Uniwill Control Center (UCC) \\\"quoted\\\"\"\n",
            "  VERSION # comment with )\n",
            "    1.2.0\n",
            "  LANGUAGES CXX\n",
            ")\n",
            "set(UCC_PRERELEASE rc-1)\n",
        );
        let info = scan_cmake_version(cmake).unwrap();
        assert_eq!(info.base, "1.2.0");
        assert_eq!(&cmake[info.base_span.0..info.base_span.1], "1.2.0");
        assert_eq!(info.prerelease.as_deref(), Some("rc-1"));
        assert!(info.prerelease_stmt_span.is_some());

        let nested = concat!(
            "project(ucc\n",
            "  DESCRIPTION (nested (parens))\n",
            "  VERSION \"2.3.4\"\n",
            ")\n",
            "set( UCC_PRERELEASE \"beta.2\" )\n",
        );
        let nested_info = scan_cmake_version(nested).unwrap();
        assert_eq!(nested_info.base, "2.3.4");
        assert_eq!(
            &nested[nested_info.base_span.0..nested_info.base_span.1],
            "2.3.4"
        );
        assert_eq!(nested_info.prerelease.as_deref(), Some("beta.2"));
    }

    #[test]
    fn scan_cmake_version_skips_multiline_bracket_comments() {
        let cmake = concat!(
            "#[[\n",
            "project(fake VERSION 0.0.0)\n",
            "set(UCC_PRERELEASE fake-1)\n",
            "]]\n",
            "#[==[\n",
            "  still commented ]] and ]=]\n",
            "  project(fake2 VERSION 9.9.9)\n",
            "]==]\n",
            "project(ucc\n",
            "  #[=[ VERSION 8.8.8\n",
            "     nested ) inside bracket comment\n",
            "  ]=]\n",
            "  VERSION 3.4.5\n",
            ")\n",
            "set(UCC_PRERELEASE \"rc.2\")\n",
        );
        let info = scan_cmake_version(cmake).unwrap();
        assert_eq!(info.base, "3.4.5");
        assert_eq!(&cmake[info.base_span.0..info.base_span.1], "3.4.5");
        assert_eq!(info.prerelease.as_deref(), Some("rc.2"));
    }

    #[test]
    fn scan_cmake_version_handles_bracket_arguments() {
        let cmake = concat!(
            "project(ucc\n",
            "  DESCRIPTION [[Uniwill Control Center ) VERSION 9.9.9]]\n",
            "  HOMEPAGE_URL [=[https://example.invalid/]] ) \"unclosed]=]\n",
            "  VERSION [[1.2.3]]\n",
            ")\n",
            "set(UCC_PRERELEASE [=[rc.4]=])\n",
        );
        let info = scan_cmake_version(cmake).unwrap();
        assert_eq!(info.base, "1.2.3");
        assert_eq!(&cmake[info.base_span.0..info.base_span.1], "1.2.3");
        assert_eq!(info.prerelease.as_deref(), Some("rc.4"));
        assert!(info.prerelease_stmt_span.is_some());
    }

    #[test]
    fn r1_01_read_optional_regular_bytes_nofollow_handles_missing_oversized_and_special_files() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let missing = tmp.path().join("does_not_exist.json");
        assert_eq!(
            read_optional_regular_bytes_nofollow(&missing, 1024).expect("missing returns None"),
            None
        );

        let regular = tmp.path().join("manifest.json");
        fs::write(&regular, b"hello").expect("write regular");
        assert_eq!(
            read_optional_regular_bytes_nofollow(&regular, 1024).expect("regular ok"),
            Some(b"hello".to_vec())
        );

        let oversized_err = read_optional_regular_bytes_nofollow(&regular, 3)
            .expect_err("oversized file must fail closed");
        assert_eq!(oversized_err.kind(), io::ErrorKind::InvalidData);

        #[cfg(unix)]
        {
            let link = tmp.path().join("manifest_link.json");
            std::os::unix::fs::symlink(&regular, &link).expect("symlink");
            assert!(
                read_optional_regular_bytes_nofollow(&link, 1024).is_err(),
                "symlink must fail closed instead of returning None or reading target"
            );

            let fifo = tmp.path().join("manifest.fifo");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .expect("mkfifo");
            assert!(status.success(), "mkfifo failed");
            let fifo_err = read_optional_regular_bytes_nofollow(&fifo, 1024)
                .expect_err("FIFO must fail closed");
            assert_eq!(fifo_err.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn round30_toml_scanner_utf8_escape_triple_quotes_and_glob_literal_after_wildcard() {
        let mut scanner = TomlLineScanner::new();
        let escaped_utf8 = r#"key = "a\é" # comment"#;
        assert_eq!(scanner.strip_line(escaped_utf8), r#"key = "a\é" "#);
        assert_eq!(split_toml_key_path(r#""a\é".b"#), vec!["aé", "b"]);

        let mut scanner2 = TomlLineScanner::new();
        assert_eq!(
            scanner2.strip_line(r#"version = """1.2.0""" # comment"#),
            r#"version = """1.2.0""" "#
        );
        assert!(!scanner2.in_multiline_string());

        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("crates/a/sub")).unwrap();
        fs::write(
            tmp.path().join("crates/a/sub/Cargo.toml"),
            "[package]\nname = \"a-sub\"\nversion = \"1.2.0\"\n",
        )
        .unwrap();
        fs::create_dir_all(tmp.path().join("crates/b")).unwrap();
        let expanded = expand_workspace_member_glob(tmp.path(), "crates/*/sub", "test").unwrap();
        assert_eq!(expanded, vec!["crates/a/sub"]);
    }

    #[test]
    fn round31_toml_triple_quoted_odd_quotes_unicode_glob_and_symlink_manifest() {
        assert_eq!(toml_bracket_brace_deltas(r##"x = """a " [b""""##), (0, 0));
        assert_eq!(
            split_once_eq_outside_quotes(r##"x = """a " = b""""##),
            Some(("x ", r##" """a " = b""""##))
        );
        let arr = r##""""a " ]""", "ok"]"##;
        assert_eq!(
            find_closing_bracket_outside_quotes(arr),
            Some(arr.len() - 1)
        );
        assert_eq!(
            split_commas_outside_quotes(r#"'''a ' , b''', 'c'"#),
            vec![r#"'''a ' , b'''"#, " 'c'"]
        );
        assert!(glob_match_segment("a?b", "aé b".replace(' ', "").as_str()));
        assert!(!glob_match_segment(
            "a?b",
            "aéé b".replace(' ', "").as_str()
        ));

        #[cfg(unix)]
        {
            let tmp = tempfile::tempdir().unwrap();
            fs::create_dir_all(tmp.path().join("crates/sym")).unwrap();
            std::os::unix::fs::symlink(
                tmp.path().join("nonexistent/Cargo.toml"),
                tmp.path().join("crates/sym/Cargo.toml"),
            )
            .unwrap();
            let err = expand_workspace_member_glob(tmp.path(), "crates/*", "test")
                .expect_err("dangling symlink Cargo.toml must fail closed");
            assert!(err.contains("symlink"), "unexpected err: {err}");
        }
    }

    #[test]
    fn round32_strip_toml_comment_respects_triple_quoted_strings() {
        assert_eq!(
            strip_toml_comment(r#"v = """a " # b""" # trailing"#),
            r#"v = """a " # b""" "#
        );
        assert_eq!(
            strip_toml_comment("v = '''a ' # b''' # trailing"),
            "v = '''a ' # b''' "
        );
    }
}
