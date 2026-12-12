// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use tempfile::TempDir;
use xtask::maintenance::{
    capture_gallery, current_euid_is_root, parse_import_offline_args, parse_junit_xml,
    prepare_deployment, CaptureGalleryArgs, CmdOutput, CommandRunner, DeploymentManager,
    DeploymentState, DesktopTransition, DesktopTransitionState, PrepareDeploymentArgs,
    UnitSnapshot,
};
use xtask::phase3_check::{
    check_uccd_facade_struct, load_tools_workspace_inventory, run_phase3_check,
    run_tools_semantic_clippy_check, run_wiring_check,
};
use xtask::{
    atomic_write_bytes, atomic_write_with, create_unique_temp_file, scan_cmake_version,
    strip_toml_comment, sync_parent_dir, unique_temp_path, verify_workspace_msrv_and_members,
};

#[cfg(unix)]
use std::os::unix::ffi::OsStringExt;
#[cfg(unix)]
use std::os::unix::fs::{symlink, PermissionsExt};
#[cfg(unix)]
use xtask::atomic_symlink;

#[cfg(unix)]
struct ChmodGuard {
    path: PathBuf,
    mode: u32,
}

#[cfg(unix)]
impl ChmodGuard {
    fn new(path: PathBuf, mode: u32) -> Self {
        Self { path, mode }
    }
}

#[cfg(unix)]
impl Drop for ChmodGuard {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.mode));
    }
}

fn env_is_truthy(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .map(|v| {
            let trimmed = v.trim();
            !trimmed.is_empty()
                && !trimmed.eq_ignore_ascii_case("0")
                && !trimmed.eq_ignore_ascii_case("false")
        })
        .unwrap_or(false)
}

fn require_non_root_or_skip(context: &str) -> bool {
    if current_euid_is_root() {
        if env_is_truthy("CI") || env_is_truthy("UCC_REQUIRE_NON_ROOT_TESTS") {
            panic!(
                "{context}: non-root permission tests are required in CI / UCC_REQUIRE_NON_ROOT_TESTS=1"
            );
        }
        eprintln!("skipping {context}: running as root");
        false
    } else {
        true
    }
}

fn xtask_bin() -> &'static str {
    env!("CARGO_BIN_EXE_xtask")
}

type RunnerFn = Box<dyn Fn(&str, &[String]) -> Result<CmdOutput, String> + Send + Sync>;

struct ScriptedRunner {
    calls: Mutex<Vec<(String, Vec<String>)>>,
    handler: RunnerFn,
}

impl ScriptedRunner {
    fn new<F>(f: F) -> Self
    where
        F: Fn(&str, &[String]) -> Result<CmdOutput, String> + Send + Sync + 'static,
    {
        Self {
            calls: Mutex::new(Vec::new()),
            handler: Box::new(f),
        }
    }

    fn recorded_calls(&self) -> Vec<(String, Vec<String>)> {
        self.calls.lock().unwrap().clone()
    }
}

impl CommandRunner for ScriptedRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<CmdOutput, String> {
        self.calls
            .lock()
            .unwrap()
            .push((program.to_string(), args.to_vec()));
        (self.handler)(program, args)
    }

    fn run_with_env(
        &self,
        program: &str,
        args: &[String],
        _env: &[(&str, &str)],
    ) -> Result<CmdOutput, String> {
        self.run(program, args)
    }
}

// ============================================================================
// 1. crates/xtask/src/lib.rs coverage
// ============================================================================

#[test]
fn lib_unique_temp_path_and_atomic_write_error_paths() {
    let tmp = TempDir::new().unwrap();

    // Path without a file_name falls back to ".ucc.tmp.<pid>.<seq>".
    let root_tmp = unique_temp_path(Path::new("/"));
    let root_name = root_tmp
        .file_name()
        .and_then(|s| s.to_str())
        .expect("temp file name");
    assert!(
        root_name.starts_with(".ucc.tmp."),
        "unexpected fallback temp name: {root_name}"
    );

    // create_unique_temp_file fails cleanly when parent directory does not exist.
    let missing_parent = tmp.path().join("no_such_dir").join("target.txt");
    let err = create_unique_temp_file(&missing_parent, 0o600).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);

    // atomic_write_with fails when parent path is a regular file (create_dir_all fails).
    let blocker_file = tmp.path().join("blocker");
    fs::write(&blocker_file, b"file").unwrap();
    let nested_under_file = blocker_file.join("child.txt");
    let err = atomic_write_bytes(&nested_under_file, b"data", Some(0o644)).unwrap_err();
    assert!(
        err.kind() == io::ErrorKind::AlreadyExists
            || err.kind() == io::ErrorKind::NotADirectory
            || err.raw_os_error() == Some(libc::EEXIST)
            || err.raw_os_error() == Some(libc::ENOTDIR),
        "unexpected atomic_write_bytes parent-is-file error: {err}"
    );

    // atomic_write_with cleans up sibling temp file when write_fn returns Err.
    let target = tmp.path().join("aborted.txt");
    let err: io::Error = atomic_write_with::<_, ()>(&target, Some(0o600), |_| {
        Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "simulated write failure",
        ))
    })
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    assert!(!target.exists());
    let leftovers: Vec<_> = fs::read_dir(tmp.path())
        .unwrap()
        .map(|e| e.expect("read tmp dir entry"))
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".aborted.txt.tmp.")
        })
        .collect();
    assert!(leftovers.is_empty(), "temp file leaked: {leftovers:?}");

    // atomic_write_with cleans up sibling temp file when rename fails (target is a directory).
    let dir_target = tmp.path().join("existing_dir");
    fs::create_dir(&dir_target).unwrap();
    fs::write(dir_target.join("keep"), b"x").unwrap();
    let err = atomic_write_bytes(&dir_target, b"overwrite", Some(0o644)).unwrap_err();
    assert!(
        err.kind() == io::ErrorKind::IsADirectory
            || err.raw_os_error() == Some(libc::EISDIR)
            || err.raw_os_error() == Some(libc::ENOTEMPTY),
        "unexpected rename error: {err}"
    );
    let dir_leftovers: Vec<_> = fs::read_dir(tmp.path())
        .unwrap()
        .map(|e| e.expect("read tmp dir entry"))
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".existing_dir.tmp.")
        })
        .collect();
    assert!(
        dir_leftovers.is_empty(),
        "temp file leaked on rename failure"
    );

    // sync_parent_dir on a bare filename falls back to ".".
    sync_parent_dir(Path::new("bare_filename_no_parent")).unwrap();

    #[cfg(unix)]
    {
        // atomic_symlink creates missing parent directories and points to target.
        let link_nested = tmp.path().join("new_sub/dir/link");
        atomic_symlink("dest_target", &link_nested).unwrap();
        assert_eq!(
            fs::read_link(&link_nested).unwrap(),
            PathBuf::from("dest_target")
        );

        // atomic_symlink fails and removes temp symlink when link path is an existing directory.
        let err = atomic_symlink("dest_target", &dir_target).unwrap_err();
        assert!(
            err.kind() == io::ErrorKind::IsADirectory
                || err.raw_os_error() == Some(libc::EISDIR)
                || err.raw_os_error() == Some(libc::ENOTEMPTY),
            "unexpected symlink rename error: {err}"
        );

        // atomic_symlink fails when parent is a regular file.
        let bad_link = blocker_file.join("sym");
        let err = atomic_symlink("dest", &bad_link)
            .expect_err("atomic_symlink must fail when parent is a regular file");
        assert!(
            err.kind() == io::ErrorKind::AlreadyExists
                || err.kind() == io::ErrorKind::NotADirectory
                || err.raw_os_error() == Some(libc::EEXIST)
                || err.raw_os_error() == Some(libc::ENOTDIR),
            "unexpected atomic_symlink parent-is-file error: {err}"
        );
    }
}

#[test]
fn lib_scan_cmake_version_edge_cases_and_errors() {
    // Space before '(', non-bracket `[foo]`, escaped chars in unquoted tokens, empty VERSION,
    // empty UCC_PRERELEASE, unrelated set(), bare identifiers, and non-alpha punctuation.
    let cmake = concat!(
        "; 12345\n",
        "bare_ident_without_call\n",
        "set(OTHER_VAR value)\n",
        "set(UCC_PRERELEASE \"\")\n",
        "project (ucc [not_a_bracket] foo\\ bar VERSION \"\" VERSION 4.5.6)\n",
    );
    let info = scan_cmake_version(cmake).unwrap();
    assert_eq!(info.base, "4.5.6");
    assert_eq!(info.prerelease, None);
    assert!(info.prerelease_stmt_span.is_some());

    // Unclosed double-quoted string inside project(...) yields missing project error.
    let unclosed_quote = "project(ucc DESCRIPTION \"unclosed VERSION 1.0.0)\n";
    let err = scan_cmake_version(unclosed_quote).unwrap_err();
    assert!(err.contains("Missing project(ucc VERSION ...)"), "{err}");

    // Unclosed bracket argument inside project(...) yields missing project error.
    let unclosed_bracket = "project(ucc DESCRIPTION [[unclosed VERSION 1.0.0)\n";
    let err = scan_cmake_version(unclosed_bracket).unwrap_err();
    assert!(err.contains("Missing project(ucc VERSION ...)"), "{err}");

    // Missing closing ')' on project(...) yields missing project error.
    let unclosed_paren = "project(ucc VERSION 1.0.0\n";
    let err = scan_cmake_version(unclosed_paren).unwrap_err();
    assert!(err.contains("Missing project(ucc VERSION ...)"), "{err}");
}

#[test]
fn lib_strip_toml_comment_and_verify_workspace_msrv_errors() {
    // Escaped quote inside double-quoted string must not end the string early.
    assert_eq!(
        strip_toml_comment(r#"key = "val \" # keep" # strip"#).trim(),
        r#"key = "val \" # keep""#
    );

    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("crates/m1")).unwrap();
    fs::write(
        root.join("crates/m1/Cargo.toml"),
        concat!(
            "# comment line\n",
            "\n",
            "[package]\n",
            "name = \"m1\"\n",
            "edition = \"2024\"\n",
            "rust-version.workspace = true\n",
        ),
    )
    .unwrap();

    // Unquoted rust-version.
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/m1\"]\n[workspace.package]\nrust-version = 1.91\n",
    )
    .unwrap();
    let err = verify_workspace_msrv_and_members(root, "unquoted").unwrap_err();
    assert!(err.contains("quoted string"), "{err}");

    // Missing rust-version.
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/m1\"]\n[workspace.package]\n",
    )
    .unwrap();
    let err = verify_workspace_msrv_and_members(root, "missing-ver").unwrap_err();
    assert!(err.contains("must declare rust-version"), "{err}");

    // Invalid major version.
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/m1\"]\n[workspace.package]\nrust-version = \"x.91\"\n",
    )
    .unwrap();
    let err = verify_workspace_msrv_and_members(root, "bad-major").unwrap_err();
    assert!(err.contains("invalid major version"), "{err}");

    // Invalid minor version.
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/m1\"]\n[workspace.package]\nrust-version = \"1.x\"\n",
    )
    .unwrap();
    let err = verify_workspace_msrv_and_members(root, "bad-minor").unwrap_err();
    assert!(err.contains("invalid minor version"), "{err}");

    // MSRV below 1.89.
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/m1\"]\n[workspace.package]\nrust-version = \"1.88.0\"\n",
    )
    .unwrap();
    let err = verify_workspace_msrv_and_members(root, "low-msrv").unwrap_err();
    assert!(err.contains("at least 1.89"), "{err}");

    // members is not an array (missing '[').
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = \"crates/m1\"\n[workspace.package]\nrust-version = \"1.91\"\n",
    )
    .unwrap();
    let err = verify_workspace_msrv_and_members(root, "no-members").unwrap_err();
    assert!(err.contains("must define [workspace] members"), "{err}");

    // Unclosed members bracket.
    fs::write(
        root.join("Cargo.toml"),
        "[workspace.package]\nrust-version = \"1.91\"\n[workspace]\nmembers = [\"crates/m1\"\n",
    )
    .unwrap();
    let err = verify_workspace_msrv_and_members(root, "unclosed-members").unwrap_err();
    assert!(err.contains("closing bracket"), "{err}");

    // Empty members list.
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = []\n[workspace.package]\nrust-version = \"1.91\"\n",
    )
    .unwrap();
    let err = verify_workspace_msrv_and_members(root, "empty-members").unwrap_err();
    assert!(err.contains("must list workspace crates"), "{err}");

    // Valid manifest exercises blank/comment lines and non-matching keys inside member [package].
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/m1\"]\n[workspace.package]\nrust-version = \"1.91\"\n",
    )
    .unwrap();
    let (ver, members) = verify_workspace_msrv_and_members(root, "valid").unwrap();
    assert_eq!(ver, (1, 91, 0));
    assert_eq!(members, vec!["crates/m1"]);
}

// ============================================================================
// 2. crates/xtask/src/maintenance.rs coverage
// ============================================================================

#[test]
fn maintenance_parse_import_offline_args_duplicate_flags() {
    let cases = [
        (
            vec!["--settings", "a", "--settings", "b", "out"],
            "Duplicate --settings flag",
        ),
        (
            vec!["--tcc-dir", "a", "--tcc-dir", "b", "out"],
            "Duplicate --tcc-dir flag",
        ),
        (
            vec!["--tcc-archive", "a", "--tcc-archive", "b", "out"],
            "Duplicate --tcc-archive flag",
        ),
        (
            vec!["--brightness", "50", "--brightness", "60", "out"],
            "Duplicate --brightness flag",
        ),
    ];
    for (raw, expected) in cases {
        let args: Vec<String> = raw.into_iter().map(String::from).collect();
        let err = parse_import_offline_args(&args).unwrap_err();
        assert!(err.contains(expected), "expected '{expected}', got '{err}'");
    }
}

