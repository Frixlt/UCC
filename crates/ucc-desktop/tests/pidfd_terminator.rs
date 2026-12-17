// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(unix)]

//! Behavioral tests for `ProcessTerminator`:
//! - Blocks termination when `UCC_READ_ONLY_PREVIEW=1`.
//! - Escalates `SIGTERM` -> `SIGKILL` when a target child ignores `SIGTERM`.

use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use ucc_desktop::{ProcessTerminator, SessionPaths, SessionReader, TerminationTarget};

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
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
    fn set(key: &'static str, value: &str) -> Self {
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

struct ChildGuard {
    child: Child,
}

impl ChildGuard {
    async fn spawn_ignoring_sigterm(fake_nvidia_device: &Path) -> Self {
        let mut guard = Self {
            child: Command::new("/bin/sh")
                .args([
                    "-c",
                    "exec 3< \"$1\"; trap '' TERM; printf 'READY\\n'; read -r _",
                    "_",
                    fake_nvidia_device
                        .to_str()
                        .expect("temp path must be valid UTF-8"),
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("failed to spawn /bin/sh child"),
        };

        let stdout = guard
            .child
            .stdout
            .take()
            .expect("child stdout must be piped");
        let line = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::task::spawn_blocking(move || {
                let mut reader = BufReader::new(stdout);
                let mut line = String::new();
                reader
                    .read_line(&mut line)
                    .expect("failed waiting for child READY signal");
                line
            }),
        )
        .await
        .expect("timed out waiting for child READY signal")
        .expect("child READY signal reader panicked");
        assert_eq!(line.trim(), "READY", "child did not reach READY state");
        guard
    }

    fn pid(&self) -> i64 {
        i64::from(self.child.id())
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test]
async fn blocks_termination_when_read_only_preview_enabled() {
    let _env_lock = ENV_LOCK.lock().await;
    let _preview_guard = EnvVarGuard::set("UCC_READ_ONLY_PREVIEW", "1");

    let tmp = TempDirGuard::new("ucc-pidfd-preview");
    let fake_dev = tmp.path().join("fake_nvidia0");
    fs::write(&fake_dev, b"").expect("create fake nvidia device file");

    let mut guard = ChildGuard::spawn_ignoring_sigterm(&fake_dev).await;
    let pid = guard.pid();

    let paths = SessionPaths {
        proc: PathBuf::from("/proc"),
        nvidia_prefix: tmp
            .path()
            .join("fake_nvidia")
            .to_string_lossy()
            .into_owned(),
        ..SessionPaths::default()
    };
    let reader = SessionReader::new(paths.clone());
    let ident = reader
        .process_identity(pid)
        .expect("child process identity must be readable");
    assert!(
        reader.holds_nvidia_device(pid),
        "child must hold open fd to fake_nvidia0"
    );

    let terminator = ProcessTerminator::new(paths)
        .with_timeouts(Duration::from_millis(150), Duration::from_millis(200));
    let report = terminator
        .terminate(&[TerminationTarget {
            pid: ident.pid,
            start_time: ident.start_time,
        }])
        .await;

    assert_eq!(report.terminated, 0);
    assert_eq!(report.killed, 0);
    assert_eq!(report.errors.len(), 1);
    assert!(
        report.errors[0].contains("read-only preview"),
        "unexpected error message: {:?}",
        report.errors
    );
    assert!(
        guard.child.try_wait().expect("try_wait child").is_none(),
        "child process must remain alive when termination is blocked by preview mode"
    );
}

#[tokio::test]
async fn escalates_sigterm_to_sigkill_for_child_ignoring_sigterm() {
    let _env_lock = ENV_LOCK.lock().await;
    let _preview_guard = EnvVarGuard::remove("UCC_READ_ONLY_PREVIEW");

    let tmp = TempDirGuard::new("ucc-pidfd-escalate");
    let fake_dev = tmp.path().join("fake_nvidia0");
    fs::write(&fake_dev, b"").expect("create fake nvidia device file");

    let mut guard = ChildGuard::spawn_ignoring_sigterm(&fake_dev).await;
    let pid = guard.pid();

    let paths = SessionPaths {
        proc: PathBuf::from("/proc"),
        nvidia_prefix: tmp
            .path()
            .join("fake_nvidia")
            .to_string_lossy()
            .into_owned(),
        ..SessionPaths::default()
    };
    let reader = SessionReader::new(paths.clone());
    let ident = reader
        .process_identity(pid)
        .expect("child process identity must be readable");
    assert!(
        reader.holds_nvidia_device(pid),
        "child must hold open fd to fake_nvidia0"
    );

    let terminator = ProcessTerminator::new(paths)
        .with_timeouts(Duration::from_millis(200), Duration::from_secs(1));
    let report = terminator
        .terminate(&[TerminationTarget {
            pid: ident.pid,
            start_time: ident.start_time,
        }])
        .await;

    assert_eq!(report.terminated, 0);
    assert_eq!(report.killed, 1);
    assert!(
        report.errors.is_empty(),
        "expected clean SIGKILL escalation without errors, got {:?}",
        report.errors
    );

    let status = wait_child_status_async(&mut guard.child, Duration::from_secs(10))
        .await
        .expect("wait for killed child");
    assert_eq!(
        status.signal(),
        Some(nix::libc::SIGKILL),
        "child ignoring SIGTERM must be terminated via SIGKILL escalation"
    );
}

async fn wait_child_status_async(
    child: &mut std::process::Child,
    timeout: std::time::Duration,
) -> std::io::Result<std::process::ExitStatus> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if tokio::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "child wait timed out",
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}
