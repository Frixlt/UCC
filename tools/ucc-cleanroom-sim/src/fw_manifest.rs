// SPDX-License-Identifier: GPL-3.0-or-later
//! Fail-closed parser and validator for `UCC_LOCAL_FW_MANIFEST` (`B5`, `P1-11`).
//!
//! Supports both JSON and TOML-like manifest formats declaring local firmware
//! artifacts (`ec_rom`, `dsdt_aml`, `dsdt_dsl`, `ssdts`) with mandatory `sha256`
//! digests. Enforces strict security boundaries:
//! - Manifest size `<= 256 KiB` and JSON nesting depth `<= 16` (`P1-11`).
//! - Rejects missing/malformed/mismatched SHA-256 digests (fail-closed).
//! - Rejects relative paths, `..` path traversal, and any path (or symlink target)
//!   located inside the git repository (`P1-11` / CI leak-guard boundary).

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

/// Environment variable pointing to the local firmware manifest file.
pub const ENV_UCC_LOCAL_FW_MANIFEST: &str = "UCC_LOCAL_FW_MANIFEST";
/// Maximum manifest size in bytes (`256 KiB`, `P1-11`).
pub const MAX_MANIFEST_BYTES: usize = 256 * 1024;
/// Maximum allowed firmware/ACPI artifact size hashed by [`sha256_file`] (64 MiB).
pub const MAX_ARTIFACT_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum JSON nesting depth (`P1-11`).
pub const MAX_JSON_DEPTH: usize = 16;
pub const MAX_SSDT_COUNT: usize = 64;

/// Single firmware artifact entry inside `UCC_LOCAL_FW_MANIFEST`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirmwareArtifact {
    pub path: PathBuf,
    pub sha256: String,
}

/// Validated `UCC_LOCAL_FW_MANIFEST` structure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalFwManifest {
    pub ec_rom: FirmwareArtifact,
    pub dsdt_aml: FirmwareArtifact,
    pub dsdt_dsl: FirmwareArtifact,
    pub ssdts: Vec<FirmwareArtifact>,
}

/// Fail-closed validation and parsing errors for `UCC_LOCAL_FW_MANIFEST`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestError {
    EnvVarMissing,
    ManifestTooLarge {
        size: usize,
        max_size: usize,
    },
    ParseError(String),
    MissingField(&'static str),
    InvalidSha256Format {
        field: String,
        value: String,
    },
    Sha256Mismatch {
        field: String,
        path: PathBuf,
        expected: String,
        actual: String,
    },
    UnsafeEmptyOrNulPath {
        field: String,
    },
    RelativePath {
        field: String,
        path: PathBuf,
    },
    PathTraversal {
        field: String,
        path: PathBuf,
    },
    PathInsideRepository {
        field: String,
        path: PathBuf,
    },
    NotRegularFile {
        field: String,
        path: PathBuf,
    },
    IoError {
        path: PathBuf,
        message: String,
    },
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EnvVarMissing => {
                write!(
                    f,
                    "environment variable {ENV_UCC_LOCAL_FW_MANIFEST} is not set"
                )
            }
            Self::ManifestTooLarge { size, max_size } => {
                write!(f, "manifest size {size} exceeds limit {max_size} bytes")
            }
            Self::ParseError(msg) => write!(f, "manifest parse error: {msg}"),
            Self::MissingField(field) => write!(f, "missing required manifest field '{field}'"),
            Self::InvalidSha256Format { field, value } => {
                write!(f, "invalid sha256 digest for '{field}': '{value}'")
            }
            Self::Sha256Mismatch {
                field,
                path,
                expected,
                actual,
            } => write!(
                f,
                "sha256 mismatch for '{field}' ({}): expected {expected}, got {actual}",
                path.display()
            ),
            Self::UnsafeEmptyOrNulPath { field } => {
                write!(f, "unsafe empty or NUL path for '{field}'")
            }
            Self::RelativePath { field, path } => {
                write!(
                    f,
                    "relative path not allowed for '{field}': {}",
                    path.display()
                )
            }
            Self::PathTraversal { field, path } => {
                write!(
                    f,
                    "path traversal ('..') forbidden for '{field}': {}",
                    path.display()
                )
            }
            Self::PathInsideRepository { field, path } => {
                write!(
                    f,
                    "firmware path inside git repository is forbidden for '{field}': {}",
                    path.display()
                )
            }
            Self::NotRegularFile { field, path } => {
                write!(
                    f,
                    "artifact '{field}' is not a regular file: {}",
                    path.display()
                )
            }
            Self::IoError { path, message } => {
                write!(f, "I/O error for {}: {message}", path.display())
            }
        }
    }
}

impl std::error::Error for ManifestError {}

impl LocalFwManifest {
    /// Loads and validates the manifest referenced by `UCC_LOCAL_FW_MANIFEST`.
    pub fn load_from_env(repo_root: &Path) -> Result<Self, ManifestError> {
        let raw_path =
            std::env::var_os(ENV_UCC_LOCAL_FW_MANIFEST).ok_or(ManifestError::EnvVarMissing)?;
        let manifest_path = PathBuf::from(raw_path);
        Self::load_from_file(&manifest_path, repo_root)
    }

