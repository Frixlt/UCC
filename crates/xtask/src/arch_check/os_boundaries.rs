// SPDX-License-Identifier: GPL-3.0-or-later
//! Permanent OS-boundary CI gates (`SYSTEMD_UNIT_INVARIANTS`, `SYSTEMCTL_NO_BLOCK_IN_SLEEP_HOOKS`,
//! `DBUS_NO_AUTO_START_CLIENT_HYGIENE`, `NVML_DROP_D3COLD_GUARD`).

#[allow(clippy::disallowed_methods)] // xtask static repo-source scanner (not privileged daemon I/O)
fn read_text(p: &Path) -> std::io::Result<String> {
    fs::read_to_string(p)
}

#[allow(clippy::disallowed_methods)] // xtask static repo-source scanner
fn path_exists(p: &Path) -> bool {
    p.exists()
}

use super::{gate_json, to_repo_rel};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

const SLEEP_TARGETS: &[&str] = &[
    "systemd-suspend.service",
    "systemd-hibernate.service",
    "systemd-hybrid-sleep.service",
    "systemd-suspend-then-hibernate.service",
];

const PACKAGING_FILES: &[&str] = &[
    "PKGBUILD",
    "debian/rules",
    "debian/ucc.install",
    "ucc.spec",
    "package.nix",
    "crates/xtask/src/main.rs",
    "crates/xtask/src/maintenance.rs",
];

const DBUS_CLIENT_DIRS: &[&str] = &[
    "crates/ucc-ui/src",
    "crates/ucc-session-agent/src",
    "crates/ucc-desktop/src",
    "crates/ucc-cli/src",
    "crates/ucc-dbus/src",
];

pub fn check_systemd_unit_invariants(repo_root: &Path) -> Value {
    let mut violations = Vec::new();
    let uccd_path = repo_root.join("uccd/uccd.service");
    let sleep_path = repo_root.join("uccd/uccd-sleep.service");
    let nix_path = repo_root.join("nix/nixos-module.nix");
    let mut scanned = 0usize;

    let read_req = |p: &Path, label: &str| -> Result<String, String> {
        read_text(p).map_err(|e| format!("failed to read {label}: {e}"))
    };

    let uccd = match read_req(&uccd_path, "uccd/uccd.service") {
        Ok(s) => s,
        Err(e) => return gate_json("SYSTEMD_UNIT_INVARIANTS", None, json!([]), Some(e)),
    };
    scanned += 1;
    for (idx, line) in uccd.lines().enumerate() {
        let t = line.trim();
        if t.starts_with("After=") {
            for bad in SLEEP_TARGETS {
                if t.contains(bad) {
                    violations.push(json!({
                        "file": "uccd/uccd.service", "line": idx + 1,
                        "reason": format!("uccd.service must not declare After={bad}"),
                    }));
                }
            }
        }
    }

    let sleep = match read_req(&sleep_path, "uccd/uccd-sleep.service") {
        Ok(s) => s,
        Err(e) => return gate_json("SYSTEMD_UNIT_INVARIANTS", None, json!([]), Some(e)),
    };
    scanned += 1;
    if sleep.contains("RequiredBy=sleep.target") {
        violations.push(json!({
            "file": "uccd/uccd-sleep.service",
            "reason": "must use WantedBy=sleep.target instead of RequiredBy=sleep.target",
        }));
    }
    for req in [
        "WantedBy=sleep.target",
        "ExecStart=-",
        "ExecStopPost=-",
        "Conflicts=shutdown.target",
    ] {
        if !sleep.contains(req) {
            violations.push(json!({
                "file": "uccd/uccd-sleep.service",
                "reason": format!("missing required directive `{req}`"),
            }));
        }
    }
    let before_line = sleep
        .lines()
        .find(|l| l.trim().starts_with("Before="))
        .unwrap_or("");
    for dep in [
        "sleep.target",
        "nvidia-suspend.service",
        "nvidia-resume.service",
        "shutdown.target",
    ] {
        if !before_line.contains(dep) {
            violations.push(json!({
                "file": "uccd/uccd-sleep.service",
                "reason": format!("Before= must include `{dep}`"),
            }));
        }
    }

    let nix = match read_req(&nix_path, "nix/nixos-module.nix") {
        Ok(s) => s,
        Err(e) => return gate_json("SYSTEMD_UNIT_INVARIANTS", None, json!([]), Some(e)),
    };
    scanned += 1;
    let nix_uccd_section = nix
        .split("systemd.services.uccd-sleep")
        .next()
        .unwrap_or(&nix);
    let nix_sleep_section = nix
        .split("systemd.services.uccd-sleep")
        .nth(1)
        .unwrap_or("");
    for bad in SLEEP_TARGETS {
        if nix_uccd_section.contains(bad) {
            violations.push(json!({
                "file": "nix/nixos-module.nix",
                "reason": format!("systemd.services.uccd must not order after `{bad}`"),
            }));
        }
    }
    if nix_sleep_section.contains("requiredBy") && nix_sleep_section.contains("sleep.target") {
        violations.push(json!({
            "file": "nix/nixos-module.nix",
            "reason": "systemd.services.uccd-sleep must use wantedBy, not requiredBy",
        }));
    }
    for req in [
        "wantedBy = [ \"sleep.target\" ];",
        "ExecStart = \"-",
        "ExecStopPost = \"-",
        "nvidia-resume.service",
        "shutdown.target",
    ] {
        if !nix_sleep_section.contains(req) {
            violations.push(json!({
                "file": "nix/nixos-module.nix",
                "reason": format!("systemd.services.uccd-sleep missing `{req}`"),
            }));
        }
    }

    gate_json(
        "SYSTEMD_UNIT_INVARIANTS",
        Some(("files_scanned", scanned)),
        json!(violations),
        None,
    )
}

