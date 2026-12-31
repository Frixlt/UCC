// SPDX-License-Identifier: GPL-3.0-or-later
//! Workspace automation CLI dispatcher (`cargo xtask`).
#![forbid(unsafe_code)]
use clap_complete::Shell;
use serde_json::json;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::{env, fs, io, process};
use xtask::{
    arch_check, arch_docs, coverage_check, formal_check, layer_freeze, maintenance as m, parse_kv,
    phase3_check, release, test_hygiene,
};
type BoxErr = Box<dyn std::error::Error>;
const BINS: &str = "bin:uccd bin:ucc-cli bin:ucc-desktop-tray bin:ucc-session-agent lib/ucc:ucc-hardware lib/ucc:ucc-sleep lib/ucc:ucc-import-check";
const USAGE: &str = "Usage: cargo xtask <dist|install-runtime|dist-cli|completions|manpages|build-fixtures|check-versions|release|import-offline|maintenance|capture-gallery|parser-check|arch-check|arch-docs|formal-check|coverage-check|layer-freeze|baseline-check|phase2-check|phase3-check|wiring-check|semantic-check|test-hygiene|help>";
fn wb(p: &Path, b: &[u8]) -> io::Result<()> {
    xtask::atomic_write_bytes(p, b, Some(0o644))
}
fn cp(src: &Path, dst: &Path, mode: u32) -> io::Result<()> {
    xtask::atomic_write_bytes(
        dst,
        &xtask::read_regular_bytes_nofollow(src, None)?,
        Some(mode),
    )
}
fn pjson<T: serde::Serialize>(v: &T, ok: bool, err: &str) -> Result<(), BoxErr> {
    println!("{}", serde_json::to_string_pretty(v)?);
    ok.then_some(()).ok_or_else(|| err.into())
}
fn pos<'a>(c: &str, a: &'a [String], lo: usize, hi: usize) -> Result<Vec<&'a str>, String> {
    let (_, _, p) = parse_kv(a, "", "")?;
    if (lo..=hi).contains(&p.len()) {
        Ok(p)
    } else {
        Err(format!("{c}: bad args"))
    }
}
fn gen_comp(dest: &Path, specs: &str) -> Result<(), BoxErr> {
    for (sh, rel) in [Shell::Bash, Shell::Zsh, Shell::Fish]
        .into_iter()
        .zip(specs.split_whitespace())
    {
        let mut buf = Vec::new();
        ucc_cli::cli::generate_completions(sh, &mut buf);
        wb(&dest.join(rel), &buf)?;
    }
    Ok(())
}
fn write_man(p: &Path) -> io::Result<()> {
    let mut buf = Vec::new();
    ucc_cli::cli::generate_manpage(&mut buf)?;
    wb(p, &buf)
}
// Build-time staging probe; binary contents are read via read_regular_bytes_nofollow.
#[allow(clippy::disallowed_methods)]
fn install_runtime(dest: &Path, bins: &Path, root: &Path) -> Result<(), BoxErr> {
    for spec in BINS.split_whitespace() {
        let (sub, name) = spec
            .split_once(':')
            .ok_or_else(|| format!("malformed binary spec: {spec}"))?;
        let f = format!("{name}{}", env::consts::EXE_SUFFIX);
        let src = bins.join(&f);
        if !src.is_file() {
            return Err(format!("missing binary: {}", src.display()).into());
        }
        cp(&src, &dest.join(sub).join(&f), 0o755)?;
    }
    write_man(&dest.join("share/man/man1/ucc-cli.1"))?;
    gen_comp(dest, "share/bash-completion/completions/ucc-cli share/zsh/site-functions/_ucc-cli share/fish/vendor_completions.d/ucc-cli.fish")?;
    let ver = format!("{}\n", release::read_versions_in_root(root)?[0].1);
    Ok(wb(
        &dest.join("share/ucc/installed_version"),
        ver.as_bytes(),
    )?)
}
// Uses explicit O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC when hashing staged binaries.
#[allow(clippy::disallowed_methods)]
fn stage_dist(dest: &Path, root: &Path) -> Result<(), BoxErr> {
    let files = "uccd.8:share/man/man8 uccd.service:lib/systemd/system uccd-sleep.service:lib/systemd/system com.uniwill.uccd.conf:share/dbus-1/system.d com.uniwill.uccd.service:share/dbus-1/system-services com.uniwill.uccd.policy:share/polkit-1/actions";
    for pair in files.split_whitespace() {
        let (f, d) = pair
            .split_once(':')
            .ok_or_else(|| format!("malformed staged file spec: {pair}"))?;
        cp(&root.join("uccd").join(f), &dest.join(d).join(f), 0o644)?;
    }
    let sl = dest.join("lib/systemd/system/uccd-pre-sleep.service");
    xtask::atomic_symlink(Path::new("uccd-sleep.service"), &sl)?;
    m::install_user_systemd_units(root, dest)?;
    let ver = &release::read_versions_in_root(root)?[0].1;
    let mut bins = Vec::new();
    for spec in BINS.split_whitespace() {
        let (sub, n) = spec
            .split_once(':')
            .ok_or_else(|| format!("malformed binary spec: {spec}"))?;
        let rel = format!("{sub}/{n}{}", env::consts::EXE_SUFFIX);
        let p = dest.join(&rel);
        let mut opts = fs::OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
        }
        let mut file = opts.open(&p)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(format!("staged binary '{}' is not a regular file", p.display()).into());
        }
        let sha = xtask::sha256_reader(&mut file)?;
        bins.push(json!({ "path": rel, "bytes": meta.len(), "sha256": sha }));
    }
    let sbom = generate_sbom_json(root, ver)?;
    m::verify_cyclonedx_sbom_json(&sbom)?;
    let mv = json!({ "package": "ucc-rusted", "version": ver, "binaries": bins });
    let man = format!("{}\n", serde_json::to_string_pretty(&mv)?);
    wb(
        &dest.join("share/doc/ucc/RELEASE_MANIFEST.json"),
        man.as_bytes(),
    )?;
    Ok(wb(&dest.join("share/doc/ucc/SBOM.json"), sbom.as_bytes())?)
}
fn build_fixtures(root: &Path) -> Result<PathBuf, BoxErr> {
    let def = xtask::resolve_cargo_target_dir(root)?.join("fixtures");
    let base = env::var_os("UCC_FIXTURES_DIR")
        .filter(|v| !v.is_empty())
        .map_or(def, PathBuf::from);
    for s in ["stand", "extra/index", "extra/bdf"] {
        fs::create_dir_all(base.join(s))?;
    }
    let specs = "stand-fixtures/nvml.c|stand/libnvidia-ml.so.1| stand-fixtures/open-swap.c|stand/open-swap.so|-ldl extra-fixtures/nvml.c|extra/index/libnvidia-ml.so.1| extra-fixtures/nvml.c|extra/bdf/libnvidia-ml.so.1|-DAUDIT_WITH_BDF extra-fixtures/open-ancestor.c|extra/open-ancestor.so|-ldl";
    for spec in specs.split_whitespace() {
        let p: Vec<_> = spec.split('|').collect();
        let mut c = process::Command::new("cc");
        c.args(["-shared", "-fPIC"]).arg(root.join(p[0]));
        if !p[2].is_empty() {
            c.arg(p[2]);
        }
        if !c.arg("-o").arg(base.join(p[1])).status()?.success() {
            return Err(format!("cc failed: {}", p[1]).into());
        }
    }
    Ok(base)
}
pub fn generate_sbom_json(root: &Path, version: &str) -> Result<String, String> {
    let doc = xtask::load_toml(&root.join("Cargo.lock"))?;
    let (mut comps, mut seen) = (Vec::new(), BTreeSet::new());
    let pkgs = doc.get("package").and_then(|i| i.as_array_of_tables());
    for t in pkgs.into_iter().flatten() {
        let n = t.get("name").and_then(|x| x.as_str());
        let v = t.get("version").and_then(|x| x.as_str());
        let (Some(n), Some(v)) = (n, v) else { continue };
        let mut purl = format!("pkg:cargo/{n}@{v}");
        if !seen.insert(purl.clone()) {
            purl.push_str(&format!("?i={}", seen.len()));
            seen.insert(purl.clone());
        }
        let mut o = json!({ "type": "library", "name": n, "version": v, "purl": purl });
        if let Some(c) = t.get("checksum").and_then(|x| x.as_str()) {
            o["hashes"] = json!([{ "alg": "SHA-256", "content": c }]);
        }
        comps.push(o);
    }
    let sbom = json!({
        "bomFormat": "CycloneDX", "specVersion": "1.5",
        "metadata": { "component": { "type": "application", "name": "ucc-rusted", "version": version } },
        "components": comps
    });
    let s = serde_json::to_string_pretty(&sbom).map_err(|e| e.to_string())?;
    Ok(format!("{s}\n"))
}
fn run_maintenance_cli(sub: &str, rest: &[String], root: &Path) -> Result<(), BoxErr> {
    let runner = m::SystemCommandRunner;
    match sub {
        "prepare-deployment" => {
            let v = m::prepare_deployment_cli(rest, root, &runner, false)?;
            println!("{}", serde_json::to_string(&v)?);
        }
        "deploy" => {
            let (kv, _, p) = parse_kv(rest, "--install --rollback --root", "")?;
            if !p.is_empty() || kv.contains_key("--install") == kv.contains_key("--rollback") {
                return Err("Use --install or --rollback".into());
            }
            let r = fs::canonicalize(kv.get("--root").copied().unwrap_or("/"))?;
            if r != Path::new("/") || !m::current_euid_is_root() {
                return Err("Requires root on /".into());
            }
            let out = if let Some(&b) = kv.get("--install") {
                let bk = m::DeploymentManager::new(Path::new(b), &r, &runner).install()?;
                json!({ "installed": true, "backup": bk.display().to_string() })
            } else {
                let bk = fs::canonicalize(kv["--rollback"])?;
                m::DeploymentManager::from_backup(&bk, &r, &runner)?.rollback()?;
                json!({ "rolledBack": true, "backup": bk.display().to_string() })
            };
            println!("{out}");
        }
        "desktop-transition" => {
            let (kv, _, p) = parse_kv(rest, "--source --preferences --home", "")?;
            if p.len() != 2 {
                return Err("Usage: desktop-transition <action> <dir>".into());
            }
            let eh = env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from);
            let home = kv
                .get("--home")
                .map(PathBuf::from)
                .or(eh)
                .ok_or("HOME not set")?;
            let tr = m::DesktopTransition::new(Path::new(p[1]), &home, &runner);
            let req = |k| kv.get(k).map(Path::new).ok_or(format!("{k} required"));
            let st = match p[0] {
                "quiesce" => tr.quiesce(req("--source")?)?,
                "activate" => tr.activate(req("--preferences")?)?,
                "restore" => tr.restore()?,
                o => return Err(format!("Unknown action: {o}").into()),
            };
            pjson(&st, true, "")?;
        }
        o => return Err(format!("Unknown maintenance subcommand: {o}").into()),
    }
    Ok(())
}
// CLI dispatcher checks whether release/uccd exists to pick default staging dir.
#[allow(clippy::disallowed_methods)]
fn main() -> Result<(), BoxErr> {
    let args: Vec<String> = env::args().skip(1).collect();
    let task = args.first().map_or("help", String::as_str);
    let rest = args.get(1..).unwrap_or(&[]);
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .ok_or("cannot resolve workspace root from CARGO_MANIFEST_DIR")?
        .to_path_buf();
    macro_rules! gate_cmd {
        ($f:expr, $msg:expr) => {{
            pos(task, rest, 0, 0)?;
            let r = $f(&root);
            pjson(&r, r["passed"] == true, $msg)?;
        }};
    }
    match task {
        "help" | "--help" | "-h" => println!("{USAGE}"),
        "dist" => {
            let p = pos(task, rest, 0, 2)?;
            let t = xtask::resolve_cargo_target_dir(&root)?;
            let dest = p.first().map_or_else(|| t.join("dist"), PathBuf::from);
            let rel = t.join("release");
            let uccd = rel.join(format!("uccd{}", env::consts::EXE_SUFFIX));
            let def_b = if uccd.is_file() { rel } else { t.join("debug") };
            install_runtime(&dest, &p.get(1).map_or(def_b, PathBuf::from), &root)?;
            stage_dist(&dest, &root)?;
            println!("Distribution assets staged in {}", dest.display());
        }
        "install-runtime" => {
            let p = pos(task, rest, 2, 2)?;
            install_runtime(Path::new(p[0]), Path::new(p[1]), &root)?;
            let dst = Path::new(p[0]).join("share/man/man8/uccd.8");
            cp(&root.join("uccd/uccd.8"), &dst, 0o644)?;
        }
        "dist-cli" | "assets" | "completions" | "manpages" => {
            let t = xtask::resolve_cargo_target_dir(&root)?;
            let hi = usize::from(matches!(task, "completions" | "manpages"));
            let p = pos(task, rest, 0, hi)?;
            if task != "manpages" {
                let d = p
                    .first()
                    .map_or_else(|| t.join("completions"), PathBuf::from);
                gen_comp(&d, "ucc-cli.bash _ucc-cli ucc-cli.fish")?;
            }
            if task != "completions" {
                let d = p.first().map_or_else(|| t.join("man"), PathBuf::from);
                write_man(&d.join("ucc-cli.1"))?;
                cp(&root.join("uccd/uccd.8"), &d.join("uccd.8"), 0o644)?;
            }
        }
        "build-fixtures" | "fixtures" => {
            pos(task, rest, 0, 0)?;
            println!(
                "Test fixtures compiled to {}",
                build_fixtures(&root)?.display()
            );
        }
        "check-versions" => {
            pos(task, rest, 0, 0)?;
            let vs = release::check_versions_in_root(&root)?;
            vs.iter().for_each(|(f, v)| println!("{f}: {v}"));
            println!("All {} versioned manifests match {}", vs.len(), vs[0].1);
        }
        "release" => println!("{}", release::run_release_cli(&root, rest)?),
        "import-offline" => pjson(&m::run_import_offline_cli(rest)?, true, "")?,
        "maintenance" => {
            let sub = rest.first().ok_or("subcommand required")?;
            run_maintenance_cli(sub, rest.get(1..).unwrap_or(&[]), &root)?;
        }
        "capture-gallery" => {
            let (kv, _, p) = parse_kv(rest, "--build --output", "")?;
            if !p.is_empty() {
                return Err(format!("Unexpected arg: {}", p[0]).into());
            }
            let out = kv
                .get("--output")
                .map_or_else(|| root.join("screenshots/current"), PathBuf::from);
            let b = Path::new(kv.get("--build").ok_or("--build required")?);
            let r = m::capture_gallery(&root, b, &out, &m::SystemCommandRunner)?;
            println!(
                "Captured {} images at {}",
                r["files"].as_object().map_or(0, |x| x.len()),
                out.display()
            );
        }
        "parser-check" => {
            pos(task, rest, 0, 0)?;
            let vs = release::check_versions_in_root(&root)?;
            let sbom = generate_sbom_json(&root, &vs[0].1)?;
            pjson(&m::run_parser_check(&root, vs.len(), &sbom)?, true, "")?;
        }
        "arch-check" => gate_cmd!(arch_check::run_arch_check, "arch-check failed"),
        "baseline-check" => gate_cmd!(arch_check::run_baseline_check, "baseline-check failed"),
        "arch-docs" => run_arch_docs_cli(&root, rest)?,
        "formal-check" => {
            let r = formal_check::run_formal_check(&root);
            pjson(&r, r.passed, "formal-check failed")?;
        }
        "coverage-check" => run_coverage_cli(&root, rest)?,
        "layer-freeze" => {
            let r = layer_freeze::run_layer_freeze_check(&root);
            pjson(&r, r.passed, "layer-freeze failed")?;
        }
        "phase2-check" => gate_cmd!(arch_check::run_phase2_check, "phase2-check failed"),
        "phase3-check" => gate_cmd!(phase3_check::run_phase3_check, "phase3-check failed"),
        "test-hygiene" => gate_cmd!(test_hygiene::run_test_hygiene_check, "test-hygiene failed"),
        "wiring-check" => {
            let (_, bs, p) = parse_kv(rest, "", "--enforce")?;
            if !p.is_empty() {
                return Err(format!("Unexpected arg: {}", p[0]).into());
            }
            let r = phase3_check::run_wiring_check(&root);
            let ok = !bs.contains("--enforce") || r["passed"] == true;
            let st = r["status"].as_str().unwrap_or("");
            pjson(&r, ok, &format!("wiring-check failed ({st})"))?;
        }
        "semantic-check" => {
            let (_, bs, p) = parse_kv(rest, "", "--inventory-only")?;
            if !p.is_empty() {
                return Err(format!("Unexpected arg: {}", p[0]).into());
            }
            let inv = bs.contains("--inventory-only");
            let ri = arch_check::load_workspace_inventory(&root.join("Cargo.toml"))?;
            let ti = phase3_check::load_tools_workspace_inventory(&root)?;
            let td = xtask::resolve_cargo_target_dir(&root)?;
            let cl = if inv {
                Ok(())
            } else {
                phase3_check::run_tools_semantic_clippy_check(&root, &ti, &td)
            };
            let out = json!({ "passed": cl.is_ok(), "inventory_only": inv, "clippy_checked": !inv, "root_workspace": ri, "tools_workspace": ti });
            pjson(&out, cl.is_ok(), &cl.err().unwrap_or_default())?;
        }
        _ => {
            eprintln!("{USAGE}");
            process::exit(1);
        }
    }
    Ok(())
}