    /// Loads and validates a manifest file from disk.
    pub fn load_from_file(manifest_path: &Path, repo_root: &Path) -> Result<Self, ManifestError> {
        let canonical_repo = fs::canonicalize(repo_root).map_err(|e| ManifestError::IoError {
            path: repo_root.to_path_buf(),
            message: e.to_string(),
        })?;
        validate_path_lexical("manifest", manifest_path, repo_root)?;
        validate_path_lexical("manifest", manifest_path, &canonical_repo)?;
        for ancestor in manifest_path.ancestors().skip(1) {
            if ancestor.as_os_str().is_empty() {
                continue;
            }
            if let Ok(canonical_anc) = fs::canonicalize(ancestor) {
                if canonical_anc.starts_with(&canonical_repo) {
                    return Err(ManifestError::PathInsideRepository {
                        field: "manifest".to_string(),
                        path: manifest_path.to_path_buf(),
                    });
                }
            }
        }
        let canonical_manifest =
            fs::canonicalize(manifest_path).map_err(|e| ManifestError::IoError {
                path: manifest_path.to_path_buf(),
                message: e.to_string(),
            })?;
        if canonical_manifest.starts_with(&canonical_repo) {
            return Err(ManifestError::PathInsideRepository {
                field: "manifest".to_string(),
                path: canonical_manifest,
            });
        }
        let pre_meta =
            fs::symlink_metadata(&canonical_manifest).map_err(|e| ManifestError::IoError {
                path: canonical_manifest.clone(),
                message: e.to_string(),
            })?;
        if !pre_meta.is_file() {
            return Err(ManifestError::NotRegularFile {
                field: "manifest".to_string(),
                path: canonical_manifest,
            });
        }
        let file =
            open_nofollow_nonblock(&canonical_manifest).map_err(|e| ManifestError::IoError {
                path: manifest_path.to_path_buf(),
                message: e.to_string(),
            })?;
        let meta = file.metadata().map_err(|e| ManifestError::IoError {
            path: canonical_manifest.clone(),
            message: e.to_string(),
        })?;
        if !meta.is_file() {
            return Err(ManifestError::NotRegularFile {
                field: "manifest".to_string(),
                path: canonical_manifest,
            });
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if (meta.dev(), meta.ino()) != (pre_meta.dev(), pre_meta.ino()) {
                return Err(ManifestError::NotRegularFile {
                    field: "manifest".to_string(),
                    path: canonical_manifest,
                });
            }
        }
        let mut raw = Vec::new();
        file.take((MAX_MANIFEST_BYTES + 1) as u64)
            .read_to_end(&mut raw)
            .map_err(|e| ManifestError::IoError {
                path: manifest_path.to_path_buf(),
                message: e.to_string(),
            })?;
        if raw.len() > MAX_MANIFEST_BYTES {
            return Err(ManifestError::ManifestTooLarge {
                size: raw.len(),
                max_size: MAX_MANIFEST_BYTES,
            });
        }
        let content = String::from_utf8(raw).map_err(|e| ManifestError::IoError {
            path: manifest_path.to_path_buf(),
            message: e.to_string(),
        })?;
        Self::parse_and_validate_str(&content, repo_root)
    }

    /// Parses (JSON or TOML-like) and validates all paths and SHA-256 digests.
    pub fn parse_and_validate_str(content: &str, repo_root: &Path) -> Result<Self, ManifestError> {
        let manifest = Self::parse_str(content)?;
        manifest.validate_artifacts_on_disk(repo_root)?;
        Ok(manifest)
    }

    /// Parses a manifest string (JSON if starting with `{`, otherwise TOML-like)
    /// and validates structural/digest format invariants without touching disk.
    pub fn parse_str(content: &str) -> Result<Self, ManifestError> {
        if content.len() > MAX_MANIFEST_BYTES {
            return Err(ManifestError::ManifestTooLarge {
                size: content.len(),
                max_size: MAX_MANIFEST_BYTES,
            });
        }

        let trimmed = content
            .strip_prefix('\u{FEFF}')
            .unwrap_or(content)
            .trim_start();
        let manifest = if trimmed.starts_with('{') {
            parse_json_manifest(trimmed)?
        } else {
            parse_toml_like_manifest(trimmed)?
        };

        manifest.validate_format()?;
        Ok(manifest)
    }

    fn validate_format(&self) -> Result<(), ManifestError> {
        if self.ssdts.len() > MAX_SSDT_COUNT {
            return Err(ManifestError::ParseError(format!(
                "ssdts count {} exceeds safety cap {MAX_SSDT_COUNT}",
                self.ssdts.len()
            )));
        }
        validate_sha256_format("ec_rom", &self.ec_rom.sha256)?;
        validate_sha256_format("dsdt_aml", &self.dsdt_aml.sha256)?;
        validate_sha256_format("dsdt_dsl", &self.dsdt_dsl.sha256)?;
        for (i, ssdt) in self.ssdts.iter().enumerate() {
            validate_sha256_format(&format!("ssdts[{i}]"), &ssdt.sha256)?;
        }
        Ok(())
    }

    /// Validates that every artifact path is safe, outside `repo_root`, exists as a
    /// regular file, and matches its declared SHA-256 digest.
    pub fn validate_on_disk(&self, repo_root: &Path) -> Result<(), ManifestError> {
        self.validate_format()?;
        self.validate_artifacts_on_disk(repo_root)
    }

    fn validate_artifacts_on_disk(&self, repo_root: &Path) -> Result<(), ManifestError> {
        let canonical_repo = fs::canonicalize(repo_root).map_err(|e| ManifestError::IoError {
            path: repo_root.to_path_buf(),
            message: e.to_string(),
        })?;
        validate_artifact("ec_rom", &self.ec_rom, repo_root, &canonical_repo)?;
        validate_artifact("dsdt_aml", &self.dsdt_aml, repo_root, &canonical_repo)?;
        validate_artifact("dsdt_dsl", &self.dsdt_dsl, repo_root, &canonical_repo)?;
        for (i, ssdt) in self.ssdts.iter().enumerate() {
            validate_artifact(&format!("ssdts[{i}]"), ssdt, repo_root, &canonical_repo)?;
        }
        Ok(())
    }
}

