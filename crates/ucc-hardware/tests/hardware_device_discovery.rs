// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(target_os = "linux")]
use libloading::Library;
use std::process::Command;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Barrier, Mutex, OnceLock},
};
use ucc_hardware::{set_uniwill_tdp, MockHardwareIo, NvidiaPowerGuard, NvmlWrapper, SysfsRoot};

fn write_cached_so(dst: &Path, bytes: &[u8]) {
    std::fs::write(dst, bytes).expect("failed to write cached mock .so");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dst, std::fs::Permissions::from_mode(0o755))
            .expect("failed to set executable permissions on mock .so");
    }
}

static TEST_MUTEX: Mutex<()> = Mutex::new(());
static STAND_NVML_SO: OnceLock<Vec<u8>> = OnceLock::new();
static OPEN_ANCESTOR_SO: OnceLock<Vec<u8>> = OnceLock::new();

fn compile_stand_nvml(dir: &Path) -> PathBuf {
    let cached_bytes = STAND_NVML_SO.get_or_init(|| {
        let cache_dir = tempfile::tempdir().unwrap();
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let src = manifest_dir.join("../../stand-fixtures/nvml.c");
        let so_path = cache_dir.path().join("libnvidia-ml.so.1");
        let status = Command::new("cc")
            .args(["-shared", "-fPIC"])
            .arg(&src)
            .arg("-o")
            .arg(&so_path)
            .status()
            .expect("cc must be available");
        assert!(status.success(), "failed to compile stand-fixtures/nvml.c");
        std::fs::read(&so_path).expect("failed to read compiled mock .so")
    });
    let so_path = dir.join("libnvidia-ml.so.1");
    write_cached_so(&so_path, cached_bytes);
    so_path
}

fn compile_open_ancestor(dir: &Path) -> PathBuf {
    let cached_bytes = OPEN_ANCESTOR_SO.get_or_init(|| {
        let cache_dir = tempfile::tempdir().unwrap();
        let src =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../extra-fixtures/open-ancestor.c");
        let so_path = cache_dir.path().join("open-ancestor.so");
        let cc_status = Command::new("cc")
            .args(["-shared", "-fPIC"])
            .arg(&src)
            .args(["-ldl", "-o"])
            .arg(&so_path)
            .status()
            .expect("cc must be available");
        assert!(cc_status.success(), "failed to compile open-ancestor.c");
        std::fs::read(&so_path).expect("failed to read compiled mock .so")
    });
    let so_path = dir.join("open-ancestor.so");
    write_cached_so(&so_path, cached_bytes);
    so_path
}

fn gpu(root: &Path, id: &str, status: &str) -> std::path::PathBuf {
    let dev = root.join(id);
    fs::create_dir_all(dev.join("power")).unwrap();
    fs::write(dev.join("vendor"), "0x10de").unwrap();
    fs::write(dev.join("class"), "0x030000").unwrap();
    let node = dev.join("power/runtime_status");
    fs::write(&node, status).unwrap();
    node
}

