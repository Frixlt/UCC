// SPDX-License-Identifier: GPL-3.0-or-later
//! Offline CLI verifier & signer for hybrid `ML-DSA-87 + Ed25519` (`schema_version = 3`)
//! evidence payloads used by `scripts/check_arch_docs.py` release-gate verification.

#![forbid(unsafe_code)]
#![deny(clippy::disallowed_types)]

use std::collections::BTreeMap;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
#[cfg(any(windows, test))]
use std::path::Path;
use std::process::ExitCode;

use serde::Serialize;
use ucc_e6_registry::{
    decode_hex_fixed_zeroizing, verify_hybrid_detached, HybridSignature, MaintainerSigner,
    BUNDLE_SIGNING_DOMAIN, RECORD_SIGNING_DOMAIN, UPGRADE_SIGNING_DOMAIN,
};
use zeroize::Zeroizing;

const SEED_LEN: usize = 32;
const MAX_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;
const MAX_SEED_FILE_BYTES: usize = 4096;

const RESERVED_REGISTRY_DOMAINS: [&str; 3] = [
    RECORD_SIGNING_DOMAIN,
    BUNDLE_SIGNING_DOMAIN,
    UPGRADE_SIGNING_DOMAIN,
];
const RESERVED_REGISTRY_DOMAIN_PREFIX: &[u8] = b"UCC-E6-";

fn reject_reserved_registry_domain(payload: &[u8]) -> Result<(), String> {
    for domain in RESERVED_REGISTRY_DOMAINS {
        let mut prefix = Vec::with_capacity(8 + domain.len());
        prefix.extend_from_slice(&(domain.len() as u64).to_be_bytes());
        prefix.extend_from_slice(domain.as_bytes());
        if payload.starts_with(&prefix) {
            return Err(format!(
                "refusing to sign payload with reserved registry domain `{domain}`"
            ));
        }
    }
    if payload.len() >= 8 + RESERVED_REGISTRY_DOMAIN_PREFIX.len() {
        let domain_len = u64::from_be_bytes([
            payload[0], payload[1], payload[2], payload[3], payload[4], payload[5], payload[6],
            payload[7],
        ]);
        if domain_len >= RESERVED_REGISTRY_DOMAIN_PREFIX.len() as u64
            && payload[8..].starts_with(RESERVED_REGISTRY_DOMAIN_PREFIX)
        {
            return Err(
                "refusing to sign payload with reserved registry domain prefix `UCC-E6-`"
                    .to_string(),
            );
        }
    }
    Ok(())
}

#[derive(Serialize)]
#[cfg_attr(test, derive(serde::Deserialize))]
struct SignedOutput {
    ed25519_public_key_hex: String,
    ml_dsa_87_public_key_hex: String,
    key_fingerprint_sha256: String,
    ed25519_signature_hex: String,
    ml_dsa_87_signature_hex: String,
}

fn read_all<R: Read>(input: &mut R) -> Result<Vec<u8>, String> {
    let limit = (MAX_PAYLOAD_BYTES as u64).saturating_add(1);
    let mut buf = Vec::new();
    input
        .take(limit)
        .read_to_end(&mut buf)
        .map_err(|e| format!("failed to read stdin: {e}"))?;
    if buf.len() > MAX_PAYLOAD_BYTES {
        return Err(format!(
            "stdin payload exceeds maximum allowed size of {MAX_PAYLOAD_BYTES} bytes"
        ));
    }
    Ok(buf)
}

fn parse_flags(args: &[String], allowed: &[&str]) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    let mut i = 0usize;
    while i < args.len() {
        let flag = args[i].as_str();
        if !allowed.contains(&flag) {
            return Err(format!("unknown or unexpected argument: {flag}"));
        }
        let val = args
            .get(i + 1)
            .ok_or_else(|| format!("missing value for {flag}"))?;
        if out.insert(flag.to_string(), val.clone()).is_some() {
            return Err(format!("duplicate flag: {flag}"));
        }
        i += 2;
    }
    Ok(out)
}

fn require_flag<'a>(flags: &'a BTreeMap<String, String>, flag: &str) -> Result<&'a str, String> {
    flags
        .get(flag)
        .map(String::as_str)
        .ok_or_else(|| format!("missing required flag {flag}"))
}

