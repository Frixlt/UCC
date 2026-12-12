// SPDX-License-Identifier: GPL-3.0-or-later

//! Rootless workflow tests for `M11.3` and `M11.4` maintenance subcommands:
//! `import-offline`, `prepare-deployment`, `deploy` / rollback, `desktop-transition`,
//! `capture-gallery`, and `parser-check`.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};
use tempfile::TempDir;
use xtask::maintenance::{
    capture_gallery, find_duplicate_json_keys, prepare_deployment, verify_cyclonedx_sbom_json,
    verify_gallery_output, verify_junit_report, CaptureGalleryArgs, CmdOutput, CommandRunner,
    DeploymentManager, DesktopTransition, PrepareDeploymentArgs, DESKTOP_ACTIVATE_UNITS,
    DESKTOP_STOP_UNITS, GALLERY_PAGES, NEW_UNITS, OLD_UNITS, PACKAGE_NAME,
};
use xtask::sha256_hex;

type RecordedCall = (String, Vec<String>, Vec<(String, String)>);
type CallHook = Box<dyn Fn(&str, &[String], &[(&str, &str)]) -> Option<CmdOutput>>;

#[derive(Default)]
struct RecordingRunner {
    calls: RefCell<Vec<RecordedCall>>,
    scripted: RefCell<BTreeMap<String, VecDeque<CmdOutput>>>,
    on_call: Option<CallHook>,
}

impl RecordingRunner {
    fn push_reply(&self, prog: &str, reply: CmdOutput) {
        self.scripted
            .borrow_mut()
            .entry(prog.to_string())
            .or_default()
            .push_back(reply);
    }

    fn calls(&self) -> Vec<RecordedCall> {
        self.calls.borrow().clone()
    }
}

impl CommandRunner for RecordingRunner {
    fn run_with_env(
        &self,
        program: &str,
        args: &[String],
        envs: &[(&str, &str)],
    ) -> Result<CmdOutput, String> {
        self.calls.borrow_mut().push((
            program.to_string(),
            args.to_vec(),
            envs.iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
        ));
        if let Some(cb) = &self.on_call {
            if let Some(res) = cb(program, args, envs) {
                return Ok(res);
            }
        }
        if let Some(queue) = self.scripted.borrow_mut().get_mut(program) {
            if let Some(res) = queue.pop_front() {
                return Ok(res);
            }
        }
        Ok(CmdOutput::ok(""))
    }
}

fn build_asar(path: &Path) {
    let literal = b"export const defaultFanProfiles = [\n{name: 'Balanced', tableCPU: [{temp: 0, speed: 10}, {temp: 100, speed: 90}], tableGPU: [{temp: 0, speed: 10}, {temp: 100, speed: 90}]},\n];\n";
    let mut tree = json!({ "size": literal.len(), "offset": "0" });
    for part in [
        "dist",
        "tuxedo-control-center",
        "service-app",
        "common",
        "models",
        "TccFanTable.js",
    ]
    .into_iter()
    .rev()
    {
        tree = json!({ "files": { (part): tree } });
    }
    let header = serde_json::to_vec(&tree).unwrap();
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&4_u32.to_le_bytes());
    bytes.extend_from_slice(&((header.len() + 8) as u32).to_le_bytes());
    bytes.extend_from_slice(&((header.len() + 4) as u32).to_le_bytes());
    bytes.extend_from_slice(&(header.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&header);
    bytes.extend_from_slice(literal);
    fs::write(path, bytes).unwrap();
}