#[test]
fn maintenance_parse_junit_xml_cdata_attrs_and_malformed_cases() {
    let tmp = TempDir::new().unwrap();

    // Top-level CDATA containing a fake testcase is skipped; malformed/unusual attributes and
    // child tags are parsed deterministically.
    let xml_path = tmp.path().join("edge.xml");
    fs::write(
        &xml_path,
        concat!(
            "<testsuite>",
            "<![CDATA[<testcase name=\"ignored\"/>]]>",
            "<testcase/>",
            "<testcase =bad bareflag unquoted=123 name=\"t1\"><failurex/></testcase>",
            "<testcase title=\"a>b\" name=\"t2\"><failure>boom</failure></testcase>",
            "<testcase name=\"t3\" trailing=></testcase>",
            "</testsuite>",
        ),
    )
    .unwrap();
    let summary = parse_junit_xml(&xml_path).unwrap();
    assert_eq!(summary.total, 4);
    assert_eq!(summary.failed_names, vec!["t2"]);

    // Unterminated top-level CDATA returns an error.
    let bad_cdata = tmp.path().join("bad_cdata.xml");
    fs::write(&bad_cdata, "<testsuite><![CDATA[unterminated").unwrap();
    let err = parse_junit_xml(&bad_cdata).unwrap_err();
    assert!(err.contains("Unterminated CDATA"), "{err}");

    // Unterminated <testcase tag (EOF inside open tag) returns an error.
    let bad_open = tmp.path().join("bad_open.xml");
    fs::write(&bad_open, "<testsuite><testcase name=\"unclosed").unwrap();
    let err = parse_junit_xml(&bad_open).unwrap_err();
    assert!(err.contains("Unterminated <testcase>"), "{err}");

    // Unterminated CDATA / comment inside testcase body returns an error.
    let bad_body_cdata = tmp.path().join("bad_body_cdata.xml");
    fs::write(
        &bad_body_cdata,
        "<testsuite><testcase name=\"x\"><![CDATA[oops</testcase></testsuite>",
    )
    .unwrap();
    let err_cdata = parse_junit_xml(&bad_body_cdata).unwrap_err();
    assert!(
        err_cdata.contains("CDATA") || err_cdata.contains("Unterminated"),
        "expected unterminated CDATA diagnostic, got: {err_cdata}"
    );

    let bad_body_comment = tmp.path().join("bad_body_comment.xml");
    fs::write(
        &bad_body_comment,
        "<testsuite><testcase name=\"x\"><!--oops</testcase></testsuite>",
    )
    .unwrap();
    let err_comment = parse_junit_xml(&bad_body_comment).unwrap_err();
    assert!(
        err_comment.contains("comment") || err_comment.contains("Unterminated"),
        "expected unterminated comment diagnostic, got: {err_comment}"
    );

    // Unclosed attribute quote inside self-closing tag stops attribute parsing cleanly.
    let unclosed_attr = tmp.path().join("unclosed_attr.xml");
    fs::write(
        &unclosed_attr,
        "<testsuite><testcase name=\"unclosed/></testsuite>",
    )
    .unwrap();
    let err_attr = parse_junit_xml(&unclosed_attr).unwrap_err();
    assert!(
        err_attr.contains("Unterminated") || err_attr.contains("quote"),
        "expected unterminated attribute diagnostic, got: {err_attr}"
    );
}

#[test]
fn maintenance_deployment_manager_from_backup_install_and_rollback_safety() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("root");
    let bundle = tmp.path().join("bundle");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&bundle).unwrap();
    let runner = ScriptedRunner::new(|_, _| Ok(CmdOutput::ok("")));

    // Cross-check current_euid_is_root() against `id -u` (non-tautological on both root and non-root).
    #[cfg(unix)]
    {
        let id_out = Command::new("id").arg("-u").output().unwrap();
        assert!(id_out.status.success());
        let uid = String::from_utf8_lossy(&id_out.stdout).trim().to_string();
        assert_eq!(current_euid_is_root(), uid == "0");
    }

    // from_backup fails when /var/lib/ucc/deployments does not exist.
    let err = DeploymentManager::from_backup(&bundle, &root, &runner)
        .err()
        .expect("missing deployments dir must fail");
    assert!(
        err.contains("Failed resolving deployments directory"),
        "{err}"
    );

    // Create /var/lib/ucc/deployments; a regular file as backup is rejected.
    let deployments_dir = root.join("var/lib/ucc/deployments");
    fs::create_dir_all(&deployments_dir).unwrap();
    let file_backup = deployments_dir.join("not-a-dir");
    fs::write(&file_backup, b"nope").unwrap();
    let err = DeploymentManager::from_backup(&file_backup, &root, &runner)
        .err()
        .expect("file backup must fail");
    assert!(err.contains("Backup path is not a directory"), "{err}");

    // Backup directory missing state.json fails cleanly.
    let empty_backup = deployments_dir.join("20260101-deadbeef");
    fs::create_dir_all(&empty_backup).unwrap();
    let err = DeploymentManager::from_backup(&empty_backup, &root, &runner)
        .err()
        .expect("missing state.json must fail");
    assert!(err.contains("reading backup state.json"), "{err}");

    // Helper to write a valid DeploymentState into a backup directory.
    let write_state = |dir: &Path| {
        let mut units = BTreeMap::new();
        units.insert(
            "tccd.service".to_string(),
            UnitSnapshot {
                active: "active".to_string(),
                enabled: "enabled".to_string(),
            },
        );
        let state = DeploymentState {
            phase: "installed".to_string(),
            package: "ucc-rusted-1.2.0-1-x86_64.pkg.tar.zst".to_string(),
            manifest: serde_json::json!({}),
            package_install_started: true,
            package_installed: true,
            services_touched: true,
            units,
        };
        fs::write(
            dir.join("state.json"),
            serde_json::to_string_pretty(&state).unwrap(),
        )
        .unwrap();
    };

    // Rollback refuses when backup/etc/ucc is a regular file (not a directory).
    let b_not_dir = deployments_dir.join("b-not-dir");
    fs::create_dir_all(b_not_dir.join("etc")).unwrap();
    fs::write(b_not_dir.join("etc/ucc"), b"not a dir").unwrap();
    write_state(&b_not_dir);
    let mut mgr = DeploymentManager::from_backup(&b_not_dir, &root, &runner).unwrap();
    let err = mgr.rollback().unwrap_err();
    assert!(
        err.contains("Backup restore path is not a directory"),
        "{err}"
    );

    // Rollback fails with ENOTDIR when backup/etc is a regular file.
    let b_etc_file = deployments_dir.join("b-etc-file");
    fs::create_dir_all(&b_etc_file).unwrap();
    fs::write(b_etc_file.join("etc"), b"file").unwrap();
    write_state(&b_etc_file);
    let mut mgr = DeploymentManager::from_backup(&b_etc_file, &root, &runner).unwrap();
    let err = mgr.rollback().unwrap_err();
    assert!(
        err.contains("Failed inspecting backup restore path"),
        "{err}"
    );

    #[cfg(unix)]
    {
        // Rollback refuses when backup/etc is a symlink.
        let b_etc_sym = deployments_dir.join("b-etc-sym");
        fs::create_dir_all(&b_etc_sym).unwrap();
        symlink(&bundle, b_etc_sym.join("etc")).unwrap();
        write_state(&b_etc_sym);
        let mut mgr = DeploymentManager::from_backup(&b_etc_sym, &root, &runner).unwrap();
        let err = mgr.rollback().unwrap_err();
        assert!(
            err.contains("Refusing to follow symlink in backup restore path"),
            "{err}"
        );

        // Rollback preserves relative symlinks inside backup/etc/ucc via atomic_symlink.
        let b_inner_sym = deployments_dir.join("b-inner-sym");
        fs::create_dir_all(b_inner_sym.join("etc/ucc")).unwrap();
        symlink("rel_target.json", b_inner_sym.join("etc/ucc/link_entry")).unwrap();
        write_state(&b_inner_sym);
        let mut mgr = DeploymentManager::from_backup(&b_inner_sym, &root, &runner).unwrap();
        mgr.rollback().unwrap();
        assert_eq!(
            fs::read_link(root.join("etc/ucc/link_entry")).unwrap(),
            PathBuf::from("rel_target.json")
        );
        fs::remove_dir_all(root.join("etc/ucc")).unwrap();

        // Rollback cleans up restore temp dir when copy_dir_recursive fails on an unreadable file.
        if require_non_root_or_skip("DeploymentManager::rollback unreadable backup file") {
            let b_unreadable = deployments_dir.join("b-unreadable");
            fs::create_dir_all(b_unreadable.join("etc/ucc")).unwrap();
            let secret = b_unreadable.join("etc/ucc/secret.json");
            fs::write(&secret, b"{}").unwrap();
            fs::set_permissions(&secret, fs::Permissions::from_mode(0o000)).unwrap();
            let _secret_guard = ChmodGuard::new(secret.clone(), 0o600);
            write_state(&b_unreadable);
            let mut mgr = DeploymentManager::from_backup(&b_unreadable, &root, &runner).unwrap();
            let res = mgr.rollback();
            drop(_secret_guard);
            let err = res
                .expect_err("expected rollback failure on unreadable backup file")
                .to_string();
            assert!(
                err.contains("secret.json")
                    || err.contains("Permission denied")
                    || err.contains("failed to copy"),
                "unexpected rollback error: {err}"
            );
            let leftover: Vec<String> = fs::read_dir(root.join("etc"))
                .unwrap()
                .map(|e| {
                    e.expect("read /etc dir entry")
                        .file_name()
                        .to_string_lossy()
                        .into_owned()
                })
                .filter(|name| name.starts_with(".ucc.tmp."))
                .collect();
            assert!(
                leftover.is_empty(),
                "rollback must clean up restore temp dir on copy failure: {leftover:?}"
            );
        }
    }

    // Happy-path rollback retires existing /etc/ucc and restores backup/etc/ucc.
    let etc_ucc = root.join("etc/ucc");
    fs::create_dir_all(&etc_ucc).unwrap();
    fs::write(etc_ucc.join("settings.json"), b"{\"new\":true}").unwrap();
    let b_ok = deployments_dir.join("b-ok");
    fs::create_dir_all(b_ok.join("etc/ucc")).unwrap();
    fs::write(b_ok.join("etc/ucc/settings.json"), b"{\"old\":true}").unwrap();
    write_state(&b_ok);
    let mut mgr = DeploymentManager::from_backup(&b_ok, &root, &runner).unwrap();
    mgr.rollback().unwrap();
    assert_eq!(
        fs::read_to_string(etc_ucc.join("settings.json")).unwrap(),
        "{\"old\":true}"
    );
    assert_eq!(
        fs::read_to_string(b_ok.join("retired-ucc-settings/settings.json")).unwrap(),
        "{\"new\":true}"
    );

    // install() rejects when /var/lib/ucc/deployments is a regular file instead of a directory.
    let bad_root = tmp.path().join("bad_root");
    fs::create_dir_all(bad_root.join("var/lib/ucc")).unwrap();
    fs::write(bad_root.join("var/lib/ucc/deployments"), b"not-a-dir").unwrap();
    let pkg_path = bundle.join("ucc-rusted-1.2.0-1-x86_64.pkg.tar.zst");
    fs::write(&pkg_path, b"fake-pkg-bytes").unwrap();
    let caps_path = bundle.join("capabilities.json");
    fs::write(&caps_path, b"{\"caps\":true}").unwrap();
    let pkg_sha = xtask::sha256_hex(b"fake-pkg-bytes");
    let caps_sha = xtask::sha256_hex(b"{\"caps\":true}");
    fs::write(
        bundle.join("deployment.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "package": "ucc-rusted-1.2.0-1-x86_64.pkg.tar.zst",
            "packageSha256": pkg_sha,
            "capabilitiesSha256": caps_sha,
            "version": "1.2.0",
            "guiAuditPassed": true,
            "inputs": []
        }))
        .unwrap(),
    )
    .unwrap();
    let install_runner = ScriptedRunner::new(|prog, args| {
        if prog == "pacman" && args == ["-Q".to_string(), "ucc-rusted".to_string()] {
            return Ok(CmdOutput::fail(1, "not installed"));
        }
        Ok(CmdOutput::ok(""))
    });
    let mut mgr = DeploymentManager::new(&bundle, &bad_root, &install_runner);
    let err = mgr.install().unwrap_err();
    assert!(
        err.contains("Deployments directory is not a real directory"),
        "{err}"
    );
}