fn read_seed_secret(
    flags: &BTreeMap<String, String>,
    file_flag: &str,
    env_var: &str,
) -> Result<Zeroizing<[u8; SEED_LEN]>, String> {
    if let Some(path) = flags.get(file_flag) {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
            for ancestor in Path::new(path).ancestors().skip(1) {
                if ancestor.as_os_str().is_empty() {
                    continue;
                }
                let anc_meta = fs::symlink_metadata(ancestor).map_err(|e| {
                    format!(
                        "failed to inspect parent `{}` for {file_flag} `{path}`: {e}",
                        ancestor.display()
                    )
                })?;
                if anc_meta.file_type().is_symlink()
                    || anc_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
                {
                    return Err(format!(
                        "refusing to traverse reparse point parent `{}` for {file_flag} `{path}`",
                        ancestor.display()
                    ));
                }
            }
        }
        let symlink_meta = fs::symlink_metadata(path)
            .map_err(|e| format!("failed to read {file_flag} `{path}`: {e}"))?;
        if symlink_meta.file_type().is_symlink() {
            return Err(format!(
                "refusing to follow symlink for {file_flag} `{path}`"
            ));
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
            if symlink_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(format!(
                    "refusing to follow reparse point for {file_flag} `{path}`"
                ));
            }
        }
        let mut opts = fs::OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(ucc_e6_registry::unix_nofollow_nonblock_flags());
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // FILE_FLAG_OPEN_REPARSE_POINT prevents opening through a swapped reparse point/junction.
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let mut file = opts
            .open(path)
            .map_err(|e| format!("failed to read {file_flag} `{path}`: {e}"))?;
        let meta = file
            .metadata()
            .map_err(|e| format!("failed to stat {file_flag} `{path}`: {e}"))?;
        if !meta.is_file() {
            return Err(format!("{file_flag} `{path}` must be a regular file"));
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
            if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(format!(
                    "refusing to read reparse point for {file_flag} `{path}`"
                ));
            }
            if symlink_meta.file_size() != meta.file_size()
                || symlink_meta.creation_time() != meta.creation_time()
                || symlink_meta.last_write_time() != meta.last_write_time()
            {
                return Err(format!(
                    "refusing to read {file_flag} `{path}`: file changed during open"
                ));
            }
            // Note: full NTFS DACL and GetFileInformationByHandle volume/file-index checks
            // require Win32 APIs outside std (windows-sys is not a direct dep of ucc-e6-registry),
            // and a residual parent-directory reparse TOCTOU window remains between
            // `symlink_metadata(ancestor)` and `opts.open(path)`.
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = meta.permissions().mode();
            if mode & 0o077 != 0 {
                return Err(format!(
                    "refusing to read {file_flag} `{path}` with group/world permissions (mode {:04o}; expected 0600 or stricter)",
                    mode & 0o7777
                ));
            }
        }
        let mut buf = Zeroizing::new([0u8; MAX_SEED_FILE_BYTES + 1]);
        let mut len = 0usize;
        while len < buf.len() {
            match file.read(&mut buf[len..]) {
                Ok(0) => break,
                Ok(n) => len += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("failed to read {file_flag} `{path}`: {e}")),
            }
        }
        if len > MAX_SEED_FILE_BYTES {
            return Err(format!(
                "{file_flag} `{path}` exceeds maximum allowed size of {MAX_SEED_FILE_BYTES} bytes"
            ));
        }
        let raw = std::str::from_utf8(&buf[..len]).map_err(|_| {
            format!("invalid seed in {file_flag} `{path}`: file is not valid UTF-8")
        })?;
        return decode_hex_fixed_zeroizing::<SEED_LEN>(raw.trim(), file_flag)
            .map_err(|e| e.to_string());
    }
    let raw = match env::var(env_var) {
        Ok(val) => Zeroizing::new(val),
        Err(env::VarError::NotPresent) => {
            return Err(format!(
                "missing seed: provide {file_flag} <path> or env {env_var}"
            ));
        }
        Err(env::VarError::NotUnicode(_)) => {
            return Err(format!(
                "invalid seed in env {env_var}: value is not valid UTF-8"
            ));
        }
    };
    decode_hex_fixed_zeroizing::<SEED_LEN>(raw.trim(), env_var).map_err(|e| e.to_string())
}