pub fn check_systemctl_no_block_in_sleep_hooks(repo_root: &Path) -> Value {
    let rel = "crates/uccd/src/bin/ucc-sleep.rs";
    let src = match read_text(&repo_root.join(rel)) {
        Ok(s) => s,
        Err(e) => {
            return gate_json(
                "SYSTEMCTL_NO_BLOCK_IN_SLEEP_HOOKS",
                None,
                json!([]),
                Some(format!("failed to read {rel}: {e}")),
            );
        }
    };
    let mut violations = Vec::new();
    let prod = src.split("#[cfg(test)]").next().unwrap_or(&src);
    if !prod.contains("\"--no-block\"") {
        violations.push(json!({
            "file": rel,
            "reason": "ucc-sleep must pass --no-block when starting uccd via systemctl",
        }));
    }
    if !prod.contains("\"start\" => args.push(\"--no-block\")")
        && !prod.contains("\"start\" =>")
        && !prod.contains("args.push(\"--no-block\")")
    {
        violations.push(json!({
            "file": rel,
            "reason": "build_systemctl_args must attach --no-block for start/restart",
        }));
    }
    if prod.contains("\"restart\"") && !prod.contains("\"restart\" => args.push(\"--no-block\")") {
        violations.push(json!({
            "file": rel,
            "reason": "systemctl restart in ucc-sleep must pass --no-block",
        }));
    }
    gate_json(
        "SYSTEMCTL_NO_BLOCK_IN_SLEEP_HOOKS",
        Some(("files_scanned", 1)),
        json!(violations),
        None,
    )
}

pub fn check_dbus_no_auto_start_client_hygiene(repo_root: &Path) -> Value {
    let mut violations = Vec::new();
    let mut scanned = 0usize;

    for dir_rel in DBUS_CLIENT_DIRS {
        let dir = repo_root.join(dir_rel);
        if !path_exists(&dir) {
            continue;
        }
        let files = match super::collect_rs_files_sorted(&dir) {
            Ok(f) => f,
            Err(e) => {
                return gate_json(
                    "DBUS_NO_AUTO_START_CLIENT_HYGIENE",
                    None,
                    json!([]),
                    Some(e),
                );
            }
        };
        for file in files {
            let rel = to_repo_rel(repo_root, &file);
            if rel.ends_with("_tests.rs") || rel.contains("/tests/") {
                continue;
            }
            let Ok(src) = read_text(&file) else {
                continue;
            };
            scanned += 1;
            let prod = src.split("\n#[cfg(test)]").next().unwrap_or(&src);
            for (idx, line) in prod.lines().enumerate() {
                let code = line.split("//").next().unwrap_or("");
                if code.contains("Proxy::new(") {
                    violations.push(json!({
                        "file": rel,
                        "line": idx + 1,
                        "reason": "bare Proxy::new() enables implicit D-Bus property caching/auto-start; use builder().cache_properties(CacheProperties::No)",
                    }));
                }
            }
        }
    }

    for pkg_rel in PACKAGING_FILES {
        let path = repo_root.join(pkg_rel);
        if !path_exists(&path) {
            continue;
        }
        let Ok(src) = read_text(&path) else {
            continue;
        };
        scanned += 1;
        let prod = src.split("\n#[cfg(test)]").next().unwrap_or(&src);
        for (idx, line) in prod.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with('#') || trimmed.starts_with("//") {
                continue;
            }
            if trimmed.contains("com.uniwill.uccd.service") {
                violations.push(json!({
                    "file": pkg_rel,
                    "line": idx + 1,
                    "reason": "packaging must not install D-Bus auto-activation file com.uniwill.uccd.service",
                }));
            }
        }
    }

    gate_json(
        "DBUS_NO_AUTO_START_CLIENT_HYGIENE",
        Some(("files_scanned", scanned)),
        json!(violations),
        None,
    )
}