struct EnvGuard {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl EnvGuard {
    fn set(pairs: &[(&'static str, std::ffi::OsString)]) -> Self {
        let mut saved = Vec::with_capacity(pairs.len());
        for (k, v) in pairs {
            saved.push((*k, std::env::var_os(k)));
            std::env::set_var(k, v);
        }
        Self { saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, prev) in self.saved.iter().rev() {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }
}

#[test]
fn nvml_index_order_is_not_an_environment_override() {
    let _lock = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let lib_dir = tempfile::tempdir().unwrap();
    let so_path = compile_stand_nvml(lib_dir.path());
    let lib = unsafe { Library::new(&so_path).unwrap() };
    let count = unsafe {
        lib.get::<unsafe extern "C" fn() -> u32>(b"nvmlAuditSleepingProbes")
            .unwrap()
    };
    let dir = tempfile::tempdir().unwrap();
    gpu(dir.path(), "0000:02:00.0", "active");
    gpu(dir.path(), "0000:03:00.0", "suspended");
    // Only the fake driver knows its actual device order.
    assert!(std::env::var_os("UCC_AUDIT_REVERSED_NVML_INDEX").is_none());
    let _env = EnvGuard::set(&[("UCC_E1_FIXTURE_REVERSED_ORDER", "1".into())]);
    let wrapper =
        unsafe { NvmlWrapper::with_library_path(NvidiaPowerGuard::new(dir.path()), &so_path) }
            .unwrap();
    let _ = wrapper.get_telemetry(0);
    drop(_env);
    assert_eq!(unsafe { count() }, 0, "handle requested for suspended BDF");
}

#[test]
fn concurrent_first_queries_leave_no_nvml_initialization_reference() {
    let _lock = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let lib_dir = tempfile::tempdir().unwrap();
    let so_path = compile_stand_nvml(lib_dir.path());
    let lib = unsafe { Library::new(&so_path).unwrap() };
    let refs = unsafe {
        lib.get::<unsafe extern "C" fn() -> u32>(b"nvmlAuditRefCount")
            .unwrap()
    };
    let dir = tempfile::tempdir().unwrap();
    let status = gpu(dir.path(), "0000:02:00.0", "suspended");
    let wrapper = Arc::new(
        unsafe { NvmlWrapper::with_library_path(NvidiaPowerGuard::new(dir.path()), &so_path) }
            .unwrap(),
    );
    fs::write(status, "active").unwrap();
    let _env = EnvGuard::set(&[("UCC_E1_FIXTURE_SLOW_INIT", "1".into())]);
    let gate = Arc::new(Barrier::new(3));
    let threads: Vec<_> = (0..2)
        .map(|_| {
            let worker = wrapper.clone();
            let gate = gate.clone();
            std::thread::spawn(move || {
                gate.wait();
                worker.get_telemetry(0).unwrap().temperature_c
            })
        })
        .collect();
    gate.wait();
    for thread in threads {
        assert_eq!(thread.join().unwrap(), 42);
    }
    drop(_env);
    drop(wrapper);
    assert_eq!(
        unsafe { refs() },
        0,
        "concurrent init left an unmatched reference"
    );
}

#[test]
fn caller_tdp_range_does_not_bypass_unavailable_hardware_limits() {
    let _lock = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let hw = MockHardwareIo::new();
    let result = set_uniwill_tdp(&hw, 0, 500, Some((1, 500)));
    assert!(
        result.is_err() && hw.journal().is_empty(),
        "{result:?}, {:?}",
        hw.journal()
    );
}

#[test]
fn ancestor_replacement_cannot_truncate_an_external_file() {
    let _lock = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    if std::env::var_os("UCC_PRELOAD_CHILD").is_none() {
        let preload_dir = tempfile::tempdir().unwrap();
        let so_path = compile_open_ancestor(preload_dir.path());

        let exe = std::env::current_exe().unwrap();
        let out = Command::new(exe)
            .env_remove("UCC_E1_FIXTURE_REVERSED_ORDER")
            .env_remove("UCC_E1_FIXTURE_SLOW_INIT")
            .env("LD_PRELOAD", &so_path)
            .env("UCC_PRELOAD_CHILD", "1")
            .args([
                "--exact",
                "ancestor_replacement_cannot_truncate_an_external_file",
                "--nocapture",
            ])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "preload child did not pass 1 test for ancestor_replacement_cannot_truncate_an_external_file:\nstdout: {stdout}\nstderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    let parent = root.join("sub");
    fs::create_dir_all(&parent).unwrap();
    fs::write(parent.join("node"), "inside").unwrap();
    let outside = dir.path().join("outside");
    fs::create_dir(&outside).unwrap();
    let external_file = outside.join("node");
    fs::write(&external_file, "must survive").unwrap();
    let _env = EnvGuard::set(&[
        ("UCC_E1_SWAP_ANCESTOR", parent.as_os_str().to_os_string()),
        (
            "UCC_E1_SWAP_OPEN_PATH",
            parent.join("node").into_os_string(),
        ),
        (
            "UCC_E1_SWAP_DESTINATION",
            outside.as_os_str().to_os_string(),
        ),
    ]);
    let result = SysfsRoot::custom(root).write_string("/sub/node", "changed");
    drop(_env);
    assert!(
        fs::symlink_metadata(&parent)
            .map(|m| m.is_symlink())
            .unwrap_or(false),
        "LD_PRELOAD open-ancestor fixture must swap parent to a symlink"
    );
    assert!(
        result.is_err(),
        "swapped symlink write must be rejected: {result:?}"
    );
    assert_eq!(
        fs::read_to_string(external_file).unwrap(),
        "must survive",
        "result={result:?}"
    );
}