#[test]
fn maintenance_desktop_transition_error_and_rollback_paths() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let source = tmp.path().join("source");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&source).unwrap();

    // 1. resolve_safe_home_path fails with ENOTDIR when ~/.config is a regular file.
    let home_file_cfg = tmp.path().join("home_file_cfg");
    fs::create_dir_all(&home_file_cfg).unwrap();
    fs::write(home_file_cfg.join(".config"), b"not a dir").unwrap();
    let ok_runner = ScriptedRunner::new(|_, _| Ok(CmdOutput::ok("")));
    let dt = DesktopTransition::new(&tmp.path().join("st_enotdir"), &home_file_cfg, &ok_runner);
    let err = dt.quiesce(&source).unwrap_err();
    assert!(err.contains("Failed inspecting"), "{err}");

    // 2. quiesce cleans up state_dir when prepare_quiesce_state fails (systemctl list-unit-files fails).
    let fail_list_runner = ScriptedRunner::new(|prog, args| {
        if prog == "systemctl" && args.iter().any(|a| a == "list-units") {
            return Err("dbus unavailable".to_string());
        }
        Ok(CmdOutput::ok(""))
    });
    let st_fail = tmp.path().join("st_quiesce_fail");
    let dt = DesktopTransition::new(&st_fail, &home, &fail_list_runner);
    let err = dt.quiesce(&source).unwrap_err();
    assert!(err.contains("dbus unavailable"), "{err}");
    assert!(!st_fail.exists(), "failed quiesce must remove state dir");

    // 3. activate rolls back started units when `systemctl --user is-active` returns Err.
    let st_act_err = tmp.path().join("st_act_err");
    let prefs = tmp.path().join("prefs.json");
    fs::write(&prefs, b"{}").unwrap();
    let unit_dir = tmp.path().join("user_units");
    fs::create_dir_all(&unit_dir).unwrap();
    fs::write(unit_dir.join("ucc-tray.service"), b"[Unit]\n").unwrap();
    fs::write(unit_dir.join("ucc-gui.service"), b"[Unit]\n").unwrap();

    let quiesce_runner = ScriptedRunner::new(|prog, args| {
        if prog == "systemctl" && args.iter().any(|a| a == "list-units") {
            return Ok(CmdOutput::ok("[]"));
        }
        Ok(CmdOutput::ok(""))
    });
    let dt =
        DesktopTransition::new(&st_act_err, &home, &quiesce_runner).with_user_unit_dir(&unit_dir);
    dt.quiesce(&source).unwrap();

    let is_active_err_runner = ScriptedRunner::new(|prog, args| {
        if prog == "systemctl" && args.len() >= 2 && args[0] == "--user" && args[1] == "is-active" {
            return Err("systemd user bus lost".to_string());
        }
        Ok(CmdOutput::ok(""))
    });
    let dt_err = DesktopTransition::new(&st_act_err, &home, &is_active_err_runner)
        .with_user_unit_dir(&unit_dir);
    let err = dt_err.activate(&prefs).unwrap_err();
    assert!(err.contains("systemd user bus lost"), "{err}");
    let calls = is_active_err_runner.recorded_calls();
    assert!(
        calls
            .iter()
            .any(|(p, a)| p == "systemctl" && a.contains(&"stop".to_string())),
        "expected rollback stop calls, got {calls:?}"
    );

    // 4. activate rolls back when writing desktop_override fails (target is a directory).
    let home_dir_override = tmp.path().join("home_dir_override");
    fs::create_dir_all(home_dir_override.join(".config/autostart/control-center.desktop")).unwrap();
    let st_override_fail = tmp.path().join("st_override_fail");
    let dt_ov = DesktopTransition::new(&st_override_fail, &home_dir_override, &quiesce_runner)
        .without_user_unit_dir();
    // Write quiesced state directly so we can test activate failure on write_private_file.
    fs::create_dir_all(&st_override_fail).unwrap();
    let q_state = DesktopTransitionState {
        phase: "quiesced".to_string(),
        source: source.display().to_string(),
        old_units: Vec::new(),
        files: BTreeMap::new(),
    };
    fs::write(
        st_override_fail.join("state.json"),
        serde_json::to_string(&q_state).unwrap(),
    )
    .unwrap();
    let err = dt_ov.activate(&prefs).unwrap_err();
    assert!(
        err.contains("control-center.desktop")
            || err.to_ascii_lowercase().contains("is a directory")
            || err.to_ascii_lowercase().contains("override"),
        "unexpected activate override error: {err}"
    );

    // 5. activate rolls back desktop_override (both when prev_override_existed=true and false)
    // when self.save(&state) fails (state_dir made read-only during is-active).
    #[cfg(unix)]
    if require_non_root_or_skip("DesktopTransition::activate read-only state dir") {
        for prev_existed in [true, false] {
            let h = tmp.path().join(format!("home_save_fail_{prev_existed}"));
            let st = tmp.path().join(format!("st_save_fail_{prev_existed}"));
            fs::create_dir_all(&h).unwrap();
            let override_path = h.join(".config/autostart/control-center.desktop");
            if prev_existed {
                fs::create_dir_all(override_path.parent().unwrap()).unwrap();
                fs::write(&override_path, b"[Desktop Entry]\nName=Original\n").unwrap();
            }
            let dt_q = DesktopTransition::new(&st, &h, &quiesce_runner).without_user_unit_dir();
            dt_q.quiesce(&source).unwrap();

            let st_clone = st.clone();
            let lock_on_active = ScriptedRunner::new(move |prog, args| {
                if prog == "systemctl"
                    && args.len() >= 2
                    && args[0] == "--user"
                    && args[1] == "is-active"
                {
                    fs::set_permissions(&st_clone, fs::Permissions::from_mode(0o500)).unwrap();
                }
                Ok(CmdOutput::ok(""))
            });
            let _st_guard = ChmodGuard::new(st.clone(), 0o700);
            let dt_a = DesktopTransition::new(&st, &h, &lock_on_active).without_user_unit_dir();
            let res = dt_a.activate(&prefs);
            drop(_st_guard);
            let save_err = res.expect_err(&format!(
                "expected save failure for prev_existed={prev_existed}"
            ));
            assert!(
                save_err.contains("Permission denied")
                    || save_err.contains("state")
                    || save_err.contains("write"),
                "expected state save failure diagnostic for prev_existed={prev_existed}, got: {save_err}"
            );
            if prev_existed {
                assert_eq!(
                    fs::read_to_string(&override_path).unwrap(),
                    "[Desktop Entry]\nName=Original\n"
                );
            } else {
                assert!(
                    !override_path.exists(),
                    "newly created override should be removed on save failure"
                );
            }
        }
    }

    // 6. restore rejects absolute paths in state.json, symlinked files dir, and missing backup file.
    let st_abs = tmp.path().join("st_restore_abs");
    fs::create_dir_all(&st_abs).unwrap();
    let mut bad_files = BTreeMap::new();
    bad_files.insert("/etc/passwd".to_string(), false);
    let abs_state = DesktopTransitionState {
        phase: "activated".to_string(),
        source: source.display().to_string(),
        old_units: Vec::new(),
        files: bad_files,
    };
    fs::write(
        st_abs.join("state.json"),
        serde_json::to_string(&abs_state).unwrap(),
    )
    .unwrap();
    let dt_abs = DesktopTransition::new(&st_abs, &home, &quiesce_runner).without_user_unit_dir();
    let err = dt_abs.restore().unwrap_err();
    assert!(err.contains("Absolute transition path rejected"), "{err}");

    let st_missing_backup = tmp.path().join("st_restore_missing");
    fs::create_dir_all(st_missing_backup.join("files")).unwrap();
    let mut missing_files = BTreeMap::new();
    missing_files.insert(".config/autostart/control-center.desktop".to_string(), true);
    let miss_state = DesktopTransitionState {
        phase: "activated".to_string(),
        source: source.display().to_string(),
        old_units: Vec::new(),
        files: missing_files.clone(),
    };
    fs::write(
        st_missing_backup.join("state.json"),
        serde_json::to_string(&miss_state).unwrap(),
    )
    .unwrap();
    let dt_miss =
        DesktopTransition::new(&st_missing_backup, &home, &quiesce_runner).without_user_unit_dir();
    let err = dt_miss.restore().unwrap_err();
    assert!(
        err.contains("Failed inspecting backup restore path"),
        "{err}"
    );

    #[cfg(unix)]
    {
        let st_sym_files = tmp.path().join("st_restore_sym");
        fs::create_dir_all(&st_sym_files).unwrap();
        symlink(&source, st_sym_files.join("files")).unwrap();
        fs::write(
            st_sym_files.join("state.json"),
            serde_json::to_string(&miss_state).unwrap(),
        )
        .unwrap();
        let dt_sym =
            DesktopTransition::new(&st_sym_files, &home, &quiesce_runner).without_user_unit_dir();
        let err = dt_sym.restore().unwrap_err();
        assert!(err.contains("Refusing to restore through symlink"), "{err}");
    }
}

#[test]
fn maintenance_capture_gallery_stale_cleanup_and_missing_version() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let build = tmp.path().join("build");
    let out = tmp.path().join("out");
    fs::create_dir_all(build.join("include")).unwrap();
    fs::create_dir_all(&repo).unwrap();

    // Missing #define UCC_VERSION_FULL returns an explicit error.
    fs::write(build.join("include/version.h"), "// empty header\n").unwrap();
    let args = CaptureGalleryArgs {
        build_dir: build.clone(),
        output_dir: out.clone(),
    };
    let noop_runner = ScriptedRunner::new(|_, _| Ok(CmdOutput::ok("")));
    let err = capture_gallery(&args, &repo, &noop_runner).unwrap_err();
    assert!(err.contains("Missing #define UCC_VERSION_FULL"), "{err}");

    // Valid version.h + stale PNG in out/light/ is removed before runner executes.
    fs::write(
        build.join("include/version.h"),
        "#define UCC_VERSION_FULL \"1.2.0-test\"\n",
    )
    .unwrap();
    fs::create_dir_all(out.join("light")).unwrap();
    let stale_png = out.join("light/stale.png");
    fs::write(&stale_png, b"stale").unwrap();
    let fail_after_cleanup = ScriptedRunner::new(|_, _| Err("stop after cleanup".to_string()));
    let err = capture_gallery(&args, &repo, &fail_after_cleanup).unwrap_err();
    assert!(err.contains("stop after cleanup"), "{err}");
    assert!(
        !stale_png.exists(),
        "stale PNG should be deleted before invoking gallery capture"
    );
}

// ============================================================================
// 3. crates/xtask/src/phase3_check.rs coverage
// ============================================================================

#[test]
fn phase3_check_uccd_facade_struct_generics_visibility_and_aliases() {
    // Default type parameters with arrows, parens, brackets, braces, lifetimes, const params,
    // and a default containing std::sync::Mutex.
    let generic_src = r#"
pub struct UccdFacade<
    'a,
    const N: usize = { 1 + 2 },
    F: Fn(u8) -> [u8; 4] = fn(u8) -> [u8; 4],
    L = std::sync::Mutex<u8>,
> {
    marker: &'a [u8; N],
    cb: F,
    lock: L,
}
"#;
    let violations = check_uccd_facade_struct("crates/uccd/src/facade.rs", generic_src)
        .expect("UccdFacade struct should be found");
    assert!(
        !violations.is_empty(),
        "expected lock violation via default type param L = std::sync::Mutex<u8>"
    );

    // Tuple struct with pub(crate), pub (in super), identifier starting with `pub_`,
    // function pointer `->`, nested parens/brackets/braces/angles, and `::`.
    let tuple_src = r#"
use std::sync::{Mutex as M, RwLock};
type MyLock = M<u8>;
pub struct UccdFacade(
    pub(crate) MyLock,
    pub (in super) fn(u8) -> [u8; 2],
    pub_mod::Helper<(u8, [u16; 3])>,
    RwLock<u32>,
);
"#;
    let violations = check_uccd_facade_struct("crates/uccd/src/tuple.rs", tuple_src)
        .expect("tuple UccdFacade should be found");
    assert_eq!(
        violations.len(),
        2,
        "expected exact 2 violations for MyLock and RwLock, got: {violations:?}"
    );
    assert!(
        violations.iter().any(|v| v.contains("MyLock")),
        "expected MyLock violation in: {violations:?}"
    );
    assert!(
        violations.iter().any(|v| v.contains("RwLock")),
        "expected RwLock violation in: {violations:?}"
    );
}

#[test]
fn phase3_check_wiring_check_cfg_test_mods_strings_and_errors() {
    // 1. Empty repo: missing crates/uccd/src and missing traceability file.
    let empty = TempDir::new().unwrap();
    let rep = run_wiring_check(empty.path());
    assert!(!rep.passed);
    assert_eq!(rep.status, "INTEGRATION_BLOCKED");
    assert!(rep
        .error
        .as_deref()
        .unwrap_or("")
        .contains("crates/uccd/src: directory missing"));
    assert!(rep
        .blockers
        .iter()
        .any(|b| b.contains("0 release 1.2.0 requirements")));

    // 2. Repo with crates/uccd/src exercising #![cfg(test)], #[path = r#"..."#], #[path = "...\\..."],
    // pub(crate) mod, raw/byte/C strings, and char literals.
    let tmp = TempDir::new().unwrap();
    let uccd_src = tmp.path().join("crates/uccd/src");
    fs::create_dir_all(uccd_src.join("sub")).unwrap();
    fs::create_dir_all(tmp.path().join("docs/architecture")).unwrap();

    fs::write(
        uccd_src.join("lib.rs"),
        r####"
#![allow(dead_code)]
pub(crate) mod prod;

mod inline_container {
    #![cfg(test)]
    mod nested_test;
}

#[cfg(test)]
#[path = r#"sub/raw_test.rs"#]
mod raw_mod;

#[cfg(test)]
#[path = "sub/esc_test.rs"]
mod esc_mod;

#[path_other = "ignored"]
const S1: &str = r#"ProfileTxEngine::execute"#;
const S2: &[u8] = br#"HardwareArbiter::execute_sync"#;
const S3: &[u8] = b"controllers::fan";
const S4: &core::ffi::CStr = c"NamedPipeServer";
const S5: &str = "escaped \" quote";
const C1: char = 'a';
const C2: char = '\n';
const C3: u8 = b'x';
const C4: char = 'é';
"####,
    )
    .unwrap();
    fs::write(
        uccd_src.join("prod.rs"),
        "pub fn run() { ProfileTxEngine::execute(); controllers::fan(); HardwareArbiter::execute_sync(); }\n",
    )
    .unwrap();
    fs::write(
        uccd_src.join("main.rs"),
        "fn main() { let _ = NamedPipeServer; }\n",
    )
    .unwrap();
    // Excluded test files containing decoy symbols that must NOT be counted as production callers.
    fs::write(
        uccd_src.join("sub/raw_test.rs"),
        "#![cfg(test)]\nfn t() { ProfileTxEngine::execute(); }\n",
    )
    .unwrap();
    fs::write(
        uccd_src.join("sub/esc_test.rs"),
        "fn t2() { HardwareArbiter::execute_sync(); }\n",
    )
    .unwrap();
    fs::write(
        tmp.path()
            .join("docs/architecture/REQUIREMENTS_TRACEABILITY.toml"),
        concat!(
            "[[requirement]]\n",
            "id = \"REQ-1\"\n",
            "release = \"1.2.0\"\n",
            "status = \"verified\"\n",
        ),
    )
    .unwrap();

    let rep = run_wiring_check(tmp.path());
    assert!(rep.passed, "expected WIRED, got: {rep:?}");
    assert_eq!(rep.status, "WIRED");
    assert_eq!(rep.traceability_v1_2_0.verified, 1);

    // 3. Symlinked traceability file produces an error.
    #[cfg(unix)]
    {
        let sym_repo = TempDir::new().unwrap();
        fs::create_dir_all(sym_repo.path().join("crates/uccd/src")).unwrap();
        fs::create_dir_all(sym_repo.path().join("docs/architecture")).unwrap();
        symlink(
            tmp.path()
                .join("docs/architecture/REQUIREMENTS_TRACEABILITY.toml"),
            sym_repo
                .path()
                .join("docs/architecture/REQUIREMENTS_TRACEABILITY.toml"),
        )
        .unwrap();
        let rep = run_wiring_check(sym_repo.path());
        assert!(!rep.passed);
        let err = rep.error.as_deref().expect("expected symlink error");
        assert!(
            err.contains("symlink") && err.contains("REQUIREMENTS_TRACEABILITY.toml"),
            "expected symlink rejection diagnostic, got: {err}"
        );
    }
}

