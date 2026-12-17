// SPDX-License-Identifier: GPL-3.0-or-later

//! Behavioral security & invariant tests for `ucc-desktop` public APIs.

use ksni::Tray;
use tokio::sync::mpsc;
#[cfg(unix)]
use ucc_desktop::{find_gui_binary, ProcessTerminator};
use ucc_desktop::{SessionPaths, SessionReader, UccTray};

static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct TempDirGuard(std::path::PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn t_desk_01_tray_preview_and_production_ids_are_isolated() {
    let (tx, _rx) = mpsc::channel(4);
    let prod = UccTray::new_bounded(vec!["Balanced".into()], 0, tx.clone());
    assert_eq!(prod.id(), UccTray::TRAY_ID);
    assert!(!prod.menu().is_empty());

    let preview = UccTray::new_bounded(vec!["Balanced".into()], 0, tx).with_preview(true);
    assert_eq!(preview.id(), UccTray::TRAY_PREVIEW_ID);
    assert_eq!(preview.title(), "ucc-rusted");
}

#[test]
fn t_desk_02_session_reader_d3cold_safe_snapshot() {
    let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = std::env::temp_dir().join(format!("ucc-tray-sec-session-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let supplies_dir = root.join("power_supply");
    let pci_dir = root.join("pci");
    let proc_dir = root.join("proc");
    let gpu_power_dir = pci_dir.join("0000:01:00.0").join("power");

    let _dir_guard = TempDirGuard(root);
    std::fs::create_dir_all(&supplies_dir).expect("create fake power_supply dir");
    std::fs::create_dir_all(&gpu_power_dir).expect("create fake PCI GPU power dir");
    std::fs::create_dir_all(&proc_dir).expect("create fake proc dir");

    let gpu_dir = pci_dir.join("0000:01:00.0");
    std::fs::write(gpu_dir.join("vendor"), "0x10de\n").expect("write fake NVIDIA vendor");
    std::fs::write(gpu_dir.join("class"), "0x030000\n").expect("write fake VGA class");
    std::fs::write(gpu_power_dir.join("runtime_status"), "suspended\n")
        .expect("write fake suspended runtime_status");

    let reader = SessionReader::new(SessionPaths {
        supplies: supplies_dir,
        pci: pci_dir,
        proc: proc_dir,
        nvidia_prefix: "/dev/nvidia".to_string(),
    });
    // Must never panic or wake sleeping NVIDIA GPUs (reads isolated sysfs/proc only).
    let snap = reader.snapshot(false);
    assert_eq!(snap.gpu_state, "suspended");
    assert!(!snap.processes_sampled);
    assert!(snap.processes.is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn t_desk_03_pidfd_terminator_and_launcher_handle_edge_cases() {
    use std::ffi::OsString;
    use std::os::unix::fs::PermissionsExt;

    struct EnvGuard {
        key: &'static str,
        prev: Option<OsString>,
    }
    impl EnvGuard {
        fn set(key: &'static str, val: &std::ffi::OsStr) -> Self {
            let prev = std::env::var_os(key);
            std::env::set_var(key, val);
            Self { key, prev }
        }
        fn remove(key: &'static str) -> Self {
            let prev = std::env::var_os(key);
            std::env::remove_var(key);
            Self { key, prev }
        }
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }
    struct CwdGuard(std::path::PathBuf);
    impl CwdGuard {
        fn enter(dir: &std::path::Path) -> Self {
            let prev = std::env::current_dir().expect("read current_dir");
            std::env::set_current_dir(dir).expect("enter temp dir");
            Self(prev)
        }
    }
    impl Drop for CwdGuard {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.0);
        }
    }

    let terminator = ProcessTerminator::new(SessionPaths::default());
    let report = terminator.terminate(&[]).await;
    assert_eq!(report.terminated, 0);
    assert!(report.errors.is_empty());

    let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let base_dir = std::env::temp_dir().join(format!("ucc-tray-sec-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base_dir);
    let rel_bin_dir = base_dir.join("relative-fake-bin");
    let non_exec_dir = base_dir.join("non-exec-bin");
    let valid_exec_dir = base_dir.join("valid-exec-bin");
    let _dir_guard = TempDirGuard(base_dir.clone());
    std::fs::create_dir_all(&rel_bin_dir).expect("create relative fake bin dir");
    std::fs::create_dir_all(&non_exec_dir).expect("create non-exec fake bin dir");
    std::fs::create_dir_all(&valid_exec_dir).expect("create valid exec fake bin dir");

    let rel_exec = rel_bin_dir.join("ucc-gui");
    std::fs::write(&rel_exec, b"#!/bin/sh\nexit 0\n").expect("write relative fake binary");
    std::fs::set_permissions(&rel_exec, std::fs::Permissions::from_mode(0o755))
        .expect("chmod 0755 on relative fake binary");

    let non_exec_fake = non_exec_dir.join("ucc-gui");
    std::fs::write(&non_exec_fake, b"#!/bin/sh\nexit 0\n").expect("write non-exec fake binary");
    std::fs::set_permissions(&non_exec_fake, std::fs::Permissions::from_mode(0o644))
        .expect("chmod 0644 on non-exec fake binary");

    let valid_exec = valid_exec_dir.join("ucc-gui");
    std::fs::write(&valid_exec, b"#!/bin/sh\nexit 0\n").expect("write valid fake binary");
    std::fs::set_permissions(&valid_exec, std::fs::Permissions::from_mode(0o755))
        .expect("chmod 0755 on valid fake binary");

    let _cwd_guard = CwdGuard::enter(&base_dir);
    let path_entries = vec![
        std::path::PathBuf::from("relative-fake-bin"),
        non_exec_dir,
        valid_exec_dir,
    ];
    let joined_path = std::env::join_paths(path_entries).expect("join PATH entries");
    let _path_guard = EnvGuard::set("PATH", &joined_path);
    let _bin_guard = EnvGuard::remove("UCC_GUI_BIN");

    assert_eq!(find_gui_binary(), Some(valid_exec));
}