fn run_arch_docs_cli(root: &Path, rest: &[String]) -> Result<(), BoxErr> {
    let (kv, _, pos) = parse_kv(
        rest,
        "--repo-root --mode --target-release --release-version --expected-revision --trust-anchors --pqc-verifier --evidence-dir --min-trust-floor-epoch",
        "",
    )?;
    if !pos.is_empty() {
        return Err(format!("arch-docs: unexpected positional arg `{}`", pos[0]).into());
    }
    let mode_raw = kv.get("--mode").copied().unwrap_or("design");
    let (mode, auto_target) = match mode_raw {
        "design" => (arch_docs::ArchDocsMode::Design, None),
        "rc-gate" => (arch_docs::ArchDocsMode::RcGate, None),
        "release-gate" => (arch_docs::ArchDocsMode::ReleaseGate, None),
        "auto" => {
            let rv = kv
                .get("--release-version")
                .copied()
                .ok_or("arch-docs: --mode auto requires --release-version")?;
            let (m, tgt, _) = arch_docs::resolve_release_gate_routing(rv)?;
            (m, tgt.map(ToOwned::to_owned))
        }
        other => return Err(format!("arch-docs: unsupported --mode `{other}`").into()),
    };
    let min_floor = match kv.get("--min-trust-floor-epoch").copied() {
        Some(v) => Some(
            v.parse::<u64>()
                .map_err(|_| format!("arch-docs: invalid --min-trust-floor-epoch `{v}`"))?,
        ),
        None => None,
    };
    let cfg = arch_docs::ArchDocsConfig {
        repo_root: kv
            .get("--repo-root")
            .copied()
            .map_or_else(|| root.to_path_buf(), PathBuf::from),
        mode,
        target_release: kv
            .get("--target-release")
            .copied()
            .map(ToOwned::to_owned)
            .or(auto_target),
        expected_revision: kv
            .get("--expected-revision")
            .copied()
            .map(ToOwned::to_owned),
        trust_anchors_path: kv.get("--trust-anchors").copied().map(PathBuf::from),
        pqc_verifier_bin: kv.get("--pqc-verifier").copied().map(PathBuf::from),
        evidence_dir: kv.get("--evidence-dir").copied().map(PathBuf::from),
        min_trust_floor_epoch: min_floor,
    };
    let report = arch_docs::run_arch_docs_check(&cfg);
    pjson(&report, report.passed, "arch-docs failed")
}