#[test]
fn phase3_check_tools_workspace_hygiene_and_cargo_toml_variants() {
    // Helper to create a minimal repo with passing non-tools gates so we focus on tools & traceability.
    let init_base = |root: &Path| {
        fs::write(root.join("Cargo.lock"), "version = 4\n").unwrap();
        fs::create_dir_all(root.join("crates/uccd/src")).unwrap();
        fs::write(
            root.join("crates/uccd/src/lib.rs"),
            "pub struct UccdFacade { pub ok: u32 }\n",
        )
        .unwrap();
    };

    // Variant A: tools/ is a symlink.
    #[cfg(unix)]
    {
        let tmp = TempDir::new().unwrap();
        init_base(tmp.path());
        let outside = TempDir::new().unwrap();
        symlink(outside.path(), tmp.path().join("tools")).unwrap();
        let rep = run_phase3_check(tmp.path());
        assert!(!rep.tools_workspace_hygiene.passed);
        assert!(rep
            .tools_workspace_hygiene
            .violations
            .iter()
            .any(|v| v.contains("symlink")));
    }

    // Variant B: tools/Cargo.toml and tools/clippy.toml missing, no crates.
    {
        let tmp = TempDir::new().unwrap();
        init_base(tmp.path());
        fs::create_dir_all(tmp.path().join("tools")).unwrap();
        let rep = run_phase3_check(tmp.path());
        assert!(!rep.tools_workspace_hygiene.passed);
        assert!(rep
            .tools_workspace_hygiene
            .violations
            .iter()
            .any(|v| v.contains("tools/Cargo.toml: failed reading file")));
        assert!(rep
            .tools_workspace_hygiene
            .violations
            .iter()
            .any(|v| v.contains("tools/clippy.toml: failed reading file")));
        assert!(rep
            .tools_workspace_hygiene
            .violations
            .iter()
            .any(|v| v.contains("no workspace crates found")));
    }

    // Variant C: symlinked tools/Cargo.toml and tools/clippy.toml.
    #[cfg(unix)]
    {
        let tmp = TempDir::new().unwrap();
        init_base(tmp.path());
        let tools = tmp.path().join("tools");
        fs::create_dir_all(&tools).unwrap();
        let dummy = tmp.path().join("dummy.toml");
        fs::write(&dummy, "").unwrap();
        symlink(&dummy, tools.join("Cargo.toml")).unwrap();
        symlink(&dummy, tools.join("clippy.toml")).unwrap();
        let rep = run_phase3_check(tmp.path());
        assert!(!rep.tools_workspace_hygiene.passed);
        assert!(rep
            .tools_workspace_hygiene
            .violations
            .iter()
            .any(|v| v.contains("tools/Cargo.toml:") && v.contains("symlink")));
        assert!(rep
            .tools_workspace_hygiene
            .violations
            .iter()
            .any(|v| v.contains("symlinked clippy config")));
    }

    // Variant D: inline workspace/lints tables with negative/invalid priorities, rust.warnings,
    // shadowing clippy config, [[disallowed-types]] in clippy.toml, and unmatched globs/members.
    {
        let tmp = TempDir::new().unwrap();
        init_base(tmp.path());
        let tools = tmp.path().join("tools");
        fs::create_dir_all(tools.join("sub")).unwrap();
        fs::write(
            tools.join("Cargo.toml"),
            concat!(
                "bare_line_without_equals\n",
                "workspace = { members = [\"\", \"missing_crate\", \"crates/*\", \"../escape\"] }\n",
                "[[ignored_array_table]]\n",
                "[workspace.lints]\n",
                "clippy = { disallowed_types = { level = \"deny\", priority = -1 }, disallowed_types.priority = \"bad\", all = { level = \"warn\", priority = 1 }, style = { level = \"warn\", priority = \"bad\" }, all.priority = 2, style.priority = \"nope\", other = \"warn\" }\n",
                "rust = { warnings = \"warn\", other = \"deny\" }\n",
            ),
        )
        .unwrap();
        fs::write(
            tools.join("clippy.toml"),
            concat!(
                "bare_line\n",
                "other-key = 1\n",
                "[other_section]\n",
                "[[disallowed-types]]\n",
                "path = \"std::collections::HashMap\"\n",
                "[[disallowed-types]]\n",
                "path = \"std::collections::HashSet\"\n",
            ),
        )
        .unwrap();
        fs::write(tools.join("sub/.clippy.toml"), "").unwrap();

        let rep = run_phase3_check(tmp.path());
        assert!(!rep.tools_workspace_hygiene.passed);
        let joined = rep.tools_workspace_hygiene.violations.join("\n");
        assert!(joined.contains("negative `priority`"), "{joined}");
        assert!(joined.contains("invalid integer `priority`"), "{joined}");
        assert!(joined.contains("[workspace.lints.rust]"), "{joined}");
        assert!(joined.contains("shadowing clippy config"), "{joined}");
        assert!(joined.contains("matched no crates"), "{joined}");
        assert!(
            joined.contains("missing directory or `Cargo.toml`"),
            "{joined}"
        );
    }

    // Variant E: dotted table lints, inline crate lints, explicit targets, src/bin/*/main.rs,
    // empty crate without root targets, and allow(clippy::disallowed_types) violation.
    {
        let tmp = TempDir::new().unwrap();
        init_base(tmp.path());
        let tools = tmp.path().join("tools");
        let crate_a = tools.join("crate_a");
        let crate_empty = tools.join("crate_empty");
        fs::create_dir_all(crate_a.join("src/bin/sub")).unwrap();
        fs::create_dir_all(&crate_empty).unwrap();

        fs::write(
            tools.join("Cargo.toml"),
            concat!(
                "[workspace]\n",
                "members = [\"crate_a\", \"crate_empty\"]\n",
                "[workspace.lints.clippy]\n",
                "disallowed_types = { level = \"deny\", priority = \"bad\" }\n",
                "all = { level = \"warn\", priority = \"bad\" }\n",
                "style.level = \"warn\"\n",
                "style.priority = 1\n",
                "style.priority = \"bad\"\n",
                "[workspace.lints.rust.warnings]\n",
                "level = \"warn\"\n",
            ),
        )
        .unwrap();
        fs::write(
            tools.join("clippy.toml"),
            "disallowed-types = [\"std::collections::HashMap\", \"std::collections::HashSet\"]\n",
        )
        .unwrap();
        fs::write(
            crate_a.join("Cargo.toml"),
            concat!(
                "[package]\n",
                "name = \"crate_a\"\n",
                "lints = { workspace = true }\n",
                "[[bin]]\n",
                "name = \"b1\"\n",
                "path = \"\"\n",
                "[[test]]\n",
                "name = \"t1\"\n",
                "path = \".\"\n",
                "[[example]]\n",
                "name = \"e1\"\n",
                "path = \"no_such_dir/ex.rs\"\n",
                "[[bench]]\n",
                "name = \"bn1\"\n",
                "path = \"src/missing.rs\"\n",
                "bin = { path = \"src/custom.rs\" }\n",
            ),
        )
        .unwrap();
        fs::write(
            crate_a.join("src/bin/sub/main.rs"),
            "// SPDX-License-Identifier: GPL-3.0-or-later\n#![forbid(unsafe_code)]\nfn main() {}\n",
        )
        .unwrap();
        fs::write(
            crate_a.join("src/custom.rs"),
            concat!(
                "// SPDX-License-Identifier: GPL-3.0-or-later\n",
                "#![forbid(unsafe_code)]\n",
                "#[allow(clippy::disallowed_types)]\n",
                "fn bad() { let _ = std::collections::HashMap::<u8, u8>::new(); }\n",
            ),
        )
        .unwrap();
        fs::write(
            crate_empty.join("Cargo.toml"),
            "[package]\nname = \"crate_empty\"\n[lints]\nworkspace = true\n",
        )
        .unwrap();

        let rep = run_phase3_check(tmp.path());
        assert!(!rep.tools_workspace_hygiene.passed);
        let joined = rep.tools_workspace_hygiene.violations.join("\n");
        assert!(joined.contains("no crate root targets"), "{joined}");
        assert!(
            joined.contains("forbidden `allow`/`expect`/`warn(clippy::disallowed_types)`"),
            "{joined}"
        );
        assert!(joined.contains("forbidden non-deterministic"), "{joined}");
    }
}

#[test]
fn phase3_check_tools_inventory_and_semantic_clippy_errors() {
    let tmp = TempDir::new().unwrap();
    let target_dir = tmp.path().join("target");

    // Missing tools/Cargo.toml.
    let err = load_tools_workspace_inventory(tmp.path()).unwrap_err();
    assert!(err.contains("tools/Cargo.toml does not exist"), "{err}");

    let err = run_tools_semantic_clippy_check(tmp.path(), &[], &target_dir).unwrap_err();
    assert!(err.contains("tools/Cargo.toml does not exist"), "{err}");

    // Present tools/Cargo.toml, missing tools/clippy.toml.
    fs::create_dir_all(tmp.path().join("tools")).unwrap();
    fs::write(tmp.path().join("tools/Cargo.toml"), "[workspace]\n").unwrap();
    let err = run_tools_semantic_clippy_check(tmp.path(), &[], &target_dir).unwrap_err();
    assert!(err.contains("tools/clippy.toml does not exist"), "{err}");
}

// ============================================================================
// 4. crates/xtask/src/main.rs CLI coverage via CARGO_BIN_EXE_xtask
// ============================================================================

#[test]
fn xtask_cli_help_unknown_and_asset_generation_in_tempdir() {
    let tmp = TempDir::new().unwrap();

    // No args -> prints usage, exit 0.
    let out = Command::new(xtask_bin()).output().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Usage:") || stdout.contains("xtask"),
        "{stdout}"
    );

    // --help -> prints usage, exit 0.
    let out = Command::new(xtask_bin()).arg("--help").output().unwrap();
    assert!(out.status.success());

    // Unknown subcommand -> exit 1, prints usage to stderr.
    let out = Command::new(xtask_bin())
        .arg("definitely-unknown-subcommand")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr_unk = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr_unk.contains("Unknown") || stderr_unk.contains("Usage"),
        "expected unknown-command/usage stderr, got: {stderr_unk}"
    );

    // completions <tempdir> -> generates shell completions inside TempDir only.
    let comp_dir = tmp.path().join("completions");
    let out = Command::new(xtask_bin())
        .args(["completions", comp_dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "completions failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(comp_dir.is_dir());
    let comp_files: Vec<String> = fs::read_dir(&comp_dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            assert!(
                e.metadata().unwrap().len() > 0,
                "completion file {:?} must be non-empty",
                e.file_name()
            );
            e.file_name().to_string_lossy().into_owned()
        })
        .collect();
    assert!(
        comp_files
            .iter()
            .any(|n| n.ends_with(".bash") || n == "ucc.bash"),
        "expected bash completion in {comp_files:?}"
    );
    assert!(
        comp_files
            .iter()
            .any(|n| n.ends_with(".fish") || n.starts_with('_')),
        "expected fish/zsh completion in {comp_files:?}"
    );

    // manpages <tempdir> -> generates man pages inside TempDir only.
    let man_dir = tmp.path().join("man");
    let out = Command::new(xtask_bin())
        .args(["manpages", man_dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "manpages failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(man_dir.is_dir());
    let man_files: Vec<String> = fs::read_dir(&man_dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            assert!(
                e.metadata().unwrap().len() > 0,
                "manpage file {:?} must be non-empty",
                e.file_name()
            );
            e.file_name().to_string_lossy().into_owned()
        })
        .collect();
    assert!(
        man_files.iter().any(|n| n.ends_with(".1")),
        "expected .1 manpage in {man_files:?}"
    );

    // Positional arg validation errors for install-runtime, dist-cli, and fixtures.
    for (args, expected_err) in [
        (
            vec!["install-runtime"],
            "install-runtime requires at least 2 argument(s)",
        ),
        (
            vec!["dist-cli", "unexpected"],
            "dist-cli received unexpected trailing argument",
        ),
        (
            vec!["fixtures", "unexpected"],
            "fixtures received unexpected trailing argument",
        ),
    ] {
        let out = Command::new(xtask_bin()).args(&args).output().unwrap();
        assert!(!out.status.success(), "expected failure for {args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(expected_err),
            "expected `{expected_err}` in stderr for {args:?}, got: {stderr}"
        );
    }
}

#[test]
fn xtask_cli_release_dry_run_and_non_utf8_arg_rejection() {
    // Read-only release --dry-run (no files mutated).
    let out = Command::new(xtask_bin())
        .args(["release", "9.9.9", "--dry-run"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "release --dry-run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Dry-run complete for version 9.9.9"),
        "{stdout}"
    );

    // Read-only release --dry-run with --sha256 exercises both matching and updating PKGBUILD paths.
    let zero_sha = "0".repeat(64);
    let out = Command::new(xtask_bin())
        .args(["release", "9.9.9", "--dry-run", "--sha256", &zero_sha])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "release --dry-run --sha256 (zero) failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("PKGBUILD sha256sums"), "{stdout}");

    let update_sha = "a".repeat(64);
    let out = Command::new(xtask_bin())
        .args(["release", "9.9.9", "--dry-run", "--sha256", &update_sha])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "release --dry-run --sha256 (update) failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("would update PKGBUILD sha256sums"),
        "{stdout}"
    );

    #[cfg(unix)]
    {
        let bad = std::ffi::OsString::from_vec(vec![0xff, 0xfe]);
        for cmd in [
            vec!["release"],
            vec!["import-offline"],
            vec!["maintenance"],
            vec!["maintenance", "deploy"],
            vec!["capture-gallery"],
            vec!["wiring-check"],
            vec!["semantic-check"],
        ] {
            let out = Command::new(xtask_bin())
                .args(&cmd)
                .arg(&bad)
                .output()
                .unwrap();
            assert!(
                !out.status.success(),
                "expected non-UTF-8 rejection for {cmd:?}"
            );
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("Non-UTF-8 argument not supported"),
                "unexpected stderr for {cmd:?}: {stderr}"
            );
        }
    }
}

