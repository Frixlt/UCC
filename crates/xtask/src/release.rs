// SPDX-License-Identifier: GPL-3.0-or-later
//! Version checking and release bumping across repository manifests.
use crate::arch_check::VERSIONED_MANIFEST_REL_PATHS as MANIFESTS;
const STANDALONE_CARGO: &[&str] = &[];
fn all_manifests() -> impl Iterator<Item = &'static str> {
    MANIFESTS.iter().chain(STANDALONE_CARGO).copied()
}
fn cargo_ver<'a>(doc: &'a toml_edit::DocumentMut, rel: &str) -> Option<&'a str> {
    let pkg = if rel.starts_with("crates/") {
        doc.get("package")
    } else {
        doc.get("workspace").and_then(|w| w.get("package"))
    };
    pkg?.get("version")?.as_str().filter(|s| !s.is_empty())
}
use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
pub fn run_release_cli(root: &Path, args: &[String]) -> Result<String, String> {
    let (kv, bs, p) = crate::parse_kv(args, "--tarball --sha256", "--dry-run")?;
    if kv.len() > 1 {
        return Err("Cannot specify both --tarball and --sha256".into());
    }
    let [ver] = p.as_slice() else {
        return Err("Usage: release <X.Y.Z[-pre]>".into());
    };
    let sha = if let Some(&t) = kv.get("--tarball") {
        let mut f = File::open(t).map_err(|e| format!("{t}: {e}"))?;
        let m = f.metadata().map_err(|e| format!("{t}: {e}"))?;
        if !m.is_file() || m.len() == 0 {
            return Err(format!("'{t}' must be non-empty regular file"));
        }
        Some(crate::sha256_reader(&mut f).map_err(|e| format!("{t}: {e}"))?)
    } else {
        kv.get("--sha256")
            .map(|d| validate_sha256_hex(d))
            .transpose()?
    };
    let dry = bs.contains("--dry-run");
    let (ch, u) = execute_release(root, ver, dry, sha.as_deref())?;
    Ok(format!(
        "Release {ver} (dry_run={dry}): {} files, sha={u}",
        ch.len()
    ))
}
pub fn validate_sha256_hex(digest: &str) -> Result<String, String> {
    let t = digest.trim();
    (t.len() == 64 && t.bytes().all(|b| b.is_ascii_hexdigit()) && !t.bytes().all(|b| b == b'0'))
        .then(|| t.to_ascii_lowercase())
        .ok_or_else(|| format!("Invalid SHA-256 '{digest}'"))
}
pub fn validate_bash_syntax(content: &str) -> Result<(), String> {
    let mut cmd = Command::new("bash");
    cmd.arg("-n")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Err(format!("`bash -n`: {e}")),
    };
    if let Some(mut w) = child.stdin.take() {
        let _ = w.write_all(content.as_bytes());
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("`bash -n`: {e}"))?;
    let err = || String::from_utf8_lossy(&out.stderr).trim().into();
    out.status.success().then_some(()).ok_or_else(err)
}
pub fn rewrite_pkgbuild_sha256(content: &str, sha256: &str) -> Result<String, String> {
    let sha = validate_sha256_hex(sha256)?;
    let mut ls: Vec<String> = content.lines().map(str::to_string).collect();
    let ok = set_pfx(&mut ls, "_release_sha256=", &format!("'{sha}'"))
        || set_pfx(&mut ls, "sha256sums=(", &format!("'{sha}')"));
    ok.then(|| join_lines(&ls, content))
        .ok_or_else(|| "No sha256 in PKGBUILD".into())
}
#[rustfmt::skip]
pub fn validate_semver(ver: &str) -> Result<(), String> {
    let (core, pre) = ver.split_once('-').map_or((ver, None), |(c, p)| (c, Some(p)));
    let num = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && !(s.len() > 1 && s.starts_with('0'));
    let parts: Vec<&str> = core.split('.').collect();
    let ok_core = !ver.starts_with('v') && parts.len() == 3 && parts.iter().all(|p| num(p));
    let ok_pre = pre.is_none_or(|p| !p.is_empty() && p.split('.').all(|s| {
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric()) && (!s.bytes().all(|b| b.is_ascii_digit()) || num(s))
    }));
    (ok_core && ok_pre).then_some(()).ok_or_else(|| format!("Invalid SemVer '{ver}'"))
}
#[rustfmt::skip]
fn join_lines(ls: &[String], orig: &str) -> String { format!("{}{}", ls.join("\n"), if orig.ends_with('\n') { "\n" } else { "" }) }
#[rustfmt::skip]
fn arch_ver(v: &str) -> String { v.split_once('-').map_or_else(|| v.into(), |(b, p)| format!("{b}{}", p.replace(['-', '.'], ""))) }
#[rustfmt::skip]
fn quoted(s: &str) -> Option<&str> { s.split_once('"')?.1.split_once('"').map(|(v, _)| v) }
#[rustfmt::skip]
fn get_pfx<'a>(t: &'a str, p: &str) -> Option<&'a str> { t.lines().find_map(|l| l.strip_prefix(p)).map(str::trim) }
#[rustfmt::skip]
fn set_pfx(ls: &mut [String], p: &str, v: &str) -> bool { ls.iter_mut().find(|l| l.starts_with(p)).map(|l| *l = format!("{p}{v}")).is_some() }
fn set_q(ls: &mut [String], pred: impl Fn(&str) -> bool, v: &str) -> bool {
    let Some(l) = ls.iter_mut().find(|l| pred(l)) else {
        return false;
    };
    let Some((h, (_, t))) = l
        .split_once('"')
        .and_then(|(h, r)| Some((h, r.split_once('"')?)))
    else {
        return false;
    };
    *l = format!("{h}\"{v}\"{t}");
    true
}
fn read_manifest(rel: &str, text: &str) -> Result<String, String> {
    let e = |m: &str| format!("{rel}: {m}");
    match rel {
        r if r.ends_with("Cargo.toml") => {
            let doc: toml_edit::DocumentMut = text.parse().map_err(|x| e(&format!("{x}")))?;
            cargo_ver(&doc, rel)
                .map(str::to_string)
                .ok_or_else(|| e("missing version"))
        }
        "CMakeLists.txt" => {
            let (mut in_p, mut base, mut pre) = (false, None, "");
            for l in text.lines().map(str::trim) {
                in_p |= l.starts_with("project(") && l.contains("ucc");
                if in_p {
                    base = l
                        .strip_prefix("VERSION ")
                        .and_then(|r| r.split_whitespace().next())
                        .or(base);
                    in_p = !l.contains(')');
                }
                if l.starts_with("set(") && l.contains("UCC_PRERELEASE") && !l.contains("${") {
                    pre = quoted(l).unwrap_or("");
                }
            }
            let b = base.ok_or_else(|| e("missing VERSION"))?;
            Ok(if pre.is_empty() {
                b.into()
            } else {
                format!("{b}-{pre}")
            })
        }
        "libucc-dbus/CMakeLists.txt" => text
            .lines()
            .filter(|l| l.contains("_ucc_dbus_ver"))
            .filter_map(quoted)
            .find(|x| !x.starts_with('$'))
            .map(str::to_string)
            .ok_or_else(|| e("no ver")),
        "PKGBUILD" | "kernel/uwcc-rs/packaging/arch/PKGBUILD" => {
            validate_bash_syntax(text).map_err(|m| e(&m))?;
            let k = if rel == "PKGBUILD" {
                "_distver="
            } else {
                "_dkms_ver="
            };
            let pv = get_pfx(text, "pkgver=").ok_or_else(|| e("missing pkgver"))?;
            let dv = get_pfx(text, k)
                .ok_or_else(|| e("missing distver"))?
                .trim_matches(['\'', '"']);
            (pv == arch_ver(dv))
                .then(|| dv.into())
                .ok_or_else(|| e("pkgver mismatch"))
        }
        "ucc.spec" => {
            let dv = get_pfx(text, "%global dist_version ").ok_or_else(|| e("no dist_version"))?;
            let rv = get_pfx(text, "Version:").ok_or_else(|| e("no Version"))?;
            (rv == dv.replace('-', "~"))
                .then(|| dv.into())
                .ok_or_else(|| e("Version mismatch"))
        }
        "package.nix" => text
            .lines()
            .find_map(|l| l.contains("version ? \"").then_some(l).and_then(quoted))
            .map(str::to_string)
            .ok_or_else(|| e("missing version")),
        "debian/changelog" => {
            let l = text
                .lines()
                .find(|l| !l.trim().is_empty())
                .ok_or_else(|| e("empty"))?;
            let v = l.strip_prefix("ucc (1:").and_then(|r| r.split_once(')'));
            Ok(v.ok_or_else(|| e("bad header"))?.0.replace('~', "-"))
        }
        "kernel/uwcc-rs/dkms.conf" => get_pfx(text, "PACKAGE_VERSION=")
            .map(|s| s.trim_matches('"').into())
            .ok_or_else(|| e("missing PACKAGE_VERSION")),
        _ => Err(e("unknown manifest")),
    }
}
fn rewrite_manifest(rel: &str, text: &str, ver: &str) -> Result<String, String> {
    let e = |m: &str| format!("{rel}: {m}");
    let (base, pre) = ver.split_once('-').map_or((ver, ""), |(b, p)| (b, p));
    let mut ls: Vec<String> = text.lines().map(str::to_string).collect();
    let ok = match rel {
        r if r.ends_with("Cargo.toml") => {
            let doc: toml_edit::DocumentMut = text.parse().map_err(|x| e(&format!("{x}")))?;
            cargo_ver(&doc, rel).ok_or_else(|| e("no ver"))?;
            let hdr = if rel.starts_with("crates/") {
                "[package]"
            } else {
                "[workspace.package]"
            };
            let (mut in_s, mut hit) = (false, false);
            for l in &mut ls {
                let t = l.trim();
                if t.starts_with('[') {
                    in_s = t == hdr;
                } else if in_s && t.starts_with("version") && t.contains('=') {
                    (*l, hit) = (format!("version = \"{ver}\""), true);
                    break;
                }
            }
            hit
        }
        "CMakeLists.txt" => {
            let (mut in_p, mut hv) = (false, false);
            for l in &mut ls {
                let t = l.trim();
                in_p |= t.starts_with("project(") && t.contains("ucc");
                if in_p && t.starts_with("VERSION ") {
                    let ind = &l[..l.len() - l.trim_start().len()];
                    (*l, hv) = (format!("{ind}VERSION {base}"), true);
                }
                in_p &= !l.contains(')');
            }
            let p = |l: &str| {
                let t = l.trim_start();
                t.starts_with("set(") && t.contains("UCC_PRERELEASE") && !t.contains("${")
            };
            hv && set_q(&mut ls, p, pre)
        }
        "libucc-dbus/CMakeLists.txt" => set_q(
            &mut ls,
            |l| l.contains("_ucc_dbus_ver") && !l.contains("${") && l.contains('"'),
            base,
        ),
        "PKGBUILD" | "kernel/uwcc-rs/packaging/arch/PKGBUILD" => {
            let k = if rel == "PKGBUILD" {
                "_distver="
            } else {
                "_dkms_ver="
            };
            let pv = arch_ver(ver);
            let old_pv = get_pfx(text, "pkgver=");
            let old_dv = get_pfx(text, k).map(|o| o.trim_matches(['\'', '"']));
            let ver_changed = old_pv.is_some_and(|o| o != pv) || old_dv.is_some_and(|o| o != ver);
            let ok_ver = set_pfx(&mut ls, "pkgver=", &pv) && set_pfx(&mut ls, k, ver);
            if ok_ver && ver_changed {
                set_pfx(&mut ls, "pkgrel=", "1");
            }
            ok_ver
        }
        "ucc.spec" => {
            let rv_val = ver.replace('-', "~");
            let old_dv = get_pfx(text, "%global dist_version ");
            let old_rv = get_pfx(text, "Version:");
            let ver_changed =
                old_dv.is_some_and(|o| o != ver) || old_rv.is_some_and(|o| o != rv_val);
            let rv = format!("        {rv_val}");
            let ok_ver =
                set_pfx(&mut ls, "%global dist_version ", ver) && set_pfx(&mut ls, "Version:", &rv);
            if ok_ver && ver_changed {
                set_pfx(&mut ls, "Release:", "        1%{?dist}");
            }
            ok_ver
        }
        "package.nix" => set_q(&mut ls, |l| l.contains("version ? \""), ver),
        "debian/changelog" => ls
            .iter_mut()
            .find_map(|l| {
                let tail = l.starts_with("ucc (1:").then(|| l.split_once(')'))??.1;
                *l = format!("ucc (1:{}){tail}", ver.replace('-', "~"));
                Some(())
            })
            .is_some(),
        "kernel/uwcc-rs/dkms.conf" => set_pfx(&mut ls, "PACKAGE_VERSION=", &format!("\"{ver}\"")),
        _ => return Err(e("unknown manifest")),
    };
    let out = ok
        .then(|| join_lines(&ls, text))
        .ok_or_else(|| e("version field not found"))?;
    if rel.ends_with("PKGBUILD") {
        validate_bash_syntax(&out).map_err(|m| e(&m))?;
    }
    Ok(out)
}
pub fn read_versions_in_root(root: &Path) -> Result<Vec<(String, String)>, String> {
    all_manifests()
        .map(|rel| {
            let s = crate::read_regular_to_string_nofollow(&root.join(rel))
                .map_err(|e| format!("{rel}: {e}"))?;
            Ok((rel.into(), read_manifest(rel, &s)?))
        })
        .collect()
}
pub fn check_versions_in_root(root: &Path) -> Result<Vec<(String, String)>, String> {
    let versions = read_versions_in_root(root)?;
    for (rel, v) in &versions {
        validate_semver(v).map_err(|e| format!("{rel}: {e}"))?;
    }
    let exp = versions[0].1.clone();
    let base = exp.split_once('-').map_or(exp.as_str(), |(b, _)| b);
    #[rustfmt::skip]
    let bad: Vec<_> = versions.iter()
        .filter(|(r, v)| v != &exp && !(r == "libucc-dbus/CMakeLists.txt" && v == base))
        .map(|(r, v)| format!("{r}={v}")).collect();
    let err = || format!("Version mismatch ({exp}): {}", bad.join(", "));
    bad.is_empty().then_some(versions).ok_or_else(err)
}
#[rustfmt::skip]
pub fn execute_release(root: &Path, version: &str, dry_run: bool, resolved_sha: Option<&str>) -> Result<(Vec<PathBuf>, bool), String> {
    validate_semver(version)?;
    let sha = resolved_sha.map(validate_sha256_hex).transpose()?;
    let (mut planned, mut sha_updated) = (Vec::new(), false);
    for rel in all_manifests() {
        let path = root.join(rel);
        let orig =
            crate::read_regular_to_string_nofollow(&path).map_err(|e| format!("{rel}: {e}"))?;
        let mut next = rewrite_manifest(rel, &orig, version)?;
        let vc = next != orig;
        if let Some(ref d) = sha {
            if rel.ends_with("PKGBUILD") {
                let s = rewrite_pkgbuild_sha256(&next, d)?;
                validate_bash_syntax(&s).map_err(|m| format!("{rel}: {m}"))?;
                (sha_updated, next) = (sha_updated || s != next, s);
            }
        }
        if next != orig {
            planned.push((path, next, vc));
        }
    }
    if !dry_run {
        for (p, body, _) in &planned {
            crate::atomic_write_bytes(p, body.as_bytes(), None).map_err(|e| e.to_string())?;
        }
    }
    let changed = planned.into_iter().filter(|x| x.2).map(|x| x.0).collect();
    Ok((changed, sha_updated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const SHA_A: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn semver_sha256_and_bash_validation() {
        assert!(validate_semver("1.2.0").is_ok());
        assert!(validate_semver("1.2.0-rc.1").is_ok());
        assert!(validate_semver("v1.2.0").is_err());
        assert!(validate_semver("01.2.0").is_err());
        assert!(validate_semver("1.2.0-rc.01").is_err());
        assert_eq!(validate_sha256_hex(&SHA_A.to_uppercase()).unwrap(), SHA_A);
        assert!(validate_sha256_hex("not-hex").is_err());
        assert!(validate_bash_syntax("pkgver=1.2.0\n").is_ok());
        if Command::new("bash").arg("--version").output().is_ok() {
            assert!(validate_bash_syntax("if true; then\n").is_err());
        }
    }

    #[test]
    fn check_and_bump_all_ten_manifests() {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        for d in [
            "tools",
            "libucc-dbus",
            "kernel/uwcc-rs/packaging/arch",
            "debian",
        ] {
            fs::create_dir_all(r.join(d)).unwrap();
        }
        fs::write(
            r.join("Cargo.toml"),
            "[workspace.package]\nversion = \"1.2.0\"\n",
        )
        .unwrap();
        fs::write(
            r.join("tools/Cargo.toml"),
            "[workspace.package]\nversion = \"1.2.0\"\n",
        )
        .unwrap();
        fs::write(
            r.join("CMakeLists.txt"),
            "project( ucc\n  VERSION 1.2.0\n)\nset( UCC_PRERELEASE \"\" )\n",
        )
        .unwrap();
        fs::write(
            r.join("libucc-dbus/CMakeLists.txt"),
            "set( _ucc_dbus_ver \"${CMAKE_PROJECT_VERSION}\" )\nset( _ucc_dbus_ver \"1.2.0\" )\n",
        )
        .unwrap();
        fs::write(r.join("PKGBUILD"), "pkgver=1.2.0\n_distver=1.2.0\npkgrel=2\n_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n").unwrap();
        fs::write(r.join("kernel/uwcc-rs/packaging/arch/PKGBUILD"), "pkgver=1.2.0\n_dkms_ver=1.2.0\npkgrel=2\n_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'\n").unwrap();
        fs::write(
            r.join("ucc.spec"),
            "%global dist_version 1.2.0\nVersion:        1.2.0\nRelease:        2%{?dist}\n",
        )
        .unwrap();
        fs::write(r.join("package.nix"), "{\n  version ? \"1.2.0\",\n}:\n").unwrap();
        fs::write(
            r.join("debian/changelog"),
            "ucc (1:1.2.0) unstable; urgency=medium\n",
        )
        .unwrap();
        fs::write(
            r.join("kernel/uwcc-rs/dkms.conf"),
            "PACKAGE_VERSION=\"1.2.0\"\n",
        )
        .unwrap();
        assert_eq!(check_versions_in_root(r).unwrap().len(), 10);
        // Same-version SHA-256 stamp must preserve pkgrel=2 and report zero version changes.
        let (changed_same, sha_updated_same) =
            execute_release(r, "1.2.0", false, Some(SHA_A)).unwrap();
        for pb in [
            "PKGBUILD",
            "kernel/uwcc-rs/packaging/arch/PKGBUILD",
            "ucc.spec",
        ] {
            assert!(
                !changed_same.contains(&r.join(pb)),
                "{pb} unexpectedly in changed_same"
            );
        }
        assert!(sha_updated_same);
        for pb in ["PKGBUILD", "kernel/uwcc-rs/packaging/arch/PKGBUILD"] {
            let body = fs::read_to_string(r.join(pb)).unwrap();
            assert!(body.contains("pkgrel=2"), "{pb} lost pkgrel=2:\n{body}");
            assert!(body.contains(SHA_A), "{pb} missing SHA_A:\n{body}");
        }
        let spec_same = fs::read_to_string(r.join("ucc.spec")).unwrap();
        assert!(
            spec_same.contains("Release:        2%{?dist}"),
            "ucc.spec lost Release: 2%{{?dist}}:\n{spec_same}"
        );
        // Version bump must reset pkgrel=1 across both PKGBUILDs.
        let (changed, sha_updated) = execute_release(r, "1.3.0", false, Some(SHA_A)).unwrap();
        assert_eq!(changed.len(), 10);
        assert!(!sha_updated);
        assert!(check_versions_in_root(r)
            .unwrap()
            .iter()
            .all(|(_, v)| v == "1.3.0"));
        for pb in ["PKGBUILD", "kernel/uwcc-rs/packaging/arch/PKGBUILD"] {
            let body = fs::read_to_string(r.join(pb)).unwrap();
            assert!(body.contains("pkgrel=1"), "{pb} missing pkgrel=1:\n{body}");
            assert!(body.contains(SHA_A), "{pb} missing SHA_A:\n{body}");
        }
        let spec_bumped = fs::read_to_string(r.join("ucc.spec")).unwrap();
        assert!(
            spec_bumped.contains("Release:        1%{?dist}"),
            "ucc.spec missing Release: 1%{{?dist}}:\n{spec_bumped}"
        );
    }

    #[test]
    fn validate_sha256_hex_rejects_all_zero_placeholder() {
        let zero_sha = "0".repeat(64);
        assert!(
            validate_sha256_hex(&zero_sha).is_err(),
            "all-zero placeholder SHA-256 must be rejected"
        );
        assert!(validate_sha256_hex(SHA_A).is_ok());
    }

    #[test]
    fn rewrite_libucc_dbus_skips_not_guard_line() {
        let sample = concat!(
            "set( _ucc_dbus_ver \"${CMAKE_PROJECT_VERSION}\" )\n",
            "if( NOT _ucc_dbus_ver )\n",
            "  set( _ucc_dbus_ver \"1.2.0\" )\n",
            "endif()\n",
        );
        let rewritten = rewrite_manifest("libucc-dbus/CMakeLists.txt", sample, "1.2.0-rc.1")
            .expect("rewrite_manifest should skip if( NOT _ucc_dbus_ver )");
        assert!(rewritten.contains("if( NOT _ucc_dbus_ver )"));
        assert!(rewritten.contains("set( _ucc_dbus_ver \"1.2.0\" )"));
        let bumped = rewrite_manifest("libucc-dbus/CMakeLists.txt", sample, "1.2.1-rc.1")
            .expect("rewrite_manifest should bump quoted _ucc_dbus_ver");
        assert!(bumped.contains("set( _ucc_dbus_ver \"1.2.1\" )"));
    }
}
