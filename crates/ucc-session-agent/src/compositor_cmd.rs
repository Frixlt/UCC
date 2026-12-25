// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded, timeout-enforced execution helper for compositor CLI commands.

use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use tracing::warn;

pub(crate) const MAX_COMPOSITOR_CMD_TIMEOUT_MS: u64 = 300_000;

pub(crate) fn parse_compositor_cmd_timeout(raw: Option<&str>) -> Duration {
    let ms = raw
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|ms| ms.clamp(50, MAX_COMPOSITOR_CMD_TIMEOUT_MS))
        .unwrap_or(1500);
    Duration::from_millis(ms)
}

fn compositor_cmd_timeout() -> Duration {
    static CACHED: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *CACHED.get_or_init(|| {
        parse_compositor_cmd_timeout(
            std::env::var("UCC_COMPOSITOR_CMD_TIMEOUT_MS")
                .ok()
                .as_deref(),
        )
    })
}

pub(crate) async fn run_compositor_command(
    prog: &str,
    args: &[&str],
    capture_stdout: bool,
) -> std::io::Result<std::process::Output> {
    use tokio::io::AsyncReadExt;

    let mut cmd = Command::new(prog);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(if capture_stdout {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);

    const MAX_COMPOSITOR_STDOUT_BYTES: u64 = 1024 * 1024;
    const MAX_COMPOSITOR_STDERR_BYTES: u64 = 4096;

    struct ProcessGroupKillGuard {
        #[cfg(unix)]
        pgid: Option<u32>,
    }

    impl ProcessGroupKillGuard {
        fn disarm(&mut self) {
            #[cfg(unix)]
            {
                self.pgid = None;
            }
        }
    }

    impl Drop for ProcessGroupKillGuard {
        fn drop(&mut self) {
            #[cfg(unix)]
            if let Some(pid) = self.pgid.take() {
                if pid > 0 && pid <= i32::MAX as u32 {
                    let _ = nix::sys::signal::killpg(
                        nix::unistd::Pid::from_raw(pid as i32),
                        nix::sys::signal::Signal::SIGKILL,
                    );
                }
            }
        }
    }

    let mut child = cmd.spawn()?;
    let child_pid = child.id();
    let mut pg_guard = ProcessGroupKillGuard {
        #[cfg(unix)]
        pgid: child_pid,
    };
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let has_stdout = stdout_pipe.is_some();
    let has_stderr = stderr_pipe.is_some();
    let timeout = compositor_cmd_timeout();

    let wait_and_read = async {
        let read_stdout = async move {
            let mut buf = Vec::with_capacity(8192);
            if let Some(pipe) = stdout_pipe {
                if let Err(err) = pipe
                    .take(MAX_COMPOSITOR_STDOUT_BYTES)
                    .read_to_end(&mut buf)
                    .await
                {
                    warn!(%err, "Failed to read compositor helper stdout");
                }
            }
            buf
        };
        let read_stderr = async move {
            let mut buf = Vec::new();
            if let Some(pipe) = stderr_pipe {
                if let Err(err) = pipe
                    .take(MAX_COMPOSITOR_STDERR_BYTES)
                    .read_to_end(&mut buf)
                    .await
                {
                    warn!(%err, "Failed to read compositor helper stderr");
                }
            }
            buf
        };
        tokio::pin!(read_stdout);
        tokio::pin!(read_stderr);

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut stdout_done = !has_stdout;
        let mut stderr_done = !has_stderr;
        let status = loop {
            tokio::select! {
                res = child.wait() => {
                    break res?;
                }
                buf = &mut read_stdout, if !stdout_done => {
                    stdout = buf;
                    stdout_done = true;
                }
                buf = &mut read_stderr, if !stderr_done => {
                    stderr = buf;
                    stderr_done = true;
                }
            }
        };

        if !stdout_done {
            if let Ok(buf) =
                tokio::time::timeout(Duration::from_millis(200), &mut read_stdout).await
            {
                stdout = buf;
            }
        }
        if !stderr_done {
            if let Ok(buf) =
                tokio::time::timeout(Duration::from_millis(200), &mut read_stderr).await
            {
                stderr = buf;
            }
        }
        if !status.success() && !stderr.is_empty() {
            let tail = String::from_utf8_lossy(&stderr);
            warn!(
                cmd = prog,
                status = ?status.code(),
                stderr = %tail.trim(),
                "Compositor helper exited non-zero"
            );
        }

        Ok::<std::process::Output, std::io::Error>(std::process::Output {
            status,
            stdout,
            stderr,
        })
    };

    let result = tokio::time::timeout(timeout, wait_and_read).await;
    match result {
        Ok(res) => {
            pg_guard.disarm();
            res
        }
        Err(_) => {
            #[cfg(unix)]
            if let Some(pid) = child_pid {
                if pid > 0 && pid <= i32::MAX as u32 {
                    let _ = nix::sys::signal::killpg(
                        nix::unistd::Pid::from_raw(pid as i32),
                        nix::sys::signal::Signal::SIGKILL,
                    );
                }
            }
            pg_guard.disarm();
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_millis(200), child.wait()).await;
            warn!(
                "Compositor helper `{prog} {:?}` timed out after {:?} and was killed (pgid={:?})",
                args, timeout, child_pid
            );
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("Compositor helper `{prog}` timed out"),
            ))
        }
    }
}