#[test]
fn xtask_cli_maintenance_and_capture_gallery_arg_validation() {
    let tmp = TempDir::new().unwrap();
    let d = tmp.path().to_str().unwrap();

    // Missing/unknown maintenance subcommand.
    for (args, expected_err) in [
        (vec!["maintenance"], "Usage:"),
        (
            vec!["maintenance", "bogus"],
            "Unknown maintenance subcommand",
        ),
    ] {
        let out = Command::new(xtask_bin()).args(&args).output().unwrap();
        assert!(!out.status.success(), "expected failure for {args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(expected_err),
            "expected `{expected_err}` in stderr for {args:?}, got: {stderr}"
        );
    }

    // prepare-deployment duplicate flags and extra positional after `--`.
    let prep_cases = [
        (
            vec!["maintenance", "prepare-deployment", "--", "a", "b"],
            "Unexpected extra argument",
        ),
        (
            vec![
                "maintenance",
                "prepare-deployment",
                "--data",
                d,
                "--data",
                d,
            ],
            "Duplicate --data flag",
        ),
        (
            vec![
                "maintenance",
                "prepare-deployment",
                "--tcc-dir",
                d,
                "--tcc-dir",
                d,
            ],
            "Duplicate --tcc-dir flag",
        ),
        (
            vec![
                "maintenance",
                "prepare-deployment",
                "--tcc-archive",
                d,
                "--tcc-archive",
                d,
            ],
            "Duplicate --tcc-archive flag",
        ),
        (
            vec![
                "maintenance",
                "prepare-deployment",
                "--normal-tests",
                d,
                "--normal-tests",
                d,
            ],
            "Duplicate --normal-tests flag",
        ),
        (
            vec![
                "maintenance",
                "prepare-deployment",
                "--preview-tests",
                d,
                "--preview-tests",
                d,
            ],
            "Duplicate --preview-tests flag",
        ),
        (
            vec![
                "maintenance",
                "prepare-deployment",
                "--sysfs-leds",
                d,
                "--sysfs-leds",
                d,
            ],
            "Duplicate --sysfs-leds flag",
        ),
    ];
    for (args, expected) in prep_cases {
        let out = Command::new(xtask_bin()).args(&args).output().unwrap();
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(expected),
            "expected '{expected}', got '{stderr}'"
        );
    }

    // deploy CLI duplicate flags, custom --root rejection, and non-root guard.
    let deploy_cases = [
        (
            vec!["maintenance", "deploy", "--install", d, "--install", d],
            "Duplicate --install flag",
        ),
        (
            vec!["maintenance", "deploy", "--rollback", d, "--rollback", d],
            "Duplicate --rollback flag",
        ),
        (
            vec!["maintenance", "deploy", "--root", d, "--root", d],
            "Duplicate --root flag",
        ),
        (
            vec!["maintenance", "deploy", "--install", d, "--root", d],
            "Custom --root",
        ),
    ];
    let mut deploy_cases = deploy_cases.to_vec();
    if require_non_root_or_skip("maintenance deploy --install requires root") {
        deploy_cases.push((
            vec!["maintenance", "deploy", "--install", d],
            "System installation requires root",
        ));
    }
    for (args, expected) in deploy_cases {
        let out = Command::new(xtask_bin()).args(&args).output().unwrap();
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(expected),
            "expected '{expected}', got '{stderr}'"
        );
    }

    // desktop-transition CLI duplicate flags, missing HOME, and mutually exclusive flags.
    let dt_cases = [
        (
            vec![
                "maintenance",
                "desktop-transition",
                "--source",
                d,
                "--source",
                d,
            ],
            "Duplicate --source flag",
        ),
        (
            vec![
                "maintenance",
                "desktop-transition",
                "--preferences",
                d,
                "--preferences",
                d,
            ],
            "Duplicate --preferences flag",
        ),
        (
            vec![
                "maintenance",
                "desktop-transition",
                "--home",
                d,
                "--home",
                d,
            ],
            "Duplicate --home flag",
        ),
        (
            vec![
                "maintenance",
                "desktop-transition",
                "--user-unit-dir",
                d,
                "--user-unit-dir",
                d,
            ],
            "Duplicate --user-unit-dir flag",
        ),
        (
            vec![
                "maintenance",
                "desktop-transition",
                "quiesce",
                d,
                "--home",
                d,
                "--preferences",
                d,
            ],
            "--preferences is not valid for quiesce",
        ),
        (
            vec![
                "maintenance",
                "desktop-transition",
                "activate",
                d,
                "--home",
                d,
                "--source",
                d,
            ],
            "--source is not valid for activate",
        ),
        (
            vec![
                "maintenance",
                "desktop-transition",
                "restore",
                d,
                "--home",
                d,
                "--preferences",
                d,
            ],
            "--preferences is not valid for restore",
        ),
    ];
    for (args, expected) in dt_cases {
        let out = Command::new(xtask_bin()).args(&args).output().unwrap();
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(expected),
            "expected '{expected}', got '{stderr}'"
        );
    }

    // Missing HOME env var without --home.
    let out = Command::new(xtask_bin())
        .args(["maintenance", "desktop-transition", "restore", d])
        .env_remove("HOME")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("HOME environment variable is not set"),
        "{stderr}"
    );

    // capture-gallery duplicate --build and missing --build.
    let out = Command::new(xtask_bin())
        .args(["capture-gallery", "--build", d, "--build", d])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Duplicate --build flag"));

    let out = Command::new(xtask_bin())
        .args(["capture-gallery"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--build is required"));
}

#[test]
fn xtask_cli_phase3_wiring_and_semantic_inventory_checks() {
    // phase3-check on live repo -> exit 0 and JSON with passed=true.
    let out = Command::new(xtask_bin())
        .arg("phase3-check")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "phase3-check failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["passed"], serde_json::Value::Bool(true));

    // wiring-check on live repo -> exit 0 and JSON with status field.
    let out = Command::new(xtask_bin())
        .arg("wiring-check")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "wiring-check failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let status = json["status"]
        .as_str()
        .expect("wiring-check JSON must include string `status`");
    assert!(
        matches!(status, "INTEGRATION_READY" | "INTEGRATION_BLOCKED"),
        "unexpected wiring-check status `{status}` in {json}"
    );
    assert!(
        json["passed"].is_boolean(),
        "wiring-check JSON must include boolean `passed`: {json}"
    );
    assert_eq!(
        json["targets"].as_array().map(Vec::len),
        Some(4),
        "wiring-check JSON must report all 4 integration targets: {json}"
    );

    // wiring-check unknown flag -> exit non-zero with diagnostic.
    let out = Command::new(xtask_bin())
        .args(["wiring-check", "--unknown-flag"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Unknown") && stderr.contains("--unknown-flag"),
        "expected unknown-flag diagnostic in stderr, got: {stderr}"
    );

    // semantic-check --inventory-only -> exit 0 and JSON with inventory_only=true.
    let out = Command::new(xtask_bin())
        .args(["semantic-check", "--inventory-only"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "semantic-check --inventory-only failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["inventory_only"], serde_json::Value::Bool(true));
    assert_eq!(json["passed"], serde_json::Value::Bool(true));
}

#[test]
fn phase3_check_traceability_loc_facade_and_toml_literals() {
    // 1. Missing crates/ and missing REQUIREMENTS_TRACEABILITY.toml exercises missing-dir and
    // missing-file error paths in daemon_core_file_loc_limit, uccd_facade_complexity, and
    // requirements_traceability_present.
    let empty = TempDir::new().unwrap();
    fs::write(empty.path().join("Cargo.lock"), "version = 4\n").unwrap();
    let rep = run_phase3_check(empty.path());
    assert!(!rep.passed);
    assert!(!rep.daemon_core_file_loc_limit.passed);
    assert!(
        rep.daemon_core_file_loc_limit
            .violations
            .iter()
            .any(|v| v.contains("crates/ucc-daemon-core/src")),
        "expected missing crates/ucc-daemon-core/src diagnostic in daemon_core_file_loc_limit: {:?}",
        rep.daemon_core_file_loc_limit
    );
    assert!(!rep.uccd_facade_complexity.passed);
    assert!(
        rep.uccd_facade_complexity
            .violations
            .iter()
            .any(|v| v.contains("crates/uccd/src")),
        "expected missing crates/uccd/src diagnostic in uccd_facade_complexity: {:?}",
        rep.uccd_facade_complexity
    );
    assert!(!rep.requirements_traceability_present.passed);
    assert!(
        rep.requirements_traceability_present
            .violations
            .iter()
            .any(|v| v.contains("REQUIREMENTS_TRACEABILITY.toml")),
        "expected missing REQUIREMENTS_TRACEABILITY.toml diagnostic, got: {:?}",
        rep.requirements_traceability_present.violations
    );

    // 2. Malformed REQUIREMENTS_TRACEABILITY.toml + single-quoted/escaped TOML arrays & inline tables.
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::write(root.join("Cargo.lock"), "version = 4\n").unwrap();
    fs::create_dir_all(root.join("crates/uccd/src")).unwrap();
    // Create a file without UccdFacade to exercise "UccdFacade not found" path.
    fs::write(root.join("crates/uccd/src/lib.rs"), "pub fn ok() {}\n").unwrap();
    fs::create_dir_all(root.join("docs/architecture")).unwrap();
    fs::write(
        root.join("docs/architecture/REQUIREMENTS_TRACEABILITY.toml"),
        concat!(
            "schema_version = 1\n",
            "[[requirement]]\n",
            "id = \"REQ-DUP\"\n",
            "release = \"1.2.0\"\n",
            "status = \"invalid_status\"\n",
            "[[requirement]]\n",
            "id = \"REQ-DUP\"\n",
            "release = \"1.2.0\"\n",
            "status = \"open\"\n",
        ),
    )
    .unwrap();
    fs::create_dir_all(root.join("tools/c1/src")).unwrap();
    fs::write(
        root.join("tools/Cargo.toml"),
        concat!(
            "[workspace]\n",
            "members = ['c1', \"escaped\\path\"]\n",
            "[workspace.lints.clippy]\n",
            "disallowed_types = \"deny\"\n",
        ),
    )
    .unwrap();
    fs::write(
        root.join("tools/clippy.toml"),
        concat!(
            "disallowed-types = [\n",
            "  { path = 'std::collections::HashMap', reason = \"a, b\\\"c\" },\n",
            "  { path = \"std::collections::HashSet\", reason = 'x, y' },\n",
            "]\n",
        ),
    )
    .unwrap();
    fs::write(
        root.join("tools/c1/Cargo.toml"),
        "[package]\nname = \"c1\"\n[lints]\nworkspace = true\n",
    )
    .unwrap();
    fs::write(
        root.join("tools/c1/src/lib.rs"),
        "// SPDX-License-Identifier: GPL-3.0-or-later\n#![forbid(unsafe_code)]\npub fn ok() {}\n",
    )
    .unwrap();

    let rep = run_phase3_check(root);
    assert!(!rep.passed);
    assert!(!rep.uccd_facade_complexity.passed);
    assert!(
        rep.uccd_facade_complexity
            .violations
            .iter()
            .any(|v| v.contains("UccdFacade")),
        "expected missing UccdFacade diagnostic, got: {:?}",
        rep.uccd_facade_complexity.violations
    );
    assert!(!rep.requirements_traceability_present.passed);
    assert!(
        rep.requirements_traceability_present
            .violations
            .iter()
            .any(|v| v.contains("duplicate v1.2.0 requirement id `REQ-DUP`")),
        "expected duplicate REQ-DUP diagnostic, got: {:?}",
        rep.requirements_traceability_present.violations
    );
    assert!(
        rep.requirements_traceability_present
            .violations
            .iter()
            .any(|v| v.contains("missing non-empty `component`")),
        "expected missing component diagnostic, got: {:?}",
        rep.requirements_traceability_present.violations
    );
    assert!(!rep.tools_workspace_hygiene.passed);
    // R8-52-P3-2: assert the exact `escapedpath` missing-member diagnostic (not a disjunctive OR)
    assert!(
        rep.tools_workspace_hygiene
            .violations
            .iter()
            .any(|v| v.contains("escapedpath")),
        "expected tools_workspace_hygiene diagnostic for escapedpath member, got: {:?}",
        rep.tools_workspace_hygiene.violations
    );
}

#[test]
fn maintenance_verify_bundle_invalid_caps_sha_and_prepare_deployment_errors() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("root");
    let bundle = tmp.path().join("bundle");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&bundle).unwrap();
    let pkg_name = "ucc-rusted-1.2.0-1-x86_64.pkg.tar.zst";
    fs::write(bundle.join(pkg_name), b"pkg").unwrap();
    fs::write(bundle.join("capabilities.json"), b"{}").unwrap();
    let pkg_sha = xtask::sha256_hex(b"pkg");
    fs::write(
        bundle.join("deployment.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "package": pkg_name,
            "packageSha256": pkg_sha,
            "capabilitiesSha256": "not-64-hex",
            "version": "1.2.0",
            "guiAuditPassed": true,
            "inputs": []
        }))
        .unwrap(),
    )
    .unwrap();
    let runner = ScriptedRunner::new(|_, _| Ok(CmdOutput::ok("")));
    let mgr = DeploymentManager::new(&bundle, &root, &runner);
    let err = mgr.verify_bundle().unwrap_err();
    assert!(err.contains("Invalid capabilitiesSha256"), "{err}");

    // prepare_deployment fails cleanly when build_dir does not exist (with valid JUnit inputs so
    // `missing_build` is actually reached, and `allow_root_for_tests = true` for root CI parity).
    let valid_junit =
        "<testsuite tests=\"1\" failures=\"0\" errors=\"0\"><testcase name=\"ok\"/></testsuite>";
    fs::write(tmp.path().join("normal.xml"), valid_junit).unwrap();
    fs::write(tmp.path().join("preview.xml"), valid_junit).unwrap();
    let args = PrepareDeploymentArgs {
        build_dir: tmp.path().join("missing_build"),
        data_dir: tmp.path().join("missing_data"),
        tcc_dir: tmp.path().join("tcc"),
        tcc_archive: tmp.path().join("app.asar"),
        normal_tests: tmp.path().join("normal.xml"),
        preview_tests: tmp.path().join("preview.xml"),
        sysfs_leds: tmp.path().join("leds"),
        allow_gui_audit_failure: false,
        output_dir: tmp.path().join("out"),
    };
    let err = prepare_deployment(&args, tmp.path(), &runner, true).unwrap_err();
    assert!(
        err.contains("missing_build"),
        "expected missing_build error, got: {err}"
    );
}

