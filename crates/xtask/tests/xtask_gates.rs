// SPDX-License-Identifier: GPL-3.0-or-later
use serde_json::json;
use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use xtask::arch_check;
use xtask::maintenance::{
    capture_gallery, verify_cyclonedx_sbom_json, verify_junit_report, CmdOutput, CommandRunner,
    DeploymentManager, DesktopTransition, GALLERY_PAGES,
};
use xtask::phase3_check;
use xtask::release;
use xtask::test_hygiene;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn xtask_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_xtask"))
}

#[test]
fn live_repo_gates_and_cli_contracts_pass() {
    let root = repo_root();

    let versions = release::check_versions_in_root(&root).unwrap();
    assert_eq!(versions.len(), 10);

    let arch = arch_check::run_arch_check(&root);
    assert_eq!(arch["passed"], true, "{arch}");
    assert!(arch["clock_hygiene"]["files_scanned"].as_u64().unwrap() > 0);
    assert!(
        arch["no_sim_deps_in_prod_lock"]["packages_scanned"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert_eq!(arch["loc_limit_500"]["passed"], true, "{arch}");
    assert!(arch["loc_limit_500"]["files_scanned"].as_u64().unwrap() > 0);

    let th = test_hygiene::run_test_hygiene_check(&root);
    assert_eq!(th["passed"], true, "{th}");
    assert!(th["files_scanned"].as_u64().unwrap() > 0);

    let baseline = arch_check::run_baseline_check(&root);
    assert_eq!(baseline["passed"], true, "{baseline}");
    assert_eq!(baseline["versioned_manifests"], 10);
    assert_eq!(baseline["kernel_uwcc_rs_present"], true);
    assert_eq!(baseline["spec_valid"], true);

    let phase2 = arch_check::run_phase2_check(&root);
    assert_eq!(phase2["passed"], true, "{phase2}");

    let phase3 = phase3_check::run_phase3_check(&root);
    assert_eq!(phase3["passed"], true, "{phase3}");

    let wiring = phase3_check::run_wiring_check(&root);
    assert_eq!(wiring["targets"].as_array().unwrap().len(), 4);
    assert!(wiring["targets"]
        .as_array()
        .unwrap()
        .iter()
        .all(|t| t["wired"] == true));
    assert_eq!(wiring["traceability_v1_2_0"]["total"], 47);

    let out = Command::new(xtask_bin())
        .arg("parser-check")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let pj: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(pj["versions_matched"], 10);
    assert_eq!(pj["importer_self_test"], true);
    assert!(pj["sbom_components"].as_u64().unwrap() > 0);
}

#[test]
fn clock_hygiene_and_safety_contract_catch_real_violations() {
    let dir = tempfile::tempdir().unwrap();
    for t in arch_check::CLOCK_HYGIENE_TARGETS {
        fs::create_dir_all(dir.path().join(t)).unwrap();
    }
    let p = dir.path().join("crates/ucc-core/src");
    fs::write(
        p.join("lib.rs"),
        "pub fn bad() { let _ = std::time::Instant::now(); }\n#[cfg(test)]\nmod t { fn ok() { let _ = std::time::Instant::now(); } }\n",
    )
    .unwrap();
    let rep = arch_check::check_clock_hygiene(dir.path());
    assert_eq!(rep["passed"], false);
    assert_eq!(rep["violations"].as_array().unwrap().len(), 1);

    let bad_manifest = "[package]\nname = \"ucc-safety-contract\"\n[dependencies]\nucc-hardware = { path = \"../../crates/ucc-hardware\" }\n";
    assert!(!arch_check::check_safety_contract_manifest_content(bad_manifest).is_empty());
}

#[test]
fn octal_and_hex_o_nofollow_gate_rejects_hex_literal() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("crates/demo/src");
    fs::create_dir_all(&src).unwrap();
    fs::write(
        src.join("lib.rs"),
        "const H: i32 = 0x0002_0000;\n#[cfg(test)]\nmod t { const OK: i32 = 0x0002_0000; }\n",
    )
    .unwrap();
    let rep = arch_check::check_no_hardcoded_o_nofollow_octal(dir.path());
    assert_eq!(rep["passed"], false);
    assert_eq!(rep["violations"].as_array().unwrap().len(), 1);
}

struct MockRunner {
    fail_on: Option<String>,
    calls: RefCell<Vec<String>>,
}
impl CommandRunner for MockRunner {
    fn run_with_env(
        &self,
        p: &str,
        a: &[String],
        _e: &[(&str, &str)],
    ) -> Result<CmdOutput, String> {
        let cmd = format!("{p} {}", a.join(" "));
        self.calls.borrow_mut().push(cmd.clone());
        if let Some(ref f) = self.fail_on {
            if cmd.contains(f) {
                return Ok(CmdOutput {
                    status: 1,
                    stdout: String::new(),
                    stderr: "injected failure".into(),
                });
            }
        }
        let stdout = if cmd == "pacman -Qq" {
            "linux\nucc-rusted\n".into()
        } else if a.first().is_some_and(|x| x == "is-active") {
            "active\n".into()
        } else if a.first().is_some_and(|x| x == "is-enabled") {
            "enabled\n".into()
        } else {
            String::new()
        };
        Ok(CmdOutput {
            status: 0,
            stdout,
            stderr: String::new(),
        })
    }
}

#[test]
fn deployment_install_rollback_and_desktop_transition_work() {
    let dir = tempfile::tempdir().unwrap();
    let bundle = dir.path().join("bundle");
    let root = dir.path().join("root");
    fs::create_dir_all(&bundle).unwrap();
    fs::create_dir_all(&root).unwrap();
    let pkg = bundle.join("ucc-rusted.pkg.tar.zst");
    fs::write(&pkg, b"pkg-bytes").unwrap();
    let manifest = json!({
        "package_file": "ucc-rusted.pkg.tar.zst",
        "package_sha256": xtask::sha256_hex(b"pkg-bytes").unwrap(),
    });
    fs::write(bundle.join("manifest.json"), manifest.to_string()).unwrap();

    let runner = MockRunner {
        fail_on: None,
        calls: RefCell::new(vec![]),
    };
    let mut dm = DeploymentManager::new(&bundle, &root, &runner);
    let backup = dm.install().unwrap();
    assert!(backup.join("state.json").is_file());
    dm.rollback().unwrap();
    assert_eq!(dm.state["phase"], "rolled_back");
    assert_eq!(dm.state["package_preexisting"], true);
    assert!(!runner
        .calls
        .borrow()
        .iter()
        .any(|c| c.starts_with("pacman -R")));
    dm.state["package_preexisting"] = json!(null);
    dm.rollback().unwrap();
    assert!(!runner
        .calls
        .borrow()
        .iter()
        .any(|c| c.starts_with("pacman -R")));
    dm.state["package_preexisting"] = json!(false);
    dm.rollback().unwrap();
    assert!(runner
        .calls
        .borrow()
        .iter()
        .any(|c| c == "pacman -Rns --noconfirm ucc-rusted"));
    let failed = MockRunner {
        fail_on: Some("pacman -Qq".into()),
        calls: RefCell::default(),
    };
    assert!(DeploymentManager::new(&bundle, &root, &failed)
        .install()
        .is_err());
    assert_eq!(failed.calls.into_inner(), ["pacman -Qq"]);

    let home = dir.path().join("home");
    let desk = home.join(".config/autostart/tuxedo-control-center.desktop");
    fs::create_dir_all(desk.parent().unwrap()).unwrap();
    fs::write(&desk, "[Desktop Entry]\n").unwrap();
    let tr_dir = dir.path().join("tr");
    let prefs = dir.path().join("prefs.json");
    fs::write(&prefs, "{}").unwrap();
    let tr = DesktopTransition::new(&tr_dir, &home, &runner);
    assert_eq!(tr.quiesce(dir.path()).unwrap()["phase"], "quiesced");
    assert!(!desk.exists());
    assert_eq!(tr.activate(&prefs).unwrap()["phase"], "activated");
    assert_eq!(tr.restore().unwrap()["phase"], "restored");
    assert!(desk.exists());
}

#[test]
fn gallery_junit_and_sbom_helpers_validate_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("gallery");
    for theme in ["light", "dark"] {
        fs::create_dir_all(out.join(theme)).unwrap();
        for page in GALLERY_PAGES {
            fs::write(
                out.join(theme).join(format!("{page}.png")),
                b"\x89PNG\r\n\x1a\nbody",
            )
            .unwrap();
        }
    }
    let runner = MockRunner {
        fail_on: None,
        calls: RefCell::new(vec![]),
    };
    let err = capture_gallery(dir.path(), dir.path(), &out, &runner).unwrap_err();
    assert!(err.contains("retired in v1.3"), "unexpected err: {err}");
    assert!(err.contains("crates/ucc-ui"), "unexpected err: {err}");
    assert!(
        runner.calls.borrow().is_empty(),
        "capture_gallery must not invoke removed Qt6 test_gui_audit runner"
    );

    let junit = dir.path().join("junit.xml");
    fs::write(
        &junit,
        r#"<testsuite tests="1"><testcase name="ok"/></testsuite>"#,
    )
    .unwrap();
    assert_eq!(verify_junit_report(&junit, "ci", false).unwrap(), 1);
    fs::write(
        &junit,
        r#"<testsuite name="a > b" tests="2"><!-- <failure/> --><![CDATA[<error/>]]></testsuite>"#,
    )
    .unwrap();
    assert_eq!(verify_junit_report(&junit, "ci", false).unwrap(), 2);
    fs::write(&junit, r#"<testsuite tests="1"><!-- missing terminator"#).unwrap();
    assert!(verify_junit_report(&junit, "ci", false).is_err());
    fs::write(&junit, r#"<testsuite tests="1"><testcase name="bad"><failure message="x"/></testcase></testsuite>"#).unwrap();
    assert!(verify_junit_report(&junit, "ci", false).is_err());
    assert!(verify_cyclonedx_sbom_json(r#"{"bomFormat":"SPDX"}"#).is_err());
}

#[test]
fn xtask_atomic_write_bytes_accepts_large_runtime_binary_payloads() {
    let dir = tempfile::tempdir().unwrap();
    let payload = vec![0x7Fu8; ucc_config::persistence::MAX_CONFIG_FILE_BYTES + 4096];
    let dest = dir.path().join("uccd");
    xtask::atomic_write_bytes(&dest, &payload, Some(0o755)).unwrap();
    assert_eq!(fs::metadata(&dest).unwrap().len() as usize, payload.len());
}
