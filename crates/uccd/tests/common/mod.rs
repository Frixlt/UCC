// SPDX-License-Identifier: GPL-3.0-or-later
#![allow(dead_code)]

use std::process::Command;

/// Returns `true` when an environment variable is set to a non-empty value
/// other than `"0"` or `"false"` (case-insensitive, trimmed).
pub fn env_is_truthy(name: &str) -> bool {
    std::env::var(name).ok().is_some_and(|v| {
        let t = v.trim();
        !t.is_empty() && !t.eq_ignore_ascii_case("0") && !t.eq_ignore_ascii_case("false")
    })
}

/// Unified CI environment check (`CI` or `GITHUB_ACTIONS`).
pub fn is_ci() -> bool {
    env_is_truthy("CI") || env_is_truthy("GITHUB_ACTIONS")
}

/// Unified strict predicate for tests requiring non-root EUID.
/// Never silently skips in CI (`CI` / `GITHUB_ACTIONS`) or when
/// `UCC_REQUIRE_NON_ROOT_TESTS` is truthy.
pub fn require_non_root_tests() -> bool {
    is_ci() || env_is_truthy("UCC_REQUIRE_NON_ROOT_TESTS")
}

/// Unified strict predicate for tests requiring `unshare -r -m` user/mount namespaces.
///
/// Only enforces hard failure when explicitly requested via `UCC_REQUIRE_USERNS_TESTS=1`
/// (unless opted out via `UCC_ALLOW_SKIP_USERNS_TESTS=1`), because standard Ubuntu 24.04
/// CI runners restrict unprivileged user namespaces via AppArmor
/// (`kernel.apparmor_restrict_unprivileged_userns=1`).
pub fn require_userns_tests() -> bool {
    env_is_truthy("UCC_REQUIRE_USERNS_TESTS") && !env_is_truthy("UCC_ALLOW_SKIP_USERNS_TESTS")
}

/// Unified strict predicate for tests requiring a private D-Bus daemon.
pub fn require_dbus_tests() -> bool {
    is_ci() || env_is_truthy("UCC_REQUIRE_DBUS_TESTS")
}

/// Unified strict predicate for tests requiring `/run` isolation (e.g., under root).
pub fn require_run_isolation() -> bool {
    require_non_root_tests() || env_is_truthy("UCC_REQUIRE_USERNS_TESTS")
}

/// Probes whether `unshare -r -m` can mount a read-only `tmpfs` over `/run`.
#[cfg(target_os = "linux")]
pub fn unshare_ro_run_supported() -> bool {
    let mut cmd = Command::new("unshare");
    cmd.args(["-r", "-m", "sh", "-c", "mount -t tmpfs -o ro tmpfs /run"]);
    run_output_with_timeout(cmd, std::time::Duration::from_secs(10))
        .is_ok_and(|o| o.status.success())
}

/// Builds a `Command` that executes `program` (optionally under `timeout <dur>`)
/// with `/run` isolated so `uccd` never reads or writes host `/run/uccd.pid`.
///
/// - When running as non-root with non-writable `/run` and no host `/run/uccd.pid`,
///   executes directly.
/// - Otherwise uses `unshare -r -m` with a read-only `tmpfs` mounted over `/run`
///   so `uccd` falls back to `$XDG_RUNTIME_DIR/uccd.pid`.
/// - Returns `None` if `/run` cannot be isolated safely (e.g., root without userns).
#[cfg(target_os = "linux")]
pub fn isolated_run_command(program: &str, timeout_dur: Option<&str>) -> Option<Command> {
    use nix::unistd::{access, geteuid, AccessFlags};
    let run_writable =
        access("/run/ucc", AccessFlags::W_OK).is_ok() || access("/run", AccessFlags::W_OK).is_ok();
    let host_pid_exists = std::path::Path::new("/run/uccd.pid").exists()
        || std::path::Path::new("/run/ucc/uccd.pid").exists();

    if !geteuid().is_root() && !run_writable && !host_pid_exists {
        let mut cmd = if let Some(dur) = timeout_dur {
            let mut c = Command::new("timeout");
            c.args([dur, program]);
            c
        } else {
            Command::new(program)
        };
        cmd.env_remove("UCC_ALLOW_SESSION_BUS");
        return Some(cmd);
    }

    if unshare_ro_run_supported() {
        let mut cmd = Command::new("unshare");
        cmd.args([
            "-r",
            "-m",
            "sh",
            "-c",
            "mount -t tmpfs -o ro tmpfs /run && exec \"$@\"",
            "--",
        ]);
        if let Some(dur) = timeout_dur {
            cmd.args(["timeout", dur, program]);
        } else {
            cmd.arg(program);
        }
        cmd.env_remove("UCC_ALLOW_SESSION_BUS");
        return Some(cmd);
    }

    None
}

#[allow(dead_code)]
pub fn run_output_with_timeout(
    mut cmd: Command,
    timeout: std::time::Duration,
) -> std::io::Result<std::process::Output> {
    use std::io::Read;
    use std::process::Stdio;
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stdout_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let stderr_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stderr_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait()? {
            Some(status) => {
                let stdout = stdout_handle.join().unwrap_or_default();
                let stderr = stderr_handle.join().unwrap_or_default();
                return Ok(std::process::Output {
                    status,
                    stdout,
                    stderr,
                });
            }
            None => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("test subprocess timed out after {:?}", timeout),
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }
}

#[cfg(unix)]
pub struct PrivateDbusDaemon {
    child: std::process::Child,
    pub address: String,
}

#[cfg(unix)]
impl PrivateDbusDaemon {
    pub async fn spawn() -> Self {
        use std::io::{BufRead, BufReader};
        use std::process::Stdio;
        let child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("dbus-daemon must be installed to run private D-Bus daemon tests");
        let mut daemon = Self {
            child,
            address: String::new(),
        };
        let stdout = daemon.child.stdout.take().expect("piped stdout");
        let line = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio::task::spawn_blocking(move || {
                let mut reader = BufReader::new(stdout);
                let mut line = String::new();
                reader
                    .read_line(&mut line)
                    .expect("failed reading dbus-daemon address");
                line
            }),
        )
        .await
        .expect("timed out reading dbus-daemon address")
        .expect("dbus-daemon address reader panicked");
        let address = line.trim().to_string();
        assert!(!address.is_empty(), "empty dbus-daemon address");
        daemon.address = address;
        daemon
    }

    pub fn builder(&self) -> zbus::connection::Builder<'_> {
        zbus::connection::Builder::address(self.address.as_str()).expect("private dbus address")
    }

    pub async fn connect(&self) -> zbus::Connection {
        self.builder()
            .build()
            .await
            .expect("connect to private dbus-daemon")
    }
}

#[cfg(unix)]
impl Drop for PrivateDbusDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