#[test]
fn xtask_cli_readonly_repo_checks() {
    for sub in [
        "check-versions",
        "arch-check",
        "baseline-check",
        "phase2-check",
    ] {
        let out = Command::new(xtask_bin()).arg(sub).output().unwrap();
        assert!(
            out.status.success(),
            "xtask {sub} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn round50_phase3_target_component_cfg_test_block_and_renamed_dep_alias() {
    // R4-50-P2-1: explicit target path containing `target` or `.git` in any path component
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("tools/ucc-sim-runtime/sub/target")).unwrap();
    fs::write(
        root.join("tools/ucc-sim-runtime/sub/Cargo.toml"),
        "[package]\nname = \"sub\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        root.join("tools/Cargo.toml"),
        "[workspace]\nmembers = [\"ucc-sim-runtime\"]\n",
    )
    .unwrap();
    fs::write(
        root.join("tools/ucc-sim-runtime/Cargo.toml"),
        "[package]\nname = \"ucc-sim-runtime\"\nversion = \"0.1.0\"\n\n[lib]\npath = \"sub/target/sneak.rs\"\n",
    )
    .unwrap();
    fs::write(
        root.join("tools/ucc-sim-runtime/sub/target/sneak.rs"),
        "#![forbid(unsafe_code)]\npub fn x() {}\n",
    )
    .unwrap();
    fs::write(root.join("Cargo.lock"), "version = 4\n").unwrap();
    let rep_target = run_phase3_check(root);
    assert!(!rep_target.tools_workspace_hygiene.passed);
    assert!(
        rep_target
            .tools_workspace_hygiene
            .violations
            .iter()
            .any(|v| v.contains("sub/target/sneak.rs")
                && v.contains("must not reside under Cargo")),
        "expected nested target component rejection, got {:?}",
        rep_target.tools_workspace_hygiene.violations
    );

    // R4-50-P2-2: #[path = "..."] mod inside #[cfg(test)] fn body must be excluded from production LOC
    let tmp2 = TempDir::new().unwrap();
    let root2 = tmp2.path();
    fs::create_dir_all(root2.join("crates/ucc-daemon-core/src")).unwrap();
    fs::create_dir_all(root2.join("crates/uccd/src")).unwrap();
    fs::write(
        root2.join("crates/ucc-daemon-core/src/lib.rs"),
        r#"
#[cfg(test)]
fn test_wrapper() {
    #[path = "huge_test_helper.rs"]
    mod huge_test_helper;
}
pub type HiddenLock = std::sync::Mutex<u32>;
pub fn ok() {}
"#,
    )
    .unwrap();
    // Create a file exceeding the LOC limit (> 700 lines) that is only included inside #[cfg(test)] fn
    let huge = "pub fn line() {}\n".repeat(800);
    fs::write(
        root2.join("crates/ucc-daemon-core/src/huge_test_helper.rs"),
        huge,
    )
    .unwrap();
    fs::write(
        root2.join("crates/uccd/Cargo.toml"),
        r#"[package]
name = "uccd"
version = "1.2.0"

[dependencies]
core_alias = { package = "ucc-daemon-core", path = "../ucc-daemon-core" }
"#,
    )
    .unwrap();
    fs::write(
        root2.join("crates/ucc-daemon-core/Cargo.toml"),
        "[package]\nname = \"ucc-daemon-core\"\nversion = \"1.2.0\"\n",
    )
    .unwrap();
    fs::write(
        root2.join("crates/uccd/src/lib.rs"),
        "pub struct UccdFacade { lock: core_alias::HiddenLock }\n",
    )
    .unwrap();
    fs::write(root2.join("Cargo.lock"), "version = 4\n").unwrap();
    let rep2 = run_phase3_check(root2);
    assert!(
        rep2.daemon_core_file_loc_limit.passed,
        "#[cfg(test)] fn-scoped #[path] mod should be excluded from LOC limit: {:?}",
        rep2.daemon_core_file_loc_limit
    );
    // R4-50-P3-1: renamed dependency alias `core_alias` for `ucc-daemon-core` must resolve
    // cross-crate lock aliases inside UccdFacade.
    assert!(
        !rep2.uccd_facade_complexity.passed
            && rep2
                .uccd_facade_complexity
                .violations
                .iter()
                .any(|v| v.contains("HiddenLock") || v.contains("business mutex")),
        "renamed dep alias `core_alias::HiddenLock` must be caught by uccd_facade_complexity: {:?}",
        rep2.uccd_facade_complexity
    );
}

#[test]
fn round51_phase3_cfg_test_extern_array_toml_aliases_and_src_target_dir() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();

    // R4-51-P2-2: legitimate `src/target/main.rs` (no `src/Cargo.toml`) must NOT be rejected as Cargo target/
    fs::create_dir_all(root.join("tools/ucc-sim-runtime/src/target")).unwrap();
    fs::write(
        root.join("tools/Cargo.toml"),
        "[workspace]\nmembers = [\"ucc-sim-runtime\"]\n[workspace.lints.clippy]\ndisallowed_types = \"deny\"\n[workspace.lints.rust]\nunsafe_code = \"forbid\"\n",
    )
    .unwrap();
    fs::write(
        root.join("tools/clippy.toml"),
        "disallowed-types = [\n  { path = \"std::collections::HashMap\", reason = \"det\" },\n  { path = \"std::collections::HashSet\", reason = \"det\" },\n]\n",
    )
    .unwrap();
    fs::write(
        root.join("tools/ucc-sim-runtime/Cargo.toml"),
        "[package]\nname = \"ucc-sim-runtime\"\nversion = \"0.1.0\"\n[lints]\nworkspace = true\n[[bin]]\nname = \"ucc-sim-runtime\"\npath = \"src/target/main.rs\"\n",
    )
    .unwrap();
    fs::write(
        root.join("tools/ucc-sim-runtime/src/target/main.rs"),
        "// SPDX-License-Identifier: GPL-3.0-or-later\n#![forbid(unsafe_code)]\nfn main() {}\n",
    )
    .unwrap();

    // R4-51-P1-1: #[cfg(test)] extern "C" fn with [u8; 4] and [u8; { 1 }] must keep pending_cfg_test
    fs::create_dir_all(root.join("crates/ucc-daemon-core/src")).unwrap();
    fs::create_dir_all(root.join("crates/uccd/src")).unwrap();
    fs::write(
        root.join("crates/ucc-daemon-core/src/lib.rs"),
        r#"
#[cfg(test)]
extern "C" fn test_abi(_a: [u8; 4], _b: [u8; { 1 }]) {
    #[path = "huge_extern_test.rs"]
    mod huge_extern_test;
}
pub type HiddenTargetLock = std::sync::Mutex<u32>;
pub fn ok() {}
"#,
    )
    .unwrap();
    fs::write(
        root.join("crates/ucc-daemon-core/src/huge_extern_test.rs"),
        "pub fn line() {}\n".repeat(800),
    )
    .unwrap();

    // R4-51-P1-2: [target.'cfg(unix)'.dependencies.hidden], dotted keys, inline table with `path = "../my_package"`,
    // and [workspace.dependencies] inheritance
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/ucc-daemon-core\", \"crates/uccd\"]\n[workspace.dependencies]\nws_core = { package = \"ucc-daemon-core\", path = \"crates/ucc-daemon-core\" }\n",
    )
    .unwrap();
    fs::write(
        root.join("crates/ucc-daemon-core/Cargo.toml"),
        "[package]\nname = \"ucc-daemon-core\"\nversion = \"1.2.0\"\n",
    )
    .unwrap();
    fs::write(
        root.join("crates/uccd/Cargo.toml"),
        r#"[package]
name = "uccd"
version = "1.2.0"

[dependencies]
ws_core = { workspace = true }
inline_core = {
    path = "../my_package",
    package = "ucc-daemon-core",
}

[target.'cfg(unix)'.dependencies.unix_core]
package = "ucc-daemon-core"
"#,
    )
    .unwrap();
    fs::write(
        root.join("crates/uccd/src/lib.rs"),
        "pub struct UccdFacade {\n    a: unix_core::HiddenTargetLock,\n    b: ws_core::HiddenTargetLock,\n    c: inline_core::HiddenTargetLock,\n}\n",
    )
    .unwrap();
    fs::write(root.join("Cargo.lock"), "version = 4\n").unwrap();

    let rep = run_phase3_check(root);
    assert!(
        rep.tools_workspace_hygiene.passed,
        "legitimate src/target/main.rs must pass tools_workspace_hygiene: {:?}",
        rep.tools_workspace_hygiene
    );
    assert!(
        rep.daemon_core_file_loc_limit.passed,
        "#[cfg(test)] extern \"C\" fn with array lengths must exclude huge_extern_test.rs: {:?}",
        rep.daemon_core_file_loc_limit
    );
    // R8-52-P2-2: assert all 3 aliased fields (unix_core, ws_core, inline_core) are individually flagged
    assert!(
        !rep.uccd_facade_complexity.passed,
        "renamed target/workspace/multiline dep aliases must fail uccd_facade_complexity"
    );
    for alias in ["unix_core", "ws_core", "inline_core"] {
        assert!(
            rep.uccd_facade_complexity
                .violations
                .iter()
                .any(|v| v.contains(alias) && v.contains("HiddenTargetLock")),
            "expected uccd_facade_complexity violation for alias `{alias}`, got: {:?}",
            rep.uccd_facade_complexity.violations
        );
    }
}

#[test]
fn round52_phase3_paren_mod_cfg_test_unclosed_toml_key_and_multiline_strings() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();

    // R4-52-P1-1: #[cfg(test)] before paren-delimited macro containing `mod` must NOT exclude prod `mod`
    fs::create_dir_all(root.join("crates/ucc-daemon-core/src")).unwrap();
    fs::create_dir_all(root.join("crates/uccd/src")).unwrap();
    fs::write(
        root.join("crates/ucc-daemon-core/src/lib.rs"),
        r#"
#[cfg(test)]
foo!(mod huge_prod;);
mod huge_prod;
#[cfg(test)]
foo![mod huge_prod2;];
mod huge_prod2;
pub type HiddenTargetLock = std::sync::Mutex<u32>;
"#,
    )
    .unwrap();
    fs::write(
        root.join("crates/ucc-daemon-core/src/huge_prod.rs"),
        "pub fn prod_line() {}\n".repeat(805),
    )
    .unwrap();
    fs::write(
        root.join("crates/ucc-daemon-core/src/huge_prod2.rs"),
        "pub fn prod_line2() {}\n".repeat(805),
    )
    .unwrap();

    // R4-52-P2-1 & R4-52-P2-2: unclosed quoted table header must not panic; multiline TOML strings in inline table must parse
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/ucc-daemon-core\", \"crates/uccd\"]\n",
    )
    .unwrap();
    fs::write(
        root.join("crates/ucc-daemon-core/Cargo.toml"),
        "[package]\nname = \"ucc-daemon-core\"\nversion = \"1.2.0\"\n",
    )
    .unwrap();
    fs::write(
        root.join("crates/uccd/Cargo.toml"),
        concat!(
            "[package]\n",
            "name = \"uccd\"\n",
            "version = \"1.2.0\"\n",
            "[dependencies]\n",
            "ml_dq = { note = \"\"\"a, } b\"\"\", package = \"\"\"\nucc-daemon-core\"\"\" }\n",
            "ml_sq = { note = '''x, } y''', package = '''\nucc-daemon-core''' }\n",
        ),
    )
    .unwrap();
    fs::write(
        root.join("crates/uccd/src/lib.rs"),
        "pub struct UccdFacade {\n    a: ml_dq::HiddenTargetLock,\n    b: ml_sq::HiddenTargetLock,\n}\n",
    )
    .unwrap();
    fs::write(root.join("Cargo.lock"), "version = 4\n").unwrap();

    let rep = run_phase3_check(root);
    // R4-52-P1-1 / R8-54-P1-2: both huge_prod.rs and huge_prod2.rs are NOT cfg(test) and must trigger LOC limit
    assert!(
        !rep.daemon_core_file_loc_limit.passed
            && rep
                .daemon_core_file_loc_limit
                .violations
                .iter()
                .any(|v| v.contains("huge_prod.rs"))
            && rep
                .daemon_core_file_loc_limit
                .violations
                .iter()
                .any(|v| v.contains("huge_prod2.rs")),
        "prod mods after #[cfg(test)] foo!(...) / foo![...] must NOT be excluded: {:?}",
        rep.daemon_core_file_loc_limit
    );
    // R4-52-P2-1 & R4-52-P2-2: no panic on unclosed headers, and both ml_dq and ml_sq aliases caught
    assert!(!rep.uccd_facade_complexity.passed);
    for alias in ["ml_dq", "ml_sq"] {
        assert!(
            rep.uccd_facade_complexity
                .violations
                .iter()
                .any(|v| v.contains(alias) && v.contains("HiddenTargetLock")),
            "expected multiline TOML alias `{alias}` to be caught: {:?}",
            rep.uccd_facade_complexity.violations
        );
    }

    // R4-52-P2-1: unclosed quoted table headers (`["]` and `["é]`) must not panic
    for malformed in ["[\"]\n", "[\"é]\n"] {
        fs::write(root.join("crates/uccd/Cargo.toml"), malformed).unwrap();
        let _ = run_phase3_check(root);
    }
}

