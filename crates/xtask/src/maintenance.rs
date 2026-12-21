// SPDX-License-Identifier: GPL-3.0-or-later
//! Maintenance, deployment, desktop transition, gallery capture, and SBOM/parser checks.
#![forbid(unsafe_code)]
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{fs, process::Command};
use ucc_config::{
    convert_offline_import, desktop_preferences, merge_tcc, read_tcc_fan_presets,
    write_offline_import_bundle, OfflineUserData,
};
type Res<T> = Result<T, String>;
pub const OLD_UNITS: [&str; 3] = ["tccd-sleep.service", "tccd.service", "tuxedo-power.service"];
pub const NEW_UNITS: [&str; 2] = ["uccd.service", "uccd-sleep.service"];
pub const PACKAGE_NAME: &str = "ucc-rusted";
pub const DESKTOP_ACTIVATE_UNITS: [&str; 2] =
    ["ucc-session-agent.service", "ucc-desktop-tray.service"];
#[rustfmt::skip]
pub const DESKTOP_FILES: [&str; 3] = [
    ".config/autostart/tuxedo-control-center.desktop",
    ".config/autostart/tuxedo-control-center-tray.desktop",
    ".config/autostart/ucc-desktop-tray.desktop",
];
#[rustfmt::skip]
pub const USER_SYSTEMD_UNITS: [(&str, &str); 2] = [
    ("packaging/systemd/ucc-desktop-tray.service", "ucc-desktop-tray.service"),
    ("packaging/systemd/ucc-session-agent.service", "ucc-session-agent.service"),
];
#[rustfmt::skip]
pub const DESKTOP_STOP_UNITS: [&str; 3] = [
    "tuxedo-control-center.service", "ucc-desktop-tray.service", "ucc-session-agent.service",
];
#[rustfmt::skip]
pub const GALLERY_PAGES: [&str; 11] = [
    "overview", "profiles", "cooler-settings", "watercool-settings", "monitor",
    "lighting", "about", "power-devices", "experimental", "battery-processes", "driver-warning",
];
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CmdOutput {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}
pub trait CommandRunner {
    fn run_with_env(&self, p: &str, a: &[String], e: &[(&str, &str)]) -> Res<CmdOutput>;
}
pub struct SystemCommandRunner;
impl CommandRunner for SystemCommandRunner {
    fn run_with_env(&self, p: &str, a: &[String], e: &[(&str, &str)]) -> Res<CmdOutput> {
        let o = Command::new(p)
            .args(a)
            .envs(e.iter().copied())
            .output()
            .map_err(err)?;
        let s = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        Ok(CmdOutput {
            status: o.status.code().unwrap_or(1),
            stdout: s(&o.stdout),
            stderr: s(&o.stderr),
        })
    }
}
pub fn current_euid_is_root() -> bool {
    let s = fs::read_to_string("/proc/self/status").unwrap_or_default();
    s.lines()
        .any(|l| l.starts_with("Uid:") && l.split_whitespace().nth(2) == Some("0"))
}
#[rustfmt::skip]
fn err(e: impl std::fmt::Display) -> String { e.to_string() }
#[rustfmt::skip]
fn run_raw(r: &dyn CommandRunner, p: &str, a: &[&str], e: &[(&str, &str)]) -> Res<CmdOutput> {
    r.run_with_env(p, &a.iter().map(|s| (*s).into()).collect::<Vec<_>>(), e)
}
#[rustfmt::skip]
fn run_ok(r: &dyn CommandRunner, p: &str, a: &[&str], e: &[(&str, &str)]) -> Res<String> {
    let o = run_raw(r, p, a, e)?;
    (o.status == 0).then_some(o.stdout).ok_or_else(|| format!("{p} ({}): {}", o.status, o.stderr.trim()))
}
#[rustfmt::skip]
fn sc(r: &dyn CommandRunner, a: &[&str]) -> Res<String> { run_ok(r, "systemctl", a, &[]) }
#[rustfmt::skip]
fn sc_u(r: &dyn CommandRunner, act: &str, units: &[&str], strict: bool) -> Res<()> {
    for &u in units {
        let a: Vec<&str> = act.split_whitespace().chain([u]).collect();
        if let Err(e) = sc(r, &a) { if strict { return Err(e); } }
    }
    Ok(())
}
#[rustfmt::skip]
fn rjson(p: &Path) -> Res<Value> { serde_json::from_str(&crate::read_regular_to_string_nofollow(p).map_err(err)?).map_err(err) }
#[rustfmt::skip]
fn wjson(p: &Path, v: &Value, m: u32) -> Res<()> {
    crate::atomic_write_bytes(p, format!("{}\n", serde_json::to_string_pretty(v).map_err(err)?).as_bytes(), Some(m)).map_err(err)
}
fn sha256(p: &Path) -> Res<String> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let mut file = opts.open(p).map_err(err)?;
    if !file.metadata().map_err(err)?.is_file() {
        return Err(format!("not a regular file: {}", p.display()));
    }
    crate::sha256_reader(&mut file).map_err(err)
}
fn copy_p(src: &Path, dst: &Path) -> Res<()> {
    let bytes = crate::read_regular_bytes_nofollow(src, None).map_err(err)?;
    crate::atomic_write_bytes(dst, &bytes, None).map_err(err)
}
#[rustfmt::skip]
fn safe_join(root: &Path, raw: &str) -> Res<PathBuf> {
    let rel = Path::new(raw);
    let (mut cur, mut has_normal) = (root.to_path_buf(), false);
    if raw.is_empty() || rel.is_absolute() { return Err(format!("unsafe path: {raw}")); }
    for c in rel.components() {
        match c {
            Component::CurDir => continue,
            Component::Normal(seg) => {
                has_normal = true;
                cur.push(seg);
                if fs::symlink_metadata(&cur).is_ok_and(|m| m.file_type().is_symlink()) { return Err(format!("unsafe path: {raw}")); }
            }
            _ => return Err(format!("unsafe path: {raw}")),
        }
    }
    if has_normal { Ok(cur) } else { Err(format!("unsafe path: {raw}")) }
}
pub fn run_import_offline_cli(args: &[String]) -> Res<Value> {
    let fl = "--data-dir --data --output-dir --output --capabilities --settings --tcc-dir --tcc-archive --brightness";
    let (kv, _, p) = crate::parse_kv(args, fl, "")?;
    let (hd, ho) = (
        kv.contains_key("--data") || kv.contains_key("--data-dir"),
        kv.contains_key("--output") || kv.contains_key("--output-dir"),
    );
    let dup = (kv.contains_key("--data") && kv.contains_key("--data-dir"))
        || (kv.contains_key("--output") && kv.contains_key("--output-dir"))
        || p.len() > 2
        || (!p.is_empty() && hd)
        || (p.len() == 2 && ho);
    if dup {
        return Err("Invalid or duplicate import-offline args".into());
    }
    let g = |k| kv.get(k).map(Path::new);
    let data = g("--data-dir")
        .or_else(|| g("--data"))
        .or_else(|| p.first().map(Path::new))
        .ok_or("--data-dir is required")?;
    let out = g("--output-dir")
        .or_else(|| g("--output"))
        .or_else(|| p.get(1).map(Path::new))
        .ok_or("--output-dir is required")?;
    let br = kv
        .get("--brightness")
        .map(|v| v.parse().map_err(err))
        .transpose()?;
    run_import_offline(
        data,
        out,
        g("--capabilities").ok_or("--capabilities is required")?,
        g("--settings"),
        g("--tcc-dir"),
        g("--tcc-archive"),
        br,
    )
}
pub fn run_import_offline(
    data_dir: &Path,
    output_dir: &Path,
    capabilities: &Path,
    settings: Option<&Path>,
    tcc_dir: Option<&Path>,
    tcc_archive: Option<&Path>,
    brightness: Option<i64>,
) -> Res<Value> {
    if tcc_archive.is_some() && tcc_dir.is_none() {
        return Err("--tcc-archive requires --tcc-dir".into());
    }
    let data = OfflineUserData::from_dir(data_dir).map_err(err)?;
    let mut base = settings.map_or_else(|| Ok(json!({})), rjson)?;
    let mut tcc_rep = None;
    if let Some(tcc) = tcc_dir {
        let pre = match tcc_archive {
            Some(a) => read_tcc_fan_presets(a).map_err(err)?,
            None => BTreeMap::new(),
        };
        let (s, p) = (rjson(&tcc.join("settings"))?, rjson(&tcc.join("profiles"))?);
        let (m, rep) = merge_tcc(&base, &s, &p, &pre).map_err(err)?;
        (base, tcc_rep) = (m, Some(rep));
    }
    let mut out =
        convert_offline_import(&data, &base, &rjson(capabilities)?, brightness).map_err(err)?;
    if let (Some(rep), Some(obj)) = (tcc_rep, out.report.as_object_mut()) {
        obj.insert("tccImport".into(), rep);
    }
    write_offline_import_bundle(output_dir, &out, &desktop_preferences(&data).map_err(err)?)
        .map_err(err)?;
    Ok(out.report)
}
pub fn verify_junit_report(path: &Path, label: &str, allow_failure: bool) -> Res<usize> {
    let text = crate::read_regular_to_string_nofollow(path).map_err(err)?;
    if !text.contains("<testsuite") {
        return Err(format!("{label}: no <testsuite>"));
    }
    let attr = |tag: &str, k: &str| -> Res<usize> {
        let bytes = tag.as_bytes();
        let mut i = 0;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'/' {
            i += 1;
        }
        while i < bytes.len() {
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() || bytes[i] == b'/' {
                break;
            }
            let name_start = i;
            while i < bytes.len()
                && !bytes[i].is_ascii_whitespace()
                && bytes[i] != b'='
                && bytes[i] != b'/'
            {
                i += 1;
            }
            let name = &tag[name_start..i];
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() || bytes[i] != b'=' {
                continue;
            }
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            let (val_start, val_end) = match bytes.get(i).copied() {
                Some(q @ (b'"' | b'\'')) => {
                    i += 1;
                    let s = i;
                    while i < bytes.len() && bytes[i] != q {
                        i += 1;
                    }
                    let e = i;
                    if i < bytes.len() {
                        i += 1;
                    }
                    (s, e)
                }
                Some(_) => {
                    let s = i;
                    while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'/' {
                        i += 1;
                    }
                    (s, i)
                }
                None => break,
            };
            if name == k {
                return tag[val_start..val_end]
                    .parse::<usize>()
                    .map_err(|_| format!("{label}: invalid `{k}` attribute"));
            }
        }
        Ok(0)
    };
    let (mut total, mut decl, mut failed) = (0usize, 0usize, 0usize);
    let mut rest = text.as_str();
    while let Some(lt) = rest.find('<') {
        rest = &rest[lt + 1..];
        if let Some(after_comment) = rest.strip_prefix("!--") {
            let Some(end) = after_comment.find("-->") else {
                return Err(format!("{label}: truncated XML"));
            };
            rest = &after_comment[end + 3..];
            continue;
        }
        if let Some(after_cdata) = rest.strip_prefix("![CDATA[") {
            let Some(end) = after_cdata.find("]]>") else {
                return Err(format!("{label}: truncated XML"));
            };
            rest = &after_cdata[end + 3..];
            continue;
        }
        let mut quote: Option<u8> = None;
        let mut gt = None;
        for (idx, b) in rest.bytes().enumerate() {
            match quote {
                Some(q) if b == q => quote = None,
                Some(_) => {}
                None if b == b'"' || b == b'\'' => quote = Some(b),
                None if b == b'>' => {
                    gt = Some(idx);
                    break;
                }
                None => {}
            }
        }
        let Some(gt_idx) = gt else {
            return Err(format!("{label}: truncated XML"));
        };
        let tag = rest[..gt_idx].trim_start();
        rest = &rest[gt_idx + 1..];
        let tag_name = tag.split(|c: char| c.is_whitespace() || c == '/').next();
        if tag_name == Some("testsuite") {
            total = total.saturating_add(attr(tag, "tests")?);
            decl = decl
                .saturating_add(attr(tag, "failures")?)
                .saturating_add(attr(tag, "errors")?);
        } else if matches!(tag_name, Some("failure" | "error")) {
            failed += 1;
        }
    }
    if total == 0 || ((failed > 0 || decl > 0) && !allow_failure) {
        return Err(format!("{label}: total={total} failed={failed}/{decl}"));
    }
    Ok(total)
}
pub fn prepare_deployment_cli(
    args: &[String],
    root: &Path,
    r: &dyn CommandRunner,
    dry: bool,
) -> Res<Value> {
    let fl = "--build --data --tcc-dir --tcc-archive --normal-tests --preview-tests --sysfs-leds --capabilities --package";
    let (kv, bs, p) = crate::parse_kv(
        args,
        fl,
        "--allow-gui-audit-failure --allow-runtime-only-pkg",
    )?;
    let out = PathBuf::from(
        p.first()
            .filter(|_| p.len() == 1)
            .ok_or("output dir required")?,
    );
    let req = |k| kv.get(k).map(PathBuf::from).ok_or(format!("{k} required"));
    let def = |k, v| kv.get(k).map_or_else(|| PathBuf::from(v), PathBuf::from);
    let allow = bs.contains("--allow-gui-audit-failure");
    let n = verify_junit_report(&req("--normal-tests")?, "normal", allow)?;
    let pv = verify_junit_report(&req("--preview-tests")?, "preview", allow)?;
    let (stage, bundle) = (out.join("stage"), out.join("bundle"));
    fs::create_dir_all(&stage)
        .and_then(|()| fs::create_dir_all(&bundle))
        .map_err(err)?;
    let b = req("--build")?;
    let bins = if b.join("bin").is_dir() {
        b.join("bin")
    } else {
        b
    };
    let stage_usr = stage.join("usr");
    fs::create_dir_all(&stage_usr).map_err(err)?;
    let (st_usr_s, bn_s) = (stage_usr.to_string_lossy(), bins.to_string_lossy());
    run_ok(
        r,
        "cargo",
        &["xtask", "install-runtime", &st_usr_s, &bn_s],
        &[],
    )?;
    install_user_systemd_units(root, &stage_usr)?;
    install_system_package_assets(root, &stage)?;
    let caps = bundle.join("capabilities.json");
    if let Some(cp) = kv.get("--capabilities") {
        copy_p(Path::new(cp), &caps)?;
    } else if !caps.exists() {
        let (mut ids, mut mb) = (Vec::new(), 50u64);
        for p in fs::read_dir(def("--sysfs-leds", "/sys/class/leds"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
        {
            if p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.contains("kbd_backlight"))
            {
                mb = fs::read_to_string(p.join("max_brightness"))
                    .ok()
                    .and_then(|x| x.trim().parse().ok())
                    .map_or(mb, |v: u64| v.clamp(1, 65535));
                ids.push(ids.len());
            }
        }
        if ids.is_empty() {
            ids.push(0);
        }
        wjson(
            &caps,
            &json!({"zones": ids.len(), "maxBrightness": mb, "ledIds": ids}),
            0o644,
        )?;
    }
    let (td, ta) = (
        def("--tcc-dir", "/etc/tcc"),
        def(
            "--tcc-archive",
            "/opt/tuxedo-control-center/resources/app.asar",
        ),
    );
    let imp = run_import_offline(
        &req("--data")?,
        &bundle.join("import"),
        &caps,
        None,
        Some(&td),
        Some(&ta),
        None,
    )?;
    let pkg_name = format!("{PACKAGE_NAME}.pkg.tar.zst");
    let pkg = bundle.join(&pkg_name);
    if let Some(prebuilt) = kv.get("--package") {
        let src = Path::new(prebuilt);
        let entries = run_ok(r, "bsdtar", &["-tf", &src.to_string_lossy()], &[])?;
        let has_leading_pkginfo = entries
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .take_while(|line| line.starts_with('.') && !line.starts_with("./"))
            .any(|line| line == ".PKGINFO");
        if !has_leading_pkginfo {
            return Err(format!(
                "prebuilt package must have .PKGINFO among leading metadata entries: {}",
                src.display()
            ));
        }
        copy_p(src, &pkg)?;
    } else if !dry {
        if !bs.contains("--allow-runtime-only-pkg") {
            return Err(
                "building a full Arch package requires a prebuilt makepkg artifact via --package <path.pkg.tar.zst>; \
                 prepare-deployment staging only contains Rust runtime binaries (missing ucc-ui, .desktop, icons, GNOME extension, and docs). \
                 Pass --allow-runtime-only-pkg only for an intentional runtime-only archive"
                    .to_string(),
            );
        }
        let install_src = root.join("ucc.install");
        if install_src.is_file() {
            crate::atomic_write_bytes(
                &stage.join(".INSTALL"),
                &crate::read_regular_bytes_nofollow(&install_src, None).map_err(err)?,
                Some(0o644),
            )
            .map_err(err)?;
        }
        write_arch_pkginfo(&stage, root)?;
        let st_s = stage.to_string_lossy().into_owned();
        let pkg_s = pkg.to_string_lossy().into_owned();
        let top_entries = collect_stage_archive_entries(&stage)?;
        let mut tar_args: Vec<&str> = vec!["--zstd", "-cf", &pkg_s, "-C", &st_s];
        tar_args.extend(top_entries.iter().map(String::as_str));
        run_ok(r, "bsdtar", &tar_args, &[])?;
    } else if !pkg.exists() {
        crate::atomic_write_bytes(&pkg, b"", Some(0o644)).map_err(err)?;
    }
    let m = json!({
        "package": PACKAGE_NAME, "package_file": pkg_name, "package_sha256": sha256(&pkg)?,
        "capabilities_file": "capabilities.json", "capabilities_sha256": sha256(&caps)?,
        "normal_tests": n, "preview_tests": pv, "import": imp
    });
    wjson(&bundle.join("manifest.json"), &m, 0o644)?;
    let sh = b"#!/usr/bin/env bash\nset -euo pipefail\nexec cargo xtask maintenance deploy --install \"$(dirname \"$0\")\" \"$@\"\n";
    crate::atomic_write_bytes(&bundle.join("install.sh"), sh, Some(0o755)).map_err(err)?;
    Ok(m)
}
pub struct DeploymentManager<'a> {
    pub bundle: PathBuf,
    pub root: PathBuf,
    pub runner: &'a dyn CommandRunner,
    pub backup: Option<PathBuf>,
    pub state: Value,
}
impl<'a> DeploymentManager<'a> {
    #[rustfmt::skip]
    pub fn new(bundle: &Path, root: &Path, runner: &'a dyn CommandRunner) -> Self {
        Self { bundle: bundle.into(), root: root.into(), runner, backup: None, state: Value::Null }
    }
    pub fn from_backup(backup: &Path, root: &Path, runner: &'a dyn CommandRunner) -> Res<Self> {
        let mut m = Self::new(backup, root, runner);
        (m.state, m.backup) = (rjson(&backup.join("state.json"))?, Some(backup.into()));
        Ok(m)
    }
    fn save(&self) -> Res<()> {
        let p = self.backup.as_ref().ok_or("no backup")?.join("state.json");
        wjson(&p, &self.state, 0o600)
    }
    pub fn verify_bundle(&self) -> Res<(Value, PathBuf)> {
        let m = rjson(&self.bundle.join("manifest.json"))?;
        let ck = |fk, sk| -> Res<PathBuf> {
            let p = safe_join(&self.bundle, m[fk].as_str().ok_or(fk)?)?;
            if sha256(&p)? == m[sk].as_str().ok_or(sk)? {
                Ok(p)
            } else {
                Err(format!("{sk} mismatch"))
            }
        };
        let pkg = ck("package_file", "package_sha256")?;
        if m["capabilities_file"].is_string() {
            ck("capabilities_file", "capabilities_sha256")?;
        }
        Ok((m, pkg))
    }
    pub fn install(&mut self) -> Res<PathBuf> {
        let (manifest, pkg) = self.verify_bundle()?;
        // A failed single-package query is ambiguous. Require a successful local inventory.
        let package_preexisting = run_ok(self.runner, "pacman", &["-Qq"], &[])?
            .lines()
            .any(|name| name == PACKAGE_NAME);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let backups_dir = self.root.join("var/lib/ucc/backups");
        fs::create_dir_all(&backups_dir).map_err(err)?;
        let backup = backups_dir.join(format!(
            "deploy-{}-{:09}-{}",
            now.as_secs(),
            now.subsec_nanos(),
            std::process::id()
        ));
        fs::create_dir(&backup).map_err(err)?;
        let mut units = Map::new();
        for &u in OLD_UNITS.iter().chain(NEW_UNITS.iter()) {
            let a = run_raw(self.runner, "systemctl", &["is-active", u], &[])?.stdout;
            let e = run_raw(self.runner, "systemctl", &["is-enabled", u], &[])?.stdout;
            units.insert(u.into(), json!({ "active": a.trim(), "enabled": e.trim() }));
        }
        self.backup = Some(backup.clone());
        self.state = json!({
            "phase": "initialized", "package": PACKAGE_NAME, "manifest": manifest,
            "package_installed": false, "package_install_started": true,
            "package_preexisting": package_preexisting,
            "services_touched": false, "units": units
        });
        self.save()?;
        let res = (|| -> Res<()> {
            let ps = pkg.to_string_lossy();
            run_ok(self.runner, "pacman", &["-U", "--noconfirm", &ps], &[])?;
            self.state["package_installed"] = json!(true);
            self.state["services_touched"] = json!(true);
            self.save()?;
            let _ = sc(self.runner, &["daemon-reload"]);
            sc_u(self.runner, "disable --now", &OLD_UNITS, false)?;
            sc(self.runner, &["enable", "--now", "uccd.service"])?;
            sc(self.runner, &["enable", "uccd-sleep.service"])?;
            for (c, u, w) in [
                ("is-active", "uccd.service", "active"),
                ("is-enabled", "uccd-sleep.service", "enabled"),
            ] {
                let o = run_raw(self.runner, "systemctl", &[c, u], &[])?;
                if o.status != 0 || o.stdout.trim() != w {
                    return Err(format!("unit {u} not {w}"));
                }
            }
            self.state["phase"] = json!("completed");
            self.save()
        })();
        if let Err(e) = res {
            if let Err(rb_err) = self.rollback() {
                return Err(format!("{e}; rollback also failed: {rb_err}"));
            }
            return Err(e);
        }
        Ok(backup)
    }
    #[rustfmt::skip]
    pub fn rollback(&mut self) -> Res<()> {
        if self.state.is_null() {
            return Err("no state for rollback".into());
        }
        let mut errs: Vec<String> = Vec::new();
        let touched = self.state["services_touched"].as_bool().unwrap_or(false);
        if touched {
            if let Err(e) = sc_u(self.runner, "disable --now", &NEW_UNITS, false) {
                errs.push(e);
            }
        }
        let pkg_installed = self.state["package_installed"] == true;
        let pkg_started = self.state["package_install_started"] == true;
        // A legacy backup lacks this field. Only a confirmed fresh install is removable.
        if self.state["package_preexisting"] == false && (pkg_installed || pkg_started) {
            if let Err(e) = run_ok(self.runner, "pacman", &["-Rns", "--noconfirm", PACKAGE_NAME], &[]) {
                let still_present = pkg_installed
                    || run_raw(self.runner, "pacman", &["-Qq", PACKAGE_NAME], &[])
                        .map(|o| o.status == 0)
                        .unwrap_or(true);
                if still_present {
                    errs.push(e);
                }
            }
        }
        if touched {
            if let Err(e) = sc(self.runner, &["daemon-reload"]) {
                errs.push(e);
            }
            for &u in OLD_UNITS.iter().chain(NEW_UNITS.iter()) {
                let st = &self.state["units"][u];
                if st["enabled"] == "enabled" {
                    if let Err(e) = sc(self.runner, &["enable", u]) {
                        errs.push(e);
                    }
                }
                if st["active"] == "active" {
                    if let Err(e) = sc(self.runner, &["start", u]) {
                        errs.push(e);
                    }
                }
            }
        }
        if !errs.is_empty() {
            self.state["phase"] = json!("rollback_failed");
            self.state["rollback_errors"] = json!(errs);
            let _ = self.save();
            return Err(errs.join("; "));
        }
        self.state["phase"] = json!("rolled_back");
        self.save()
    }
}
#[rustfmt::skip]
pub fn install_user_systemd_units(repo_root: &Path, dest: &Path) -> Res<()> {
    let dir = dest.join("lib/systemd/user");
    fs::create_dir_all(&dir).map_err(err)?;
    for (src, name) in USER_SYSTEMD_UNITS { crate::atomic_write_bytes(&dir.join(name), &crate::read_regular_bytes_nofollow(&repo_root.join(src), None).map_err(err)?, Some(0o644)).map_err(err)?; }
    Ok(())
}
pub struct DesktopTransition<'a> {
    pub directory: PathBuf,
    pub home: PathBuf,
    pub runner: &'a dyn CommandRunner,
}
impl<'a> DesktopTransition<'a> {
    #[rustfmt::skip]
    pub fn new(directory: &Path, home: &Path, runner: &'a dyn CommandRunner) -> Self {
        Self { directory: directory.into(), home: home.into(), runner }
    }
    fn save_st(&self, st: Value) -> Res<Value> {
        wjson(&self.directory.join("state.json"), &st, 0o600)?;
        Ok(st)
    }
    pub fn quiesce(&self, source: &Path) -> Res<Value> {
        let bk = self.directory.join("backup");
        fs::create_dir_all(&bk).map_err(err)?;
        let mut files = Map::new();
        for rel in DESKTOP_FILES {
            let hp = safe_join(&self.home, rel)?;
            files.insert(rel.into(), json!(hp.exists()));
            if hp.exists() {
                copy_p(&hp, &bk.join(rel))?;
                fs::remove_file(&hp).map_err(err)?;
            }
        }
        let mut old_units = Vec::new();
        for u in DESKTOP_STOP_UNITS {
            let o = run_raw(self.runner, "systemctl", &["--user", "is-active", u], &[])?;
            if o.status == 0 && o.stdout.trim() == "active" {
                old_units.push(u);
            }
            let _ = sc(self.runner, &["--user", "stop", u]);
        }
        let src = source.display().to_string();
        self.save_st(
            json!({ "source": src, "phase": "quiesced", "files": files, "old_units": old_units }),
        )
    }
    pub fn activate(&self, preferences: &Path) -> Res<Value> {
        let mut st = rjson(&self.directory.join("state.json"))?;
        let _ = rjson(preferences)?;
        let ps = preferences.to_string_lossy();
        run_ok(
            self.runner,
            "ucc-ui",
            &["--import-preferences", &ps, "--preferences-only"],
            &[],
        )?;
        let _ = sc(self.runner, &["--user", "daemon-reload"]);
        sc_u(
            self.runner,
            "--user enable --now",
            &DESKTOP_ACTIVATE_UNITS,
            true,
        )?;
        st["phase"] = json!("activated");
        self.save_st(st)
    }
    #[rustfmt::skip]
    pub fn restore(&self) -> Res<Value> {
        let mut st = rjson(&self.directory.join("state.json"))?;
        sc_u(
            self.runner,
            "--user disable --now",
            &DESKTOP_ACTIVATE_UNITS,
            false,
        )?;
        let bk = self.directory.join("backup");
        for (rel, had) in st["files"].as_object().into_iter().flatten() {
            if had == true {
                copy_p(&safe_join(&bk, rel)?, &safe_join(&self.home, rel)?)?;
            }
        }
        let mut errs: Vec<String> = Vec::new();
        for u in st["old_units"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            if let Err(e) = sc(self.runner, &["--user", "start", u]) {
                errs.push(e);
            }
        }
        if !errs.is_empty() {
            st["phase"] = json!("restore_failed");
            st["restore_errors"] = json!(errs);
            let _ = self.save_st(st);
            return Err(errs.join("; "));
        }
        st["phase"] = json!("restored");
        self.save_st(st)
    }
}
pub fn capture_gallery(
    repo_root: &Path,
    build_dir: &Path,
    output_dir: &Path,
    r: &dyn CommandRunner,
) -> Res<Value> {
    fs::create_dir_all(output_dir).map_err(err)?;
    let script = repo_root
        .join("tests/run_gui_audit_test.sh")
        .to_string_lossy()
        .into_owned();
    let bin = build_dir
        .join("bin/test_gui_audit")
        .to_string_lossy()
        .into_owned();
    for theme in ["light", "dark"] {
        let dir = output_dir.join(theme);
        fs::create_dir_all(&dir).map_err(err)?;
        let ds = dir.to_string_lossy();
        run_ok(
            r,
            "bash",
            &[&script, &bin],
            &[
                ("QT_QPA_PLATFORM", "offscreen"),
                ("UCC_GUI_AUDIT_THEME", theme),
                ("UCC_GUI_AUDIT_SCREENSHOT_DIR", &ds),
            ],
        )?;
    }
    let mut files = Map::new();
    for pre in ["dark/", "light/"] {
        for page in GALLERY_PAGES {
            let p = output_dir.join(pre).join(format!("{page}.png"));
            if !fs::read(&p).map_err(err)?.starts_with(b"\x89PNG\r\n\x1a\n") {
                return Err(format!("invalid PNG: {page}"));
            }
            files.insert(format!("{pre}{page}.png"), json!(sha256(&p)?));
        }
    }
    let m = json!({ "files": files });
    wjson(&output_dir.join("manifest.json"), &m, 0o644)?;
    Ok(m)
}
#[rustfmt::skip]
pub fn verify_cyclonedx_sbom_json(sbom_text: &str) -> Res<usize> {
    let v: Value = serde_json::from_str(sbom_text).map_err(err)?;
    if v["bomFormat"] != "CycloneDX" || v["specVersion"] != "1.5" { return Err("not CycloneDX 1.5".into()); }
    let comps = v["components"].as_array().filter(|a| !a.is_empty()).ok_or("empty components")?;
    let mut seen = BTreeSet::new();
    for c in comps {
        let p = c["purl"].as_str().filter(|s| s.starts_with("pkg:cargo/")).ok_or("bad purl")?;
        if !seen.insert(p) { return Err(format!("dup purl: {p}")); }
    }
    Ok(comps.len())
}
#[rustfmt::skip]
pub fn run_parser_check(repo_root: &Path, versions_matched: usize, sbom_json: &str) -> Res<Value> {
    let sbom_components = verify_cyclonedx_sbom_json(sbom_json)?;
    let json_files = crate::walk_files_sorted(repo_root, "json", true)?;
    for p in &json_files { rjson(p)?; }
    let j = |s| serde_json::from_str::<Value>(s).map_err(err);
    let e = OfflineUserData {
        config: j(r#"{"settings":{"ac":{"tuxedo_profile_id":"p","cpu_profile":"balanced"},"type_c":{"tuxedo_profile_id":"p","cpu_profile":"balanced"},"bat":{"tuxedo_profile_id":"p","cpu_profile":"power-saver"}},"devices":[]}"#)?,
        keyboard_colors: j(r#"{"0":[10,20,30]}"#)?, lightbar: json!({}), gui_settings: j(r#"{"theme":"system","start_minimized":false}"#)?,
    };
    let base = j(r#"{"profiles":{"p":{"id":"p","name":"Base","fan":{}}}}"#)?;
    let ok = convert_offline_import(&e, &base, &j(r#"{"zones":1,"maxBrightness":50,"ledIds":[0]}"#)?, None).map_err(err)?;
    if ok.report["importedKeys"] != 1 || convert_offline_import(&e, &base, &j(r#"{"zones":1,"maxBrightness":50,"ledIds":[7]}"#)?, None).is_ok() {
        return Err("Offline importer self-check failed".into());
    }
    Ok(json!({"versions_matched": versions_matched, "json_files_checked": json_files.len(), "sbom_components": sbom_components, "importer_self_test": true}))
}

fn write_arch_pkginfo(stage: &Path, repo_root: &Path) -> Res<()> {
    let cargo_toml_path = repo_root.join("Cargo.toml");
    let cargo_toml = fs::read_to_string(&cargo_toml_path).map_err(err)?;
    let doc: toml_edit::DocumentMut = cargo_toml.parse().map_err(err)?;
    let raw_ver = doc
        .get("workspace")
        .and_then(|w| w.get("package"))
        .and_then(|p| p.get("version"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            format!(
                "missing [workspace.package].version in {}",
                cargo_toml_path.display()
            )
        })?;
    let pkgver = raw_ver.split_once('-').map_or_else(
        || raw_ver.to_string(),
        |(base, pre)| format!("{base}{}", pre.replace(['-', '.'], "")),
    );
    let arch = std::env::consts::ARCH;
    let builddate = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut size: u64 = 0;
    let mut stack = vec![stage.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).map_err(err)? {
            let entry = entry.map_err(err)?;
            let path = entry.path();
            if dir == stage && entry.file_name() == ".PKGINFO" {
                continue;
            }
            let meta = fs::symlink_metadata(&path).map_err(err)?;
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                size = size.saturating_add(meta.len());
            }
        }
    }
    let pkgbuild_path = repo_root.join("PKGBUILD");
    let pkgbuild_text = crate::read_regular_to_string_nofollow(&pkgbuild_path).map_err(|e| {
        format!(
            "failed to read PKGBUILD metadata from {}: {e}",
            pkgbuild_path.display()
        )
    })?;
    let pkgrel = parse_pkgbuild_scalar(&pkgbuild_text, "pkgrel")
        .ok_or_else(|| format!("missing pkgrel in {}", pkgbuild_path.display()))?;
    let epoch = parse_pkgbuild_scalar(&pkgbuild_text, "epoch");
    let full_pkgver = match epoch.as_deref().filter(|e| !e.is_empty() && *e != "0") {
        Some(ep) => format!("{ep}:{pkgver}-{pkgrel}"),
        None => format!("{pkgver}-{pkgrel}"),
    };
    let pkgdesc = parse_pkgbuild_scalar(&pkgbuild_text, "pkgdesc").unwrap_or_else(|| {
        "Uniwill Control Center (Rust daemon, CLI, Rust/Slint GUI, and desktop tray)".to_string()
    });
    let url = parse_pkgbuild_scalar(&pkgbuild_text, "url")
        .unwrap_or_else(|| "https://github.com/Frixlt/UCC".to_string());
    let license = parse_pkgbuild_array(&pkgbuild_text, "license");
    let depends = parse_pkgbuild_array(&pkgbuild_text, "depends");
    if depends.is_empty() {
        return Err(format!("missing depends in {}", pkgbuild_path.display()));
    }
    let optdepends = parse_pkgbuild_array(&pkgbuild_text, "optdepends");
    let provides = parse_pkgbuild_array(&pkgbuild_text, "provides");
    let conflicts = parse_pkgbuild_array(&pkgbuild_text, "conflicts");
    let replaces = parse_pkgbuild_array(&pkgbuild_text, "replaces");
    let backup = parse_pkgbuild_array(&pkgbuild_text, "backup");
    let mut pkginfo = format!(
        "pkgname = {PACKAGE_NAME}\n\
         pkgbase = {PACKAGE_NAME}\n\
         pkgver = {full_pkgver}\n\
         pkgdesc = {pkgdesc}\n\
         url = {url}\n\
         builddate = {builddate}\n\
         packager = ucc-xtask <noreply@localhost>\n\
         size = {size}\n\
         arch = {arch}\n"
    );
    let expand_ver = |s: &str| {
        let ep = epoch.as_deref().unwrap_or("0");
        s.replace("${epoch}", ep)
            .replace("$epoch", ep)
            .replace("${pkgver}", &pkgver)
            .replace("$pkgver", &pkgver)
            .replace("${pkgrel}", &pkgrel)
            .replace("$pkgrel", &pkgrel)
    };
    for (key, values) in [
        ("license", &license),
        ("depend", &depends),
        ("optdepend", &optdepends),
        ("provides", &provides),
        ("conflict", &conflicts),
        ("replaces", &replaces),
        ("backup", &backup),
    ] {
        for val in values {
            pkginfo.push_str(&format!("{key} = {}\n", expand_ver(val)));
        }
    }
    crate::atomic_write_bytes(&stage.join(".PKGINFO"), pkginfo.as_bytes(), Some(0o644)).map_err(err)
}

fn parse_pkgbuild_scalar(text: &str, key: &str) -> Option<String> {
    let prefix = format!("{key}=");
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix(&prefix) {
            let rest = rest.trim();
            if rest.starts_with('(') {
                continue;
            }
            let mut in_single = false;
            let mut in_double = false;
            let mut escaped = false;
            let mut end = rest.len();
            for (idx, ch) in rest.char_indices() {
                if in_single {
                    if ch == '\'' {
                        in_single = false;
                    }
                } else if in_double {
                    if escaped {
                        escaped = false;
                    } else if ch == '\\' {
                        escaped = true;
                    } else if ch == '"' {
                        in_double = false;
                    }
                } else if ch == '\'' {
                    in_single = true;
                } else if ch == '"' {
                    in_double = true;
                } else if ch == '#' {
                    end = idx;
                    break;
                }
            }
            let val = rest[..end].trim().trim_matches('\'').trim_matches('"');
            return Some(val.to_string());
        }
    }
    None
}

fn parse_pkgbuild_array(text: &str, key: &str) -> Vec<String> {
    let prefix = format!("{key}=(");
    let mut start_idx = None;
    let mut offset = 0usize;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with(&prefix) {
            let leading = line.len() - trimmed.len();
            start_idx = Some(offset + leading + prefix.len());
            break;
        }
        offset += line.len();
    }
    let Some(start) = start_idx else {
        return Vec::new();
    };
    let mut items = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_comment = false;
    let mut escaped = false;

    for ch in text[start..].chars() {
        if in_comment {
            if ch == '\n' {
                in_comment = false;
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        if in_double {
            if escaped {
                current.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        if escaped {
            current.push(ch);
            in_token = true;
            escaped = false;
            continue;
        }
        match ch {
            ')' => {
                if in_token && !current.is_empty() {
                    items.push(std::mem::take(&mut current));
                }
                break;
            }
            '#' if !in_token => {
                in_comment = true;
            }
            '\'' => {
                in_single = true;
                in_token = true;
            }
            '"' => {
                in_double = true;
                in_token = true;
            }
            '\\' => {
                escaped = true;
                in_token = true;
            }
            c if c.is_whitespace() => {
                if in_token {
                    if !current.is_empty() {
                        items.push(std::mem::take(&mut current));
                    }
                    in_token = false;
                }
            }
            c => {
                current.push(c);
                in_token = true;
            }
        }
    }
    items
}

fn install_system_package_assets(repo_root: &Path, stage: &Path) -> Res<()> {
    let assets = [
        ("uccd/uccd.8", "usr/share/man/man8/uccd.8"),
        ("uccd/uccd.service", "usr/lib/systemd/system/uccd.service"),
        (
            "uccd/uccd-sleep.service",
            "usr/lib/systemd/system/uccd-sleep.service",
        ),
        (
            "uccd/com.uniwill.uccd.conf",
            "usr/share/dbus-1/system.d/com.uniwill.uccd.conf",
        ),
        (
            "uccd/com.uniwill.uccd.service",
            "usr/share/dbus-1/system-services/com.uniwill.uccd.service",
        ),
        (
            "uccd/com.uniwill.uccd.policy",
            "usr/share/polkit-1/actions/com.uniwill.uccd.policy",
        ),
    ];
    for (src_rel, dst_rel) in assets {
        let (src, dst) = (repo_root.join(src_rel), stage.join(dst_rel));
        if !src.is_file() {
            return Err(format!("missing system package asset: {}", src.display()));
        }
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).map_err(err)?;
        }
        let data = crate::read_regular_bytes_nofollow(&src, None).map_err(err)?;
        crate::atomic_write_bytes(&dst, &data, Some(0o644)).map_err(err)?;
    }
    crate::atomic_symlink(
        Path::new("uccd-sleep.service"),
        &stage.join("usr/lib/systemd/system/uccd-pre-sleep.service"),
    )
    .map_err(err)?;
    fs::create_dir_all(stage.join("etc/ucc")).map_err(err)?;
    Ok(())
}

fn collect_stage_archive_entries(stage: &Path) -> Res<Vec<String>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(stage).map_err(err)? {
        let entry = entry.map_err(err)?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| "non-UTF-8 entry in staging directory".to_string())?;
        entries.push(name);
    }
    entries.sort();
    // Ensure .PKGINFO is always first (required by pacman/libalpm).
    if let Some(pos) = entries.iter().position(|e| e == ".PKGINFO") {
        let pkginfo = entries.remove(pos);
        entries.insert(0, pkginfo);
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn junit_and_sbom_checks_work() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("r.xml");
        fs::write(&p, r#"<testsuite tests="2" failures="1" errors="0"><testcase name="ok"/><testcase name="bad"><failure/></testcase></testsuite>"#).unwrap();
        assert!(verify_junit_report(&p, "t", false).is_err());
        assert_eq!(verify_junit_report(&p, "t", true).unwrap(), 2);
        assert_eq!(verify_cyclonedx_sbom_json(r#"{"bomFormat":"CycloneDX","specVersion":"1.5","components":[{"purl":"pkg:cargo/a@1"}]}"#).unwrap(), 1);
    }

    #[test]
    fn write_arch_pkginfo_emits_required_pacman_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let stage = dir.path().join("stage");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(stage.join("usr/bin")).unwrap();
        fs::write(
            repo.join("Cargo.toml"),
            "[workspace.package]\nversion = \"1.2.0\"\n",
        )
        .unwrap();
        fs::write(
            repo.join("PKGBUILD"),
            "pkgrel=1\n\
             epoch=1\n\
             pkgdesc='Test UCC package'\n\
             url='https://example.invalid/ucc'\n\
             license=('GPL-3.0-or-later')\n\
             depends=('qt6-base' 'dbus')\n\
             optdepends=('uwcc-dkms>=1.1.3: native driver')\n\
             provides=(\"uniwill-control-center=$epoch:$pkgver\")\n\
             conflicts=('tuxedo-drivers')\n\
             replaces=('frixit-control-center')\n\
             backup=('etc/xdg/autostart/ucc-desktop-tray.desktop')\n",
        )
        .unwrap();
        fs::write(stage.join("usr/bin/uccd"), b"binary-payload").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/nonexistent/target", stage.join("usr/bin/broken-link"))
                .unwrap();
            std::os::unix::fs::symlink(&stage, stage.join("usr/cycle-link")).unwrap();
        }

        write_arch_pkginfo(&stage, &repo).unwrap();
        // Second call must remain idempotent (not include prior .PKGINFO in size).
        write_arch_pkginfo(&stage, &repo).unwrap();
        let pkginfo = fs::read_to_string(stage.join(".PKGINFO")).unwrap();
        assert!(pkginfo.contains(&format!("pkgname = {PACKAGE_NAME}\n")));
        assert!(pkginfo.contains("pkgver = 1:1.2.0-1\n"), "{pkginfo}");
        assert!(pkginfo.contains("depend = qt6-base\n"), "{pkginfo}");
        assert!(pkginfo.contains("depend = dbus\n"), "{pkginfo}");
        assert!(
            pkginfo.contains("optdepend = uwcc-dkms>=1.1.3: native driver\n"),
            "{pkginfo}"
        );
        assert!(
            pkginfo.contains("provides = uniwill-control-center=1:1.2.0\n"),
            "{pkginfo}"
        );
        assert!(pkginfo.contains("conflict = tuxedo-drivers\n"), "{pkginfo}");
        assert!(
            pkginfo.contains("replaces = frixit-control-center\n"),
            "{pkginfo}"
        );
        assert!(
            pkginfo.contains("backup = etc/xdg/autostart/ucc-desktop-tray.desktop\n"),
            "{pkginfo}"
        );
        assert!(pkginfo.contains("size = 14\n"));
        assert!(pkginfo.contains("arch = "));
        assert!(pkginfo.contains("builddate = "));

        let entries = collect_stage_archive_entries(&stage).unwrap();
        assert_eq!(entries.first().map(String::as_str), Some(".PKGINFO"));
        assert!(
            entries.iter().all(|e| !e.starts_with("./")),
            "archive entries must not have ./ prefix: {entries:?}"
        );
    }

    #[test]
    fn install_system_package_assets_fails_closed_and_matches_stage_dist() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let stage = dir.path().join("stage");
        fs::create_dir_all(repo.join("uccd")).unwrap();
        fs::create_dir_all(&stage).unwrap();

        // Missing assets must fail closed instead of silently skipping.
        assert!(install_system_package_assets(&repo, &stage).is_err());

        for f in [
            "uccd.8",
            "uccd.service",
            "uccd-sleep.service",
            "com.uniwill.uccd.conf",
            "com.uniwill.uccd.service",
            "com.uniwill.uccd.policy",
        ] {
            fs::write(repo.join("uccd").join(f), format!("content:{f}")).unwrap();
        }

        install_system_package_assets(&repo, &stage).unwrap();
        assert!(stage.join("usr/share/man/man8/uccd.8").is_file());
        assert!(stage.join("etc/ucc").is_dir());
        let link = stage.join("usr/lib/systemd/system/uccd-pre-sleep.service");
        assert_eq!(
            fs::read_link(&link).unwrap(),
            Path::new("uccd-sleep.service")
        );
    }

    #[test]
    fn write_arch_pkginfo_parses_workspace_version_normalizes_prerelease_and_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let stage = dir.path().join("stage");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&stage).unwrap();

        // Missing [workspace.package].version must fail closed (no silent "1.2.0" fallback).
        fs::write(repo.join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
        assert!(write_arch_pkginfo(&stage, &repo).is_err());

        // Distracting earlier version + prerelease SemVer in [workspace.package], missing PKGBUILD.
        fs::write(
            repo.join("Cargo.toml"),
            "[workspace.dependencies]\nfoo = { version = \"0.1.0\" }\n[workspace.package]\nversion = \"1.2.1-rc.1\"\n",
        )
        .unwrap();
        assert!(write_arch_pkginfo(&stage, &repo).is_err());

        fs::write(
            repo.join("PKGBUILD"),
            "pkgrel=1\nlicense=('GPL-3.0-or-later')\ndepends=('dbus')\n",
        )
        .unwrap();
        write_arch_pkginfo(&stage, &repo).unwrap();
        let pkginfo = fs::read_to_string(stage.join(".PKGINFO")).unwrap();
        assert!(pkginfo.contains("pkgver = 1.2.1rc1-1\n"), "{pkginfo}");
    }

    #[test]
    fn parse_pkgbuild_array_handles_quoted_parens_comments_and_real_pkgbuild() {
        let sample = "\
optdepends=('uwcc-dkms>=1.1.3: driver (/dev/uwcc, dead-man UAPI)' # inline comment)\n\
            'tuxedo-drivers: legacy interface'\n\
            # full-line comment with )\n\
            \"bluez: Bluetooth (BLE) cooler\")\n";
        let parsed = parse_pkgbuild_array(sample, "optdepends");
        assert_eq!(
            parsed,
            vec![
                "uwcc-dkms>=1.1.3: driver (/dev/uwcc, dead-man UAPI)",
                "tuxedo-drivers: legacy interface",
                "bluez: Bluetooth (BLE) cooler",
            ]
        );

        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap();
        let real_pkgbuild = fs::read_to_string(repo_root.join("PKGBUILD")).unwrap();
        let real_optdepends = parse_pkgbuild_array(&real_pkgbuild, "optdepends");
        assert_eq!(real_optdepends.len(), 5, "{real_optdepends:?}");
        assert!(real_optdepends[0].contains("(/dev/uwcc, protected dead-man UAPI)"));
        assert!(real_optdepends
            .iter()
            .any(|s| s.starts_with("tuxedo-drivers:")));
        assert!(real_optdepends.iter().any(|s| s.starts_with("bluez:")));
        assert!(
            real_optdepends.iter().any(|s| s.starts_with("mesa:"))
                && real_optdepends.iter().any(|s| s.starts_with("kscreen:"))
        );
    }

    #[test]
    fn pkgbuild_scalar_inline_comments_and_braced_version_vars() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let stage = dir.path().join("stage");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&stage).unwrap();

        fs::write(
            repo.join("Cargo.toml"),
            "[workspace.package]\nversion = \"1.2.1\"\n",
        )
        .unwrap();
        fs::write(
            repo.join("PKGBUILD"),
            "epoch=2 # epoch comment\n\
             pkgrel=3 # release bump\n\
             pkgdesc='Uniwill Control Center # not a comment'\n\
             license=('GPL-3.0-or-later')\n\
             depends=('dbus')\n\
             provides=(\"ucc=${epoch}:${pkgver}-${pkgrel}\")\n",
        )
        .unwrap();

        write_arch_pkginfo(&stage, &repo).unwrap();
        let pkginfo = fs::read_to_string(stage.join(".PKGINFO")).unwrap();
        assert!(pkginfo.contains("pkgver = 2:1.2.1-3\n"), "{pkginfo}");
        assert!(
            pkginfo.contains("pkgdesc = Uniwill Control Center # not a comment\n"),
            "{pkginfo}"
        );
        assert!(pkginfo.contains("provides = ucc=2:1.2.1-3\n"), "{pkginfo}");
    }
}
