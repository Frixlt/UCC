// SPDX-License-Identifier: GPL-3.0-or-later
//! Firmware / ACPI / binary Leak-Guard (B5 / C07) for `xtask arch-docs`.

use std::path::Path;
use std::process::Command;

const FORBIDDEN_EXTENSIONS: &[&str] = &[
    ".rom", ".bin", ".dsl", ".aml", ".dat", ".fd", ".cap", ".bio", ".efi", ".fv", ".fw", ".hex",
    ".ihex", ".srec", ".img", ".raw", ".ec", ".dump", ".zip", ".gz", ".xz", ".zst", ".tar", ".7z",
    ".bz2", ".lz4", ".lzma", ".rar", ".cab",
];

const ALLOWED_BINARY_DIRS: &[&str] = &[
    "screenshots/",
    "docs/screenshots/",
    "docs/design/",
    "packaging/",
    "assets/",
    "icons/",
];

const ALLOWED_DESIGN_ASSETS: &[&str] = &[
    "docs/design/UCC-Phase-A.zip",
    "docs/design/v2-phase-b1/threads.mp4",
];

const ALLOWED_IMAGE_EXTENSIONS: &[&str] = &[".png", ".jpg", ".jpeg", ".webp", ".ico", ".icns"];
const MAX_BINARY_BYTES: usize = 64 * 1024;
const CLEANROOM_PREFIX: &str = "tools/cleanroom-stubs/";
const CLEANROOM_MAX_BYTES: usize = 16 * 1024;
const ACPI_SIGNATURES: &[&[u8; 4]] = &[b"DSDT", b"SSDT", b"FACP"];
const ACPI_MAX_LEN: usize = 16 * 1024 * 1024;

pub fn check_firmware_leak_guard(repo_root: &Path) -> Vec<String> {
    let tracked = match list_tracked_files(repo_root) {
        Ok(files) => files,
        Err(e) => return vec![format!("Leak-Guard B5: failed to list tracked files: {e}")],
    };
    let mut errors = Vec::new();
    for rel in tracked {
        check_tracked_file(repo_root, &rel, &mut errors);
    }
    errors
}

fn list_tracked_files(repo_root: &Path) -> Result<Vec<String>, String> {
    #[allow(clippy::disallowed_methods)] // git worktree metadata probe before git ls-files
    if !repo_root.join(".git").exists() {
        return Err("missing .git metadata (refusing to skip Leak-Guard)".to_string());
    }
    let out = Command::new("git")
        .args(["-c", "safe.directory=*", "ls-files", "-z"])
        .current_dir(repo_root)
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    let mut files = Vec::new();
    for part in out.stdout.split(|b| *b == 0) {
        if part.is_empty() {
            continue;
        }
        files.push(String::from_utf8_lossy(part).into_owned());
    }
    Ok(files)
}

fn check_tracked_file(repo_root: &Path, rel: &str, errors: &mut Vec<String>) {
    let lower = rel.to_ascii_lowercase();
    let is_allowed_design_asset = ALLOWED_DESIGN_ASSETS.contains(&rel);
    if !is_allowed_design_asset && FORBIDDEN_EXTENSIONS.iter().any(|ext| lower.ends_with(ext)) {
        errors.push(format!(
            "Leak-Guard B5: forbidden binary/firmware extension tracked in git: `{rel}`."
        ));
        return;
    }
    let full = repo_root.join(rel);
    let data = match crate::read_regular_bytes_nofollow(&full, None) {
        Ok(bytes) => bytes,
        Err(err) => {
            if err.kind() == std::io::ErrorKind::NotFound {
                return;
            }
            errors.push(format!(
                "Leak-Guard B5: failed to safely read tracked file `{rel}`: {err}."
            ));
            return;
        }
    };
    if rel.starts_with(CLEANROOM_PREFIX) && data.len() >= CLEANROOM_MAX_BYTES {
        errors.push(format!(
            "Leak-Guard B5: cleanroom stub `{rel}` exceeds strict 16 KiB limit ({} bytes).",
            data.len()
        ));
    }
    if has_acpi_or_asl_signature(&data) {
        errors.push(format!(
            "Leak-Guard B5: ACPI/ASL firmware signature detected in `{rel}`."
        ));
        return;
    }
    if is_allowed_design_asset {
        return;
    }
    let is_binary = data.contains(&0);
    if !is_binary {
        return;
    }
    let in_allowed_dir = ALLOWED_BINARY_DIRS.iter().any(|dir| rel.starts_with(dir));
    let is_allowed_img = ALLOWED_IMAGE_EXTENSIONS
        .iter()
        .any(|ext| lower.ends_with(ext));
    if in_allowed_dir && is_allowed_img {
        if !has_valid_image_magic(&data, &lower) {
            errors.push(format!(
                "Leak-Guard B5: image `{rel}` has invalid or mismatched magic header."
            ));
        }
        return;
    }
    if data.len() > MAX_BINARY_BYTES {
        errors.push(format!(
            "Leak-Guard B5: oversized binary file `{rel}` ({} bytes > {MAX_BINARY_BYTES}).",
            data.len()
        ));
    }
}