fn validate_sha256_format(field: &str, digest: &str) -> Result<(), ManifestError> {
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ManifestError::InvalidSha256Format {
            field: field.to_string(),
            value: digest.to_string(),
        });
    }
    Ok(())
}

fn validate_path_lexical(field: &str, path: &Path, repo_root: &Path) -> Result<(), ManifestError> {
    let raw = path.to_string_lossy();
    if raw.is_empty() || raw.contains('\0') {
        return Err(ManifestError::UnsafeEmptyOrNulPath {
            field: field.to_string(),
        });
    }
    if !path.is_absolute() {
        return Err(ManifestError::RelativePath {
            field: field.to_string(),
            path: path.to_path_buf(),
        });
    }
    for comp in path.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(ManifestError::PathTraversal {
                field: field.to_string(),
                path: path.to_path_buf(),
            });
        }
    }
    if path.starts_with(repo_root) {
        return Err(ManifestError::PathInsideRepository {
            field: field.to_string(),
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

fn validate_artifact(
    field: &str,
    artifact: &FirmwareArtifact,
    repo_root: &Path,
    canonical_repo: &Path,
) -> Result<(), ManifestError> {
    validate_path_lexical(field, &artifact.path, repo_root)?;
    validate_path_lexical(field, &artifact.path, canonical_repo)?;
    for ancestor in artifact.path.ancestors().skip(1) {
        if ancestor.as_os_str().is_empty() {
            continue;
        }
        if let Ok(canonical_anc) = fs::canonicalize(ancestor) {
            if canonical_anc.starts_with(canonical_repo) {
                return Err(ManifestError::PathInsideRepository {
                    field: field.to_string(),
                    path: artifact.path.clone(),
                });
            }
        }
    }

    let canonical_artifact =
        fs::canonicalize(&artifact.path).map_err(|e| ManifestError::IoError {
            path: artifact.path.clone(),
            message: e.to_string(),
        })?;

    if canonical_artifact.starts_with(canonical_repo) {
        return Err(ManifestError::PathInsideRepository {
            field: field.to_string(),
            path: artifact.path.clone(),
        });
    }

    let pre_meta =
        fs::symlink_metadata(&canonical_artifact).map_err(|e| ManifestError::IoError {
            path: artifact.path.clone(),
            message: e.to_string(),
        })?;
    if !pre_meta.is_file() {
        return Err(ManifestError::NotRegularFile {
            field: field.to_string(),
            path: artifact.path.clone(),
        });
    }
    let mut file =
        open_nofollow_nonblock(&canonical_artifact).map_err(|e| ManifestError::IoError {
            path: artifact.path.clone(),
            message: e.to_string(),
        })?;
    let meta = file.metadata().map_err(|e| ManifestError::IoError {
        path: artifact.path.clone(),
        message: e.to_string(),
    })?;
    if !meta.is_file() {
        return Err(ManifestError::NotRegularFile {
            field: field.to_string(),
            path: artifact.path.clone(),
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (meta.dev(), meta.ino()) != (pre_meta.dev(), pre_meta.ino()) {
            return Err(ManifestError::NotRegularFile {
                field: field.to_string(),
                path: artifact.path.clone(),
            });
        }
    }

    let actual = sha256_reader(&mut file, &canonical_artifact)?;
    let expected = artifact.sha256.to_ascii_lowercase();
    if actual != expected {
        return Err(ManifestError::Sha256Mismatch {
            field: field.to_string(),
            path: artifact.path.clone(),
            expected,
            actual,
        });
    }
    Ok(())
}

/// Computes lowercase hex SHA-256 of a byte slice (pure Rust, FIPS 180-4).
#[must_use]
pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize_hex()
}

/// Computes lowercase hex SHA-256 of a file on disk.
pub fn sha256_file(path: &Path) -> Result<String, ManifestError> {
    let pre_meta = fs::symlink_metadata(path).map_err(|e| ManifestError::IoError {
        path: path.to_path_buf(),
        message: e.to_string(),
    })?;
    if !pre_meta.is_file() {
        return Err(ManifestError::NotRegularFile {
            field: "sha256_file".to_string(),
            path: path.to_path_buf(),
        });
    }
    let mut file = open_nofollow_nonblock(path).map_err(|e| ManifestError::IoError {
        path: path.to_path_buf(),
        message: e.to_string(),
    })?;
    let meta = file.metadata().map_err(|e| ManifestError::IoError {
        path: path.to_path_buf(),
        message: e.to_string(),
    })?;
    if !meta.is_file() {
        return Err(ManifestError::NotRegularFile {
            field: "sha256_file".to_string(),
            path: path.to_path_buf(),
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (meta.dev(), meta.ino()) != (pre_meta.dev(), pre_meta.ino()) {
            return Err(ManifestError::NotRegularFile {
                field: "sha256_file".to_string(),
                path: path.to_path_buf(),
            });
        }
    }
    sha256_reader(&mut file, path)
}

#[cfg(unix)]
#[doc(hidden)]
pub const fn unix_nofollow_nonblock_flags() -> i32 {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        0x0100 | 0x0004
    }
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "x86",
            target_arch = "x86_64",
            target_arch = "riscv32",
            target_arch = "riscv64",
            target_arch = "s390x",
            target_arch = "loongarch64"
        )
    ))]
    {
        0x20000 | 0x0800
    }
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "arm",
            target_arch = "aarch64",
            target_arch = "powerpc",
            target_arch = "powerpc64",
            target_arch = "m68k"
        )
    ))]
    {
        0x8000 | 0x0800
    }
    #[cfg(all(target_os = "linux", any(target_arch = "mips", target_arch = "mips64")))]
    {
        0x20000 | 0x0080
    }
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "sparc", target_arch = "sparc64")
    ))]
    {
        0x20000 | 0x4000
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        all(
            target_os = "linux",
            any(
                target_arch = "x86",
                target_arch = "x86_64",
                target_arch = "riscv32",
                target_arch = "riscv64",
                target_arch = "s390x",
                target_arch = "loongarch64",
                target_arch = "arm",
                target_arch = "aarch64",
                target_arch = "powerpc",
                target_arch = "powerpc64",
                target_arch = "m68k",
                target_arch = "mips",
                target_arch = "mips64",
                target_arch = "sparc",
                target_arch = "sparc64"
            )
        )
    )))]
    {
        compile_error!("unsupported Unix target for O_NOFOLLOW | O_NONBLOCK flags")
    }
}

