// SPDX-License-Identifier: GPL-3.0-or-later

//! Shared isolated D-Bus daemon and CLI runner helpers for `ucc-cli` integration tests.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use zbus::connection::Builder;

static SERVICE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Ephemeral isolated `dbus-daemon --session` instance per test.
#[cfg(unix)]
pub struct PrivateDbusDaemon {
    child: Child,
    pub address: String,
}

#[cfg(unix)]
impl PrivateDbusDaemon {
    pub fn spawn() -> Self {
        let child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("dbus-daemon must be installed to run CLI integration tests");
        let mut daemon = Self {
            child,
            address: String::new(),
        };
        let stdout = daemon.child.stdout.take().expect("piped stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .expect("failed reading dbus-daemon address");
        let address = line.trim().to_string();
        assert!(!address.is_empty(), "empty dbus-daemon address");
        daemon.address = address;
        daemon
    }
}

#[cfg(unix)]
impl Drop for PrivateDbusDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// RAII guard for a spawned child process that ensures it is killed and reaped on drop.
#[allow(dead_code)]
pub struct ChildGuard(pub Child);

#[allow(dead_code)]
impl ChildGuard {
    pub fn wait_with_output(mut self) -> std::io::Result<Output> {
        use std::io::Read;
        drop(self.0.stdin.take());
        let mut stdout_buf = Vec::new();
        let mut stderr_buf = Vec::new();
        let stdout_handle = self.0.stdout.take().map(|mut out| {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                out.read_to_end(&mut buf).map(|_| buf)
            })
        });
        if let Some(mut err) = self.0.stderr.take() {
            err.read_to_end(&mut stderr_buf)?;
        }
        if let Some(h) = stdout_handle {
            stdout_buf = h
                .join()
                .map_err(|_| std::io::Error::other("stdout reader thread panicked"))??;
        }
        let status = self.0.wait()?;
        Ok(Output {
            status,
            stdout: stdout_buf,
            stderr: stderr_buf,
        })
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[allow(dead_code)]
pub fn unique_service_name(tag: &str) -> String {
    let seq = SERVICE_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!(
        "org.test.uccd.{tag}_{}_{}_{}",
        std::process::id(),
        nanos,
        seq
    )
}

#[allow(dead_code)]
pub async fn connect_on_bus(address: &str, bus_name: &str) -> zbus::Connection {
    Builder::address(address)
        .expect("dbus address builder")
        .name(bus_name)
        .expect("dbus service name")
        .build()
        .await
        .expect("dbus connection")
}

#[allow(dead_code)]
pub fn cli_command_on_bus(address: &str, bus_name: &str) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ucc-cli"));
    cmd.env("DBUS_SESSION_BUS_ADDRESS", address)
        .env("UCCD_DBUS_SERVICE", bus_name);
    cmd
}

#[allow(dead_code)]
pub fn run_cli_on_bus(address: &str, bus_name: &str, args: &[&str]) -> Output {
    cli_command_on_bus(address, bus_name)
        .args(args)
        .output()
        .expect("failed to spawn ucc-cli binary")
}

#[cfg(unix)]
#[allow(dead_code)]
pub fn run_cli_on_bus_timeout(
    address: &str,
    bus_name: &str,
    timeout_secs: &str,
    args: &[&str],
) -> Output {
    Command::new("timeout")
        .arg(timeout_secs)
        .arg(env!("CARGO_BIN_EXE_ucc-cli"))
        .args(args)
        .env("DBUS_SESSION_BUS_ADDRESS", address)
        .env("UCCD_DBUS_SERVICE", bus_name)
        .output()
        .expect("failed to spawn ucc-cli binary under timeout")
}

/// Returns `true` when an environment variable is set to a non-empty value
/// other than `"0"` or `"false"` (case-insensitive, trimmed).
#[allow(dead_code)]
pub fn env_is_truthy(name: &str) -> bool {
    std::env::var(name).ok().is_some_and(|v| {
        let t = v.trim();
        !t.is_empty() && !t.eq_ignore_ascii_case("0") && !t.eq_ignore_ascii_case("false")
    })
}

/// Unified CI environment check (`CI` or `GITHUB_ACTIONS`).
#[allow(dead_code)]
pub fn is_ci() -> bool {
    env_is_truthy("CI") || env_is_truthy("GITHUB_ACTIONS")
}

/// Unified strict predicate for tests requiring non-root EUID.
#[allow(dead_code)]
pub fn require_non_root_tests() -> bool {
    is_ci() || env_is_truthy("UCC_REQUIRE_NON_ROOT_TESTS")
}
