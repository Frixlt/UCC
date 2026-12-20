// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(unix)]

//! Integration tests for `ucc-desktop` launcher and process-termination behavior:
//! - R09: Preview tray fallback must fail rather than launching production `ucc-gui`.
//! - M-DESK-04: `ProcessTerminator` must handle empty target lists cleanly and reject invalid PIDs.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use ucc_desktop::activate_or_launch_gui;

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        static TEMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = TEMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("{prefix}_{}_{nanos}_{seq}", std::process::id()));
        fs::create_dir_all(&path).expect("failed to create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct EnvVarGuard {
    key: &'static str,
    prev: Option<OsString>,
}

impl EnvVarGuard {
    fn set(key: &'static str, value: impl AsRef<OsStr>) -> Self {
        let prev = std::env::var_os(key);
        std::env::set_var(key, value);
        Self { key, prev }
    }

    fn remove(key: &'static str) -> Self {
        let prev = std::env::var_os(key);
        std::env::remove_var(key);
        Self { key, prev }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        match &self.prev {
            Some(v) => std::env::set_var(self.key, v),
            None => std::env::remove_var(self.key),
        }
    }
}

/// R09: When preview tray activation falls back from D-Bus (`preview = true`) and no preview
/// binary is configured, it must return an error rather than launching production `ucc-gui`.
#[tokio::test]
async fn r09_preview_tray_fallback_must_not_launch_production_gui_and_reaps_children() {
    let _env_lock = ENV_LOCK.lock().await;
    let tmp = TempDirGuard::new("ucc_repro_r09");
    let marker = tmp.path().join("production_launched.marker");
    let fake_gui = tmp.path().join("ucc-gui");

    let script = format!(
        "#!/bin/sh\n\
         is_preview=0\n\
         if [ \"${{UCC_READ_ONLY_PREVIEW:-0}}\" = \"1\" ] || [ \"${{UCC_READ_ONLY_PREVIEW:-}}\" = \"true\" ]; then\n\
             is_preview=1\n\
         fi\n\
         for arg in \"$@\"; do\n\
             case \"$arg\" in\n\
                 *preview*) is_preview=1 ;;\n\
             esac\n\
         done\n\
         if [ \"$is_preview\" -eq 0 ]; then\n\
             echo \"$*\" > \"{}\"\n\
         fi\n\
         exit 0\n",
        marker.display()
    );
    fs::write(&fake_gui, script).expect("write fake ucc-gui");
    fs::set_permissions(&fake_gui, fs::Permissions::from_mode(0o755)).expect("chmod fake ucc-gui");

    struct PrivateBusGuard(std::process::Child);
    impl Drop for PrivateBusGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let mut bus_guard = PrivateBusGuard(
        std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn private dbus-daemon"),
    );
    let stdout = bus_guard.0.stdout.take().unwrap();
    let addr = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::task::spawn_blocking(move || {
            let mut addr = String::new();
            std::io::BufRead::read_line(&mut std::io::BufReader::new(stdout), &mut addr)
                .expect("read dbus address");
            addr
        }),
    )
    .await
    .expect("timed out reading dbus address")
    .expect("dbus address reader panicked");
    let addr = addr.trim().to_string();

    let _read_only_env = EnvVarGuard::remove("UCC_READ_ONLY_PREVIEW");
    let _preview_bin_env = EnvVarGuard::remove("UCC_GUI_PREVIEW_BIN");
    let _gui_env = EnvVarGuard::set("UCC_GUI_BIN", &fake_gui);
    let _path_env = EnvVarGuard::set("PATH", fake_gui.parent().unwrap());
    let _bus_env = EnvVarGuard::set("DBUS_SESSION_BUS_ADDRESS", &addr);

    // Live session bus has no com.uniwill.UccGuiPreview owner -> triggers ServiceUnknown
    // fallback path, which MUST refuse to launch production UCC_GUI_BIN.
    let res = activate_or_launch_gui(None, true).await;
    assert!(
        res.is_err(),
        "R09: preview activation must fail rather than launching production ucc-gui"
    );
    assert!(
        !marker.exists(),
        "R09: activate_or_launch_gui(None, true) launched production ucc-gui without preview mode"
    );
}

/// M-DESK-04: Behavioral check that `ProcessTerminator` handles an empty target list cleanly
/// and rejects an invalid negative PID with an error without terminating anything.
#[tokio::test]
async fn m_desk_04_pidfd_terminator_handles_empty_and_invalid_targets() {
    let _env_lock = ENV_LOCK.lock().await;
    let _read_only_env = EnvVarGuard::remove("UCC_READ_ONLY_PREVIEW");
    let terminator = ucc_desktop::ProcessTerminator::new(ucc_desktop::SessionPaths::default())
        .with_timeouts(
            std::time::Duration::from_millis(50),
            std::time::Duration::from_millis(50),
        );
    let empty_report = terminator.terminate(&[]).await;
    assert_eq!(empty_report.terminated, 0);
    assert!(empty_report.errors.is_empty());

    // Invalid negative PID must fail cleanly without panicking.
    let bad_target = ucc_desktop::TerminationTarget {
        pid: -1,
        start_time: 0,
    };
    let bad_report = terminator.terminate(&[bad_target]).await;
    assert_eq!(bad_report.terminated, 0);
    assert_eq!(bad_report.errors.len(), 1);
}