fn run_with_io<R: Read, W: Write>(
    args: &[String],
    input: &mut R,
    output: &mut W,
) -> Result<(), String> {
    let sub = args.get(1).map(String::as_str).unwrap_or("");
    match sub {
        "verify-hybrid" => {
            let flags = parse_flags(
                &args[2..],
                &[
                    "--ed25519-pk",
                    "--mldsa87-pk",
                    "--ed25519-sig",
                    "--mldsa87-sig",
                ],
            )?;
            let ed_pk = require_flag(&flags, "--ed25519-pk")?;
            let ml_pk = require_flag(&flags, "--mldsa87-pk")?;
            let ed_sig = require_flag(&flags, "--ed25519-sig")?;
            let ml_sig = require_flag(&flags, "--mldsa87-sig")?;
            let payload = read_all(input)?;
            let sig = HybridSignature {
                ed25519_signature_hex: ed_sig.to_string(),
                ml_dsa_87_signature_hex: ml_sig.to_string(),
            };
            verify_hybrid_detached(ed_pk, ml_pk, &payload, &sig, "release-evidence")
                .map_err(|e| e.to_string())
        }
        "sign-hybrid" => {
            let flags = parse_flags(&args[2..], &["--ed25519-seed-file", "--mldsa87-seed-file"])?;
            let payload = read_all(input)?;
            reject_reserved_registry_domain(&payload)?;
            let ed_seed =
                read_seed_secret(&flags, "--ed25519-seed-file", "UCC_E6_ED25519_SEED_HEX")?;
            let ml_seed =
                read_seed_secret(&flags, "--mldsa87-seed-file", "UCC_E6_MLDSA87_SEED_HEX")?;
            let signer = MaintainerSigner::from_seed_refs("cli-signer", &ed_seed, &ml_seed)
                .map_err(|e| e.to_string())?;
            let sig = signer
                .sign_payload_hybrid(&payload)
                .map_err(|e| e.to_string())?;
            let out = SignedOutput {
                ed25519_public_key_hex: signer.ed25519_public_key_hex(),
                ml_dsa_87_public_key_hex: signer.ml_dsa_87_public_key_hex(),
                key_fingerprint_sha256: signer.key_fingerprint_sha256(),
                ed25519_signature_hex: sig.ed25519_signature_hex,
                ml_dsa_87_signature_hex: sig.ml_dsa_87_signature_hex,
            };
            let json = serde_json::to_string(&out).map_err(|e| e.to_string())?;
            writeln!(output, "{json}").map_err(|e| format!("failed to write stdout: {e}"))?;
            Ok(())
        }
        "--help" | "-h" => {
            if args.len() > 2 {
                return Err(format!("unexpected argument: {}", args[2]));
            }
            writeln!(
                output,
                "Usage: ucc-e6-verify <verify-hybrid|sign-hybrid> [flags]"
            )
            .map_err(|e| format!("failed to write stdout: {e}"))?;
            Ok(())
        }
        _ => Err("usage: ucc-e6-verify <verify-hybrid|sign-hybrid> [flags]".to_string()),
    }
}

fn collect_utf8_args<I>(args: I) -> Result<Vec<String>, String>
where
    I: IntoIterator<Item = OsString>,
{
    args.into_iter()
        .enumerate()
        .map(|(idx, arg)| {
            arg.into_string()
                .map_err(|_| format!("argument at index {idx} is not valid UTF-8"))
        })
        .collect()
}

fn run(args: &[String]) -> Result<(), String> {
    let mut stdin = io::stdin();
    let mut stdout = io::stdout();
    run_with_io(args, &mut stdin, &mut stdout)
}