pub fn check_nvml_drop_d3cold_guard(repo_root: &Path) -> Value {
    let nvml_rel = "crates/ucc-hardware/src/nvml.rs";
    let drop_rel = "crates/ucc-hardware/src/nvml_drop.rs";
    let nvml = match read_text(&repo_root.join(nvml_rel)) {
        Ok(s) => s,
        Err(e) => {
            return gate_json(
                "NVML_DROP_D3COLD_GUARD",
                None,
                json!([]),
                Some(format!("failed to read {nvml_rel}: {e}")),
            );
        }
    };
    let drop_rs = match read_text(&repo_root.join(drop_rel)) {
        Ok(s) => s,
        Err(e) => {
            return gate_json(
                "NVML_DROP_D3COLD_GUARD",
                None,
                json!([]),
                Some(format!("failed to read {drop_rel}: {e}")),
            );
        }
    };
    let mut violations = Vec::new();
    let is_awake_body = nvml
        .split("fn is_awake(self)")
        .nth(1)
        .and_then(|s| s.split('}').next())
        .unwrap_or("");
    if is_awake_body.is_empty()
        || !is_awake_body.contains("Self::Active")
        || is_awake_body.contains("Unsupported")
    {
        violations.push(json!({
            "file": nvml_rel,
            "reason": "GpuRuntimeStatus::is_awake must match Self::Active only (fail closed on Unsupported)",
        }));
    }
    for req in [
        "skip_shutdown_on_drop",
        "are_all_dgpus_awake()",
        "shutdown_on_drop_if_awake",
    ] {
        if !drop_rs.contains(req) {
            violations.push(json!({
                "file": drop_rel,
                "reason": format!("nvml_drop.rs missing D3cold guard token `{req}`"),
            }));
        }
    }
    gate_json(
        "NVML_DROP_D3COLD_GUARD",
        Some(("files_scanned", 2)),
        json!(violations),
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write_rel(root: &Path, rel: &str, content: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, content).unwrap();
    }

    #[test]
    fn systemd_unit_invariants_rejects_bad_ordering_and_required_by() {
        let tmp = TempDir::new().unwrap();
        write_rel(
            tmp.path(),
            "uccd/uccd.service",
            "[Unit]\nAfter=dbus.service systemd-suspend.service\n",
        );
        write_rel(
            tmp.path(),
            "uccd/uccd-sleep.service",
            "[Unit]\nBefore=sleep.target\n[Service]\nExecStart=/usr/lib/ucc/ucc-sleep prepare\n[Install]\nRequiredBy=sleep.target\n",
        );
        write_rel(
            tmp.path(),
            "nix/nixos-module.nix",
            "systemd.services.uccd = { after = [ \"systemd-suspend.service\" ]; };\nsystemd.services.uccd-sleep = { requiredBy = [ \"sleep.target\" ]; };\n",
        );
        let rep = check_systemd_unit_invariants(tmp.path());
        assert_eq!(rep["passed"], false);
        assert!(rep["violations"].as_array().unwrap().len() >= 6);
    }

    #[test]
    fn dbus_hygiene_rejects_bare_proxy_new_and_activation_install() {
        let tmp = TempDir::new().unwrap();
        write_rel(
            tmp.path(),
            "crates/ucc-ui/src/ipc/linux.rs",
            "let p = FooProxy::new(&conn).await?;\n",
        );
        write_rel(
            tmp.path(),
            "PKGBUILD",
            "install -Dm644 uccd/com.uniwill.uccd.service \"$pkgdir/usr/share/dbus-1/system-services/com.uniwill.uccd.service\"\n",
        );
        let rep = check_dbus_no_auto_start_client_hygiene(tmp.path());
        assert_eq!(rep["passed"], false);
        assert_eq!(rep["violations"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn nvml_drop_guard_rejects_unsupported_as_awake() {
        let tmp = TempDir::new().unwrap();
        write_rel(
            tmp.path(),
            "crates/ucc-hardware/src/nvml.rs",
            "pub fn is_awake(self) -> bool { matches!(self, Self::Active | Self::Unsupported) }\n",
        );
        write_rel(
            tmp.path(),
            "crates/ucc-hardware/src/nvml_drop.rs",
            "impl Drop for NvmlWrapper { fn drop(&mut self) {} }\n",
        );
        let rep = check_nvml_drop_d3cold_guard(tmp.path());
        assert_eq!(rep["passed"], false);
        assert!(rep["violations"].as_array().unwrap().len() >= 2);
    }
}
