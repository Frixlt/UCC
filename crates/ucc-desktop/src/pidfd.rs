// SPDX-License-Identifier: GPL-3.0-or-later

//! Race-free GPU process terminator using Linux `pidfd_open` + `startTime` verification.

use crate::telemetry::{SessionPaths, SessionReader};
#[cfg(target_os = "linux")]
use std::collections::HashSet;
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
#[cfg(target_os = "linux")]
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::Duration;
#[cfg(target_os = "linux")]
use std::time::Instant;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminationTarget {
    pub pid: i64,
    pub start_time: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TerminationReport {
    pub terminated: usize,
    pub killed: usize,
    pub errors: Vec<String>,
}

#[cfg(target_os = "linux")]
struct OpenTarget {
    pid: i64,
    fd: OwnedFd,
    killed: bool,
    done: bool,
}

#[cfg(target_os = "linux")]
struct WorkerState {
    open_targets: Vec<OpenTarget>,
    drained: bool,
    terminated: usize,
    errors: Vec<String>,
}

#[cfg(target_os = "linux")]
impl WorkerState {
    fn with_capacity(cap: usize) -> Self {
        Self {
            open_targets: Vec::with_capacity(cap),
            drained: false,
            terminated: 0,
            errors: Vec::new(),
        }
    }
}

const MAX_TERMINATION_TIMEOUT: Duration = Duration::from_secs(3600);

#[cfg(target_os = "linux")]
fn safe_deadline(now: Instant, timeout: Duration) -> Instant {
    now.checked_add(timeout.min(MAX_TERMINATION_TIMEOUT))
        .unwrap_or(now)
}

pub struct ProcessTerminator {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    reader: SessionReader,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    escalation: Duration,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    deadline: Duration,
}

impl ProcessTerminator {
    pub fn new(paths: SessionPaths) -> Self {
        Self {
            reader: SessionReader::new(paths),
            escalation: Duration::from_secs(3),
            deadline: Duration::from_secs(2),
        }
    }

    pub fn with_timeouts(mut self, escalation: Duration, deadline: Duration) -> Self {
        self.escalation = escalation.min(MAX_TERMINATION_TIMEOUT);
        self.deadline = deadline.min(MAX_TERMINATION_TIMEOUT);
        self
    }

    #[cfg(target_os = "linux")]
    fn pidfd_open(pid: i64) -> Result<OwnedFd, String> {
        let Ok(raw_pid) = nix::libc::pid_t::try_from(pid) else {
            return Err(format!("PID {pid}: invalid PID"));
        };
        // SAFETY: `SYS_pidfd_open` takes a validated `pid_t` and flags `0`; negative return is checked below.
        let raw = unsafe {
            nix::libc::syscall(nix::libc::SYS_pidfd_open, raw_pid, 0 as nix::libc::c_uint)
        };
        if raw < 0 {
            let err = std::io::Error::last_os_error();
            return Err(format!("PID {pid}: {err}"));
        }
        // SAFETY: syscall returned a fresh valid file descriptor owned by this process.
        Ok(unsafe { OwnedFd::from_raw_fd(raw as i32) })
    }

    #[cfg(target_os = "linux")]
    fn pidfd_send_signal(fd: &OwnedFd, sig: i32) -> std::io::Result<()> {
        loop {
            // SAFETY: `fd` is a valid open pidfd, `info` is NULL (permitted by `pidfd_send_signal`), and `flags` is 0.
            let rc = unsafe {
                nix::libc::syscall(
                    nix::libc::SYS_pidfd_send_signal,
                    fd.as_raw_fd(),
                    sig,
                    std::ptr::null::<nix::libc::siginfo_t>(),
                    0 as nix::libc::c_uint,
                )
            };
            if rc == 0 {
                return Ok(());
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
    }

    #[cfg(target_os = "linux")]
    fn pidfd_exited(fd: &OwnedFd) -> bool {
        let mut pfd = nix::libc::pollfd {
            fd: fd.as_raw_fd(),
            events: nix::libc::POLLIN,
            revents: 0,
        };
        let rc = loop {
            // SAFETY: `pfd` is a valid writable `pollfd` element and `nfds` is 1.
            let r = unsafe { nix::libc::poll(&mut pfd, 1, 0) };
            if r < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break r;
        };
        rc > 0 && (pfd.revents & nix::libc::POLLIN) != 0
    }

    #[cfg(target_os = "linux")]
    fn wait_for_late_target_grace(fd: &OwnedFd, pid: i64, grace: Duration) {
        let mut pfd = nix::libc::pollfd {
            fd: fd.as_raw_fd(),
            events: nix::libc::POLLIN,
            revents: 0,
        };
        let timeout_ms = i32::try_from(grace.as_millis()).unwrap_or(i32::MAX);
        #[allow(clippy::disallowed_methods)] // monotonic grace deadline across EINTR retries
        let deadline = safe_deadline(Instant::now(), grace);
        loop {
            #[allow(clippy::disallowed_methods)] // compute remaining poll timeout after EINTR
            let remaining_ms = deadline
                .saturating_duration_since(Instant::now())
                .as_millis();
            let poll_ms = i32::try_from(remaining_ms)
                .unwrap_or(i32::MAX)
                .min(timeout_ms);
            // SAFETY: `pfd` is a valid writable `pollfd` element and `nfds` is 1.
            let r = unsafe { nix::libc::poll(&mut pfd, 1, poll_ms) };
            if r < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            if r > 0 && (pfd.revents & nix::libc::POLLIN) != 0 {
                return;
            }
            break;
        }
        if let Err(e) = Self::pidfd_send_signal(fd, nix::libc::SIGKILL) {
            if e.raw_os_error() != Some(nix::libc::ESRCH) {
                tracing::warn!("PID {pid}: late SIGKILL failed: {e}");
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub async fn terminate(&self, targets: &[TerminationTarget]) -> TerminationReport {
        let mut report = TerminationReport::default();
        if !targets.is_empty() {
            report
                .errors
                .push("Process termination is only supported on Linux".to_string());
        }
        report
    }

    #[cfg(target_os = "linux")]
    pub async fn terminate(&self, targets: &[TerminationTarget]) -> TerminationReport {
        let mut report = TerminationReport::default();
        if targets.is_empty() {
            return report;
        }
        // SAFETY: `getuid`/`geteuid` take no pointers and are always safe to call.
        let uid = unsafe { nix::libc::getuid() };
        let euid = unsafe { nix::libc::geteuid() };
        if uid == 0 || euid == 0 {
            report
                .errors
                .push("Run process management as your desktop user".to_string());
            return report;
        }
        if ucc_config::is_read_only_preview() {
            report
                .errors
                .push("Process termination is disabled in read-only preview".to_string());
            return report;
        }

        let reader = self.reader.clone();
        let escalation = self.escalation;
        let targets_owned = targets.to_vec();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancel);
        let shared_state = Arc::new(Mutex::new(WorkerState::with_capacity(targets.len())));
        let worker_state = Arc::clone(&shared_state);
        match tokio::time::timeout(
            Duration::from_secs(5),
            tokio::task::spawn_blocking(move || {
                let self_pid = i64::from(std::process::id());
                let mut seen = HashSet::with_capacity(targets_owned.len());

                for target in targets_owned {
                    if cancel_worker.load(Ordering::Acquire) {
                        break;
                    }
                    if !seen.insert(target.pid) {
                        continue;
                    }
                    let Some(before_start_time) =
                        reader.verify_pid_nvidia_start_time(target.pid, euid, self_pid)
                    else {
                        worker_state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .errors
                            .push(format!(
                                "PID {} ended or no longer matches the selected GPU process",
                                target.pid
                            ));
                        continue;
                    };
                    if before_start_time != target.start_time {
                        worker_state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .errors
                            .push(format!(
                                "PID {} ended or no longer matches the selected GPU process",
                                target.pid
                            ));
                        continue;
                    }

                    let fd = match Self::pidfd_open(target.pid) {
                        Ok(fd) => fd,
                        Err(msg) => {
                            worker_state
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .errors
                                .push(msg);
                            continue;
                        }
                    };

                    // Re-verify identity AFTER opening pidfd so reused PIDs cannot be signaled.
                    if reader.verify_pid_nvidia_start_time(target.pid, euid, self_pid)
                        != Some(before_start_time)
                    {
                        worker_state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .errors
                            .push(format!("PID {} changed before termination", target.pid));
                        continue;
                    }

                    if cancel_worker.load(Ordering::Acquire) {
                        break;
                    }
                    if let Err(err) = Self::pidfd_send_signal(&fd, nix::libc::SIGTERM) {
                        let mut state = worker_state.lock().unwrap_or_else(|e| e.into_inner());
                        if err.raw_os_error() == Some(nix::libc::ESRCH) {
                            state.terminated += 1;
                        } else {
                            state.errors.push(format!("PID {}: {err}", target.pid));
                        }
                        continue;
                    }

                    let late_fd = {
                        let mut state = worker_state.lock().unwrap_or_else(|e| e.into_inner());
                        if state.drained {
                            Some(fd)
                        } else {
                            state.open_targets.push(OpenTarget {
                                pid: target.pid,
                                fd,
                                killed: false,
                                done: false,
                            });
                            None
                        }
                    };
                    if let Some(late_fd) = late_fd {
                        tracing::warn!(
                            "PID {}: late after timeout; waiting {:?} grace period before SIGKILL",
                            target.pid,
                            escalation
                        );
                        Self::wait_for_late_target_grace(&late_fd, target.pid, escalation);
                        break;
                    }
                }
            }),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                report
                    .errors
                    .push(format!("Process termination worker failed: {err}"));
            }
            Err(_) => {
                cancel.store(true, Ordering::Release);
                report
                    .errors
                    .push("Process termination worker timed out".to_string());
            }
        }

        let (mut open_targets, worker_terminated, worker_errors) = {
            let mut state = shared_state.lock().unwrap_or_else(|e| e.into_inner());
            state.drained = true;
            (
                std::mem::take(&mut state.open_targets),
                std::mem::take(&mut state.terminated),
                std::mem::take(&mut state.errors),
            )
        };
        report.terminated += worker_terminated;
        report.errors.extend(worker_errors);
        if open_targets.is_empty() {
            return report;
        }

        #[allow(clippy::disallowed_methods)] // monotonic escalation deadline in pidfd wait loop
        let term_deadline = safe_deadline(Instant::now(), self.escalation);
        #[allow(clippy::disallowed_methods)] // monotonic escalation deadline in pidfd wait loop
        while Instant::now() < term_deadline {
            for t in &mut open_targets {
                if !t.done && Self::pidfd_exited(&t.fd) {
                    t.done = true;
                    report.terminated += 1;
                }
            }
            if open_targets.iter().all(|t| t.done) {
                return report;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        for t in &mut open_targets {
            if t.done {
                continue;
            }
            if Self::pidfd_exited(&t.fd) {
                t.done = true;
                report.terminated += 1;
                continue;
            }
            match Self::pidfd_send_signal(&t.fd, nix::libc::SIGKILL) {
                Ok(()) => t.killed = true,
                Err(err) if err.raw_os_error() == Some(nix::libc::ESRCH) => {
                    t.done = true;
                    report.terminated += 1;
                }
                Err(err) => {
                    t.done = true;
                    report.errors.push(format!("PID {}: {err}", t.pid));
                }
            }
        }

        #[allow(clippy::disallowed_methods)] // monotonic kill deadline in pidfd wait loop
        let kill_deadline = safe_deadline(Instant::now(), self.deadline);
        #[allow(clippy::disallowed_methods)] // monotonic kill deadline in pidfd wait loop
        while Instant::now() < kill_deadline {
            for t in &mut open_targets {
                if !t.done && Self::pidfd_exited(&t.fd) {
                    t.done = true;
                    if t.killed {
                        report.killed += 1;
                    } else {
                        report.terminated += 1;
                    }
                }
            }
            if open_targets.iter().all(|t| t.done) {
                return report;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        for t in &mut open_targets {
            if !t.done && Self::pidfd_exited(&t.fd) {
                t.done = true;
                if t.killed {
                    report.killed += 1;
                } else {
                    report.terminated += 1;
                }
            }
        }

        for t in &open_targets {
            if !t.done {
                report.errors.push(format!("PID {} has not exited", t.pid));
            }
        }

        report
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    use crate::ENV_LOCK;

    struct EnvVarGuard {
        key: &'static str,
        prev: Option<std::ffi::OsString>,
    }

    impl EnvVarGuard {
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

    #[tokio::test]
    async fn refuses_stale_or_nonexistent_pid_without_signaling() {
        let _env_lock = ENV_LOCK.lock().await;
        let _preview_guard = EnvVarGuard::remove("UCC_READ_ONLY_PREVIEW");
        let terminator = ProcessTerminator::new(SessionPaths::default())
            .with_timeouts(Duration::from_millis(50), Duration::from_millis(50));
        let report = terminator
            .terminate(&[
                TerminationTarget {
                    pid: 1,
                    start_time: 1,
                },
                TerminationTarget {
                    pid: std::process::id() as i64,
                    start_time: 999999,
                },
            ])
            .await;
        assert_eq!(report.terminated, 0);
        assert_eq!(report.killed, 0);
        assert_eq!(report.errors.len(), 2);
    }

    #[tokio::test]
    async fn desk01_with_timeouts_duration_max_never_panics() {
        let _env_lock = ENV_LOCK.lock().await;
        let _preview_guard = EnvVarGuard::remove("UCC_READ_ONLY_PREVIEW");

        let now = Instant::now();
        let deadline = safe_deadline(now, Duration::MAX);
        assert!(deadline >= now);

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time")
            .as_nanos();
        struct TempDirGuard(std::path::PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let tmp_root = std::env::temp_dir().join(format!(
            "ucc_pidfd_max_timeout_{}_{}",
            std::process::id(),
            nanos
        ));
        let _tmp_guard = TempDirGuard(tmp_root.clone());
        let proc_dir = tmp_root.join("proc");
        std::fs::create_dir_all(&proc_dir).expect("create mock proc");

        struct ChildGuard(std::process::Child);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut child = ChildGuard(
            std::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .expect("spawn sleep"),
        );
        let child_pid = i64::from(child.0.id());

        let child_proc = proc_dir.join(child_pid.to_string());
        std::fs::create_dir_all(child_proc.join("fd")).expect("create mock fd dir");
        let stat_line = format!(
            "{child_pid} (sleep) S {}",
            (0..22)
                .map(|i| if i == 18 { "777777" } else { "0" })
                .collect::<Vec<_>>()
                .join(" ")
        );
        std::fs::write(child_proc.join("stat"), stat_line).expect("write stat");
        std::os::unix::fs::symlink("/dev/nvidiactl", child_proc.join("fd/3"))
            .expect("symlink nvidia");

        let paths = SessionPaths {
            supplies: tmp_root.join("supplies"),
            pci: tmp_root.join("pci"),
            proc: proc_dir,
            nvidia_prefix: "/dev/nvidia".to_string(),
        };
        let terminator = ProcessTerminator::new(paths).with_timeouts(Duration::MAX, Duration::MAX);
        assert!(terminator.escalation <= MAX_TERMINATION_TIMEOUT);
        assert!(terminator.deadline <= MAX_TERMINATION_TIMEOUT);

        let report = terminator
            .terminate(&[TerminationTarget {
                pid: child_pid,
                start_time: 777777,
            }])
            .await;

        assert_eq!(report.terminated, 1);
        assert_eq!(report.killed, 0);
        assert!(
            report.errors.is_empty(),
            "unexpected errors: {:?}",
            report.errors
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while matches!(child.0.try_wait(), Ok(None)) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}