fn write_sample_inputs(
    root: &Path,
) -> (
    PathBuf,
    PathBuf,
    PathBuf,
    PathBuf,
    PathBuf,
    PathBuf,
    PathBuf,
) {
    let data = root.join("Data");
    fs::create_dir_all(&data).unwrap();
    fs::write(
        data.join("config.json"),
        serde_json::to_string_pretty(&json!({
            "settings": {
                "ac": { "tuxedo_profile_id": "prof1", "cpu_profile": "performance" },
                "type_c": { "tuxedo_profile_id": "prof1", "cpu_profile": "balanced" },
                "bat": { "tuxedo_profile_id": "prof1", "cpu_profile": "power-saver" }
            },
            "devices": []
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(data.join("keyboard_colors.json"), r#"{"0":[10,20,30]}"#).unwrap();
    fs::write(data.join("lightbar.json"), r#"{"silent_mode":true}"#).unwrap();
    fs::write(
        data.join("gui_settings.json"),
        r#"{"theme":"system","start_minimized":false}"#,
    )
    .unwrap();

    let tcc = root.join("etc/tcc");
    fs::create_dir_all(&tcc).unwrap();
    fs::write(tcc.join("settings"), r#"{"chargingProfile":"stationary"}"#).unwrap();
    fs::write(
        tcc.join("profiles"),
        serde_json::to_string_pretty(&json!([{
            "id": "prof1",
            "name": "Balanced Base",
            "fan": { "useControl": true, "fanProfile": "Balanced" }
        }]))
        .unwrap(),
    )
    .unwrap();

    let asar = root.join("app.asar");
    build_asar(&asar);

    let sysfs = root.join("sys/class/leds/rgb:kbd_backlight");
    fs::create_dir_all(&sysfs).unwrap();
    fs::write(sysfs.join("multi_intensity"), "0 0 0\n").unwrap();
    fs::write(sysfs.join("max_brightness"), "50\n").unwrap();
    fs::write(sysfs.join("brightness"), "25\n").unwrap();

    let build = root.join("build");
    fs::create_dir_all(build.join("bin")).unwrap();
    fs::create_dir_all(build.join("include")).unwrap();
    fs::write(
        build.join("include/version.h"),
        "#define UCC_VERSION_FULL \"0.0.1-test\"\n",
    )
    .unwrap();
    fs::write(
        build.join("CMakeCache.txt"),
        "UCC_READ_ONLY_PREVIEW:BOOL=OFF\nCMAKE_INSTALL_PREFIX:PATH=/usr\nBUILD_GUI:BOOL=ON\nUCC_PACKAGE_RUST_RUNTIME:BOOL=ON\n",
    )
    .unwrap();
    fs::write(build.join("bin/ucc-import-check"), "#!/bin/sh\nexit 0\n").unwrap();

    let normal_xml = root.join("normal.xml");
    let preview_xml = root.join("preview.xml");
    fs::write(
        &normal_xml,
        "<testsuite><testcase name=\"test_ok\"/><testcase name=\"test_gui_audit\"/></testsuite>",
    )
    .unwrap();
    fs::write(
        &preview_xml,
        "<testsuite><testcase name=\"test_preview_ok\"/></testsuite>",
    )
    .unwrap();

    (
        data,
        tcc,
        asar,
        root.join("sys/class/leds"),
        build,
        normal_xml,
        preview_xml,
    )
}

#[test]
fn cli_import_offline_creates_private_bundle_without_python() {
    let tmp = TempDir::new().unwrap();
    let (data, tcc, asar, _, _, _, _) = write_sample_inputs(tmp.path());
    let caps = tmp.path().join("caps.json");
    fs::write(&caps, r#"{"zones":1,"maxBrightness":50,"ledIds":[0]}"#).unwrap();
    let out_dir = tmp.path().join("import-out");

    let status = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args([
            "import-offline",
            data.to_str().unwrap(),
            out_dir.to_str().unwrap(),
            "--capabilities",
            caps.to_str().unwrap(),
            "--tcc-dir",
            tcc.to_str().unwrap(),
            "--tcc-archive",
            asar.to_str().unwrap(),
            "--brightness",
            "30",
        ])
        .output()
        .unwrap();
    assert!(
        status.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&status.stderr)
    );
    assert!(out_dir.join("settings").is_file());
    assert!(out_dir.join("report.json").is_file());
    assert!(out_dir.join("pending.json").is_file());
    let prefs: Value = serde_json::from_str(
        &fs::read_to_string(out_dir.join("desktop-preferences.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(prefs, json!({ "theme": "auto", "startMinimized": false }));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&out_dir).unwrap().permissions().mode() & 0o777,
            0o700,
            "import-offline output directory must have mode 0o700"
        );
        for name in [
            "settings",
            "report.json",
            "pending.json",
            "desktop-preferences.json",
        ] {
            let path = out_dir.join(name);
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600,
                "{name} must have mode 0o600"
            );
        }
    }
}

#[test]
fn prepare_deployment_stages_package_and_validates_junit() {
    let tmp = TempDir::new().unwrap();
    let (data, tcc_dir, tcc_archive, sysfs_leds, build_dir, normal_tests, preview_tests) =
        write_sample_inputs(tmp.path());
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();

    let runner = RecordingRunner {
        on_call: Some(Box::new(|prog, args, envs| match prog {
            "cmake" => {
                let dest = envs
                    .iter()
                    .find(|(k, _)| *k == "DESTDIR")
                    .map(|(_, v)| PathBuf::from(v))
                    .unwrap();
                fs::create_dir_all(dest.join("usr/bin")).unwrap();
                fs::write(dest.join("usr/bin/uccd"), b"elf").unwrap();
                Some(CmdOutput::ok("installed"))
            }
            "git" => {
                if args.iter().any(|a| a == "rev-parse") {
                    Some(CmdOutput::ok("deadbeefcafebabe\n"))
                } else {
                    Some(CmdOutput::ok("42\n"))
                }
            }
            "bsdtar" => {
                let pkg_idx = args.iter().position(|a| a == "--file").unwrap() + 1;
                fs::write(&args[pkg_idx], b"fake-zstd-pkg").unwrap();
                Some(CmdOutput::ok(""))
            }
            "pacman" => Some(CmdOutput::ok("Name : ucc-rusted\n")),
            _ => Some(CmdOutput::ok("")),
        })),
        ..Default::default()
    };

    let bundle_dir = tmp.path().join("bundle");
    let args = PrepareDeploymentArgs {
        build_dir: build_dir.clone(),
        data_dir: data.clone(),
        tcc_dir: tcc_dir.clone(),
        tcc_archive: tcc_archive.clone(),
        normal_tests: normal_tests.clone(),
        preview_tests: preview_tests.clone(),
        sysfs_leds: sysfs_leds.clone(),
        allow_gui_audit_failure: false,
        output_dir: bundle_dir.clone(),
    };
    let res = prepare_deployment(&args, &repo_root, &runner, true).unwrap();
    let pkg_name = res["package"].as_str().unwrap();
    assert!(bundle_dir.join(pkg_name).is_file());
    assert!(bundle_dir.join("deployment.json").is_file());
    assert!(!bundle_dir.join("deploy-system.py").exists());
    let manifest: Value =
        serde_json::from_str(&fs::read_to_string(bundle_dir.join("deployment.json")).unwrap())
            .unwrap();
    let expected_caps_sha = sha256_hex(&fs::read(bundle_dir.join("capabilities.json")).unwrap());
    assert_eq!(
        manifest["capabilitiesSha256"].as_str(),
        Some(expected_caps_sha.as_str())
    );

    // Failing test in JUnit XML blocks prepare-deployment unless explicitly allowed for audit only.
    let failing_xml = tmp.path().join("failing.xml");
    fs::write(
        &failing_xml,
        "<testsuite><testcase name=\"test_gui_audit\"><failure message=\"boom\"/></testcase><testcase name=\"test_gui_audit_dashboard\"><failure message=\"boom2\"/></testcase></testsuite>",
    )
    .unwrap();
    let bad_args = PrepareDeploymentArgs {
        normal_tests: failing_xml.clone(),
        output_dir: tmp.path().join("bundle-fail"),
        ..args.clone()
    };
    let bad_err = prepare_deployment(&bad_args, &repo_root, &runner, true).unwrap_err();
    assert!(
        bad_err.contains("test_gui_audit") || bad_err.contains("failing test"),
        "expected GUI audit failure diagnostic, got: {bad_err}"
    );

    let allowed_args = PrepareDeploymentArgs {
        normal_tests: failing_xml,
        allow_gui_audit_failure: true,
        output_dir: tmp.path().join("bundle-allowed"),
        ..args
    };
    assert!(prepare_deployment(&allowed_args, &repo_root, &runner, true).is_ok());

    let mixed_failing_xml = tmp.path().join("mixed-failing.xml");
    fs::write(
        &mixed_failing_xml,
        "<testsuite><testcase name=\"test_gui_audit\"><failure message=\"boom\"/></testcase><testcase name=\"test_power_policy\"><failure message=\"policy boom\"/></testcase></testsuite>",
    )
    .unwrap();
    let mixed_err = verify_junit_report(&mixed_failing_xml, true).unwrap_err();
    assert!(
        mixed_err.contains("Missing or failing test results")
            && mixed_err.contains("mixed-failing.xml"),
        "expected non-GUI failing testcase name, got: {mixed_err}"
    );

    let empty_xml = tmp.path().join("empty.xml");
    fs::write(&empty_xml, "<testsuite/>").unwrap();
    let empty_err = verify_junit_report(&empty_xml, true).unwrap_err();
    assert!(
        empty_err.contains("Missing or failing test results") && empty_err.contains("empty.xml"),
        "expected empty junit diagnostic, got: {empty_err}"
    );
}

#[test]
fn deployment_install_rollback_and_checksum_verification() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sysroot");
    fs::create_dir_all(root.join("etc/tcc")).unwrap();
    fs::write(root.join("etc/tcc/settings"), b"{}").unwrap();

    let input_file = root.join("home/user/config.json");
    fs::create_dir_all(input_file.parent().unwrap()).unwrap();
    fs::write(&input_file, b"{\"ok\":true}").unwrap();
    let input_sha = sha256_hex(b"{\"ok\":true}");

    let bundle = tmp.path().join("bundle");
    fs::create_dir_all(&bundle).unwrap();
    let pkg_bytes = b"pkg-payload";
    let pkg_name = "ucc-rusted-0.0.1-1-x86_64.pkg.tar.zst";
    fs::write(bundle.join(pkg_name), pkg_bytes).unwrap();
    fs::write(bundle.join("capabilities.json"), b"{}").unwrap();
    fs::write(
        bundle.join("deployment.json"),
        serde_json::to_string_pretty(&json!({
            "package": pkg_name,
            "packageSha256": sha256_hex(pkg_bytes),
            "capabilitiesSha256": sha256_hex(b"{}"),
            "inputs": [{ "path": "/home/user/config.json", "sha256": input_sha }]
        }))
        .unwrap(),
    )
    .unwrap();

    // 1) Happy install + explicit rollback.
    let runner = RecordingRunner::default();
    runner.push_reply("pacman", CmdOutput::fail(1, "not installed")); // -Q check
    for _ in 0..5 {
        runner.push_reply("systemctl", CmdOutput::ok("active\n"));
        runner.push_reply("systemctl", CmdOutput::ok("enabled\n"));
    }
    runner.push_reply("pacman", CmdOutput::ok("installed")); // -U
    runner.push_reply("/usr/lib/ucc/ucc-import-check", CmdOutput::ok(""));
    runner.push_reply("systemd-analyze", CmdOutput::ok(""));
    for _ in 0..8 {
        runner.push_reply("systemctl", CmdOutput::ok(""));
    }
    runner.push_reply("busctl", CmdOutput::ok("b true\n"));
    runner.push_reply(
        "ucc-cli",
        CmdOutput::ok(r#"{"current_mode":"ac","manual_mode":"auto"}"#),
    );
    runner.push_reply("systemctl", CmdOutput::ok("active\n")); // health is-active
    runner.push_reply(
        "ucc-cli",
        CmdOutput::ok(r#"{"current_mode":"ac","manual_mode":"ac"}"#),
    );
    runner.push_reply("/usr/lib/ucc/ucc-sleep", CmdOutput::ok(""));
    runner.push_reply("/usr/lib/ucc/ucc-sleep", CmdOutput::ok(""));
    runner.push_reply("busctl", CmdOutput::ok("b true\n"));
    runner.push_reply(
        "ucc-cli",
        CmdOutput::ok(r#"{"current_mode":"ac","manual_mode":"ac"}"#),
    );
    runner.push_reply("systemctl", CmdOutput::ok("active\n"));
    runner.push_reply(
        "ucc-cli",
        CmdOutput::ok(r#"{"current_mode":"ac","manual_mode":"ac"}"#),
    );

    let mut mgr = DeploymentManager::new(&bundle, &root, &runner);
    let backup = mgr.install().expect("install succeeds");
    assert_eq!(mgr.state.as_ref().unwrap().phase, "installed");
    assert!(backup.join("etc/tcc/settings").is_file());
    let backed_up_input = backup.join("inputs/home/user/config.json");
    assert_eq!(fs::read(&backed_up_input).unwrap(), br#"{"ok":true}"#);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&backed_up_input).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // Now test explicit rollback from backup directory, including /etc/ucc retirement.
    fs::create_dir_all(root.join("etc/ucc")).unwrap();
    fs::write(root.join("etc/ucc/settings"), b"new-ucc-settings").unwrap();
    let rb_runner = RecordingRunner::default();
    let mut rb_mgr = DeploymentManager::from_backup(&backup, &root, &rb_runner).unwrap();
    rb_mgr.rollback().unwrap();
    assert_eq!(rb_mgr.state.as_ref().unwrap().phase, "rolled-back");
    assert!(
        !root.join("etc/ucc").exists(),
        "rollback must retire /etc/ucc when no previous /etc/ucc existed"
    );
    assert_eq!(
        fs::read(backup.join("retired-ucc-settings/settings")).unwrap(),
        b"new-ucc-settings"
    );
    let rb_calls = rb_runner.calls();
    let has_rb_call = |prog: &str, expected_args: &[&str]| {
        rb_calls.iter().any(|(p, a, _)| {
            p == prog
                && a.len() == expected_args.len()
                && a.iter().zip(expected_args).all(|(x, y)| x == y)
        })
    };
    assert!(has_rb_call("systemctl", &["stop", "uccd-sleep.service"]));
    assert!(has_rb_call("systemctl", &["stop", "uccd.service"]));
    assert!(has_rb_call(
        "systemctl",
        &["disable", NEW_UNITS[0], NEW_UNITS[1]]
    ));
    assert!(has_rb_call("pacman", &["-R", "--noconfirm", PACKAGE_NAME]));
    assert!(has_rb_call(
        "systemctl",
        &["unmask", "--runtime", "tccd.service", "tccd-sleep.service"]
    ));
    assert!(has_rb_call("systemctl", &["daemon-reload"]));
    assert!(has_rb_call("systemctl", &["reload", "dbus.service"]));
    for unit in OLD_UNITS {
        assert!(
            has_rb_call("systemctl", &["enable", unit]),
            "rollback must re-enable {unit}: {rb_calls:?}"
        );
        assert!(
            has_rb_call("systemctl", &["start", unit]),
            "rollback must restart {unit}: {rb_calls:?}"
        );
    }
    // Re-running rollback on already rolled-back deployment fails cleanly.
    let rb_err = DeploymentManager::from_backup(&backup, &root, &rb_runner)
        .err()
        .expect("expected from_backup error");
    assert!(
        rb_err.contains("already rolled back")
            || rb_err.contains("rolled_back")
            || rb_err.contains("rollback"),
        "expected already-rolled-back diagnostic, got: {rb_err}"
    );

    // 2) Auto-rollback triggered when sleep resume loses manual mode.
    let fail_runner = RecordingRunner::default();
    fail_runner.push_reply("pacman", CmdOutput::fail(1, "not installed"));
    for _ in 0..5 {
        fail_runner.push_reply("systemctl", CmdOutput::ok("active\n"));
        fail_runner.push_reply("systemctl", CmdOutput::ok("enabled\n"));
    }
    fail_runner.push_reply("pacman", CmdOutput::ok("installed"));
    fail_runner.push_reply("/usr/lib/ucc/ucc-import-check", CmdOutput::ok(""));
    fail_runner.push_reply("systemd-analyze", CmdOutput::ok(""));
    for _ in 0..8 {
        fail_runner.push_reply("systemctl", CmdOutput::ok(""));
    }
    fail_runner.push_reply("busctl", CmdOutput::ok("b true\n"));
    fail_runner.push_reply("ucc-cli", CmdOutput::ok(r#"{"current_mode":"ac"}"#));
    fail_runner.push_reply("systemctl", CmdOutput::ok("active\n"));
    fail_runner.push_reply(
        "ucc-cli",
        CmdOutput::ok(r#"{"current_mode":"ac","manual_mode":"ac"}"#),
    );
    fail_runner.push_reply("/usr/lib/ucc/ucc-sleep", CmdOutput::ok(""));
    fail_runner.push_reply("/usr/lib/ucc/ucc-sleep", CmdOutput::ok(""));
    fail_runner.push_reply("busctl", CmdOutput::ok("b true\n"));
    fail_runner.push_reply("ucc-cli", CmdOutput::ok(r#"{"current_mode":"ac"}"#));
    fail_runner.push_reply("systemctl", CmdOutput::ok("active\n"));
    fail_runner.push_reply(
        "ucc-cli",
        CmdOutput::ok(r#"{"current_mode":"ac","manual_mode":"auto"}"#),
    );

    let auto_rb_root = tmp.path().join("sysroot-auto-rb");
    fs::create_dir_all(auto_rb_root.join("etc/tcc")).unwrap();
    fs::write(auto_rb_root.join("etc/tcc/settings"), b"old-tcc").unwrap();
    fs::create_dir_all(auto_rb_root.join("home/user")).unwrap();
    fs::copy(&input_file, auto_rb_root.join("home/user/config.json")).unwrap();
    let mut auto_rb_mgr = DeploymentManager::new(&bundle, &auto_rb_root, &fail_runner);
    let err = auto_rb_mgr.install().unwrap_err();
    assert!(err.contains("manual power mode"), "got {err}");
    assert_eq!(auto_rb_mgr.state.as_ref().unwrap().phase, "rolled-back");

    // 3) Tampered source config fails both verify_bundle() and single-pass install()
    //    without leaving an orphan backup or running pacman -U / systemctl.
    fs::write(&input_file, b"tampered").unwrap();
    let tamper_runner = RecordingRunner::default();
    let tamper_mgr = DeploymentManager::new(&bundle, &root, &tamper_runner);
    assert!(tamper_mgr
        .verify_bundle()
        .unwrap_err()
        .contains("Source configuration changed"));

    let tamper_install_root = tmp.path().join("sysroot-tamper-input");
    fs::create_dir_all(tamper_install_root.join("home/user")).unwrap();
    fs::write(
        tamper_install_root.join("home/user/config.json"),
        b"tampered",
    )
    .unwrap();
    let tamper_install_runner = RecordingRunner::default();
    tamper_install_runner.push_reply("pacman", CmdOutput::fail(1, "not installed"));
    let mut tamper_install_mgr =
        DeploymentManager::new(&bundle, &tamper_install_root, &tamper_install_runner);
    let err = tamper_install_mgr.install().unwrap_err();
    assert!(err.contains("Source configuration changed"), "got {err}");
    assert!(tamper_install_mgr.state.is_none());
    assert!(tamper_install_mgr.backup.is_none());
    let tamper_deployments = tamper_install_root.join("var/lib/ucc/deployments");
    if tamper_deployments.is_dir() {
        assert_eq!(fs::read_dir(&tamper_deployments).unwrap().count(), 0);
    }
    let calls = tamper_install_runner.calls.borrow();
    assert!(!calls
        .iter()
        .any(|(c, a, _)| c == "pacman" && a.iter().any(|x| x == "-U")));
    assert!(!calls.iter().any(|(c, _, _)| c == "systemctl"));
    drop(calls);

    // 4) Path-traversal packageSha256 is rejected before creating backup dirs.
    let bad_sha_bundle = tmp.path().join("bundle-bad-sha");
    fs::create_dir_all(&bad_sha_bundle).unwrap();
    fs::write(
        bad_sha_bundle.join("ucc-rusted-1.0.0-1-x86_64.pkg.tar.zst"),
        b"fake-pkg-bytes",
    )
    .unwrap();
    fs::write(
        bad_sha_bundle.join("deployment.json"),
        serde_json::to_string(&serde_json::json!({
            "package": "ucc-rusted-1.0.0-1-x86_64.pkg.tar.zst",
            "packageSha256": "/../../escaped",
            "inputs": [],
        }))
        .unwrap(),
    )
    .unwrap();
    let bad_sha_root = tmp.path().join("sysroot-bad-sha");
    fs::create_dir_all(&bad_sha_root).unwrap();
    let bad_sha_runner = RecordingRunner::default();
    let mut bad_sha_mgr = DeploymentManager::new(&bad_sha_bundle, &bad_sha_root, &bad_sha_runner);
    let err = bad_sha_mgr.install().unwrap_err();
    assert!(err.contains("Invalid packageSha256"), "got {err}");
    assert!(!bad_sha_root.join("var/lib/ucc/escaped").exists());
    assert!(!bad_sha_root.join("var/lib/ucc/deployments").exists());

    // 5) Tampered package bytes fail single-pass install() and clean up backup dir.
    let bad_pkg_bundle = tmp.path().join("bundle-bad-pkg");
    fs::create_dir_all(&bad_pkg_bundle).unwrap();
    fs::write(
        bad_pkg_bundle.join("ucc-rusted-1.0.0-1-x86_64.pkg.tar.zst"),
        b"corrupted-pkg",
    )
    .unwrap();
    fs::write(bad_pkg_bundle.join("capabilities.json"), b"{}").unwrap();
    fs::write(
        bad_pkg_bundle.join("deployment.json"),
        serde_json::to_string(&serde_json::json!({
            "package": "ucc-rusted-1.0.0-1-x86_64.pkg.tar.zst",
            "packageSha256": "0".repeat(64),
            "capabilitiesSha256": sha256_hex(b"{}"),
            "inputs": [],
        }))
        .unwrap(),
    )
    .unwrap();
    let bad_pkg_root = tmp.path().join("sysroot-bad-pkg");
    fs::create_dir_all(&bad_pkg_root).unwrap();
    let bad_pkg_runner = RecordingRunner::default();
    bad_pkg_runner.push_reply("pacman", CmdOutput::fail(1, "not installed"));
    let mut bad_pkg_mgr = DeploymentManager::new(&bad_pkg_bundle, &bad_pkg_root, &bad_pkg_runner);
    let err = bad_pkg_mgr.install().unwrap_err();
    assert!(err.contains("Package checksum mismatch"), "got {err}");
    assert!(bad_pkg_mgr.state.is_none());
    assert!(bad_pkg_mgr.backup.is_none());
    let bad_pkg_deployments = bad_pkg_root.join("var/lib/ucc/deployments");
    if bad_pkg_deployments.is_dir() {
        assert_eq!(fs::read_dir(&bad_pkg_deployments).unwrap().count(), 0);
    }
    let bad_pkg_calls = bad_pkg_runner.calls.borrow();
    assert!(!bad_pkg_calls
        .iter()
        .any(|(c, a, _)| c == "pacman" && a.iter().any(|x| x == "-U")));
    assert!(!bad_pkg_calls.iter().any(|(c, _, _)| c == "systemctl"));

    // 6) Tampered capabilities.json fails both verify_bundle() and install() cleanly.
    let bad_caps_bundle = tmp.path().join("bundle-bad-caps");
    fs::create_dir_all(&bad_caps_bundle).unwrap();
    fs::write(bad_caps_bundle.join(pkg_name), pkg_bytes).unwrap();
    fs::write(
        bad_caps_bundle.join("capabilities.json"),
        br#"{"tampered":true}"#,
    )
    .unwrap();
    fs::write(
        bad_caps_bundle.join("deployment.json"),
        serde_json::to_string(&serde_json::json!({
            "package": pkg_name,
            "packageSha256": sha256_hex(pkg_bytes),
            "capabilitiesSha256": sha256_hex(b"{}"),
            "inputs": [],
        }))
        .unwrap(),
    )
    .unwrap();
    let bad_caps_root = tmp.path().join("sysroot-bad-caps");
    fs::create_dir_all(&bad_caps_root).unwrap();
    let bad_caps_runner = RecordingRunner::default();
    bad_caps_runner.push_reply("pacman", CmdOutput::fail(1, "not installed"));
    let mut bad_caps_mgr =
        DeploymentManager::new(&bad_caps_bundle, &bad_caps_root, &bad_caps_runner);
    assert!(bad_caps_mgr
        .verify_bundle()
        .unwrap_err()
        .contains("capabilities.json checksum mismatch"));
    let err = bad_caps_mgr.install().unwrap_err();
    assert!(
        err.contains("capabilities.json checksum mismatch"),
        "got {err}"
    );
    assert!(bad_caps_mgr.state.is_none());
    assert!(bad_caps_mgr.backup.is_none());
}

#[test]
fn desktop_transition_quiesce_activate_and_restore_follows_adr01() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let source = tmp.path().join("old-tcc");
    let state_dir = tmp.path().join("state");
    fs::create_dir_all(home.join(".config/autostart")).unwrap();
    fs::create_dir_all(&source).unwrap();
    let orig_desktop = "[Desktop Entry]\nName=Old CC\nExec=/opt/old\n";
    fs::write(
        home.join(".config/autostart/control-center.desktop"),
        orig_desktop,
    )
    .unwrap();

    let runner = RecordingRunner::default();
    runner.push_reply(
        "systemctl",
        CmdOutput::ok(r#"[{"unit":"tuxedo-power-tray.service","active":"active"},{"unit":"unrelated.service","active":"active"}]"#),
    );
    runner.push_reply("systemctl", CmdOutput::ok("")); // stop old unit
    runner.push_reply("systemctl", CmdOutput::ok("active\n")); // uccd.service active
    runner.push_reply("/usr/bin/ucc-gui", CmdOutput::ok(""));
    runner.push_reply("systemctl", CmdOutput::ok("")); // user daemon-reload
    runner.push_reply("systemd-run", CmdOutput::ok("")); // ucc-desktop-tray
    runner.push_reply("systemd-run", CmdOutput::ok("")); // ucc-session-agent
    runner.push_reply("systemctl", CmdOutput::ok("active\n")); // is-active tray
    runner.push_reply("systemctl", CmdOutput::ok("active\n")); // is-active agent

    // restore calls:
    runner.push_reply("systemctl", CmdOutput::ok("")); // stop DESKTOP_STOP_UNITS
    runner.push_reply("systemctl", CmdOutput::ok("")); // user daemon-reload
    runner.push_reply("systemctl", CmdOutput::ok("active\n")); // tuxedo-power.service active
    runner.push_reply("bash", CmdOutput::ok("")); // launch.sh

    let mut transition = DesktopTransition::new(&state_dir, &home, &runner).without_user_unit_dir();
    transition.poll_interval = std::time::Duration::ZERO;

    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("launch.sh"), "#!/bin/sh\nexit 0\n").unwrap();
    let quiesced = transition.quiesce(&source).unwrap();
    assert_eq!(quiesced.old_units, vec!["tuxedo-power-tray.service"]);

    let prefs_file = tmp.path().join("desktop-preferences.json");
    fs::write(&prefs_file, r#"{"theme":"auto","startMinimized":false}"#).unwrap();
    let activated = transition.activate(&prefs_file).unwrap();
    assert_eq!(activated.phase, "activated");
    assert!(
        fs::read_to_string(home.join(".config/autostart/control-center.desktop"))
            .unwrap()
            .contains("Hidden=true")
    );

    // Verify ADR-01: only DESKTOP_ACTIVATE_UNITS (tray + agent, NOT permanent ucc-gui.service) started!
    let calls = runner.calls();
    let launched_units: Vec<&str> = calls
        .iter()
        .filter(|(prog, _, _)| prog == "systemd-run")
        .filter_map(|(_, args, _)| args.iter().find(|a| a.starts_with("--unit=")))
        .map(|s| s.trim_start_matches("--unit="))
        .collect();
    assert_eq!(launched_units, DESKTOP_ACTIVATE_UNITS);
    assert!(!launched_units.contains(&"ucc-gui.service"));

    let restored = transition.restore().unwrap();
    assert_eq!(restored.phase, "restored");
    assert_eq!(
        fs::read_to_string(home.join(".config/autostart/control-center.desktop")).unwrap(),
        orig_desktop
    );
    let stop_call = runner
        .calls()
        .into_iter()
        .find(|(prog, args, _)| {
            prog == "systemctl" && args.contains(&"ucc-gui.service".to_string())
        })
        .expect("restore stops all DESKTOP_STOP_UNITS including ucc-gui.service");
    for unit in DESKTOP_STOP_UNITS {
        assert!(stop_call.1.contains(&unit.to_string()));
    }
}

#[test]
fn capture_gallery_verifies_all_pages_and_writes_manifest() {
    let tmp = TempDir::new().unwrap();
    let build_dir = tmp.path().join("build");
    fs::create_dir_all(build_dir.join("include")).unwrap();
    fs::create_dir_all(build_dir.join("bin")).unwrap();
    fs::write(
        build_dir.join("include/version.h"),
        "#define UCC_VERSION_FULL \"0.0.1-audit\"\n",
    )
    .unwrap();

    let output_dir = tmp.path().join("gallery");
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();

    let runner = RecordingRunner {
        on_call: Some(Box::new(|prog, args, envs| match prog {
            "dbus-run-session" => {
                let dir = envs
                    .iter()
                    .find(|(k, _)| *k == "UCC_SCREENSHOT_DIR")
                    .map(|(_, v)| PathBuf::from(v))
                    .unwrap();
                let theme = envs
                    .iter()
                    .find(|(k, _)| *k == "UCC_AUDIT_THEME")
                    .map(|(_, v)| *v)
                    .unwrap();
                for page in GALLERY_PAGES {
                    fs::write(dir.join(format!("{page}.png")), format!("{theme}:{page}")).unwrap();
                }
                Some(CmdOutput::ok(""))
            }
            "git" if args.iter().any(|a| a == "rev-parse") => Some(CmdOutput::ok("cafebabe1234\n")),
            "pkg-config" => Some(CmdOutput::ok("6.8.1\n")),
            _ => None,
        })),
        ..Default::default()
    };

    let manifest = capture_gallery(
        &CaptureGalleryArgs {
            build_dir,
            output_dir: output_dir.clone(),
        },
        &repo_root,
        &runner,
    )
    .unwrap();
    assert_eq!(manifest["files"].as_object().unwrap().len(), 22);
    assert!(output_dir.join("manifest.json").is_file());

    // Remove one page and ensure verify_gallery_output rejects incomplete captures.
    fs::remove_file(output_dir.join("light/overview.png")).unwrap();
    let gallery_err = verify_gallery_output(&output_dir.join("light")).unwrap_err();
    assert!(
        gallery_err.contains("Unexpected gallery files"),
        "expected missing overview.png diagnostic, got: {gallery_err}"
    );

    // Verify GALLERY_PAGES stays in exact sync with tests/test_gui_audit/preview_and_gallery.cpp.
    let cpp_path = repo_root.join("tests/test_gui_audit/preview_and_gallery.cpp");
    let cpp = fs::read_to_string(&cpp_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", cpp_path.display()));
    let fn_start = cpp
        .find("void GuiAudit::renderReleaseGallery()")
        .expect("renderReleaseGallery() not found in preview_and_gallery.cpp");
    let after_start = &cpp[fn_start..];
    let fn_end = after_start[1..]
        .find("\nvoid GuiAudit::")
        .map(|rel| rel + 1)
        .unwrap_or(after_start.len());
    let body = &after_start[..fn_end];

    let mut cpp_pages = std::collections::BTreeSet::new();
    let list_marker = "const QStringList names={";
    let list_start = body
        .find(list_marker)
        .expect("const QStringList names={...} not found in renderReleaseGallery()");
    let list_rest = &body[list_start + list_marker.len()..];
    let list_end = list_rest
        .find('}')
        .expect("unterminated QStringList names={...} in renderReleaseGallery()");
    let mut scan = &list_rest[..list_end];
    while let Some(open) = scan.find('"') {
        let after_open = &scan[open + 1..];
        let close = after_open
            .find('"')
            .expect("unterminated string literal in QStringList names");
        cpp_pages.insert(after_open[..close].to_string());
        scan = &after_open[close + 1..];
    }

    let save_marker = "output+\"/";
    let mut save_scan = body;
    while let Some(pos) = save_scan.find(save_marker) {
        let after = &save_scan[pos + save_marker.len()..];
        if let Some(end_quote) = after.find('"') {
            let literal = &after[..end_quote];
            if let Some(stem) = literal.strip_suffix(".png") {
                if !stem.is_empty() {
                    cpp_pages.insert(stem.to_string());
                }
            }
            save_scan = &after[end_quote + 1..];
        } else {
            break;
        }
    }

    let rust_pages: std::collections::BTreeSet<String> =
        GALLERY_PAGES.iter().map(|s| (*s).to_string()).collect();
    assert_eq!(
        rust_pages, cpp_pages,
        "GALLERY_PAGES in maintenance.rs must match renderReleaseGallery() in preview_and_gallery.cpp"
    );
}

#[test]
fn parser_check_rejects_duplicate_json_keys_and_passes_on_repo() {
    assert_eq!(
        find_duplicate_json_keys(r#"{"a": 1, "a": 2}"#).unwrap(),
        vec!["a"]
    );
    assert_eq!(
        find_duplicate_json_keys(r#"{"nested": [{"x": 1, "x": 2}]}"#).unwrap(),
        vec!["nested[0].x"]
    );
    assert_eq!(
        find_duplicate_json_keys(r#"{"first": {"k": 1}, "dup": 1, "dup": 2}"#).unwrap(),
        vec!["dup"]
    );
    assert_eq!(
        find_duplicate_json_keys(r#"{"a": [[{"x": 1, "x": 2}]]}"#).unwrap(),
        vec!["a[0][0].x"]
    );
    assert_eq!(
        find_duplicate_json_keys(r#"{"a": 1, "\u0061": 2}"#).unwrap(),
        vec!["a"]
    );
    assert_eq!(
        find_duplicate_json_keys(r#"{"\uD83D\uDE00": 1, "😀": 2}"#).unwrap(),
        vec!["😀"]
    );
    assert_eq!(
        find_duplicate_json_keys(r#"{"a": "x\"y\\", "a": "z"}"#).unwrap(),
        vec!["a"]
    );
    assert!(
        find_duplicate_json_keys(r#"{"a": {"x": 1}, "b": {"x": 2}}"#)
            .unwrap()
            .is_empty()
    );

    assert!(verify_cyclonedx_sbom_json(r#"{"bomFormat":"CycloneDX","specVersion":"1.5","metadata":{"component":{"name":"ucc-rusted"}},"components":[{"type":"library","name":"foo","purl":"pkg:cargo/foo@0.1.0"}]}"#).is_ok());
    let err_empty_purl = verify_cyclonedx_sbom_json(r#"{"bomFormat":"CycloneDX","specVersion":"1.5","metadata":{"component":{"name":"ucc-rusted"}},"components":[{"type":"library","name":"foo","purl":""}]}"#).unwrap_err();
    assert!(err_empty_purl.contains("purl"), "got: {err_empty_purl}");
    let err_bad_purl = verify_cyclonedx_sbom_json(r#"{"bomFormat":"CycloneDX","specVersion":"1.5","metadata":{"component":{"name":"ucc-rusted"}},"components":[{"type":"library","name":"foo","purl":"not-a-purl"}]}"#).unwrap_err();
    assert!(err_bad_purl.contains("purl"), "got: {err_bad_purl}");
    let err_missing_fields = verify_cyclonedx_sbom_json(r#"{"bomFormat":"CycloneDX","specVersion":"1.5","metadata":{"component":{"name":"ucc-rusted"}},"components":[{"purl":"pkg:cargo/foo@0.1.0"}]}"#).unwrap_err();
    assert!(
        err_missing_fields.contains("name") || err_missing_fields.contains("type"),
        "got: {err_missing_fields}"
    );
    let err_wrong_meta = verify_cyclonedx_sbom_json(r#"{"bomFormat":"CycloneDX","specVersion":"1.5","metadata":{"component":{"name":"wrong"}},"components":[]}"#).unwrap_err();
    assert!(
        err_wrong_meta.contains("ucc-rusted") || err_wrong_meta.contains("metadata"),
        "got: {err_wrong_meta}"
    );

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg("parser-check")
        .output()
        .expect("run xtask parser-check");
    assert!(
        out.status.success(),
        "xtask parser-check failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("valid parser-check JSON");
    assert_eq!(report["versions_matched"].as_u64(), Some(10));
    assert_eq!(report["json_files_checked"].as_u64(), Some(11));
    assert!(report["sbom_components"].as_u64().unwrap_or(0) > 0);
    assert_eq!(report["importer_self_test"].as_bool(), Some(true));
}

#[test]
fn deployment_rejects_path_traversal_and_symlinks_and_installs_private_package_copy() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sysroot");
    fs::create_dir_all(root.join("etc/tcc")).unwrap();
    fs::write(root.join("etc/tcc/settings"), b"{}").unwrap();

    let outside_file = tmp.path().join("outside-secret.json");
    fs::write(&outside_file, b"{\"secret\":true}").unwrap();
    let outside_sha = sha256_hex(b"{\"secret\":true}");

    let pkg_bytes = b"pkg-payload-v2";
    let pkg_name = "ucc-rusted-0.0.1-1-x86_64.pkg.tar.zst";

    // 1) Reject `..` path traversal in deployment.json inputs.
    let traversal_bundle = tmp.path().join("bundle-traversal");
    fs::create_dir_all(&traversal_bundle).unwrap();
    fs::write(traversal_bundle.join(pkg_name), pkg_bytes).unwrap();
    fs::write(traversal_bundle.join("capabilities.json"), b"{}").unwrap();
    fs::write(
        traversal_bundle.join("deployment.json"),
        serde_json::to_string_pretty(&json!({
            "package": pkg_name,
            "packageSha256": sha256_hex(pkg_bytes),
            "capabilitiesSha256": sha256_hex(b"{}"),
            "inputs": [{ "path": "/../outside-secret.json", "sha256": outside_sha }]
        }))
        .unwrap(),
    )
    .unwrap();
    let runner = RecordingRunner::default();
    let mgr = DeploymentManager::new(&traversal_bundle, &root, &runner);
    let err = mgr.verify_bundle().unwrap_err();
    assert!(
        err.contains("traversal") || err.contains("invalid component"),
        "expected path traversal rejection, got: {err}"
    );

    // 2) Reject symlink file and symlink ancestor directory escaping root.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let sym_input = root.join("home/user/linked.json");
        fs::create_dir_all(sym_input.parent().unwrap()).unwrap();
        symlink(&outside_file, &sym_input).unwrap();

        let sym_bundle = tmp.path().join("bundle-symlink-file");
        fs::create_dir_all(&sym_bundle).unwrap();
        fs::write(sym_bundle.join(pkg_name), pkg_bytes).unwrap();
        fs::write(sym_bundle.join("capabilities.json"), b"{}").unwrap();
        fs::write(
            sym_bundle.join("deployment.json"),
            serde_json::to_string_pretty(&json!({
                "package": pkg_name,
                "packageSha256": sha256_hex(pkg_bytes),
                "capabilitiesSha256": sha256_hex(b"{}"),
                "inputs": [{ "path": "/home/user/linked.json", "sha256": outside_sha }]
            }))
            .unwrap(),
        )
        .unwrap();
        let sym_mgr = DeploymentManager::new(&sym_bundle, &root, &runner);
        let sym_err = sym_mgr.verify_bundle().unwrap_err();
        assert!(
            sym_err.contains("symlink"),
            "expected symlink file rejection, got: {sym_err}"
        );

        let outside_dir = tmp.path().join("outside-dir");
        fs::create_dir_all(&outside_dir).unwrap();
        fs::write(outside_dir.join("cfg.json"), b"{\"secret\":true}").unwrap();
        symlink(&outside_dir, root.join("home/escape")).unwrap();

        let dir_sym_bundle = tmp.path().join("bundle-symlink-dir");
        fs::create_dir_all(&dir_sym_bundle).unwrap();
        fs::write(dir_sym_bundle.join(pkg_name), pkg_bytes).unwrap();
        fs::write(dir_sym_bundle.join("capabilities.json"), b"{}").unwrap();
        fs::write(
            dir_sym_bundle.join("deployment.json"),
            serde_json::to_string_pretty(&json!({
                "package": pkg_name,
                "packageSha256": sha256_hex(pkg_bytes),
                "capabilitiesSha256": sha256_hex(b"{}"),
                "inputs": [{ "path": "/home/escape/cfg.json", "sha256": outside_sha }]
            }))
            .unwrap(),
        )
        .unwrap();
        let dir_sym_mgr = DeploymentManager::new(&dir_sym_bundle, &root, &runner);
        let dir_sym_err = dir_sym_mgr.verify_bundle().unwrap_err();
        assert!(
            dir_sym_err.contains("symlink"),
            "expected symlink ancestor rejection, got: {dir_sym_err}"
        );
    }

    // 3) Verify install() copies package into private 0700 backup dir and passes that copy to pacman -U.
    let valid_input = root.join("home/user/valid.json");
    fs::create_dir_all(valid_input.parent().unwrap()).unwrap();
    fs::write(&valid_input, b"{\"valid\":true}").unwrap();
    let valid_sha = sha256_hex(b"{\"valid\":true}");

    let bundle = tmp.path().join("bundle-private-copy");
    fs::create_dir_all(&bundle).unwrap();
    fs::write(bundle.join(pkg_name), pkg_bytes).unwrap();
    fs::write(bundle.join("capabilities.json"), b"{}").unwrap();
    fs::write(
        bundle.join("deployment.json"),
        serde_json::to_string_pretty(&json!({
            "package": pkg_name,
            "packageSha256": sha256_hex(pkg_bytes),
            "capabilitiesSha256": sha256_hex(b"{}"),
            "inputs": [{ "path": "/home/user/valid.json", "sha256": valid_sha }]
        }))
        .unwrap(),
    )
    .unwrap();

    let install_runner = RecordingRunner::default();
    install_runner.push_reply("pacman", CmdOutput::fail(1, "not installed")); // -Q check
    for _ in 0..5 {
        install_runner.push_reply("systemctl", CmdOutput::ok("active\n"));
        install_runner.push_reply("systemctl", CmdOutput::ok("enabled\n"));
    }
    install_runner.push_reply("pacman", CmdOutput::ok("installed")); // -U
    install_runner.push_reply("/usr/lib/ucc/ucc-import-check", CmdOutput::ok(""));
    install_runner.push_reply("systemd-analyze", CmdOutput::ok(""));
    for _ in 0..8 {
        install_runner.push_reply("systemctl", CmdOutput::ok(""));
    }
    install_runner.push_reply("busctl", CmdOutput::ok("b true\n"));
    install_runner.push_reply(
        "ucc-cli",
        CmdOutput::ok(r#"{"current_mode":"ac","manual_mode":"auto"}"#),
    );
    install_runner.push_reply("systemctl", CmdOutput::ok("active\n"));
    install_runner.push_reply(
        "ucc-cli",
        CmdOutput::ok(r#"{"current_mode":"ac","manual_mode":"ac"}"#),
    );
    install_runner.push_reply("/usr/lib/ucc/ucc-sleep", CmdOutput::ok(""));
    install_runner.push_reply("/usr/lib/ucc/ucc-sleep", CmdOutput::ok(""));
    install_runner.push_reply("busctl", CmdOutput::ok("b true\n"));
    install_runner.push_reply(
        "ucc-cli",
        CmdOutput::ok(r#"{"current_mode":"ac","manual_mode":"ac"}"#),
    );
    install_runner.push_reply("systemctl", CmdOutput::ok("active\n"));
    install_runner.push_reply(
        "ucc-cli",
        CmdOutput::ok(r#"{"current_mode":"ac","manual_mode":"ac"}"#),
    );

    let mut install_mgr = DeploymentManager::new(&bundle, &root, &install_runner);
    let backup = install_mgr.install().expect("install succeeds");

    let expected_private_pkg = backup.join(pkg_name);
    assert!(
        expected_private_pkg.is_file(),
        "private package copy must exist inside backup dir"
    );
    assert_eq!(fs::read(&expected_private_pkg).unwrap(), pkg_bytes);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let backup_mode = fs::metadata(&backup).unwrap().permissions().mode() & 0o777;
        assert_eq!(backup_mode, 0o700, "backup dir must be mode 0700");
        let pkg_mode = fs::metadata(&expected_private_pkg)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(pkg_mode, 0o600, "private package copy must be mode 0600");
    }

    let pacman_u = install_runner
        .calls()
        .into_iter()
        .find(|(prog, args, _)| prog == "pacman" && args.first().map(String::as_str) == Some("-U"))
        .expect("pacman -U call recorded");
    assert_eq!(
        pacman_u.1,
        vec![
            "-U".to_string(),
            "--noconfirm".to_string(),
            expected_private_pkg.display().to_string(),
        ],
        "pacman -U must install from the private 0700 backup copy, not the untrusted bundle"
    );

    let expected_private_caps = backup.join("capabilities.json");
    assert!(
        expected_private_caps.is_file(),
        "private capabilities.json copy must exist inside backup dir"
    );
    assert_eq!(fs::read(&expected_private_caps).unwrap(), b"{}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let caps_mode = fs::metadata(&expected_private_caps)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            caps_mode, 0o600,
            "private capabilities.json copy must be mode 0600"
        );
    }
    let import_check = install_runner
        .calls()
        .into_iter()
        .find(|(prog, _, _)| prog == "/usr/lib/ucc/ucc-import-check")
        .expect("ucc-import-check call recorded");
    assert_eq!(
        import_check.1,
        vec![
            "/etc/ucc/settings".to_string(),
            expected_private_caps.display().to_string(),
        ],
        "ucc-import-check must read the private 0600 capabilities.json copy inside backup"
    );

    // Reject symlinked capabilities.json and deployment.json without invoking pacman -U.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let sym_caps_bundle = tmp.path().join("bundle-sym-caps");
        fs::create_dir_all(&sym_caps_bundle).unwrap();
        fs::write(sym_caps_bundle.join(pkg_name), pkg_bytes).unwrap();
        let outside_caps = tmp.path().join("outside-caps.json");
        fs::write(&outside_caps, b"{}").unwrap();
        symlink(&outside_caps, sym_caps_bundle.join("capabilities.json")).unwrap();
        fs::write(
            sym_caps_bundle.join("deployment.json"),
            serde_json::to_string_pretty(&json!({
                "package": pkg_name,
                "packageSha256": xtask::sha256_hex(pkg_bytes),
                "capabilitiesSha256": xtask::sha256_hex(b"{}"),
                "inputs": [],
            }))
            .unwrap(),
        )
        .unwrap();
        let sym_root = tmp.path().join("sysroot-sym-caps");
        fs::create_dir_all(&sym_root).unwrap();
        let sym_runner = RecordingRunner::default();
        sym_runner.push_reply("pacman", CmdOutput::fail(1, "not installed"));
        let mut sym_mgr = DeploymentManager::new(&sym_caps_bundle, &sym_root, &sym_runner);
        let err = sym_mgr.install().unwrap_err();
        let err_lower = err.to_ascii_lowercase();
        assert!(
            err.contains("capabilities.json")
                && (err_lower.contains("symlink") || err_lower.contains("non-regular")),
            "expected symlink/non-regular refusal for capabilities.json, got {err}"
        );
        assert!(!sym_runner
            .calls()
            .iter()
            .any(|(p, a, _)| p == "pacman" && a.iter().any(|x| x == "-U")));

        let sym_manifest_bundle = tmp.path().join("bundle-sym-manifest");
        fs::create_dir_all(&sym_manifest_bundle).unwrap();
        fs::write(sym_manifest_bundle.join(pkg_name), pkg_bytes).unwrap();
        fs::write(sym_manifest_bundle.join("capabilities.json"), b"{}").unwrap();
        let outside_manifest = tmp.path().join("outside-deployment.json");
        fs::write(
            &outside_manifest,
            serde_json::to_string_pretty(&json!({
                "package": pkg_name,
                "packageSha256": xtask::sha256_hex(pkg_bytes),
                "capabilitiesSha256": xtask::sha256_hex(b"{}"),
                "inputs": [],
            }))
            .unwrap(),
        )
        .unwrap();
        symlink(
            &outside_manifest,
            sym_manifest_bundle.join("deployment.json"),
        )
        .unwrap();
        let sym_manifest_runner = RecordingRunner::default();
        let sym_manifest_mgr =
            DeploymentManager::new(&sym_manifest_bundle, &sym_root, &sym_manifest_runner);
        let err = sym_manifest_mgr
            .verify_bundle()
            .expect_err("symlinked deployment.json must be rejected");
        assert!(
            err.contains("deployment.json")
                && (err.to_ascii_lowercase().contains("symlink")
                    || err.to_ascii_lowercase().contains("symbolic link")
                    || err.to_ascii_lowercase().contains("regular")
                    || err.to_ascii_lowercase().contains("loop")),
            "expected symlink/non-regular rejection for deployment.json, got: {err}"
        );
    }
}

#[test]
fn prepare_deployment_uses_offline_manifest_and_rust_import_check_fallback() {
    let tmp = TempDir::new().unwrap();
    let (data, tcc_dir, tcc_archive, sysfs_leds, build_dir, normal_tests, preview_tests) =
        write_sample_inputs(tmp.path());
    // Remove C++ ucc-import-check to exercise Rust fallback.
    fs::remove_file(build_dir.join("bin/ucc-import-check")).unwrap();

    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();

    let runner = RecordingRunner {
        on_call: Some(Box::new(|prog, args, envs| match prog {
            "cmake" => {
                let dest = envs
                    .iter()
                    .find(|(k, _)| *k == "DESTDIR")
                    .map(|(_, v)| PathBuf::from(v))
                    .unwrap();
                fs::create_dir_all(dest.join("usr/bin")).unwrap();
                fs::write(dest.join("usr/bin/uccd"), b"elf").unwrap();
                Some(CmdOutput::ok("installed"))
            }
            "git" => {
                if args.iter().any(|a| a == "rev-parse") {
                    Some(CmdOutput::ok("deadbeefcafebabe\n"))
                } else {
                    Some(CmdOutput::ok("42\n"))
                }
            }
            "bsdtar" => {
                let pkg_idx = args.iter().position(|a| a == "--file").unwrap() + 1;
                fs::write(&args[pkg_idx], b"fake-zstd-pkg").unwrap();
                Some(CmdOutput::ok(""))
            }
            "pacman" => Some(CmdOutput::ok("Name : ucc-rusted\n")),
            _ => Some(CmdOutput::ok("")),
        })),
        ..Default::default()
    };

    let bundle_dir = tmp.path().join("bundle-rust-fallback");
    let args = PrepareDeploymentArgs {
        build_dir,
        data_dir: data,
        tcc_dir,
        tcc_archive,
        normal_tests,
        preview_tests,
        sysfs_leds,
        allow_gui_audit_failure: false,
        output_dir: bundle_dir,
    };
    prepare_deployment(&args, &repo_root, &runner, true).unwrap();

    let calls = runner.calls();
    let import_call = calls
        .iter()
        .find(|(prog, _, _)| prog.ends_with("ucc-import-check"))
        .expect("ucc-import-check call recorded");
    assert_ne!(
        Path::new(&import_call.0),
        args.build_dir.join("bin/ucc-import-check"),
        "expected Rust ucc-import-check fallback, got: {}",
        import_call.0
    );

    assert!(
        calls.iter().all(|(prog, _, _)| prog != "cargo"),
        "prepare_deployment must not invoke nested `cargo run -p xtask`: {calls:?}"
    );
    let runtime_call = calls
        .iter()
        .find(|(_, args, _)| args.first().map(String::as_str) == Some("install-runtime"))
        .expect("direct install-runtime call via current_exe recorded");
    assert_eq!(
        runtime_call.0,
        std::env::current_exe().unwrap().display().to_string()
    );
    assert_eq!(runtime_call.1.len(), 4);

    let pkginfo = fs::read_to_string(args.output_dir.join("stage/.PKGINFO"))
        .expect("stage/.PKGINFO must be written");
    assert!(pkginfo.contains("pkgver = 1:"));
    assert!(pkginfo.contains("provides = uniwill-control-center=1:"));
    assert!(pkginfo.contains("provides = frixit-control-center=1:"));
    assert!(pkginfo.contains("conflict = uniwill-control-center-mechrevo"));
    assert!(pkginfo.contains("conflict = frixit-control-center"));
    assert!(pkginfo.contains("replaces = frixit-control-center"));
    assert!(pkginfo.contains("depend = qt6-charts"));
    assert!(pkginfo.contains("depend = qt6-svg"));
    assert!(pkginfo.contains("depend = libxcb"));
    assert!(!pkginfo.contains("depend = qt6-connectivity"));
}

#[test]
fn desktop_transition_activate_rolls_back_on_restart_failure_and_poll_timeout() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let source = tmp.path().join("old-tcc");
    let unit_dir = tmp.path().join("usr/lib/systemd/user");
    let prefs = tmp.path().join("desktop-preferences.json");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&unit_dir).unwrap();
    for unit in DESKTOP_ACTIVATE_UNITS {
        fs::write(unit_dir.join(unit), "[Unit]\nDescription=Test\n").unwrap();
    }
    fs::write(&prefs, r#"{"theme":"auto","startMinimized":false}"#).unwrap();

    let state_restart_fail = tmp.path().join("state-restart-fail");
    let r1 = RecordingRunner::default();
    r1.push_reply("systemctl", CmdOutput::ok("[]"));
    r1.push_reply("systemctl", CmdOutput::ok("active\n"));
    r1.push_reply("/usr/bin/ucc-gui", CmdOutput::ok(""));
    r1.push_reply("systemctl", CmdOutput::ok(""));
    r1.push_reply("systemctl", CmdOutput::ok(""));
    r1.push_reply("systemctl", CmdOutput::fail(1, "restart boom"));

    let mut t1 =
        DesktopTransition::new(&state_restart_fail, &home, &r1).with_user_unit_dir(&unit_dir);
    t1.poll_attempts = 1;
    t1.poll_interval = std::time::Duration::ZERO;
    t1.quiesce(&source).unwrap();
    let act_err = t1.activate(&prefs).unwrap_err();
    assert!(
        act_err.contains("restart boom") || act_err.contains("restart"),
        "expected restart failure diagnostic, got: {act_err}"
    );

    let c1 = r1.calls();
    let first_unit = DESKTOP_ACTIVATE_UNITS[0];
    assert!(
        c1.iter()
            .any(|(p, a, _)| p == "systemctl" && a == &["--user", "stop", first_unit]),
        "failed restart must roll back with stop {first_unit}: {c1:?}"
    );
    assert!(
        c1.iter()
            .any(|(p, a, _)| p == "systemctl" && a == &["--user", "disable", first_unit]),
        "failed restart must roll back with disable {first_unit}: {c1:?}"
    );
    assert!(
        !home
            .join(".config/autostart/control-center.desktop")
            .exists(),
        "failed restart rollback must not leave ~/.config/autostart/control-center.desktop behind"
    );

    let state_timeout = tmp.path().join("state-timeout");
    let r2 = RecordingRunner::default();
    r2.push_reply("systemctl", CmdOutput::ok("[]"));
    r2.push_reply("systemctl", CmdOutput::ok("active\n"));
    r2.push_reply("/usr/bin/ucc-gui", CmdOutput::ok(""));
    r2.push_reply("systemctl", CmdOutput::ok(""));
    for _ in DESKTOP_ACTIVATE_UNITS {
        r2.push_reply("systemctl", CmdOutput::ok(""));
        r2.push_reply("systemctl", CmdOutput::ok(""));
    }
    r2.push_reply("systemctl", CmdOutput::fail(3, "inactive"));

    let mut t2 = DesktopTransition::new(&state_timeout, &home, &r2).with_user_unit_dir(&unit_dir);
    t2.poll_attempts = 1;
    t2.poll_interval = std::time::Duration::ZERO;
    t2.quiesce(&source).unwrap();
    let err = t2.activate(&prefs).unwrap_err();
    assert!(
        err.contains("failed to start"),
        "expected poll timeout error, got: {err}"
    );

    let c2 = r2.calls();
    for unit in DESKTOP_ACTIVATE_UNITS {
        assert!(
            c2.iter()
                .any(|(p, a, _)| p == "systemctl" && a == &["--user", "stop", unit]),
            "poll timeout must stop {unit}: {c2:?}"
        );
        assert!(
            c2.iter()
                .any(|(p, a, _)| p == "systemctl" && a == &["--user", "disable", unit]),
            "poll timeout must disable {unit}: {c2:?}"
        );
    }
    assert!(
        !home
            .join(".config/autostart/control-center.desktop")
            .exists(),
        "poll timeout rollback must not leave ~/.config/autostart/control-center.desktop behind"
    );
}

#[test]
fn deployment_skips_absent_legacy_units_and_retries_partial_rollback_idempotently() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sysroot");
    fs::create_dir_all(root.join("etc")).unwrap();

    let input_file = root.join("home/user/config.json");
    fs::create_dir_all(input_file.parent().unwrap()).unwrap();
    fs::write(&input_file, b"{\"ok\":true}").unwrap();

    let bundle = tmp.path().join("bundle");
    fs::create_dir_all(&bundle).unwrap();
    let pkg_bytes = b"pkg-fresh-host";
    let pkg_name = "ucc-rusted-1.0.0-1-x86_64.pkg.tar.zst";
    fs::write(bundle.join(pkg_name), pkg_bytes).unwrap();
    fs::write(bundle.join("capabilities.json"), b"{}").unwrap();
    fs::write(
        bundle.join("deployment.json"),
        serde_json::to_string_pretty(&json!({
            "package": pkg_name,
            "packageSha256": sha256_hex(pkg_bytes),
            "capabilitiesSha256": sha256_hex(b"{}"),
            "inputs": [{ "path": "/home/user/config.json", "sha256": sha256_hex(b"{\"ok\":true}") }]
        }))
        .unwrap(),
    )
    .unwrap();

    let runner = RecordingRunner::default();
    runner.push_reply("pacman", CmdOutput::fail(1, "not installed"));
    for _ in 0..5 {
        runner.push_reply("systemctl", CmdOutput::ok("inactive\n"));
        runner.push_reply("systemctl", CmdOutput::ok("not-found\n"));
    }
    runner.push_reply("pacman", CmdOutput::ok("installed"));
    runner.push_reply("/usr/lib/ucc/ucc-import-check", CmdOutput::ok(""));
    runner.push_reply("systemd-analyze", CmdOutput::ok(""));
    for _ in 0..5 {
        runner.push_reply("systemctl", CmdOutput::ok(""));
    }
    runner.push_reply("busctl", CmdOutput::ok("b true\n"));
    runner.push_reply(
        "ucc-cli",
        CmdOutput::ok(r#"{"current_mode":"ac","manual_mode":"auto"}"#),
    );
    runner.push_reply("systemctl", CmdOutput::ok("active\n"));
    runner.push_reply(
        "ucc-cli",
        CmdOutput::ok(r#"{"current_mode":"ac","manual_mode":"ac"}"#),
    );
    runner.push_reply("/usr/lib/ucc/ucc-sleep", CmdOutput::ok(""));
    runner.push_reply("/usr/lib/ucc/ucc-sleep", CmdOutput::ok(""));
    runner.push_reply("busctl", CmdOutput::ok("b true\n"));
    runner.push_reply(
        "ucc-cli",
        CmdOutput::ok(r#"{"current_mode":"ac","manual_mode":"ac"}"#),
    );
    runner.push_reply("systemctl", CmdOutput::ok("active\n"));
    runner.push_reply(
        "ucc-cli",
        CmdOutput::ok(r#"{"current_mode":"ac","manual_mode":"ac"}"#),
    );

    let mut mgr = DeploymentManager::new(&bundle, &root, &runner);
    let backup = mgr.install().expect("fresh-host install succeeds");
    assert!(
        !runner.calls().iter().any(|(prog, args, _)| {
            prog == "systemctl"
                && matches!(args.first().map(String::as_str), Some("stop" | "disable"))
        }),
        "fresh-host install must not stop/disable absent legacy units"
    );

    fs::create_dir_all(backup.join("etc/ucc")).unwrap();
    fs::write(backup.join("etc/ucc/settings"), b"{\"v\":1}").unwrap();
    fs::create_dir_all(backup.join("retired-ucc-settings")).unwrap();
    fs::write(backup.join("retired-ucc-settings/marker"), b"keep").unwrap();
    fs::create_dir_all(root.join("etc/ucc")).unwrap();
    fs::write(root.join("etc/ucc/settings"), b"{\"v\":2}").unwrap();

    let rb_runner = RecordingRunner::default();
    rb_runner.push_reply("pacman", CmdOutput::fail(1, "not installed"));
    let mut rb_mgr = DeploymentManager::from_backup(&backup, &root, &rb_runner).unwrap();
    rb_mgr
        .rollback()
        .expect("idempotent rollback retry succeeds");

    assert!(!rb_runner
        .calls()
        .iter()
        .any(|(prog, args, _)| prog == "pacman" && args.first().map(String::as_str) == Some("-R")));
    assert_eq!(
        fs::read(backup.join("retired-ucc-settings/marker")).unwrap(),
        b"keep"
    );
    assert_eq!(
        fs::read(root.join("etc/ucc/settings")).unwrap(),
        b"{\"v\":1}"
    );
    assert!(!rb_mgr.state.as_ref().unwrap().package_installed);
    assert_eq!(rb_mgr.state.as_ref().unwrap().phase, "rolled-back");
}

#[cfg(unix)]
#[test]
fn deployment_and_desktop_restore_reject_fifo_without_blocking() {
    use std::process::Command;
    use std::sync::mpsc;
    use std::time::Duration;

    let tmp = TempDir::new().unwrap();
    let sysroot = tmp.path().join("sysroot");
    fs::create_dir_all(sysroot.join("home/user")).unwrap();
    let fifo_path = sysroot.join("home/user/evil.fifo");
    let status = Command::new("mkfifo")
        .arg(&fifo_path)
        .status()
        .expect("mkfifo should be available on unix");
    assert!(status.success(), "mkfifo failed");

    let bundle = tmp.path().join("bundle");
    fs::create_dir_all(&bundle).unwrap();
    let pkg_path = bundle.join("ucc-rusted-1.0.0-1-x86_64.pkg.tar.zst");
    fs::write(&pkg_path, b"pkg-bytes").unwrap();
    fs::write(bundle.join("capabilities.json"), b"{}").unwrap();
    let pkg_sha = xtask::sha256_hex(b"pkg-bytes");
    fs::write(
        bundle.join("deployment.json"),
        serde_json::to_string_pretty(&json!({
            "package": "ucc-rusted-1.0.0-1-x86_64.pkg.tar.zst",
            "packageSha256": pkg_sha,
            "capabilitiesSha256": xtask::sha256_hex(b"{}"),
            "inputs": [{
                "path": "/home/user/evil.fifo",
                "sha256": "0".repeat(64),
            }],
        }))
        .unwrap(),
    )
    .unwrap();

    let (tx, rx) = mpsc::channel();
    let bundle_clone = bundle.clone();
    let sysroot_clone = sysroot.clone();
    let verify_handle = std::thread::spawn(move || {
        let runner = RecordingRunner::default();
        let mgr = DeploymentManager::new(&bundle_clone, &sysroot_clone, &runner);
        let res = mgr.verify_bundle();
        let _ = tx.send(res);
    });

    let err = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("verify_bundle timed out instead of rejecting FIFO in preflight metadata check")
        .expect_err("FIFO input must be rejected");
    verify_handle.join().unwrap();
    assert!(
        err.contains("non-regular"),
        "expected non-regular file rejection for FIFO, got: {err}"
    );

    // Exercise DesktopTransition::restore() directly, which enters copy_regular_file_atomic() ->
    // open_regular_file_nofollow() without a prior symlink_metadata().is_file() check and
    // relies on O_NONBLOCK to avoid blocking indefinitely on a FIFO.
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let state_dir = tmp.path().join("nested/state");
    let rel = ".config/autostart/control-center.desktop";
    let state_fifo = state_dir.join("files").join(rel);
    fs::create_dir_all(state_fifo.parent().unwrap()).unwrap();
    let fifo_status = Command::new("mkfifo")
        .arg(&state_fifo)
        .status()
        .expect("mkfifo should be available on unix");
    assert!(fifo_status.success(), "mkfifo for restore state failed");
    fs::write(
        state_dir.join("state.json"),
        serde_json::to_string_pretty(&json!({
            "phase": "quiesced",
            "source": tmp.path().display().to_string(),
            "oldUnits": [],
            "files": { rel: true }
        }))
        .unwrap(),
    )
    .unwrap();

    let (tx2, rx2) = mpsc::channel();
    let state_dir_clone = state_dir.clone();
    let home_clone = home.clone();
    let restore_handle = std::thread::spawn(move || {
        let runner = RecordingRunner::default();
        let transition =
            DesktopTransition::new(&state_dir_clone, &home_clone, &runner).without_user_unit_dir();
        let res = transition.restore();
        let calls = runner.calls();
        let _ = tx2.send((res, calls));
    });

    let (restore_res, restore_calls) = rx2
        .recv_timeout(Duration::from_secs(2))
        .expect("DesktopTransition::restore blocked on FIFO (O_NONBLOCK regression)");
    let restore_err = restore_res.expect_err("FIFO in restore state must be rejected");
    restore_handle.join().unwrap();
    assert!(
        restore_err.contains("non-regular"),
        "expected non-regular file rejection from restore(), got: {restore_err}"
    );
    assert!(
        restore_calls.is_empty(),
        "restore preflight failure must not invoke systemctl: {restore_calls:?}"
    );
}

#[cfg(unix)]
#[test]
fn release_compute_file_sha256_rejects_fifo_without_blocking() {
    use std::process::Command;
    use std::sync::mpsc;
    use std::time::Duration;

    let tmp = TempDir::new().unwrap();
    let fifo_path = tmp.path().join("tarball.fifo");
    let status = Command::new("mkfifo")
        .arg(&fifo_path)
        .status()
        .expect("mkfifo should be available on unix");
    assert!(status.success(), "mkfifo failed");

    let (tx, rx) = mpsc::channel();
    let fifo_clone = fifo_path.clone();
    let handle = std::thread::spawn(move || {
        let _ = tx.send(xtask::release::compute_file_sha256(&fifo_clone));
    });

    let err = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("compute_file_sha256 blocked on FIFO (O_NONBLOCK regression)")
        .expect_err("FIFO tarball path must be rejected");
    handle.join().unwrap();
    assert!(
        err.contains("not a regular file"),
        "expected non-regular file rejection for FIFO tarball, got: {err}"
    );
}

#[cfg(unix)]
#[test]
fn open_regular_file_nonblock_rejects_fifo_without_blocking() {
    use std::process::Command;
    use std::sync::mpsc;
    use std::time::Duration;

    let tmp = TempDir::new().unwrap();
    let fifo_path = tmp.path().join("direct.fifo");
    let status = Command::new("mkfifo")
        .arg(&fifo_path)
        .status()
        .expect("mkfifo should be available on unix");
    assert!(status.success(), "mkfifo failed");

    let (tx, rx) = mpsc::channel();
    let fifo_clone = fifo_path.clone();
    let handle = std::thread::spawn(move || {
        let _ = tx.send(xtask::open_regular_file_nonblock(&fifo_clone));
    });

    let err = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("open_regular_file_nonblock blocked on FIFO (O_NONBLOCK regression)")
        .expect_err("FIFO must be rejected as non-regular file");
    handle.join().unwrap();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert!(
        err.to_string().contains("not a regular file"),
        "expected non-regular file rejection from open_regular_file_nonblock, got: {err}"
    );
}

#[cfg(unix)]
#[test]
fn desktop_transition_restore_rejects_intermediate_symlink_in_backup_files() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let state_dir = tmp.path().join("state");
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("control-center.desktop"), b"secret-content").unwrap();

    let rel = ".config/autostart/control-center.desktop";
    fs::create_dir_all(state_dir.join("files/.config")).unwrap();
    symlink(&outside, state_dir.join("files/.config/autostart")).unwrap();
    fs::write(
        state_dir.join("state.json"),
        serde_json::to_string_pretty(&json!({
            "phase": "quiesced",
            "source": tmp.path().display().to_string(),
            "oldUnits": [],
            "files": { rel: true }
        }))
        .unwrap(),
    )
    .unwrap();

    let runner = RecordingRunner::default();
    let transition = DesktopTransition::new(&state_dir, &home, &runner).without_user_unit_dir();
    let err = transition
        .restore()
        .expect_err("restore must reject intermediate symlink directory under state/files");
    assert!(
        err.contains("symlink"),
        "expected symlink rejection in restore, got: {err}"
    );
    assert!(
        !home.join(rel).exists(),
        "restore must not copy file through symlinked backup directory"
    );
    assert!(
        runner.calls().is_empty(),
        "restore preflight symlink rejection must not invoke systemctl: {:?}",
        runner.calls()
    );
}

#[test]
fn desktop_transition_restore_preflight_rejects_dir_target_without_mutating_earlier_files() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let state_dir = tmp.path().join("state");
    fs::create_dir_all(&home).unwrap();

    let first_rel = ".config/autostart/a-first.desktop";
    let second_rel = ".config/autostart/z-second.desktop";
    // Pre-existing file at first target that must remain untouched if second target fails preflight.
    fs::create_dir_all(home.join(".config/autostart")).unwrap();
    fs::write(home.join(first_rel), b"original-home-content").unwrap();
    // Directory occupying second target path must be rejected in preflight.
    fs::create_dir_all(home.join(second_rel)).unwrap();

    fs::create_dir_all(state_dir.join("files/.config/autostart")).unwrap();
    fs::write(state_dir.join("files").join(first_rel), b"backup-first").unwrap();
    fs::write(state_dir.join("files").join(second_rel), b"backup-second").unwrap();
    fs::write(
        state_dir.join("state.json"),
        serde_json::to_string_pretty(&json!({
            "phase": "quiesced",
            "source": tmp.path().display().to_string(),
            "oldUnits": [],
            "files": { first_rel: true, second_rel: true }
        }))
        .unwrap(),
    )
    .unwrap();

    let runner = RecordingRunner::default();
    let transition = DesktopTransition::new(&state_dir, &home, &runner).without_user_unit_dir();
    let err = transition
        .restore()
        .expect_err("restore must reject directory occupying target path in preflight");
    assert!(
        err.contains("directory"),
        "expected directory rejection in restore preflight, got: {err}"
    );
    assert!(
        runner.calls().is_empty(),
        "restore preflight directory rejection must not invoke systemctl: {:?}",
        runner.calls()
    );
    assert_eq!(
        fs::read(home.join(first_rel)).unwrap(),
        b"original-home-content",
        "earlier target file in $HOME must remain untouched on preflight failure"
    );
}

#[test]
fn desktop_transition_quiesce_stop_failure_cleans_up_and_activate_rejects_non_quiesced() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let source = tmp.path().join("old-tcc");
    let state_dir = tmp.path().join("state-stop-fail");
    fs::create_dir_all(home.join(".config/autostart")).unwrap();
    fs::create_dir_all(&source).unwrap();
    fs::write(
        home.join(".config/autostart/control-center.desktop"),
        "[Desktop Entry]\nName=Old CC\n",
    )
    .unwrap();

    let runner = RecordingRunner::default();
    runner.push_reply(
        "systemctl",
        CmdOutput::ok(r#"[{"unit":"tuxedo-power-tray.service","active":"active"}]"#),
    );
    runner.push_reply(
        "systemctl",
        CmdOutput::fail(1, "failed to stop legacy unit"),
    );

    let transition = DesktopTransition::new(&state_dir, &home, &runner).without_user_unit_dir();
    let err = transition
        .quiesce(&source)
        .expect_err("quiesce must fail when systemctl --user stop fails");
    assert!(
        err.contains("failed to stop legacy unit"),
        "expected stop failure error, got: {err}"
    );
    assert!(
        state_dir.join("state.json").is_file(),
        "quiescing state.json must be preserved on stop failure so restore() can recover partially stopped units"
    );
    let persisted: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(state_dir.join("state.json")).unwrap()).unwrap();
    assert_eq!(persisted["phase"], "quiescing");
    assert_eq!(persisted["oldUnits"], json!(["tuxedo-power-tray.service"]));

    // activate() must reject any state whose phase is not "quiesced".
    let prefs_file = tmp.path().join("desktop-preferences.json");
    fs::write(&prefs_file, r#"{"theme":"auto","startMinimized":false}"#).unwrap();

    for phase in ["quiescing", "activated", "restored"] {
        let non_quiesced_dir = tmp.path().join(format!("state-{phase}"));
        fs::create_dir_all(&non_quiesced_dir).unwrap();
        fs::write(
            non_quiesced_dir.join("state.json"),
            serde_json::to_string_pretty(&json!({
                "phase": phase,
                "source": source.display().to_string(),
                "oldUnits": [],
                "files": {},
            }))
            .unwrap(),
        )
        .unwrap();

        let act_runner = RecordingRunner::default();
        let act_transition =
            DesktopTransition::new(&non_quiesced_dir, &home, &act_runner).without_user_unit_dir();
        let err = act_transition
            .activate(&prefs_file)
            .expect_err("activate must reject non-quiesced phase");
        assert!(
            err.contains(phase) && err.contains("quiesced"),
            "expected phase validation error for '{phase}', got: {err}"
        );
        assert!(
            act_runner.calls().is_empty(),
            "activate must fail before invoking any external commands for phase '{phase}'"
        );
    }
}

#[test]
fn desktop_transition_restore_rejects_already_restored_state() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let source = tmp.path().join("old-tcc");
    let state_dir = tmp.path().join("state-restored");
    fs::create_dir_all(home.join(".config/autostart")).unwrap();
    fs::create_dir_all(&source).unwrap();

    let runner = RecordingRunner::default();
    runner.push_reply("systemctl", CmdOutput::ok("[]")); // list-units during quiesce
    runner.push_reply("systemctl", CmdOutput::ok("")); // stop DESKTOP_STOP_UNITS
    runner.push_reply("systemctl", CmdOutput::ok("")); // user daemon-reload

    let transition = DesktopTransition::new(&state_dir, &home, &runner).without_user_unit_dir();
    let quiesced = transition.quiesce(&source).unwrap();
    assert_eq!(quiesced.phase, "quiesced");

    let restored = transition.restore().unwrap();
    assert_eq!(restored.phase, "restored");

    let calls_before = runner.calls().len();
    let err = transition
        .restore()
        .expect_err("restore must reject an already-restored state");
    assert!(
        err.contains("already been restored"),
        "expected already-restored error, got: {err}"
    );
    assert_eq!(
        runner.calls().len(),
        calls_before,
        "second restore must fail before invoking any commands"
    );
}

#[test]
fn prepare_deployment_cleans_up_new_output_dir_on_failure_and_preserves_existing() {
    let tmp = TempDir::new().unwrap();
    let (data, tcc_dir, tcc_archive, sysfs_leds, build_dir, normal_tests, preview_tests) =
        write_sample_inputs(tmp.path());
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();

    let base_args = PrepareDeploymentArgs {
        build_dir,
        data_dir: data,
        tcc_dir,
        tcc_archive,
        normal_tests,
        preview_tests,
        sysfs_leds,
        allow_gui_audit_failure: false,
        output_dir: tmp.path().join("unused"),
    };

    // 1) Newly created output_dir is removed when `cmake --install` fails.
    let cmake_fail_dir = tmp.path().join("bundle-cmake-fail");
    let cmake_fail_runner = RecordingRunner {
        on_call: Some(Box::new(|prog, _, _| match prog {
            "cmake" => Some(CmdOutput::fail(1, "cmake install failed")),
            _ => Some(CmdOutput::ok("")),
        })),
        ..Default::default()
    };
    let cmake_args = PrepareDeploymentArgs {
        output_dir: cmake_fail_dir.clone(),
        ..base_args.clone()
    };
    let cmake_err = prepare_deployment(&cmake_args, &repo_root, &cmake_fail_runner, true)
        .expect_err("prepare_deployment must fail when cmake fails");
    assert!(
        cmake_err.contains("cmake install failed"),
        "expected cmake failure, got: {cmake_err}"
    );
    assert!(
        !cmake_fail_dir.exists(),
        "newly created output_dir must be removed when cmake fails"
    );

    // 2) Newly created output_dir is removed when `bsdtar` fails.
    let tar_fail_dir = tmp.path().join("bundle-bsdtar-fail");
    let tar_fail_runner = RecordingRunner {
        on_call: Some(Box::new(|prog, args, envs| match prog {
            "cmake" => {
                let dest = envs
                    .iter()
                    .find(|(k, _)| *k == "DESTDIR")
                    .map(|(_, v)| PathBuf::from(v))
                    .unwrap();
                fs::create_dir_all(dest.join("usr/bin")).unwrap();
                fs::write(dest.join("usr/bin/uccd"), b"elf").unwrap();
                Some(CmdOutput::ok("installed"))
            }
            "git" => {
                if args.iter().any(|a| a == "rev-parse") {
                    Some(CmdOutput::ok("deadbeefcafebabe\n"))
                } else {
                    Some(CmdOutput::ok("42\n"))
                }
            }
            "bsdtar" => Some(CmdOutput::fail(1, "bsdtar failed")),
            _ => Some(CmdOutput::ok("")),
        })),
        ..Default::default()
    };
    let tar_args = PrepareDeploymentArgs {
        output_dir: tar_fail_dir.clone(),
        ..base_args.clone()
    };
    let err = prepare_deployment(&tar_args, &repo_root, &tar_fail_runner, true)
        .expect_err("prepare_deployment must fail when bsdtar fails");
    assert!(
        err.contains("bsdtar failed"),
        "expected bsdtar failure, got: {err}"
    );
    assert!(
        !tar_fail_dir.exists(),
        "newly created output_dir must be removed when bsdtar fails"
    );

    // 3) Pre-existing output_dir and its contents are preserved on failure.
    let existing_dir = tmp.path().join("bundle-existing");
    fs::create_dir_all(&existing_dir).unwrap();
    let sentinel = existing_dir.join("keep.txt");
    fs::write(&sentinel, b"do-not-delete").unwrap();
    let existing_args = PrepareDeploymentArgs {
        output_dir: existing_dir.clone(),
        ..base_args
    };
    let existing_err = prepare_deployment(&existing_args, &repo_root, &cmake_fail_runner, true)
        .expect_err("prepare_deployment must fail closed on pre-existing output_dir");
    let eexist_os = std::io::Error::from_raw_os_error(17)
        .to_string()
        .to_ascii_lowercase();
    let existing_err_lower = existing_err.to_ascii_lowercase();
    assert!(
        existing_err.contains("Failed creating private bundle dir")
            && (existing_err_lower.contains(&eexist_os)
                || existing_err.contains("os error 17")
                || existing_err_lower.contains("file exists")
                || existing_err_lower.contains("already exists")),
        "expected pre-existing output_dir refusal, got: {existing_err}"
    );
    assert!(
        existing_dir.is_dir(),
        "pre-existing output_dir must be preserved"
    );
    assert_eq!(
        fs::read(&sentinel).unwrap(),
        b"do-not-delete",
        "pre-existing output_dir contents must remain intact"
    );
}
