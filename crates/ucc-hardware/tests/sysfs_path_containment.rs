// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(target_os = "linux")]
use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{Mutex, MutexGuard};
use ucc_hardware::SysfsRoot;

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct ScopedEnv {
    _guard: MutexGuard<'static, ()>,
    saved: Vec<(&'static str, Option<OsString>)>,
}
impl ScopedEnv {
    fn new(keys: &[&'static str]) -> Self {
        let guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = keys.iter().map(|&k| (k, std::env::var_os(k))).collect();
        Self {
            _guard: guard,
            saved,
        }
    }
}
impl Drop for ScopedEnv {
    fn drop(&mut self) {
        for (key, prev) in &self.saved {
            match prev {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
    }
}

#[test]
fn contained_write_survives_symlink_swap_after_validation() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    fs::create_dir(&root).unwrap();
    let target = root.join("node");
    let outside = dir.path().join("outside");
    fs::write(&target, "old").unwrap();
    fs::write(&outside, "unchanged").unwrap();

    // Check if open-swap preload is active
    let shim_active = {
        let probe = dir.path().join("shim_probe");
        fs::write(&probe, "probe").unwrap();
        let _env = ScopedEnv::new(&["UCC_AUDIT_SWAP_TARGET", "UCC_AUDIT_SWAP_DESTINATION"]);
        std::env::set_var("UCC_AUDIT_SWAP_TARGET", &probe);
        std::env::set_var("UCC_AUDIT_SWAP_DESTINATION", &outside);
        let _ = std::fs::OpenOptions::new().write(true).open(&probe);
        drop(_env);
        fs::symlink_metadata(&probe)
            .map(|m| m.is_symlink())
            .unwrap_or(false)
    };

    if !shim_active {
        assert!(
            std::env::var_os("UCC_VERIFY_3F4_REEXEC").is_none(),
            "open-swap.so LD_PRELOAD shim failed to activate in re-execed child process"
        );
        let shim_src = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../stand-fixtures/open-swap.c")
            .canonicalize()
            .expect("stand-fixtures/open-swap.c must exist");
        let shim_so = dir.path().join("open-swap.so");
        let compile = Command::new("cc")
            .args(["-shared", "-fPIC", "-O2"])
            .arg(&shim_src)
            .arg("-o")
            .arg(&shim_so)
            .arg("-ldl")
            .output()
            .expect("cc must be available to compile open-swap.c");
        assert!(
            compile.status.success(),
            "compiling open-swap.c failed: {}",
            String::from_utf8_lossy(&compile.stderr)
        );
        let exe = std::env::current_exe().expect("locate current test executable");
        let child = Command::new(&exe)
            .args([
                "--exact",
                "contained_write_survives_symlink_swap_after_validation",
                "--nocapture",
            ])
            .env("LD_PRELOAD", &shim_so)
            .env("UCC_VERIFY_3F4_REEXEC", "1")
            .output()
            .expect("re-exec sysfs_path_containment with LD_PRELOAD");
        let stdout = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && stdout.contains("1 passed"),
            "LD_PRELOAD sysfs_path_containment child did not pass 1 test:\nstdout: {stdout}\nstderr: {}",
            String::from_utf8_lossy(&child.stderr)
        );
        return;
    }

    let _env = ScopedEnv::new(&["UCC_AUDIT_SWAP_TARGET", "UCC_AUDIT_SWAP_DESTINATION"]);
    std::env::set_var("UCC_AUDIT_SWAP_TARGET", &target);
    std::env::set_var("UCC_AUDIT_SWAP_DESTINATION", &outside);
    let result = SysfsRoot::custom(root).write_string("/node", "changed");
    drop(_env);
    assert!(
        fs::symlink_metadata(target).unwrap().is_symlink(),
        "the audit shim must swap the node"
    );
    assert!(
        result.is_err(),
        "write_string must return Err when target is swapped to a symlink: {result:?}"
    );
    assert_eq!(
        fs::read_to_string(outside).unwrap(),
        "unchanged",
        "{result:?}"
    );
}

#[test]
fn exists_rejects_symlinks_and_accepts_regular_files_and_dirs() {
    let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let root_dir = dir.path().join("root");
    fs::create_dir(&root_dir).unwrap();

    let regular_file = root_dir.join("regular_node");
    fs::write(&regular_file, "ok").unwrap();
    let subdir = root_dir.join("subdir");
    fs::create_dir(&subdir).unwrap();

    let internal_link = root_dir.join("internal_symlink");
    std::os::unix::fs::symlink(&regular_file, &internal_link).unwrap();

    let external_link = root_dir.join("external_passwd_symlink");
    std::os::unix::fs::symlink("/etc/passwd", &external_link).unwrap();

    let dangling_outside_target = dir.path().join("nonexistent_outside_target");
    let dangling_link = root_dir.join("dangling_outside_symlink");
    std::os::unix::fs::symlink(&dangling_outside_target, &dangling_link).unwrap();

    let sysfs = SysfsRoot::custom(&root_dir);

    assert!(
        sysfs.exists("/regular_node"),
        "exists must return true for a regular file inside root"
    );
    assert!(
        sysfs.exists("/subdir"),
        "exists must return true for a regular directory inside root"
    );
    assert!(
        !sysfs.exists("/internal_symlink"),
        "exists must return false for an internal symlink"
    );
    assert!(
        !sysfs.exists("/external_passwd_symlink"),
        "exists must return false for an external symlink (/etc/passwd)"
    );
    assert!(
        !sysfs.exists("/dangling_outside_symlink"),
        "exists must return false for a dangling symlink pointing outside root"
    );
}

#[test]
fn production_exists_rejects_escapes_and_custom_root_enforces_containment() {
    let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let prod = SysfsRoot::production();

    // Production SysfsRoot must deterministically reject paths outside /sys and /proc
    // without depending on host /sys or /proc topology.
    for outside in [
        "/etc/passwd",
        "/etc",
        "/tmp",
        "/sys/../etc/passwd",
        "/proc/../etc/passwd",
    ] {
        assert!(
            !prod.exists(outside),
            "production SysfsRoot::exists must reject path outside /sys and /proc: {outside}"
        );
    }

    // Deterministic TempDir fixture verifying containment of valid files vs. symlink escapes.
    let dir = tempfile::tempdir().unwrap();
    let sys_net = dir.path().join("sys/class/net");
    fs::create_dir_all(&sys_net).unwrap();
    let real_file = sys_net.join("operstate");
    fs::write(&real_file, "up\n").unwrap();
    let internal_link = sys_net.join("lo");
    std::os::unix::fs::symlink(&real_file, &internal_link).unwrap();
    let escape_link = sys_net.join("escape");
    std::os::unix::fs::symlink("/etc/passwd", &escape_link).unwrap();

    let custom = SysfsRoot::custom(dir.path());
    assert!(
        custom.exists("/sys/class/net/operstate"),
        "custom SysfsRoot::exists must allow regular file inside root"
    );
    assert!(
        !custom.exists("/sys/class/net/lo"),
        "custom SysfsRoot::exists must reject symlinks in custom root"
    );
    assert!(
        !custom.exists("/sys/class/net/escape"),
        "custom SysfsRoot::exists must reject escape symlinks pointing outside root"
    );
    assert!(
        !custom.exists("/sys/class/net/../../../../etc/passwd"),
        "custom SysfsRoot::exists must reject '..' traversal escapes"
    );
}

#[test]
fn w5_11_custom_root_aliases_resolving_to_slash_are_marked_production() {
    let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let link_to_root = dir.path().join("root_link");
    std::os::unix::fs::symlink("/", &link_to_root).unwrap();

    for alias in [Path::new("/."), Path::new("//"), link_to_root.as_path()] {
        let sysfs = SysfsRoot::custom(alias);
        assert!(
            sysfs.is_production(),
            "SysfsRoot::custom({}) must detect canonical '/' as production",
            alias.display()
        );
        assert!(
            !sysfs.exists("/etc/passwd"),
            "production alias {} must reject paths outside /sys and /proc",
            alias.display()
        );
    }

    let custom_dir = dir.path().join("custom");
    fs::create_dir(&custom_dir).unwrap();
    assert!(!SysfsRoot::custom(&custom_dir).is_production());
}

#[test]
fn w8_04_sysfs_resolve_rejects_dangling_symlink_in_custom_root() {
    let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let custom_root = dir.path().join("sandbox");
    fs::create_dir(&custom_root).unwrap();

    let outside_missing = dir.path().join("outside_missing_file");
    let outside_missing_dir = dir.path().join("outside_missing_dir");
    std::os::unix::fs::symlink(&outside_missing, custom_root.join("dangling_leaf")).unwrap();
    std::os::unix::fs::symlink(&outside_missing_dir, custom_root.join("dangling_dir")).unwrap();

    let sysfs = SysfsRoot::custom(&custom_root);
    assert!(
        matches!(
            sysfs.resolve("/dangling_leaf"),
            Err(ucc_hardware::sysfs::SysfsError::UnsafePath(_))
        ),
        "SysfsRoot::resolve must reject dangling symlink leaf in custom root"
    );
    assert!(
        matches!(
            sysfs.resolve("/dangling_dir/nested_file"),
            Err(ucc_hardware::sysfs::SysfsError::UnsafePath(_))
        ),
        "SysfsRoot::resolve must reject dangling symlink intermediate directory in custom root"
    );
}