#[test]
fn round53_phase3_inner_cfg_test_in_macro_and_toml10_strings() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();

    // R4-53-P1-1: `#![cfg(test)]` inside a macro call must NOT mark the file as cfg(test)
    fs::create_dir_all(root.join("crates/ucc-daemon-core/src")).unwrap();
    fs::create_dir_all(root.join("crates/uccd/src")).unwrap();
    fs::write(
        root.join("crates/ucc-daemon-core/src/lib.rs"),
        "foo!(#![cfg(test)]);\nmod big_prod;\n",
    )
    .unwrap();
    fs::write(
        root.join("crates/ucc-daemon-core/src/big_prod.rs"),
        "pub fn line() {}\n".repeat(805),
    )
    .unwrap();

    // R4-53-P1-2, P1-3, P1-4, P2-1, P3-1: TOML 1.0 4-5 quote closings, \uXXXX/\UXXXXXXXX escapes,
    // multiline strings in arrays, and trailing spaces on opening line of multiline strings.
    fs::create_dir_all(root.join("tools/sample-tool/src")).unwrap();
    fs::write(
        root.join("tools/sample-tool/src/lib.rs"),
        "// SPDX-License-Identifier: GPL-3.0-or-later\n#![forbid(unsafe_code)]\npub fn ok() {}\n",
    )
    .unwrap();
    fs::write(
        root.join("tools/sample-tool/Cargo.toml"),
        "[package]\nname = \"sample-tool\"\nversion = \"1.2.0\"\n[lints]\nworkspace = true\n",
    )
    .unwrap();
    fs::write(
        root.join("tools/Cargo.toml"),
        concat!(
            "[workspace]\n",
            "members = [\n",
            "  \"\"\"\nsample-tool\"\"\",\n",
            "]\n",
            "[workspace.lints.clippy]\n",
            "disallowed_types = { level = \"deny\", note = \"\"\"ends with quote \"\"\"\" }\n",
        ),
    )
    .unwrap();
    fs::write(
        root.join("tools/clippy.toml"),
        concat!(
            "disallowed-types = [\n",
            "  { path = \"std::collections::\\u0048ashMap\", reason = \"\"\"use BTreeMap \"\"\"\"\" },\n",
            "  { path = '''std::collections::HashSet''', reason = '''use BTreeSet '''' },\n",
            "  { path = \"\"\"std::collections::hash_map::\\U00000052andomState\"\"\", reason = '''no rand ''''' },\n",
            "  \"\"\"std::collections::hash_map::DefaultHasher\"\"\",\n",
            "]\n",
        ),
    )
    .unwrap();

    // Traceability matrix with multiline string array elements (R4-53-P1-4) and trailing-space opening line (R4-53-P3-1)
    fs::create_dir_all(root.join("docs/architecture")).unwrap();
    let mut trace_toml = String::from(concat!(
        "[[requirement]]\n",
        "id = \"\"\"REQ-R53-001\"\"\"\n",
        "component = \"\\u0075ccd\"\n",
        "release = \"1.2.0\"\n",
        "acceptance_tests = [\"\"\"\ntest_a\"\"\", '''test_b''']\n",
        "evidence = [\"\"\"ev_a \"\"\"\", \"\"\"trailing_space   \nline2\"\"\"]\n",
    ));
    for idx in 2..=47 {
        trace_toml.push_str(&format!(
            "[[requirement]]\nid = \"REQ-R53-{idx:03}\"\ncomponent = \"uccd\"\nrelease = \"1.2.0\"\nacceptance_tests = [\"t_{idx}\"]\nevidence = [\"e_{idx}\"]\n"
        ));
    }
    fs::write(
        root.join("docs/architecture/REQUIREMENTS_TRACEABILITY.toml"),
        trace_toml,
    )
    .unwrap();

    let rep = run_phase3_check(root);
    assert!(
        !rep.daemon_core_file_loc_limit.passed,
        "R4-53-P1-1: foo!(#![cfg(test)]) must NOT exclude big_prod.rs from LOC check"
    );
    assert!(
        rep.tools_workspace_hygiene.passed,
        "R4-53-P1-2/P1-3/P2-1: TOML 1.0 escapes, 4-quote closing, and multiline arrays must pass tools hygiene: {:?}",
        rep.tools_workspace_hygiene.violations
    );
    assert!(
        rep.requirements_traceability_present.passed,
        "R4-53-P1-4/P3-1: multiline strings in traceability arrays must pass: {:?}",
        rep.requirements_traceability_present.violations
    );
}

#[test]
fn round54_phase3_brace_macro_cfg_test_and_toml_edge_cases() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();

    // R4-54-P2-1: `#[cfg(test)]` inside `{}`-macro and `macro_rules!` must NOT exclude prod modules
    fs::create_dir_all(root.join("crates/ucc-daemon-core/src")).unwrap();
    fs::create_dir_all(root.join("crates/uccd/src")).unwrap();
    fs::write(
        root.join("crates/ucc-daemon-core/src/lib.rs"),
        r#"
macro_rules! gen_tests {
    () => {
        #[cfg(test)]
        mod huge_from_macro_rules;
    };
}
foo! {
    #[cfg(test)]
    mod huge_from_brace_macro;
}
mod huge_from_macro_rules;
mod huge_from_brace_macro;
"#,
    )
    .unwrap();
    fs::write(
        root.join("crates/ucc-daemon-core/src/huge_from_macro_rules.rs"),
        "pub fn prod_a() {}\n".repeat(805),
    )
    .unwrap();
    fs::write(
        root.join("crates/ucc-daemon-core/src/huge_from_brace_macro.rs"),
        "pub fn prod_b() {}\n".repeat(805),
    )
    .unwrap();

    // R8-54-P2-2 / R8-55-P2-1: non-tautological check that opening-line spaces before `\n`
    // in multiline TOML strings are NOT trimmed (if trimmed, `"""\nREQ-R54-WS"""` would strip
    // the immediate newline and produce clean `REQ-R54-WS` with zero violation).
    fs::create_dir_all(root.join("docs/architecture")).unwrap();
    let mut trace_toml = String::from(concat!(
        "[[requirement]]\n",
        "id = \"\"\"   \nREQ-R54-WS\"\"\"\n",
        "component = \"uccd\"\n",
        "release = \"1.2.0\"\n",
        "acceptance_tests = [\"t_1\"]\n",
        "evidence = [\"e_1\"]\n",
    ));
    for idx in 2..=47 {
        trace_toml.push_str(&format!(
            "[[requirement]]\nid = \"REQ-R54-{idx:03}\"\ncomponent = \"uccd\"\nrelease = \"1.2.0\"\nacceptance_tests = [\"t_{idx}\"]\nevidence = [\"e_{idx}\"]\n"
        ));
    }
    fs::write(
        root.join("docs/architecture/REQUIREMENTS_TRACEABILITY.toml"),
        trace_toml,
    )
    .unwrap();

    // R4-54-P3-1 / R8-55-P1-3: isolate `\u+048` in its own valid array with HashSet valid,
    // so `parse_toml_string_literal` + `decode_toml_basic_escapes` are genuinely exercised.
    fs::create_dir_all(root.join("tools/sample-tool/src")).unwrap();
    fs::write(
        root.join("tools/sample-tool/src/lib.rs"),
        "// SPDX-License-Identifier: GPL-3.0-or-later\n#![forbid(unsafe_code)]\npub fn ok() {}\n",
    )
    .unwrap();
    fs::write(
        root.join("tools/sample-tool/Cargo.toml"),
        "[package]\nname = \"sample-tool\"\nversion = \"1.2.0\"\n[lints]\nworkspace = true\n",
    )
    .unwrap();
    fs::write(
        root.join("tools/Cargo.toml"),
        "[workspace]\nmembers = [\"sample-tool\"]\n[workspace.lints.clippy]\ndisallowed_types = \"deny\"\n",
    )
    .unwrap();
    fs::write(
        root.join("tools/clippy.toml"),
        concat!(
            "disallowed-types = [\n",
            "  \"std::collections::\\u+048ashMap\",\n",
            "  \"std::collections::HashSet\",\n",
            "]\n",
        ),
    )
    .unwrap();

    let rep = run_phase3_check(root);
    assert!(
        !rep.daemon_core_file_loc_limit.passed
            && rep
                .daemon_core_file_loc_limit
                .violations
                .iter()
                .any(|v| v.contains("huge_from_macro_rules.rs"))
            && rep
                .daemon_core_file_loc_limit
                .violations
                .iter()
                .any(|v| v.contains("huge_from_brace_macro.rs")),
        "R4-54-P2-1: macro_rules! and brace-macro #[cfg(test)] must NOT exclude prod mods: {:?}",
        rep.daemon_core_file_loc_limit.violations
    );
    assert!(
        !rep.requirements_traceability_present.passed
            && rep
                .requirements_traceability_present
                .violations
                .iter()
                .any(|v| v.contains("leading or trailing whitespace")),
        "R8-54-P2-2: opening-line trailing spaces in multiline TOML string must be preserved and flagged: {:?}",
        rep.requirements_traceability_present.violations
    );
    assert!(
        !rep.tools_workspace_hygiene.passed
            && rep
                .tools_workspace_hygiene
                .violations
                .iter()
                .any(|v| v.contains("HashMap")),
        "R4-54-P3-1: signed \\u+048 escape must NOT decode as HashMap: {:?}",
        rep.tools_workspace_hygiene.violations
    );

    // R4-54-P3-2 / R8-55-P1-3: isolate unterminated `"""std::collections::HashSet"` via
    // `[[disallowed-types]]` so `parse_toml_string_literal` is invoked directly with HashMap valid.
    fs::write(
        root.join("tools/clippy.toml"),
        concat!(
            "[[disallowed-types]]\n",
            "path = \"std::collections::HashMap\"\n",
            "[[disallowed-types]]\n",
            "path = \"\"\"std::collections::HashSet\"\n",
        ),
    )
    .unwrap();
    let rep2 = run_phase3_check(root);
    assert!(
        !rep2.tools_workspace_hygiene.passed
            && rep2
                .tools_workspace_hygiene
                .violations
                .iter()
                .any(|v| v.contains("HashSet")),
        "R4-54-P3-2: unterminated triple-quote HashSet must fail: {:?}",
        rep2.tools_workspace_hygiene.violations
    );
    // Confirm valid HashMap + HashSet passes so the failure above is strictly due to HashSet.
    fs::write(
        root.join("tools/clippy.toml"),
        concat!(
            "[[disallowed-types]]\n",
            "path = \"std::collections::HashMap\"\n",
            "[[disallowed-types]]\n",
            "path = \"\"\"std::collections::HashSet\"\"\"\n",
        ),
    )
    .unwrap();
    let rep2_ok = run_phase3_check(root);
    assert!(
        rep2_ok.tools_workspace_hygiene.passed,
        "R4-54-P3-2: valid HashMap + triple-quoted HashSet must pass: {:?}",
        rep2_ok.tools_workspace_hygiene.violations
    );
}

#[test]
fn round55_phase3_toml_v1_and_escape_regressions() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();

    // R4-55-P2-1: `release = """1.2.0"""`, `'''1.2.0'''`, and `"\u0031.2.0"` must all be
    // recognized as v1.2.0 in both `check_requirements_traceability_content` and `run_wiring_check`.
    fs::create_dir_all(root.join("docs/architecture")).unwrap();
    let mut trace_toml = String::from(concat!(
        "[[requirement]]\n",
        "id = \"REQ-R55-001\"\n",
        "component = \"uccd\"\n",
        "release = \"\"\"1.2.0\"\"\"\n",
        "status = \"open\"\n",
        "acceptance_tests = [\"t_1\"]\n",
        "evidence = [\"e_1\"]\n",
        "[[requirement]]\n",
        "id = '''REQ-R55-002'''\n",
        "component = \"uccd\"\n",
        "release = '''1.2.0'''\n",
        "status = \"implemented\"\n",
        "acceptance_tests = [\"t_2\"]\n",
        "evidence = [\"e_2\"]\n",
        "[[requirement]]\n",
        "id = \"REQ-R55-003\"\n",
        "component = \"uccd\"\n",
        "release = \"\\u0031.2.0\"\n",
        "status = \"implemented\"\n",
        "acceptance_tests = [\"t_3\"]\n",
        "evidence = [\"e_3\"]\n",
    ));
    for idx in 4..=47 {
        trace_toml.push_str(&format!(
            "[[requirement]]\nid = \"REQ-R55-{idx:03}\"\ncomponent = \"uccd\"\nrelease = \"1.2.0\"\nstatus = \"implemented\"\nacceptance_tests = [\"t_{idx}\"]\nevidence = [\"e_{idx}\"]\n"
        ));
    }
    fs::write(
        root.join("docs/architecture/REQUIREMENTS_TRACEABILITY.toml"),
        trace_toml,
    )
    .unwrap();

    // R4-55-P2-1 + R4-55-P3-1 in tools/clippy.toml:
    // valid multiline/escaped `path = """std::collections::HashMap"""` passes,
    // while escaped-quote unterminated `"std::collections::HashSet\"` is rejected.
    fs::create_dir_all(root.join("tools/sample-tool/src")).unwrap();
    fs::write(
        root.join("tools/sample-tool/src/lib.rs"),
        "// SPDX-License-Identifier: GPL-3.0-or-later\n#![forbid(unsafe_code)]\npub fn ok() {}\n",
    )
    .unwrap();
    fs::write(
        root.join("tools/sample-tool/Cargo.toml"),
        "[package]\nname = \"sample-tool\"\nversion = \"1.2.0\"\n[lints]\nworkspace = true\n",
    )
    .unwrap();
    fs::write(
        root.join("tools/Cargo.toml"),
        "[workspace]\nmembers = [\"sample-tool\"]\n[workspace.lints.clippy]\ndisallowed_types = { level = \"\\u0064eny\", priority = 1 }\n",
    )
    .unwrap();
    fs::write(
        root.join("tools/clippy.toml"),
        concat!(
            "[[disallowed-types]]\n",
            "path = \"\"\"std::collections::HashMap\"\"\"\n",
            "[[disallowed-types]]\n",
            "path = \"std::collections::HashSet\\\"\n",
        ),
    )
    .unwrap();

    let rep = run_phase3_check(root);
    assert!(
        rep.requirements_traceability_present.passed,
        "R4-55-P2-1: valid multiline/escaped v1.2.0 traceability entries must pass: {:?}",
        rep.requirements_traceability_present.violations
    );
    assert!(
        !rep.tools_workspace_hygiene.passed
            && rep
                .tools_workspace_hygiene
                .violations
                .iter()
                .any(|v| v.contains("HashSet"))
            && !rep
                .tools_workspace_hygiene
                .violations
                .iter()
                .any(|v| v.contains("disallowed_types")),
        "R4-55-P2-1/P3-1: escaped level=deny must pass and escaped-quote unterminated HashSet must fail: {:?}",
        rep.tools_workspace_hygiene.violations
    );
    // Positive companion: with valid HashSet, triple-quoted HashMap + escaped level=deny must pass.
    fs::write(
        root.join("tools/clippy.toml"),
        concat!(
            "[[disallowed-types]]\n",
            "path = \"\"\"std::collections::HashMap\"\"\"\n",
            "[[disallowed-types]]\n",
            "path = \"std::collections::HashSet\"\n",
        ),
    )
    .unwrap();
    let rep_ok = run_phase3_check(root);
    assert!(
        rep_ok.tools_workspace_hygiene.passed,
        "R4-55-P2-1/R8-56-P2-1: triple-quoted HashMap + valid HashSet + escaped level=deny must pass: {:?}",
        rep_ok.tools_workspace_hygiene.violations
    );

    // Verify `run_wiring_check` catches the `open` v1.2.0 requirement with `release = """1.2.0"""`.
    let wiring = run_wiring_check(root);
    assert!(
        wiring.traceability_v1_2_0.open >= 1,
        "R4-55-P2-1: open v1.2.0 requirement with triple-quoted release must be counted: {:?}",
        wiring.traceability_v1_2_0
    );

    // R8-56-P1-1: non-tautological mutation-killing test for R4-55-P3-1 (`skip_toml_string` check).
    // An escaped-quote unterminated `id = "REQ-R55-BAD\"` must fail as missing `id` rather than
    // decoding to `Some("REQ-R55-BAD\\")`.
    let bad_trace = r#"[[requirement]]