fn open_nofollow_nonblock(path: &Path) -> std::io::Result<fs::File> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(unix_nofollow_nonblock_flags());
    }
    opts.open(path)
}

fn sha256_reader(reader: &mut impl Read, path: &Path) -> Result<String, ManifestError> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut total_read = 0u64;
    loop {
        let n = match reader.read(&mut buf) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(ManifestError::IoError {
                    path: path.to_path_buf(),
                    message: e.to_string(),
                });
            }
        };
        if n == 0 {
            break;
        }
        total_read = total_read.saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
        if total_read > MAX_ARTIFACT_BYTES {
            return Err(ManifestError::IoError {
                path: path.to_path_buf(),
                message: format!("artifact exceeds {MAX_ARTIFACT_BYTES}-byte safety cap"),
            });
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize_hex())
}

// ---------------------------------------------------------------------------
// Pure-Rust FIPS 180-4 SHA-256
// ---------------------------------------------------------------------------

struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bits: u64,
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
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_bits: 0,
        }
    }

    fn update(&mut self, mut input: &[u8]) {
        self.total_bits = self
            .total_bits
            .wrapping_add((input.len() as u64).wrapping_mul(8));
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(input.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&input[..take]);
            self.buf_len += take;
            input = &input[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        let (blocks, remainder) = input.as_chunks::<64>();
        for block in blocks {
            self.compress(block);
        }
        input = remainder;
        if !input.is_empty() {
            self.buf[..input.len()].copy_from_slice(input);
            self.buf_len = input.len();
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (slot, &chunk) in w.iter_mut().zip(block.as_chunks::<4>().0) {
            *slot = u32::from_be_bytes(chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for (&k, &wi) in Self::K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k)
                .wrapping_add(wi);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        let delta = [a, b, c, d, e, f, g, h];
        for (slot, val) in self.state.iter_mut().zip(delta) {
            *slot = slot.wrapping_add(val);
        }
    }

    fn finalize_hex(mut self) -> String {
        let total_bits = self.total_bits;
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf.fill(0);
            self.buf_len = 0;
        } else {
            self.buf[self.buf_len..56].fill(0);
        }
        self.buf[56..64].copy_from_slice(&total_bits.to_be_bytes());
        let block = self.buf;
        self.compress(&block);

        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(64);
        for word in self.state {
            for b in word.to_be_bytes() {
                out.push(HEX[usize::from(b >> 4)] as char);
                out.push(HEX[usize::from(b & 0x0f)] as char);
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Strict TOML-like manifest parser (zero external deps, BTreeMap only)
// ---------------------------------------------------------------------------

fn parse_toml_like_manifest(input: &str) -> Result<LocalFwManifest, ManifestError> {
    enum Section {
        None,
        Table(String),
        SsdtArrayItem(usize),
    }

    let mut tables: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut ssdts: Vec<BTreeMap<String, String>> = Vec::new();
    let mut current = Section::None;

    for (idx, raw_line) in input.lines().enumerate() {
        let line_no = idx + 1;
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }

        if line.starts_with("[[") && line.ends_with("]]") {
            let name = line[2..line.len() - 2].trim();
            if name != "ssdts" {
                return Err(ManifestError::ParseError(format!(
                    "line {line_no}: unknown array table '[[{name}]]'"
                )));
            }
            if ssdts.len() >= MAX_SSDT_COUNT {
                return Err(ManifestError::ParseError(format!(
                    "ssdts count exceeds safety cap {MAX_SSDT_COUNT}"
                )));
            }
            ssdts.push(BTreeMap::new());
            current = Section::SsdtArrayItem(ssdts.len() - 1);
            continue;
        }

        if line.starts_with('[') && line.ends_with(']') {
            let name = line[1..line.len() - 1].trim();
            if !matches!(name, "ec_rom" | "dsdt_aml" | "dsdt_dsl") {
                return Err(ManifestError::ParseError(format!(
                    "line {line_no}: unknown table '[{name}]'"
                )));
            }
            if tables.contains_key(name) {
                return Err(ManifestError::ParseError(format!(
                    "line {line_no}: duplicate table '[{name}]'"
                )));
            }
            tables.insert(name.to_string(), BTreeMap::new());
            current = Section::Table(name.to_string());
            continue;
        }

        let Some((raw_key, raw_val)) = line.split_once('=') else {
            return Err(ManifestError::ParseError(format!(
                "line {line_no}: expected 'key = \"value\"'"
            )));
        };
        let key = raw_key.trim();
        let val = parse_quoted_string(raw_val.trim(), line_no)?;

        let target = match &current {
            Section::None => {
                return Err(ManifestError::ParseError(format!(
                    "line {line_no}: key '{key}' outside of section"
                )));
            }
            Section::Table(name) => tables.get_mut(name).ok_or_else(|| {
                ManifestError::ParseError(format!("line {line_no}: missing table '{name}'"))
            })?,
            Section::SsdtArrayItem(i) => &mut ssdts[*i],
        };

        if !matches!(key, "path" | "sha256") {
            return Err(ManifestError::ParseError(format!(
                "line {line_no}: unknown key '{key}'"
            )));
        }
        if target.insert(key.to_string(), val).is_some() {
            return Err(ManifestError::ParseError(format!(
                "line {line_no}: duplicate key '{key}'"
            )));
        }
    }

    let ec_rom = artifact_from_map(
        tables
            .remove("ec_rom")
            .ok_or(ManifestError::MissingField("ec_rom"))?,
        "ec_rom",
    )?;
    let dsdt_aml = artifact_from_map(
        tables
            .remove("dsdt_aml")
            .ok_or(ManifestError::MissingField("dsdt_aml"))?,
        "dsdt_aml",
    )?;
    let dsdt_dsl = artifact_from_map(
        tables
            .remove("dsdt_dsl")
            .ok_or(ManifestError::MissingField("dsdt_dsl"))?,
        "dsdt_dsl",
    )?;
    let mut parsed_ssdts = Vec::with_capacity(ssdts.len());
    for map in ssdts {
        parsed_ssdts.push(artifact_from_map(map, "ssdts")?);
    }

    Ok(LocalFwManifest {
        ec_rom,
        dsdt_aml,
        dsdt_dsl,
        ssdts: parsed_ssdts,
    })
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn parse_quoted_string(raw: &str, line_no: usize) -> Result<String, ManifestError> {
    if !raw.starts_with('"') || !raw.ends_with('"') || raw.len() < 2 {
        return Err(ManifestError::ParseError(format!(
            "line {line_no}: expected double-quoted string"
        )));
    }
    let mut out = String::new();
    let mut chars = raw[1..raw.len() - 1].chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            let esc = chars.next().ok_or_else(|| {
                ManifestError::ParseError(format!("line {line_no}: trailing backslash"))
            })?;
            match esc {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                _ => {
                    return Err(ManifestError::ParseError(format!(
                        "line {line_no}: unsupported escape '\\{esc}'"
                    )));
                }
            }
        } else if ch == '"' {
            return Err(ManifestError::ParseError(format!(
                "line {line_no}: unescaped '\"' inside quoted string"
            )));
        } else if ch.is_control() {
            return Err(ManifestError::ParseError(format!(
                "line {line_no}: unescaped control character in quoted string"
            )));
        } else {
            out.push(ch);
        }
    }
    Ok(out)
}

fn artifact_from_map(
    mut map: BTreeMap<String, String>,
    _field: &'static str,
) -> Result<FirmwareArtifact, ManifestError> {
    let path = map
        .remove("path")
        .ok_or(ManifestError::MissingField("path"))?;
    let sha256 = map
        .remove("sha256")
        .ok_or(ManifestError::MissingField("sha256"))?;
    Ok(FirmwareArtifact {
        path: PathBuf::from(path),
        sha256,
    })
}

// ---------------------------------------------------------------------------
// Strict JSON manifest parser (zero external deps, BTreeMap only, depth <= 16)
// ---------------------------------------------------------------------------

enum JsonValue {
    String(String),
    Array(Vec<JsonValue>),
    Object(BTreeMap<String, JsonValue>),
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonValue, ManifestError> {
        if depth > MAX_JSON_DEPTH {
            return Err(ManifestError::ParseError(format!(
                "JSON nesting depth exceeds limit {MAX_JSON_DEPTH}"
            )));
        }
        self.skip_ws();
        match self.bytes.get(self.pos).copied() {
            Some(b'{') => {
                if depth >= MAX_JSON_DEPTH {
                    return Err(ManifestError::ParseError(format!(
                        "JSON nesting depth exceeds limit {MAX_JSON_DEPTH}"
                    )));
                }
                self.parse_object(depth + 1)
            }
            Some(b'[') => {
                if depth >= MAX_JSON_DEPTH {
                    return Err(ManifestError::ParseError(format!(
                        "JSON nesting depth exceeds limit {MAX_JSON_DEPTH}"
                    )));
                }
                self.parse_array(depth + 1)
            }
            Some(b'"') => self.parse_string().map(JsonValue::String),
            _ => Err(ManifestError::ParseError(format!(
                "unexpected JSON token at byte {}",
                self.pos
            ))),
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonValue, ManifestError> {
        self.pos += 1; // '{'
        let mut map = BTreeMap::new();
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(map));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.bytes.get(self.pos) != Some(&b':') {
                return Err(ManifestError::ParseError(format!(
                    "expected ':' at byte {}",
                    self.pos
                )));
            }
            self.pos += 1;
            let val = self.parse_value(depth)?;
            match map.entry(key) {
                std::collections::btree_map::Entry::Occupied(occ) => {
                    return Err(ManifestError::ParseError(format!(
                        "duplicate JSON key '{}'",
                        occ.key()
                    )));
                }
                std::collections::btree_map::Entry::Vacant(vac) => {
                    vac.insert(val);
                }
            }
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(&b',') => self.pos += 1,
                Some(&b'}') => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(map));
                }
                _ => {
                    return Err(ManifestError::ParseError(format!(
                        "expected ',' or '}}' at byte {}",
                        self.pos
                    )));
                }
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonValue, ManifestError> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(&b',') => self.pos += 1,
                Some(&b']') => {
                    self.pos += 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => {
                    return Err(ManifestError::ParseError(format!(
                        "expected ',' or ']' at byte {}",
                        self.pos
                    )));
                }
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, ManifestError> {
        if self.bytes.get(self.pos) != Some(&b'"') {
            return Err(ManifestError::ParseError(format!(
                "expected '\"' at byte {}",
                self.pos
            )));
        }
        self.pos += 1;
        let mut buf: Vec<u8> = Vec::new();
        while let Some(&b) = self.bytes.get(self.pos) {
            self.pos += 1;
            match b {
                b'"' => {
                    return String::from_utf8(buf).map_err(|e| {
                        ManifestError::ParseError(format!("invalid UTF-8 in JSON string: {e}"))
                    });
                }
                b'\\' => {
                    let esc = self.bytes.get(self.pos).copied().ok_or_else(|| {
                        ManifestError::ParseError("unterminated JSON escape".to_string())
                    })?;
                    self.pos += 1;
                    match esc {
                        b'"' => buf.push(b'"'),
                        b'\\' => buf.push(b'\\'),
                        b'/' => buf.push(b'/'),
                        b'n' => buf.push(b'\n'),
                        b'r' => buf.push(b'\r'),
                        b't' => buf.push(b'\t'),
                        _ => {
                            return Err(ManifestError::ParseError(format!(
                                "unsupported JSON escape '\\{}'",
                                esc as char
                            )));
                        }
                    }
                }
                0x00..=0x1F => {
                    return Err(ManifestError::ParseError(format!(
                        "unescaped control byte 0x{b:02X} in JSON string"
                    )));
                }
                _ => buf.push(b),
            }
        }
        Err(ManifestError::ParseError(
            "unterminated JSON string".to_string(),
        ))
    }
}

fn parse_json_manifest(input: &str) -> Result<LocalFwManifest, ManifestError> {
    let mut parser = JsonParser::new(input);
    let root = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(ManifestError::ParseError(
            "trailing tokens after JSON manifest".to_string(),
        ));
    }

    let JsonValue::Object(mut obj) = root else {
        return Err(ManifestError::ParseError(
            "manifest root must be a JSON object".to_string(),
        ));
    };

    let ec_rom = extract_json_artifact(
        obj.remove("ec_rom")
            .ok_or(ManifestError::MissingField("ec_rom"))?,
        "ec_rom",
    )?;
    let dsdt_aml = extract_json_artifact(
        obj.remove("dsdt_aml")
            .ok_or(ManifestError::MissingField("dsdt_aml"))?,
        "dsdt_aml",
    )?;
    let dsdt_dsl = extract_json_artifact(
        obj.remove("dsdt_dsl")
            .ok_or(ManifestError::MissingField("dsdt_dsl"))?,
        "dsdt_dsl",
    )?;

    let ssdts = match obj.remove("ssdts") {
        None => Vec::new(),
        Some(JsonValue::Array(items)) => {
            if items.len() > MAX_SSDT_COUNT {
                return Err(ManifestError::ParseError(format!(
                    "ssdts count {} exceeds safety cap {MAX_SSDT_COUNT}",
                    items.len()
                )));
            }
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(extract_json_artifact(item, "ssdts")?);
            }
            out
        }
        Some(_) => {
            return Err(ManifestError::ParseError(
                "'ssdts' must be a JSON array".to_string(),
            ));
        }
    };

    if let Some((unknown, _)) = obj.into_iter().next() {
        return Err(ManifestError::ParseError(format!(
            "unknown manifest field '{unknown}'"
        )));
    }

    Ok(LocalFwManifest {
        ec_rom,
        dsdt_aml,
        dsdt_dsl,
        ssdts,
    })
}

fn extract_json_artifact(
    val: JsonValue,
    field: &'static str,
) -> Result<FirmwareArtifact, ManifestError> {
    let JsonValue::Object(mut map) = val else {
        return Err(ManifestError::ParseError(format!(
            "field '{field}' must be a JSON object"
        )));
    };
    let path = match map.remove("path") {
        Some(JsonValue::String(s)) => s,
        Some(_) => {
            return Err(ManifestError::ParseError(format!(
                "field '{field}.path' must be a JSON string"
            )))
        }
        None => return Err(ManifestError::MissingField("path")),
    };
    let sha256 = match map.remove("sha256") {
        Some(JsonValue::String(s)) => s,
        Some(_) => {
            return Err(ManifestError::ParseError(format!(
                "field '{field}.sha256' must be a JSON string"
            )))
        }
        None => return Err(ManifestError::MissingField("sha256")),
    };
    if let Some((unknown, _)) = map.into_iter().next() {
        return Err(ManifestError::ParseError(format!(
            "unknown key '{unknown}' in '{field}'"
        )));
    }
    Ok(FirmwareArtifact {
        path: PathBuf::from(path),
        sha256,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempSandbox {
        base: PathBuf,
        repo_root: PathBuf,
        external_dir: PathBuf,
    }

    impl TempSandbox {
        fn new(label: &str) -> Self {
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let base = std::env::temp_dir().join(format!(
                "ucc_fw_manifest_test_{}_{}_{}",
                std::process::id(),
                label,
                id
            ));
            let repo_root = base.join("git-repo");
            let external_dir = base.join("external-fw");
            fs::create_dir_all(repo_root.join(".git")).expect("create fake repo");
            fs::create_dir_all(&external_dir).expect("create external dir");
            Self {
                base,
                repo_root,
                external_dir,
            }
        }

        fn write_external(&self, name: &str, data: &[u8]) -> (PathBuf, String) {
            let path = self.external_dir.join(name);
            fs::write(&path, data).expect("write external file");
            (path, sha256_hex(data))
        }
    }

    impl Drop for TempSandbox {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    #[test]
    fn sha256_matches_nist_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn valid_json_manifest_passes_validation() {
        let sb = TempSandbox::new("json_ok");
        let (ec, ec_sha) = sb.write_external("ec.rom", b"synthetic-ec-rom");
        let (aml, aml_sha) = sb.write_external("dsdt.aml", b"synthetic-dsdt-aml");
        let (dsl, dsl_sha) = sb.write_external("dsdt.dsl", b"synthetic-dsdt-dsl");
        let (ssdt, ssdt_sha) = sb.write_external("ssdt1.aml", b"synthetic-ssdt-1");

        let json = format!(
            r#"{{
                "ec_rom":   {{ "path": "{}", "sha256": "{}" }},
                "dsdt_aml": {{ "path": "{}", "sha256": "{}" }},
                "dsdt_dsl": {{ "path": "{}", "sha256": "{}" }},
                "ssdts": [
                    {{ "path": "{}", "sha256": "{}" }}
                ]
            }}"#,
            ec.display(),
            ec_sha,
            aml.display(),
            aml_sha,
            dsl.display(),
            dsl_sha,
            ssdt.display(),
            ssdt_sha
        );

        let manifest =
            LocalFwManifest::parse_and_validate_str(&json, &sb.repo_root).expect("valid json");
        assert_eq!(manifest.ec_rom.path, ec);
        assert_eq!(manifest.ssdts.len(), 1);
    }

    #[test]
    fn valid_toml_like_manifest_passes_validation() {
        let sb = TempSandbox::new("toml_ok");
        let (ec, ec_sha) = sb.write_external("ec.rom", b"ec-bytes");
        let (aml, aml_sha) = sb.write_external("dsdt.aml", b"aml-bytes");
        let (dsl, dsl_sha) = sb.write_external("dsdt.dsl", b"dsl-bytes");
        let (ssdt, ssdt_sha) = sb.write_external("ssdt0.aml", b"ssdt-bytes");

        let toml = format!(
            r#"# Local firmware manifest
[ec_rom]
path = "{}"
sha256 = "{}"

[dsdt_aml]
path = "{}"
sha256 = "{}"

[dsdt_dsl]
path = "{}"
sha256 = "{}"

[[ssdts]]
path = "{}"
sha256 = "{}"
"#,
            ec.display(),
            ec_sha,
            aml.display(),
            aml_sha,
            dsl.display(),
            dsl_sha,
            ssdt.display(),
            ssdt_sha
        );

        let manifest =
            LocalFwManifest::parse_and_validate_str(&toml, &sb.repo_root).expect("valid toml");
        assert_eq!(manifest.dsdt_aml.path, aml);
        assert_eq!(manifest.ssdts.len(), 1);
    }

    #[test]
    fn missing_or_mismatched_sha256_fails_closed() {
        let sb = TempSandbox::new("sha_fail");
        let (ec, _) = sb.write_external("ec.rom", b"actual-ec-content");
        let (aml, aml_sha) = sb.write_external("dsdt.aml", b"aml");
        let (dsl, dsl_sha) = sb.write_external("dsdt.dsl", b"dsl");

        let missing_sha = format!(
            r#"{{
                "ec_rom":   {{ "path": "{}" }},
                "dsdt_aml": {{ "path": "{}", "sha256": "{}" }},
                "dsdt_dsl": {{ "path": "{}", "sha256": "{}" }}
            }}"#,
            ec.display(),
            aml.display(),
            aml_sha,
            dsl.display(),
            dsl_sha
        );
        assert_eq!(
            LocalFwManifest::parse_and_validate_str(&missing_sha, &sb.repo_root),
            Err(ManifestError::MissingField("sha256"))
        );

        let wrong_sha = "0".repeat(64);
        let mismatch = format!(
            r#"{{
                "ec_rom":   {{ "path": "{}", "sha256": "{}" }},
                "dsdt_aml": {{ "path": "{}", "sha256": "{}" }},
                "dsdt_dsl": {{ "path": "{}", "sha256": "{}" }}
            }}"#,
            ec.display(),
            wrong_sha,
            aml.display(),
            aml_sha,
            dsl.display(),
            dsl_sha
        );
        assert!(matches!(
            LocalFwManifest::parse_and_validate_str(&mismatch, &sb.repo_root),
            Err(ManifestError::Sha256Mismatch { field, .. }) if field == "ec_rom"
        ));
    }

    #[test]
    fn rejects_path_traversal_relative_and_in_repo_paths() {
        let sb = TempSandbox::new("path_guard");
        let (aml, aml_sha) = sb.write_external("dsdt.aml", b"aml");
        let (dsl, dsl_sha) = sb.write_external("dsdt.dsl", b"dsl");

        // 1. Path traversal ('..')
        let traversal = sb.external_dir.join("../external-fw/ec.rom");
        let (_, ec_sha) = sb.write_external("ec.rom", b"ec");
        let json_trav = format!(
            r#"{{
                "ec_rom":   {{ "path": "{}", "sha256": "{}" }},
                "dsdt_aml": {{ "path": "{}", "sha256": "{}" }},
                "dsdt_dsl": {{ "path": "{}", "sha256": "{}" }}
            }}"#,
            traversal.display(),
            ec_sha,
            aml.display(),
            aml_sha,
            dsl.display(),
            dsl_sha
        );
        assert!(matches!(
            LocalFwManifest::parse_and_validate_str(&json_trav, &sb.repo_root),
            Err(ManifestError::PathTraversal { field, .. }) if field == "ec_rom"
        ));

        // 2. Relative path
        let json_rel = format!(
            r#"{{
                "ec_rom":   {{ "path": "local/ec.rom", "sha256": "{}" }},
                "dsdt_aml": {{ "path": "{}", "sha256": "{}" }},
                "dsdt_dsl": {{ "path": "{}", "sha256": "{}" }}
            }}"#,
            ec_sha,
            aml.display(),
            aml_sha,
            dsl.display(),
            dsl_sha
        );
        assert!(matches!(
            LocalFwManifest::parse_and_validate_str(&json_rel, &sb.repo_root),
            Err(ManifestError::RelativePath { field, .. }) if field == "ec_rom"
        ));

        // 3. Path directly inside git repository (P1-11)
        let in_repo_ec = sb.repo_root.join("leaked_ec.rom");
        fs::write(&in_repo_ec, b"leaked").expect("write in-repo file");
        let in_repo_sha = sha256_hex(b"leaked");
        let json_in_repo = format!(
            r#"{{
                "ec_rom":   {{ "path": "{}", "sha256": "{}" }},
                "dsdt_aml": {{ "path": "{}", "sha256": "{}" }},
                "dsdt_dsl": {{ "path": "{}", "sha256": "{}" }}
            }}"#,
            in_repo_ec.display(),
            in_repo_sha,
            aml.display(),
            aml_sha,
            dsl.display(),
            dsl_sha
        );
        assert!(matches!(
            LocalFwManifest::parse_and_validate_str(&json_in_repo, &sb.repo_root),
            Err(ManifestError::PathInsideRepository { field, .. }) if field == "ec_rom"
        ));

        // 4. Symlink outside repo pointing into git repository (P1-11)
        #[cfg(unix)]
        {
            let symlink_path = sb.external_dir.join("sneaky_link.rom");
            std::os::unix::fs::symlink(&in_repo_ec, &symlink_path).expect("create symlink");
            let json_symlink = format!(
                r#"{{
                    "ec_rom":   {{ "path": "{}", "sha256": "{}" }},
                    "dsdt_aml": {{ "path": "{}", "sha256": "{}" }},
                    "dsdt_dsl": {{ "path": "{}", "sha256": "{}" }}
                }}"#,
                symlink_path.display(),
                in_repo_sha,
                aml.display(),
                aml_sha,
                dsl.display(),
                dsl_sha
            );
            assert!(matches!(
                LocalFwManifest::parse_and_validate_str(&json_symlink, &sb.repo_root),
                Err(ManifestError::PathInsideRepository { field, .. }) if field == "ec_rom"
            ));
        }
    }

    #[test]
    fn load_from_file_rejects_oversized_manifest_without_unbounded_read() {
        let sb = TempSandbox::new("oversized");
        let oversized_path = sb.external_dir.join("oversized_manifest.json");
        let payload = vec![b' '; MAX_MANIFEST_BYTES + 128];
        fs::write(&oversized_path, &payload).expect("write oversized manifest");

        let err = LocalFwManifest::load_from_file(&oversized_path, &sb.repo_root)
            .expect_err("oversized manifest must be rejected");
        assert_eq!(
            err,
            ManifestError::ManifestTooLarge {
                size: MAX_MANIFEST_BYTES + 1,
                max_size: MAX_MANIFEST_BYTES,
            }
        );
    }

    #[test]
    fn json_utf8_and_control_bytes_and_toml_quote() {
        // UTF-8 non-ASCII string must round-trip without Latin-1 mojibake
        let mut p = JsonParser::new("\"привет/путь\"");
        let parsed = p.parse_string().expect("valid UTF-8 JSON string");
        assert_eq!(parsed, "привет/путь");

        // Unescaped control byte (< 0x20) must be rejected
        let mut p_ctrl = JsonParser::new("\"bad\x07ctrl\"");
        assert!(p_ctrl.parse_string().is_err());

        // Unescaped quote inside TOML-like string must be rejected
        assert!(parse_quoted_string("\"bad\"quote\"", 1).is_err());

        // Deeply nested JSON at MAX_JSON_DEPTH must fail cleanly
        let deep = format!(
            "{}{}",
            "[".repeat(MAX_JSON_DEPTH + 1),
            "]".repeat(MAX_JSON_DEPTH + 1)
        );
        let mut p_deep = JsonParser::new(&deep);
        assert!(p_deep.parse_value(0).is_err());
    }
    #[test]
    fn wave3_sha256_multiblock_56_byte_boundary_and_load_from_file_p1_11() {
        // NIST FIPS 180-4 112-byte two-block test vector.
        let nist_112 = b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu";
        let expected_112 = "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1";
        assert_eq!(sha256_hex(nist_112), expected_112);

        // Chunked streaming across 56/64-byte boundaries must match single-shot sha256_hex.
        let mut h = Sha256::new();
        for chunk in nist_112.chunks(13) {
            h.update(chunk);
        }
        assert_eq!(h.finalize_hex(), expected_112);

        // 56-byte input (triggers two-block padding branch).
        let msg56 = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        assert_eq!(
            sha256_hex(msg56),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );

        // load_from_file P1-11: reject relative path and in-repo manifest path.
        let repo_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        assert!(matches!(
            LocalFwManifest::load_from_file(Path::new("relative_manifest.json"), repo_dir),
            Err(ManifestError::RelativePath { .. })
        ));
        let in_repo_file = repo_dir.join("Cargo.toml");
        assert!(matches!(
            LocalFwManifest::load_from_file(&in_repo_file, repo_dir),
            Err(ManifestError::PathInsideRepository { .. })
        ));
    }
}
