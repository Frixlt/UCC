// SPDX-License-Identifier: GPL-3.0-or-later

//! Behavioral security & invariant tests for `ucc-desktop` public APIs.

use ksni::Tray;
use tokio::sync::mpsc;
use ucc_desktop::{find_gui_binary, ProcessTerminator, SessionPaths, SessionReader, UccTray};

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
    let reader = SessionReader::new(SessionPaths::default());
    // Must never panic or wake sleeping NVIDIA GPUs (reads sysfs/proc only).
    let snap = reader.snapshot(false);
    assert!(!snap.gpu_state.is_empty());
    assert!(!snap.processes_sampled);
    assert!(snap.processes.is_empty());
}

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
    struct TempDirGuard(std::path::PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let terminator = ProcessTerminator::new(SessionPaths::default());
    let report = terminator.terminate(&[]).await;
    assert_eq!(report.terminated, 0);
    assert!(report.errors.is_empty());

    let fake_dir = std::env::temp_dir().join(format!("ucc-tray-sec-{}", std::process::id()));
    std::fs::create_dir_all(&fake_dir).expect("create temp dir for fake gui binary");
    let _dir_guard = TempDirGuard(fake_dir.clone());
    let non_exec_fake = fake_dir.join("ucc-gui");
    std::fs::write(&non_exec_fake, b"#!/bin/sh\n").expect("write non-exec fake binary");
    std::fs::set_permissions(&non_exec_fake, std::fs::Permissions::from_mode(0o644))
        .expect("chmod 0644 on fake binary");

    let mut path_entries = vec![std::path::PathBuf::from("relative-fake-bin"), fake_dir];
    if let Some(existing) = std::env::var_os("PATH") {
        path_entries.extend(std::env::split_paths(&existing));
    }
    let joined_path = std::env::join_paths(path_entries).expect("join PATH entries");
    let _path_guard = EnvGuard::set("PATH", &joined_path);
    let _bin_guard = EnvGuard::remove("UCC_GUI_BIN");

    if let Some(found) = find_gui_binary() {
        assert!(
            found.is_absolute(),
            "find_gui_binary must return an absolute path, got {found:?}"
        );
        let meta = std::fs::metadata(&found)
            .unwrap_or_else(|e| panic!("found GUI binary {found:?} must exist: {e}"));
        assert!(
            meta.is_file(),
            "find_gui_binary must return a regular file, got {found:?}"
        );
        assert!(
            meta.permissions().mode() & 0o111 != 0,
            "find_gui_binary must return an executable file, got {found:?}"
        );
        assert_eq!(
            found.file_name().and_then(|n| n.to_str()),
            Some("ucc-gui"),
            "find_gui_binary must resolve to an executable named 'ucc-gui', got {found:?}"
        );
        assert_ne!(
            found, non_exec_fake,
            "find_gui_binary must ignore non-executable fake binary in PATH"
        );
    }
}