id = "REQ-R55-BAD\"
component = "uccd"
release = "1.2.0"
status = "implemented"
acceptance_tests = ["t_1"]
evidence = ["e_1"]
"#;
    fs::write(
        root.join("docs/architecture/REQUIREMENTS_TRACEABILITY.toml"),
        bad_trace,
    )
    .unwrap();
    let bad_rep = run_phase3_check(root);
    assert!(
        !bad_rep.requirements_traceability_present.passed
            && bad_rep
                .requirements_traceability_present
                .violations
                .iter()
                .any(|v| v.contains("missing") && v.contains("id")),
        "R8-56-P1-1: escaped-quote unterminated `id` must be rejected by parse_toml_string_literal: {:?}",
        bad_rep.requirements_traceability_present.violations
    );
}

#[test]
fn round56_phase3_empty_quoted_keys_inline_lints_and_json_hex() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();

    // R4-56-P2-1: `"".status = "verified"` and `" status " = "verified"` must NOT overwrite `status = "open"`
    fs::create_dir_all(root.join("docs/architecture")).unwrap();
    let mut trace_toml = String::from(concat!(
        "[[requirement]]\n",
        "id = \"REQ-R56-001\"\n",
        "component = \"uccd\"\n",
        "release = \"1.2.0\"\n",
        "status = \"open\"\n",
        "\"\".status = \"verified\"\n",
        "\" status \" = \"verified\"\n",
        "acceptance_tests = [\"t_1\"]\n",
        "evidence = [\"e_1\"]\n",
    ));
    for idx in 2..=47 {
        trace_toml.push_str(&format!(
            "[[requirement]]\nid = \"REQ-R56-{idx:03}\"\ncomponent = \"uccd\"\nrelease = \"1.2.0\"\nstatus = \"implemented\"\nacceptance_tests = [\"t_{idx}\"]\nevidence = [\"e_{idx}\"]\n"
        ));
    }
    fs::write(
        root.join("docs/architecture/REQUIREMENTS_TRACEABILITY.toml"),
        trace_toml,
    )
    .unwrap();
    let wiring = run_wiring_check(root);
    assert_eq!(
        wiring.traceability_v1_2_0.open, 1,
        "R4-56-P2-1: `\"\".status` and `\" status \"` must NOT overwrite `status = \"open\"`: {:?}",
        wiring.traceability_v1_2_0
    );

    // R4-56-P2-1: `["".workspace.lints.clippy]` and `["".lints]` must NOT pass tools hygiene
    fs::create_dir_all(root.join("tools/sample-tool/src")).unwrap();
    fs::write(
        root.join("tools/sample-tool/src/lib.rs"),
        "// SPDX-License-Identifier: GPL-3.0-or-later\n#![forbid(unsafe_code)]\npub fn ok() {}\n",
    )
    .unwrap();
    fs::write(
        root.join("tools/sample-tool/Cargo.toml"),
        "[package]\nname = \"sample-tool\"\nversion = \"1.2.0\"\n[\"\".lints]\nworkspace = true\n",
    )
    .unwrap();
    fs::write(
        root.join("tools/Cargo.toml"),
        "[workspace]\nmembers = [\"sample-tool\"]\n[\"\".workspace.lints.clippy]\ndisallowed_types = \"deny\"\n",
    )
    .unwrap();
    fs::write(
        root.join("tools/clippy.toml"),
        "disallowed-types = [\n  { path = \"std::collections::HashMap\" },\n  { path = \"std::collections::HashSet\" },\n]\n",
    )
    .unwrap();
    let rep_bad = run_phase3_check(root);
    assert!(
        !rep_bad.tools_workspace_hygiene.passed
            && rep_bad
                .tools_workspace_hygiene
                .violations
                .iter()
                .any(|v| v.contains("disallowed_types"))
            && rep_bad
                .tools_workspace_hygiene
                .violations
                .iter()
                .any(|v| v.contains("sample-tool")),
        "R4-56-P2-1: `[\\\"\\\".workspace.lints.clippy]` and `[\\\"\\\".lints]` must fail hygiene: {:?}",
        rep_bad.tools_workspace_hygiene.violations
    );

    // R4-56-P3-1: valid inline `lints = { clippy = { disallowed_types = "deny" } }` under `[workspace]` must pass
    fs::write(
        root.join("tools/sample-tool/Cargo.toml"),
        "[package]\nname = \"sample-tool\"\nversion = \"1.2.0\"\n[lints]\nworkspace = true\n",
    )
    .unwrap();
    fs::write(
        root.join("tools/Cargo.toml"),
        "[workspace]\nmembers = [\"sample-tool\"]\nlints = { clippy = { disallowed_types = \"deny\" } }\n",
    )
    .unwrap();
    let rep_ok = run_phase3_check(root);
    assert!(
        rep_ok.tools_workspace_hygiene.passed,
        "R4-56-P3-1: inline `lints = {{ clippy = {{ disallowed_types = \"deny\" }} }}` under `[workspace]` must pass: {:?}",
        rep_ok.tools_workspace_hygiene.violations
    );
}

#[test]
fn round57_toml_scanner_and_key_segments_regressions() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    fs::create_dir_all(root.join("tools/sample-tool/src")).unwrap();
    fs::write(
        root.join("tools/sample-tool/src/lib.rs"),
        "// SPDX-License-Identifier: GPL-3.0-or-later\n#![forbid(unsafe_code)]\npub fn ok() -> u32 { 1 }\n",
    )
    .unwrap();
    fs::write(
        root.join("tools/clippy.toml"),
        "disallowed-types = [\n  { path = \"std::collections::HashMap\" },\n  { path = \"std::collections::HashSet\" },\n]\n",
    )
    .unwrap();
    fs::write(
        root.join("tools/sample-tool/Cargo.toml"),
        "[package]\nname = \"sample-tool\"\nversion = \"1.2.0\"\n[lints]\nworkspace = true\n",
    )
    .unwrap();

    // R8 OBS-4: negative inline `lints = { clippy = { disallowed_types = "allow" } }` must fail hygiene
    fs::write(
        root.join("tools/Cargo.toml"),
        "[workspace]\nmembers = [\"sample-tool\"]\nlints = { clippy = { disallowed_types = \"allow\" } }\n",
    )
    .unwrap();
    let rep_allow = run_phase3_check(root);
    assert!(
        !rep_allow.tools_workspace_hygiene.passed
            && rep_allow
                .tools_workspace_hygiene
                .violations
                .iter()
                .any(|v| v.contains("disallowed_types")),
        "R8 OBS-4: inline disallowed_types = \"allow\" must fail hygiene: {:?}",
        rep_allow.tools_workspace_hygiene.violations
    );

    // R4-57-P3-2: malformed TOML keys (`workspace..lints.clippy`, `"disallowed_" "types"`, `""workspace.lints.clippy`)
    // must be rejected and NOT satisfy workspace lints hygiene.
    for bad_toml in [
        "[workspace]\nmembers = [\"sample-tool\"]\n[workspace..lints.clippy]\ndisallowed_types = \"deny\"\n",
        "[workspace]\nmembers = [\"sample-tool\"]\n[workspace.lints.clippy]\n\"disallowed_\" \"types\" = \"deny\"\n",
        "[workspace]\nmembers = [\"sample-tool\"]\n[workspace.lints.clippy]\ndisallowed _types = \"deny\"\n",
        "[workspace]\nmembers = [\"sample-tool\"]\n[\"\"workspace.lints.clippy]\ndisallowed_types = \"deny\"\n",
        // R4-58-P3-1: malformed lhs key must not alias section_segs
        "[workspace]\nmembers = [\"sample-tool\"]\nbad key = { lints = { clippy = { disallowed_types = \"deny\" } } }\n",
        // R4-58-P3-2: malformed [bad..section] header must not reset section_segs to root []
        "[workspace]\nmembers = [\"sample-tool\"]\n[bad..section]\nworkspace.lints.clippy.disallowed_types = \"deny\"\n",
    ] {
        fs::write(root.join("tools/Cargo.toml"), bad_toml).unwrap();
        let rep = run_phase3_check(root);
        assert!(
            !rep.tools_workspace_hygiene.passed
                && rep
                    .tools_workspace_hygiene
                    .violations
                    .iter()
                    .any(|v| v.contains("disallowed_types")),
            "R4-57/58: malformed TOML key/header must not satisfy hygiene:\n{bad_toml}\nviolations: {:?}",
            rep.tools_workspace_hygiene.violations
        );
    }

    // R2-57-P3-1 / R4-57-P3-1: single-line basic string with trailing `\` before `\n` must NOT merge next line
    fs::write(
        root.join("tools/Cargo.toml"),
        "[workspace]\nmembers = [\"sample-tool\"]\nbroken = \"abc\\\n[workspace.lints.clippy]\ndisallowed_types = \"deny\"\n",
    )
    .unwrap();
    let rep_bs = run_phase3_check(root);
    assert!(
        rep_bs.tools_workspace_hygiene.passed,
        "R2/R4-57-P3-1: trailing backslash in unterminated single-line string must not swallow next line `[workspace.lints.clippy]`: {:?}",
        rep_bs.tools_workspace_hygiene.violations
    );
}

#[test]
fn round59_malformed_toml_headers_and_empty_lhs_regressions() {
    // R8-59-P3-2: crate_inherits_workspace_lints & collect_crate_root_targets_with_statements
    // under tools_workspace_hygiene with malformed headers and empty LHS keys.
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    fs::create_dir_all(root.join("tools/member-a/src")).unwrap();
    fs::write(
        root.join("tools/Cargo.toml"),
        "[workspace]\nmembers = [\"member-a\"]\n\n[workspace.lints.clippy]\ndisallowed_types = \"deny\"\n",
    )
    .unwrap();
    fs::write(
        root.join("tools/clippy.toml"),
        "disallowed-types = [\n  { path = \"std::sync::Mutex\", reason = \"use parking_lot\" },\n]\n",
    )
    .unwrap();
    fs::write(
        root.join("tools/member-a/Cargo.toml"),
        "[package]\nname = \"member-a\"\nversion = \"1.2.0\"\nedition = \"2021\"\n\n[]\nlints.workspace = true\n[lints.workspace]\n= true\n",
    )
    .unwrap();
    fs::write(
        root.join("tools/member-a/src/lib.rs"),
        "#![forbid(unsafe_code)]\npub fn ok() {}\n",
    )
    .unwrap();
    let rep = run_phase3_check(root).tools_workspace_hygiene;
    assert!(
        !rep.passed
            && rep
                .violations
                .iter()
                .any(|v| v.contains("missing `[lints]` `workspace = true`")),
        "R8-59-P3-2: lints.workspace = true under [bad..section] must NOT satisfy inheritance: {:?}",
        rep.violations
    );

    // R4-59-P3-5: verify_workspace_msrv_and_members rejects malformed headers and empty LHS keys
    let msrv_tmp = TempDir::new().expect("tempdir");
    fs::create_dir_all(msrv_tmp.path().join("crates/m")).unwrap();
    fs::write(
        msrv_tmp.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/m\"]\n[workspace.package]\nrust-version = \"1.89\"\n",
    )
    .unwrap();
    fs::write(
        msrv_tmp.path().join("crates/m/Cargo.toml"),
        "[package]\n[]\nrust-version.workspace = true\n[package.rust-version.workspace]\n= true\n",
    )
    .unwrap();
    let msrv_res = xtask::verify_workspace_msrv_and_members(msrv_tmp.path(), "Cargo.toml");
    assert!(
        msrv_res.is_err(),
        "R4-59-P3-5: malformed [] header or empty LHS must not satisfy MSRV inheritance: {msrv_res:?}"
    );
}

#[test]
fn round60_toml_array_table_and_malformed_header_regressions() {
    // R4-60-P3-1: [[workspace]] and [[package]] array-of-tables headers must not be accepted as tables
    let ws_arr_tmp = TempDir::new().expect("tempdir");
    fs::create_dir_all(ws_arr_tmp.path().join("crates/m")).unwrap();
    fs::write(
        ws_arr_tmp.path().join("Cargo.toml"),
        "[[workspace]]\nmembers = [\"crates/m\"]\n[workspace.package]\nrust-version = \"1.89\"\n",
    )
    .unwrap();
    fs::write(
        ws_arr_tmp.path().join("crates/m/Cargo.toml"),
        "[package]\nname = \"m\"\nrust-version.workspace = true\n",
    )
    .unwrap();
    assert!(
        xtask::verify_workspace_msrv_and_members(ws_arr_tmp.path(), "Cargo.toml").is_err(),
        "R4-60-P3-1: [[workspace]] array-of-tables must be rejected"
    );

    let pkg_arr_tmp = TempDir::new().expect("tempdir");
    fs::create_dir_all(pkg_arr_tmp.path().join("crates/m")).unwrap();
    fs::write(
        pkg_arr_tmp.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/m\"]\n[workspace.package]\nrust-version = \"1.89\"\n",
    )
    .unwrap();
    fs::write(
        pkg_arr_tmp.path().join("crates/m/Cargo.toml"),
        "[[package]]\nname = \"m\"\nrust-version.workspace = true\n",
    )
    .unwrap();
    assert!(
        xtask::verify_workspace_msrv_and_members(pkg_arr_tmp.path(), "Cargo.toml").is_err(),
        "R4-60-P3-1: [[package]] array-of-tables must not satisfy MSRV inheritance"
    );

    // R4-60-P3-2: split_toml_key_path delegates to split_toml_key_segments (handles escaped quotes & rejects empty segments)
    assert_eq!(
        xtask::split_toml_key_path("a.\"b.c\".d"),
        vec!["a".to_string(), "b.c".to_string(), "d".to_string()]
    );
    assert!(
        xtask::split_toml_key_path("bad..section").is_empty(),
        "R4-60-P3-2: malformed dotted key path must return empty"
    );
}