fn main() -> ExitCode {
    let args = match collect_utf8_args(env::args_os()) {
        Ok(args) => args,
        Err(msg) => {
            let _ = writeln!(io::stderr(), "error: {msg}");
            return ExitCode::FAILURE;
        }
    };
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            let _ = writeln!(io::stderr(), "error: {msg}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::io::Cursor;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = env::temp_dir().join(format!("{prefix}_{}_{seq}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct EnvVarGuard {
        key: &'static str,
        prev: Option<OsString>,
    }

    impl EnvVarGuard {
        fn new(key: &'static str) -> Self {
            let prev = env::var_os(key);
            Self { key, prev }
        }

        fn set<V: AsRef<OsStr>>(&self, val: V) {
            env::set_var(self.key, val);
        }

        fn remove(&self) {
            env::remove_var(self.key);
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => env::set_var(self.key, v),
                None => env::remove_var(self.key),
            }
        }
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    fn flip_first_hex_char(s: &str) -> String {
        let mut out = s.to_string();
        let replacement = if out.starts_with('0') { "1" } else { "0" };
        out.replace_range(0..1, replacement);
        out
    }

    fn write_seed_file(path: &Path, contents: impl AsRef<[u8]>) {
        fs::write(path, contents).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        }
    }

    #[test]
    fn parse_flags_handles_valid_unknown_missing_and_duplicate() {
        let allowed = ["--ed25519-pk", "--mldsa87-pk"];
        let parsed = parse_flags(
            &strings(&["--ed25519-pk", "aa", "--mldsa87-pk", "bb"]),
            &allowed,
        )
        .expect("valid flags");
        assert_eq!(parsed.get("--ed25519-pk").map(String::as_str), Some("aa"));
        assert_eq!(parsed.get("--mldsa87-pk").map(String::as_str), Some("bb"));

        let err_unknown =
            parse_flags(&strings(&["--bogus", "1"]), &allowed).expect_err("unknown flag must fail");
        assert!(err_unknown.contains("unknown or unexpected argument"));

        let err_missing = parse_flags(&strings(&["--ed25519-pk"]), &allowed)
            .expect_err("missing flag value must fail");
        assert!(err_missing.contains("missing value"));

        let err_dup = parse_flags(
            &strings(&["--ed25519-pk", "aa", "--ed25519-pk", "cc"]),
            &allowed,
        )
        .expect_err("duplicate flag must fail");
        assert!(err_dup.contains("duplicate flag"));
    }

    #[test]
    fn read_seed_secret_prioritizes_file_over_env_and_diagnoses_errors() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = TempDirGuard::new("ucc_e6_cli_seed_test");

        let seed_file = dir.path().join("ed.seed");
        write_seed_file(&seed_file, format!("{}\n", "22".repeat(SEED_LEN)));

        let env_var = "UCC_E6_TEST_SEED_SECRET_HEX";
        let env_guard = EnvVarGuard::new(env_var);
        env_guard.set("11".repeat(SEED_LEN));

        // --ed25519-seed-file takes precedence over env var.
        let mut flags = BTreeMap::new();
        flags.insert(
            "--ed25519-seed-file".to_string(),
            seed_file.to_string_lossy().into_owned(),
        );
        let from_file = read_seed_secret(&flags, "--ed25519-seed-file", env_var)
            .expect("seed from file must succeed");
        assert_eq!(*from_file, [0x22u8; SEED_LEN]);

        // Falls back to env var when file flag is absent.
        let empty_flags = BTreeMap::new();
        let from_env = read_seed_secret(&empty_flags, "--ed25519-seed-file", env_var)
            .expect("seed from env must succeed");
        assert_eq!(*from_env, [0x11u8; SEED_LEN]);

        // Invalid hex in file reports the file flag as source.
        write_seed_file(&seed_file, "zzzz");
        let err_file_hex = read_seed_secret(&flags, "--ed25519-seed-file", env_var)
            .expect_err("invalid hex in file must fail");
        assert!(
            err_file_hex.contains("--ed25519-seed-file"),
            "expected file flag in error, got: {err_file_hex}"
        );

        // Invalid hex in env reports the env var as source.
        env_guard.set("not-valid-hex");
        let err_env_hex = read_seed_secret(&empty_flags, "--ed25519-seed-file", env_var)
            .expect_err("invalid hex in env must fail");
        assert!(
            err_env_hex.contains(env_var),
            "expected env var in error, got: {err_env_hex}"
        );

        // VarError::NotPresent produces missing seed error.
        env_guard.remove();
        let err_missing = read_seed_secret(&empty_flags, "--ed25519-seed-file", env_var)
            .expect_err("missing env and file must fail");
        assert!(
            err_missing.contains("missing seed"),
            "expected missing seed error, got: {err_missing}"
        );

        // VarError::NotUnicode produces distinct UTF-8 diagnostic.
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            env_guard.set(OsString::from_vec(vec![0xff, 0xfe]));
            let err_utf8 = read_seed_secret(&empty_flags, "--ed25519-seed-file", env_var)
                .expect_err("non-UTF-8 env var must fail");
            env_guard.remove();
            assert!(
                err_utf8.contains("not valid UTF-8"),
                "expected UTF-8 error, got: {err_utf8}"
            );
        }
    }

    #[test]
    fn sign_hybrid_and_verify_hybrid_round_trip() {
        let dir = TempDirGuard::new("ucc_e6_cli_roundtrip");

        let ed_seed_path = dir.path().join("ed25519.seed");
        let ml_seed_path = dir.path().join("mldsa87.seed");
        write_seed_file(&ed_seed_path, "31".repeat(SEED_LEN));
        write_seed_file(&ml_seed_path, "c1".repeat(SEED_LEN));

        let payload = b"UCC v1.2.0 release-evidence payload";
        let sign_args = vec![
            "ucc-e6-verify".to_string(),
            "sign-hybrid".to_string(),
            "--ed25519-seed-file".to_string(),
            ed_seed_path.to_string_lossy().into_owned(),
            "--mldsa87-seed-file".to_string(),
            ml_seed_path.to_string_lossy().into_owned(),
        ];
        let mut sign_out = Vec::new();
        run_with_io(&sign_args, &mut Cursor::new(payload), &mut sign_out)
            .expect("sign-hybrid must succeed");

        let signed: SignedOutput =
            serde_json::from_slice(&sign_out).expect("valid JSON SignedOutput");
        assert_eq!(signed.key_fingerprint_sha256.len(), 64);

        // Positive verify-hybrid round-trip.
        let verify_args = vec![
            "ucc-e6-verify".to_string(),
            "verify-hybrid".to_string(),
            "--ed25519-pk".to_string(),
            signed.ed25519_public_key_hex.clone(),
            "--mldsa87-pk".to_string(),
            signed.ml_dsa_87_public_key_hex.clone(),
            "--ed25519-sig".to_string(),
            signed.ed25519_signature_hex.clone(),
            "--mldsa87-sig".to_string(),
            signed.ml_dsa_87_signature_hex.clone(),
        ];
        let mut verify_out = Vec::new();
        run_with_io(&verify_args, &mut Cursor::new(payload), &mut verify_out)
            .expect("verify-hybrid must accept valid signature");

        // Negative: corrupted Ed25519 signature must fail.
        let mut bad_ed_args = verify_args.clone();
        bad_ed_args[7] = flip_first_hex_char(&signed.ed25519_signature_hex);
        assert!(
            run_with_io(&bad_ed_args, &mut Cursor::new(payload), &mut Vec::new()).is_err(),
            "corrupted Ed25519 signature must be rejected"
        );

        // Negative: corrupted ML-DSA-87 signature must fail.
        let mut bad_ml_args = verify_args.clone();
        bad_ml_args[9] = flip_first_hex_char(&signed.ml_dsa_87_signature_hex);
        assert!(
            run_with_io(&bad_ml_args, &mut Cursor::new(payload), &mut Vec::new()).is_err(),
            "corrupted ML-DSA-87 signature must be rejected"
        );

        // Negative: tampered payload must fail.
        assert!(
            run_with_io(
                &verify_args,
                &mut Cursor::new(b"tampered payload"),
                &mut Vec::new()
            )
            .is_err(),
            "tampered payload must be rejected"
        );
    }

    #[test]
    fn run_with_io_covers_help_unknown_subcommand_missing_flags_and_env_signing() {
        // --help and -h succeed and write usage text.
        for flag in ["--help", "-h"] {
            let mut out = Vec::new();
            run_with_io(
                &strings(&["ucc-e6-verify", flag]),
                &mut Cursor::new(b""),
                &mut out,
            )
            .expect("help flag must succeed");
            let text = String::from_utf8(out).expect("UTF-8 usage");
            assert!(
                text.contains("Usage: ucc-e6-verify"),
                "expected usage output for {flag}, got: {text}"
            );

            // Extra argument after --help / -h must fail.
            let err = run_with_io(
                &strings(&["ucc-e6-verify", flag, "extra"]),
                &mut Cursor::new(b""),
                &mut Vec::new(),
            )
            .expect_err("extra arg after help must fail");
            assert!(
                err.contains("unexpected argument"),
                "expected unexpected argument error, got: {err}"
            );
        }

        // Missing or unknown subcommand returns usage error.
        for args in [
            strings(&["ucc-e6-verify"]),
            strings(&["ucc-e6-verify", "bogus-subcommand"]),
        ] {
            let err = run_with_io(&args, &mut Cursor::new(b""), &mut Vec::new())
                .expect_err("unknown or empty subcommand must fail");
            assert!(
                err.contains("usage: ucc-e6-verify"),
                "expected usage error, got: {err}"
            );
        }

        // verify-hybrid missing required flags fails with clear diagnostic.
        let err_missing_all = run_with_io(
            &strings(&["ucc-e6-verify", "verify-hybrid"]),
            &mut Cursor::new(b"data"),
            &mut Vec::new(),
        )
        .expect_err("verify-hybrid without flags must fail");
        assert!(
            err_missing_all.contains("missing required flag --ed25519-pk"),
            "unexpected error: {err_missing_all}"
        );

        let err_missing_sig = run_with_io(
            &strings(&[
                "ucc-e6-verify",
                "verify-hybrid",
                "--ed25519-pk",
                "aa",
                "--mldsa87-pk",
                "bb",
                "--ed25519-sig",
                "cc",
            ]),
            &mut Cursor::new(b"data"),
            &mut Vec::new(),
        )
        .expect_err("verify-hybrid missing --mldsa87-sig must fail");
        assert!(
            err_missing_sig.contains("missing required flag --mldsa87-sig"),
            "unexpected error: {err_missing_sig}"
        );

        // sign-hybrid via environment variables without --*-seed-file flags.
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let ed_env = EnvVarGuard::new("UCC_E6_ED25519_SEED_HEX");
        let ml_env = EnvVarGuard::new("UCC_E6_MLDSA87_SEED_HEX");
        ed_env.set("41".repeat(SEED_LEN));
        ml_env.set("d1".repeat(SEED_LEN));

        let payload = b"UCC env-signed release payload";
        let mut sign_out = Vec::new();
        run_with_io(
            &strings(&["ucc-e6-verify", "sign-hybrid"]),
            &mut Cursor::new(payload),
            &mut sign_out,
        )
        .expect("sign-hybrid via env must succeed");

        let signed: SignedOutput =
            serde_json::from_slice(&sign_out).expect("valid JSON SignedOutput");
        run_with_io(
            &[
                "ucc-e6-verify".to_string(),
                "verify-hybrid".to_string(),
                "--ed25519-pk".to_string(),
                signed.ed25519_public_key_hex,
                "--mldsa87-pk".to_string(),
                signed.ml_dsa_87_public_key_hex,
                "--ed25519-sig".to_string(),
                signed.ed25519_signature_hex,
                "--mldsa87-sig".to_string(),
                signed.ml_dsa_87_signature_hex,
            ],
            &mut Cursor::new(payload),
            &mut Vec::new(),
        )
        .expect("verify-hybrid must accept env-signed payload");
    }

    #[test]
    fn read_all_enforces_max_payload_limit_and_collect_utf8_args_fails_closed() {
        let small = read_all(&mut Cursor::new(b"ok")).expect("small payload must succeed");
        assert_eq!(small, b"ok");

        let exact = read_all(&mut Cursor::new(vec![0x5au8; MAX_PAYLOAD_BYTES]))
            .expect("payload at exact MAX_PAYLOAD_BYTES must succeed");
        assert_eq!(exact.len(), MAX_PAYLOAD_BYTES);

        let oversized = vec![0u8; MAX_PAYLOAD_BYTES + 1];
        let err = read_all(&mut Cursor::new(oversized)).expect_err("oversized payload must fail");
        assert!(
            err.contains("exceeds maximum allowed size"),
            "unexpected error: {err}"
        );

        let valid = collect_utf8_args([OsString::from("ucc-e6-verify"), OsString::from("--help")])
            .expect("valid UTF-8 args must succeed");
        assert_eq!(valid, strings(&["ucc-e6-verify", "--help"]));

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let err_utf8 = collect_utf8_args([
                OsString::from("ucc-e6-verify"),
                OsString::from_vec(vec![0xff, 0xfe]),
            ])
            .expect_err("non-UTF-8 arg must fail");
            assert!(
                err_utf8.contains("not valid UTF-8"),
                "expected UTF-8 error, got: {err_utf8}"
            );
        }
    }

    #[test]
    fn read_seed_secret_enforces_size_limit_and_utf8_for_seed_files() {
        let dir = TempDirGuard::new("ucc_e6_cli_seed_bounds");
        let seed_file = dir.path().join("bounded.seed");
        let mut flags = BTreeMap::new();
        flags.insert(
            "--ed25519-seed-file".to_string(),
            seed_file.to_string_lossy().into_owned(),
        );

        // Exactly MAX_SEED_FILE_BYTES with whitespace padding around valid hex succeeds.
        let valid_hex = "55".repeat(SEED_LEN);
        let pad_len = MAX_SEED_FILE_BYTES - valid_hex.len();
        write_seed_file(&seed_file, format!("{valid_hex}{}", " ".repeat(pad_len)));
        let exact = read_seed_secret(&flags, "--ed25519-seed-file", "UCC_E6_UNUSED_ENV")
            .expect("seed file at exact MAX_SEED_FILE_BYTES must succeed");
        assert_eq!(*exact, [0x55u8; SEED_LEN]);

        // MAX_SEED_FILE_BYTES + 1 bytes is rejected fail-closed.
        write_seed_file(&seed_file, vec![b'a'; MAX_SEED_FILE_BYTES + 1]);
        let err_oversized = read_seed_secret(&flags, "--ed25519-seed-file", "UCC_E6_UNUSED_ENV")
            .expect_err("oversized seed file must fail");
        assert!(
            err_oversized.contains("exceeds maximum allowed size")
                && err_oversized.contains("--ed25519-seed-file"),
            "unexpected oversized seed error: {err_oversized}"
        );

        // Non-UTF-8 seed file is rejected fail-closed.
        write_seed_file(&seed_file, [0xffu8, 0xfe, 0x00]);
        let err_utf8 = read_seed_secret(&flags, "--ed25519-seed-file", "UCC_E6_UNUSED_ENV")
            .expect_err("non-UTF-8 seed file must fail");
        assert!(
            err_utf8.contains("not valid UTF-8") && err_utf8.contains("--ed25519-seed-file"),
            "unexpected non-UTF-8 seed error: {err_utf8}"
        );
    }

    #[test]
    fn sign_hybrid_rejects_reserved_registry_domains_and_allows_release_evidence() {
        let dir = TempDirGuard::new("ucc_e6_cli_domain_guard");
        let ed_seed_path = dir.path().join("ed25519.seed");
        let ml_seed_path = dir.path().join("mldsa87.seed");
        write_seed_file(&ed_seed_path, "61".repeat(SEED_LEN));
        write_seed_file(&ml_seed_path, "e1".repeat(SEED_LEN));

        let sign_args = vec![
            "ucc-e6-verify".to_string(),
            "sign-hybrid".to_string(),
            "--ed25519-seed-file".to_string(),
            ed_seed_path.to_string_lossy().into_owned(),
            "--mldsa87-seed-file".to_string(),
            ml_seed_path.to_string_lossy().into_owned(),
        ];

        for domain in [
            RECORD_SIGNING_DOMAIN,
            BUNDLE_SIGNING_DOMAIN,
            UPGRADE_SIGNING_DOMAIN,
        ] {
            let mut lp_payload = Vec::with_capacity(8 + domain.len() + 16);
            lp_payload.extend_from_slice(&(domain.len() as u64).to_be_bytes());
            lp_payload.extend_from_slice(domain.as_bytes());
            lp_payload.extend_from_slice(b"forged-tail-data");

            let err = run_with_io(&sign_args, &mut Cursor::new(lp_payload), &mut Vec::new())
                .expect_err("reserved registry domain must be rejected by sign-hybrid");
            assert!(
                err.contains("reserved registry domain") && err.contains(domain),
                "unexpected error for {domain}: {err}"
            );
        }

        // Release-evidence domain used by scripts/check_arch_docs.py remains fully accepted.
        let release_domain = "UCC-RELEASE-EVIDENCE-V3";
        let mut release_payload = Vec::with_capacity(8 + release_domain.len() + 16);
        release_payload.extend_from_slice(&(release_domain.len() as u64).to_be_bytes());
        release_payload.extend_from_slice(release_domain.as_bytes());
        release_payload.extend_from_slice(b"release-evidence-body");

        let mut sign_out = Vec::new();
        run_with_io(
            &sign_args,
            &mut Cursor::new(&release_payload),
            &mut sign_out,
        )
        .expect("UCC-RELEASE-EVIDENCE-V3 payload must be accepted by sign-hybrid");
        let signed: SignedOutput =
            serde_json::from_slice(&sign_out).expect("valid JSON SignedOutput");
        run_with_io(
            &[
                "ucc-e6-verify".to_string(),
                "verify-hybrid".to_string(),
                "--ed25519-pk".to_string(),
                signed.ed25519_public_key_hex,
                "--mldsa87-pk".to_string(),
                signed.ml_dsa_87_public_key_hex,
                "--ed25519-sig".to_string(),
                signed.ed25519_signature_hex,
                "--mldsa87-sig".to_string(),
                signed.ml_dsa_87_signature_hex,
            ],
            &mut Cursor::new(&release_payload),
            &mut Vec::new(),
        )
        .expect("verify-hybrid must accept UCC-RELEASE-EVIDENCE-V3 signature");
    }

    #[test]
    fn sign_hybrid_validates_payload_before_loading_seeds_and_rejects_ucc_e6_prefix() {
        // Non-existent seed paths verify that stdin reading & domain validation run BEFORE
        // touching secret seed files/env.
        let sign_args = strings(&[
            "ucc-e6-verify",
            "sign-hybrid",
            "--ed25519-seed-file",
            "/nonexistent/ucc_e6_test_ed25519.seed",
            "--mldsa87-seed-file",
            "/nonexistent/ucc_e6_test_mldsa87.seed",
        ]);

        for domain in ["UCC-E6-", "UCC-E6-FUTURE-V4"] {
            let mut lp_payload = Vec::with_capacity(8 + domain.len() + 8);
            lp_payload.extend_from_slice(&(domain.len() as u64).to_be_bytes());
            lp_payload.extend_from_slice(domain.as_bytes());
            lp_payload.extend_from_slice(b"body");

            let err = run_with_io(&sign_args, &mut Cursor::new(lp_payload), &mut Vec::new())
                .expect_err("UCC-E6-* length-prefixed domain must be rejected before seed load");
            assert!(
                err.contains("reserved registry domain prefix `UCC-E6-`"),
                "expected reserved prefix error before seed I/O for {domain}, got: {err}"
            );
        }

        // Oversized stdin payload also fails before loading seeds.
        let oversized = vec![0x42u8; MAX_PAYLOAD_BYTES + 1];
        let err_oversized = run_with_io(&sign_args, &mut Cursor::new(oversized), &mut Vec::new())
            .expect_err("oversized payload must be rejected before seed load");
        assert!(
            err_oversized.contains("exceeds maximum allowed size"),
            "expected oversized payload error before seed I/O, got: {err_oversized}"
        );

        // Length-prefixed UCC-RELEASE-EVIDENCE-V3 remains allowed by reject_reserved_registry_domain.
        let release_domain = "UCC-RELEASE-EVIDENCE-V3";
        let mut release_payload = Vec::with_capacity(8 + release_domain.len() + 8);
        release_payload.extend_from_slice(&(release_domain.len() as u64).to_be_bytes());
        release_payload.extend_from_slice(release_domain.as_bytes());
        release_payload.extend_from_slice(b"body");
        reject_reserved_registry_domain(&release_payload)
            .expect("UCC-RELEASE-EVIDENCE-V3 must remain allowed");
    }

    #[test]
    fn read_seed_secret_rejects_directory_and_symlink_paths() {
        let dir = TempDirGuard::new("ucc_e6_cli_seed_non_regular");
        let subdir = dir.path().join("seed_dir");
        fs::create_dir(&subdir).unwrap();

        let mut dir_flags = BTreeMap::new();
        dir_flags.insert(
            "--ed25519-seed-file".to_string(),
            subdir.to_string_lossy().into_owned(),
        );
        let err_dir = read_seed_secret(&dir_flags, "--ed25519-seed-file", "UCC_E6_UNUSED_ENV")
            .expect_err("directory path must be rejected");
        assert!(
            (err_dir.contains("must be a regular file") || err_dir.contains("failed to read"))
                && err_dir.contains("--ed25519-seed-file"),
            "unexpected directory seed error: {err_dir}"
        );

        #[cfg(unix)]
        {
            let target = dir.path().join("real.seed");
            write_seed_file(&target, "77".repeat(SEED_LEN));
            let link = dir.path().join("link.seed");
            std::os::unix::fs::symlink(&target, &link).unwrap();

            let mut link_flags = BTreeMap::new();
            link_flags.insert(
                "--ed25519-seed-file".to_string(),
                link.to_string_lossy().into_owned(),
            );
            let err_symlink =
                read_seed_secret(&link_flags, "--ed25519-seed-file", "UCC_E6_UNUSED_ENV")
                    .expect_err("symlink path must be rejected");
            assert!(
                err_symlink.contains("symlink") && err_symlink.contains("--ed25519-seed-file"),
                "unexpected symlink seed error: {err_symlink}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn read_seed_secret_rejects_fifo_without_blocking() {
        let dir = TempDirGuard::new("ucc_e6_cli_seed_fifo");
        let fifo_path = dir.path().join("seed.fifo");
        let status = match std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
        {
            Ok(status) => status,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let env_truthy = |name: &str| {
                    std::env::var(name).ok().is_some_and(|v| {
                        let trimmed = v.trim();
                        !trimmed.is_empty()
                            && !trimmed.eq_ignore_ascii_case("0")
                            && !trimmed.eq_ignore_ascii_case("false")
                    })
                };
                if env_truthy("CI") || env_truthy("UCC_REQUIRE_MKFIFO_TESTS") {
                    panic!("mkfifo binary is required in CI / UCC_REQUIRE_MKFIFO_TESTS=1: {e}");
                }
                eprintln!("skipping FIFO test: mkfifo not found in PATH ({e})");
                return;
            }
            Err(e) => panic!("failed to invoke mkfifo: {e}"),
        };
        assert!(
            status.success(),
            "mkfifo for seed FIFO path must succeed (status: {status})"
        );

        let mut flags = BTreeMap::new();
        flags.insert(
            "--ed25519-seed-file".to_string(),
            fifo_path.to_string_lossy().into_owned(),
        );
        let start = std::time::Instant::now();
        let err = read_seed_secret(&flags, "--ed25519-seed-file", "UCC_E6_UNUSED_ENV")
            .expect_err("FIFO seed path must be rejected fail-closed");
        assert!(
            err.contains("must be a regular file") && err.contains("--ed25519-seed-file"),
            "unexpected FIFO seed error: {err}"
        );
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "FIFO rejection must complete without blocking"
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_seed_secret_rejects_group_or_world_accessible_seed_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDirGuard::new("ucc_e6_cli_seed_perms");
        let seed_file = dir.path().join("world_readable.seed");
        fs::write(&seed_file, "88".repeat(SEED_LEN)).unwrap();
        fs::set_permissions(&seed_file, fs::Permissions::from_mode(0o644)).unwrap();

        let mut flags = BTreeMap::new();
        flags.insert(
            "--ed25519-seed-file".to_string(),
            seed_file.to_string_lossy().into_owned(),
        );
        let err = read_seed_secret(&flags, "--ed25519-seed-file", "UCC_E6_UNUSED_ENV")
            .expect_err("0644 seed file must be rejected");
        assert!(
            err.contains("group/world permissions") && err.contains("--ed25519-seed-file"),
            "unexpected permissions error: {err}"
        );

        fs::set_permissions(&seed_file, fs::Permissions::from_mode(0o600)).unwrap();
        let ok = read_seed_secret(&flags, "--ed25519-seed-file", "UCC_E6_UNUSED_ENV")
            .expect("0600 seed file must succeed");
        assert_eq!(*ok, [0x88u8; SEED_LEN]);
    }
}