pub fn has_acpi_or_asl_signature(data: &[u8]) -> bool {
    if find_acpi_binary_signature(data).is_some() {
        return true;
    }
    let lower: Vec<u8> = data.iter().map(u8::to_ascii_lowercase).collect();
    has_asl_definition_block(&lower) || has_asl_operation_region_ec(&lower)
}

fn find_acpi_binary_signature(data: &[u8]) -> Option<&'static str> {
    if data.len() < 36 {
        return None;
    }
    for sig in ACPI_SIGNATURES {
        let mut pos = 0;
        while pos + 36 <= data.len() {
            if &data[pos..pos + 4] == *sig {
                let len = u32::from_le_bytes([
                    data[pos + 4],
                    data[pos + 5],
                    data[pos + 6],
                    data[pos + 7],
                ]) as usize;
                if (36..=ACPI_MAX_LEN).contains(&len) && pos + len <= data.len() {
                    let checksum = data[pos..pos + len]
                        .iter()
                        .fold(0u8, |acc, b| acc.wrapping_add(*b));
                    if checksum == 0 {
                        return std::str::from_utf8(*sig).ok();
                    }
                }
            }
            pos += 1;
        }
    }
    None
}

fn has_asl_definition_block(lower: &[u8]) -> bool {
    let needle = b"definitionblock";
    let mut start = 0;
    while let Some(rel) = find_subslice(&lower[start..], needle) {
        let pos = start + rel;
        let left_ok = pos == 0 || !lower[pos - 1].is_ascii_alphanumeric();
        let after = &lower[pos + needle.len()..];
        let trimmed = skip_ascii_ws(after);
        if left_ok && trimmed.starts_with(b"(") {
            return true;
        }
        start = pos + 1;
    }
    false
}

fn has_asl_operation_region_ec(lower: &[u8]) -> bool {
    let needle = b"operationregion";
    let mut start = 0;
    while let Some(rel) = find_subslice(&lower[start..], needle) {
        let pos = start + rel;
        let left_ok = pos == 0 || !lower[pos - 1].is_ascii_alphanumeric();
        let after = skip_ascii_ws(&lower[pos + needle.len()..]);
        if left_ok && after.starts_with(b"(") {
            if let Some(close) = after.iter().position(|b| *b == b')') {
                let args = &after[1..close];
                if let Some(comma) = args.iter().position(|b| *b == b',') {
                    let region = skip_ascii_ws(&args[comma + 1..]);
                    if region.starts_with(b"embeddedcontrol")
                        || region.starts_with(b"0x03")
                        || region.starts_with(b"0x3")
                    {
                        return true;
                    }
                }
            }
        }
        start = pos + 1;
    }
    false
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn skip_ascii_ws(mut s: &[u8]) -> &[u8] {
    while let Some((first, rest)) = s.split_first() {
        if first.is_ascii_whitespace() {
            s = rest;
        } else {
            break;
        }
    }
    s
}

fn has_valid_image_magic(data: &[u8], lower_rel: &str) -> bool {
    if lower_rel.ends_with(".png") {
        data.starts_with(b"\x89PNG\r\n\x1a\n")
    } else if lower_rel.ends_with(".jpg") || lower_rel.ends_with(".jpeg") {
        data.starts_with(b"\xff\xd8\xff")
    } else if lower_rel.ends_with(".webp") {
        data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP"
    } else if lower_rel.ends_with(".ico") {
        data.starts_with(b"\x00\x00\x01\x00")
    } else if lower_rel.ends_with(".icns") {
        data.starts_with(b"icns")
    } else {
        false
    }
}
