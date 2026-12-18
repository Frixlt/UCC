// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]
pub mod arch_check;
pub mod maintenance;
pub mod phase3_check;
pub mod release;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Error, ErrorKind, Read as _, Write as _};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
pub const MAX_REGULAR_TEXT_BYTES: u64 = 16 * 1024 * 1024;
pub(crate) fn cargo_bin() -> std::ffi::OsString {
    std::env::var_os("CARGO")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "cargo".into())
}
pub fn sha256_reader<R: io::Read>(reader: &mut R) -> io::Result<String> {
    let mut c = Command::new("sha256sum")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut w) = c.stdin.take() {
        io::copy(reader, &mut w)?;
    }
    let out = c.wait_with_output()?;
    let s = String::from_utf8_lossy(&out.stdout);
    let hex = s.split_whitespace().next().unwrap_or("").to_lowercase();
    (out.status.success() && hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .then_some(hex)
        .ok_or_else(|| {
            let err_msg = String::from_utf8_lossy(&out.stderr);
            Error::other(format!("sha256sum failed: {}", err_msg.trim()))
        })
}
pub fn sha256_hex(data: &[u8]) -> io::Result<String> {
    sha256_reader(&mut &*data)
}
pub fn resolve_cargo_target_dir(repo_root: &Path) -> Result<PathBuf, String> {
    match std::env::var_os("CARGO_TARGET_DIR").filter(|v| !v.is_empty()) {
        None => Ok(repo_root.join("target")),
        Some(v) if Path::new(&v).is_absolute() => Ok(PathBuf::from(v)),
        Some(v) => std::env::current_dir()
            .map(|d| d.join(v))
            .map_err(|e| e.to_string()),
    }
}
pub fn read_regular_bytes_nofollow(path: &Path, max_bytes: Option<u64>) -> io::Result<Vec<u8>> {
    let mut o = OpenOptions::new();
    o.read(true);
    #[cfg(unix)]
    o.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    let f = o.open(path)?;
    if !f.metadata()?.is_file() {
        return Err(Error::new(ErrorKind::InvalidInput, "not a regular file"));
    }
    let mut buf = Vec::new();
    if let Some(limit) = max_bytes {
        f.take(limit.saturating_add(1)).read_to_end(&mut buf)?;
        if buf.len() as u64 > limit {
            return Err(Error::new(ErrorKind::InvalidData, "file too large"));
        }
    } else {
        let mut f = f;
        f.read_to_end(&mut buf)?;
    }
    Ok(buf)
}
pub fn read_regular_to_string_nofollow(path: &Path) -> io::Result<String> {
    let buf = read_regular_bytes_nofollow(path, Some(MAX_REGULAR_TEXT_BYTES))?;
    String::from_utf8(buf).map_err(|e| Error::new(ErrorKind::InvalidData, e))
}
pub fn load_toml(p: &Path) -> Result<toml_edit::DocumentMut, String> {
    let raw = read_regular_to_string_nofollow(p).map_err(|e| format!("{}: {e}", p.display()))?;
    raw.parse().map_err(|e| format!("{}: {e}", p.display()))
}
pub fn walk_files_sorted(dir: &Path, ext: &str, skip_hidden: bool) -> Result<Vec<PathBuf>, String> {
    let m = fs::symlink_metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if m.file_type().is_symlink() || !m.is_dir() {
        return Err(format!("not a regular directory: {}", dir.display()));
    }
    let (mut out, mut stack) = (Vec::new(), vec![dir.to_path_buf()]);
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).map_err(|e| format!("{}: {e}", d.display()))? {
            let e = e.map_err(|e| e.to_string())?;
            let nm = e.file_name();
            let n = nm.to_string_lossy();
            let skip = (skip_hidden && n.starts_with('.'))
                || matches!(n.as_ref(), "target" | "build" | "node_modules");
            if skip {
                continue;
            }
            let ft = e.file_type().map_err(|er| er.to_string())?;
            if ft.is_symlink() {
                return Err(format!("symlink forbidden: {}", e.path().display()));
            }
            if ft.is_dir() {
                // Keep generated packages and local builds out of the repository
                // JSON scan. A crate's own src/ must still be walked.
                if skip_hidden && ext == "json" {
                    let output = d == dir
                        && (matches!(n.as_ref(), "pkg" | "src" | "artifacts" | "dist")
                            || n.starts_with("build-"));
                    let dkms_output = matches!(n.as_ref(), "pkg" | "src")
                        && d == dir.join("kernel/uwcc-rs/packaging/arch");
                    if output || dkms_output {
                        continue;
                    }
                }
                stack.push(e.path());
            } else if ft.is_file() && Path::new(&nm).extension().is_some_and(|x| x == ext) {
                out.push(e.path());
            }
        }
    }
    out.sort();
    Ok(out)
}
fn random_suffix() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u64(nanos);
    hasher.write_u32(std::process::id());
    hasher.finish()
}
fn tmp_path(dest: &Path) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let b = dest.file_name().and_then(|n| n.to_str()).unwrap_or("ucc");
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let r = random_suffix();
    dest.with_file_name(format!(".{b}.tmp.{}.{n}.{r:016x}", std::process::id()))
}
pub fn atomic_write_bytes(dest: &Path, data: &[u8], mode: Option<u32>) -> io::Result<()> {
    if let Some(p) = dest.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(p)?;
    }
    let mut o = OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    o.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let mut tmp = PathBuf::new();
    let mut file_opt = None;
    let mut last_err = None;
    for _ in 0..16 {
        let candidate = tmp_path(dest);
        match o.open(&candidate) {
            Ok(f) => {
                tmp = candidate;
                file_opt = Some(f);
                break;
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => last_err = Some(e),
            Err(e) => return Err(e),
        }
    }
    let mut file = file_opt.ok_or_else(|| {
        last_err.unwrap_or_else(|| Error::new(ErrorKind::AlreadyExists, "temp file collision"))
    })?;
    let res = file.write_all(data).and_then(|()| {
        #[cfg(unix)]
        if let Some(m) = mode.or_else(|| {
            fs::symlink_metadata(dest)
                .ok()
                .filter(|x| x.is_file())
                .map(|x| x.permissions().mode())
        }) {
            file.set_permissions(fs::Permissions::from_mode(m & 0o777))?;
        }
        #[cfg(not(unix))]
        let _ = mode;
        file.sync_all()
    });
    drop(file);
    res.and_then(|()| {
        #[cfg(unix)]
        let parent_dir = match dest.parent().filter(|p| !p.as_os_str().is_empty()) {
            Some(parent) => Some(
                OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC)
                    .open(parent)?,
            ),
            None => None,
        };
        fs::rename(&tmp, dest)?;
        #[cfg(unix)]
        if let Some(dir) = parent_dir {
            let _ = dir.sync_all();
        }
        Ok(())
    })
    .inspect_err(|_| drop(fs::remove_file(&tmp)))
}
pub fn atomic_symlink(target: &Path, link_path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        if let Some(p) = link_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(p)?;
        }
        let mut tmp = PathBuf::new();
        let mut created = false;
        let mut last_err = None;
        for _ in 0..16 {
            let candidate = tmp_path(link_path);
            match std::os::unix::fs::symlink(target, &candidate) {
                Ok(()) => {
                    tmp = candidate;
                    created = true;
                    break;
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => last_err = Some(e),
                Err(e) => return Err(e),
            }
        }
        if !created {
            return Err(last_err.unwrap_or_else(|| {
                Error::new(ErrorKind::AlreadyExists, "temp symlink collision")
            }));
        }
        fs::rename(&tmp, link_path).inspect_err(|_| drop(fs::remove_file(&tmp)))
    }
    #[cfg(not(unix))]
    {
        let _ = (target, link_path);
        Err(Error::new(ErrorKind::Unsupported, "symlinks unsupported"))
    }
}
fn tget<'a>(doc: &'a toml_edit::DocumentMut, path: &[&str]) -> Option<&'a toml_edit::Item> {
    let mut it = doc.as_item();
    for k in path {
        it = it.get(k)?;
    }
    Some(it)
}
pub fn verify_workspace_msrv_and_members(repo_root: &Path) -> Result<(String, usize), String> {
    let doc = load_toml(&repo_root.join("Cargo.toml"))?;
    let msrv = tget(&doc, &["workspace", "package", "rust-version"])
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or("Missing rust-version")?;
    let dirs = resolve_workspace_member_dirs(repo_root)?;
    if dirs.is_empty() {
        return Err("No members".into());
    }
    for d in &dirs {
        let mdoc = load_toml(&d.join("Cargo.toml"))?;
        let ok = tget(&mdoc, &["package", "rust-version", "workspace"]).and_then(|v| v.as_bool());
        if ok != Some(true) {
            return Err(format!(
                "{}/Cargo.toml missing rust-version.workspace = true",
                d.display()
            ));
        }
    }
    Ok((msrv.into(), dirs.len()))
}
pub fn resolve_workspace_member_dirs(root: &Path) -> Result<Vec<PathBuf>, String> {
    let doc = load_toml(&root.join("Cargo.toml"))?;
    let mut dirs = Vec::new();
    let arr = tget(&doc, &["workspace", "members"])
        .and_then(|m| m.as_array())
        .ok_or("Missing members")?;
    for item in arr {
        let pat = item.as_str().ok_or("Non-string member")?;
        if let Some(pre) = pat.strip_suffix("/*") {
            for e in fs::read_dir(root.join(pre)).map_err(|e| e.to_string())? {
                let p = e.map_err(|e| e.to_string())?.path();
                if p.join("Cargo.toml").is_file() {
                    dirs.push(p);
                }
            }
        } else if root.join(pat).join("Cargo.toml").is_file() {
            dirs.push(root.join(pat));
        }
    }
    dirs.sort();
    dirs.dedup();
    Ok(dirs)
}
pub type KvArgs<'a> = (BTreeMap<&'a str, &'a str>, BTreeSet<&'a str>, Vec<&'a str>);
pub fn parse_kv<'a>(a: &'a [String], fl: &str, bl: &str) -> Result<KvArgs<'a>, String> {
    let (mut kv, mut bs, mut p, mut raw, mut i) =
        (BTreeMap::new(), BTreeSet::new(), Vec::new(), false, 0);
    let has = |l: &str, s: &str| l.split_whitespace().any(|x| x == s);
    while i < a.len() {
        let s = a[i].as_str();
        if !raw && s == "--" {
            raw = true;
        } else if !raw && has(bl, s) {
            bs.insert(s)
                .then_some(())
                .ok_or_else(|| format!("Dup {s}"))?;
        } else if !raw && has(fl, s) {
            i += 1;
            let v = a.get(i).filter(|x| !x.is_empty()).ok_or(format!("{s}?"))?;
            if kv.insert(s, v.as_str()).is_some() {
                return Err(format!("Dup {s}"));
            }
        } else if (!raw && s.starts_with('-')) || s.is_empty() {
            return Err(format!("Invalid arg: {s}"));
        } else {
            p.push(s);
        }
        i += 1;
    }
    Ok((kv, bs, p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn json_scan_skips_makepkg_output_but_rejects_source_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for base in [root.to_owned(), root.join("kernel/uwcc-rs/packaging/arch")] {
            for stage in ["pkg", "src"] {
                let output = base.join(stage);
                fs::create_dir_all(&output).unwrap();
                std::os::unix::fs::symlink("service", output.join("alias")).unwrap();
            }
        }
        for stage in ["artifacts", "build-local", "dist"] {
            let output = root.join(stage);
            fs::create_dir(&output).unwrap();
            fs::write(output.join("generated.json"), "{}").unwrap();
        }
        let source = root.join("crates/foo/src");
        fs::create_dir_all(&source).unwrap();
        let json = source.join("config.json");
        fs::write(&json, "{}").unwrap();
        assert_eq!(walk_files_sorted(root, "json", true).unwrap(), [json]);
        std::os::unix::fs::symlink("config.json", source.join("alias")).unwrap();
        assert!(walk_files_sorted(root, "json", true).is_err());
    }

    #[test]
    fn sha256_and_atomic_write_work() {
        assert_eq!(
            sha256_hex(b"").unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc").unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sub/test.txt");
        atomic_write_bytes(&file, b"hello", Some(0o644)).unwrap();
        assert_eq!(read_regular_to_string_nofollow(&file).unwrap(), "hello");
        #[cfg(unix)]
        {
            let link = dir.path().join("link.txt");
            atomic_symlink(&file, &link).unwrap();
            assert!(read_regular_to_string_nofollow(&link).is_err());

            // Symlinked parent directory must fail BEFORE overwriting the target file.
            let real_dir = dir.path().join("real_dir");
            fs::create_dir_all(&real_dir).unwrap();
            let real_file = real_dir.join("keep.txt");
            fs::write(&real_file, b"original").unwrap();
            let dir_link = dir.path().join("dir_link");
            std::os::unix::fs::symlink(&real_dir, &dir_link).unwrap();
            assert!(atomic_write_bytes(&dir_link.join("keep.txt"), b"overwritten", None).is_err());
            assert_eq!(fs::read(&real_file).unwrap(), b"original");
        }
    }
}