fn run_coverage_cli(root: &Path, rest: &[String]) -> Result<(), BoxErr> {
    let (kv, flags, pos) = parse_kv(
        rest,
        "--profile --llvm-cov-json --mutants-json",
        "--durability-only",
    )?;
    if !pos.is_empty() {
        return Err(format!("coverage-check: unexpected arg `{}`", pos[0]).into());
    }
    let profile = match kv.get("--profile").copied().unwrap_or("v1.3") {
        "v1.3" => coverage_check::CoverageProfile::V1_3,
        "v2.0" => coverage_check::CoverageProfile::V2_0,
        other => return Err(format!("coverage-check: unsupported --profile `{other}`").into()),
    };
    let cov = kv.get("--llvm-cov-json").copied().map(PathBuf::from);
    let muts = kv.get("--mutants-json").copied().map(PathBuf::from);
    let durability_only = flags.contains("--durability-only");
    let report = coverage_check::run_coverage_check_with_options(
        root,
        profile,
        cov.as_deref(),
        muts.as_deref(),
        durability_only,
    );
    pjson(&report, report.passed, "coverage-check failed")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pos_and_sbom_work() {
        assert_eq!(pos("dist", &["a".into()], 0, 2).unwrap().len(), 1);
        assert!(pos("dist", &["--bad".into()], 0, 2).is_err());
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("Cargo.lock"),
            "[[package]]\nname = \"demo\"\nversion = \"1.0.0\"\n",
        )
        .unwrap();
        let sbom = generate_sbom_json(dir.path(), "1.0.0").unwrap();
        assert_eq!(m::verify_cyclonedx_sbom_json(&sbom).unwrap(), 1);
    }
}
