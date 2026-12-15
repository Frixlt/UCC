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
    pub async fn spawn() -> Self {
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
pub fn cli_async_command_on_bus(address: &str, bus_name: &str) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_ucc-cli"));
    cmd.env("DBUS_SESSION_BUS_ADDRESS", address)
        .env("UCCD_DBUS_SERVICE", bus_name)
        .kill_on_drop(true);
    cmd
}

#[allow(dead_code)]
pub async fn run_cli_on_bus(address: &str, bus_name: &str, args: &[&str]) -> Output {
    tokio::time::timeout(
        std::time::Duration::from_secs(15),
        cli_async_command_on_bus(address, bus_name)
            .args(args)
            .output(),
    )
    .await
    .expect("ucc-cli command timed out")
    .expect("failed to spawn ucc-cli binary")
}

#[cfg(unix)]
#[allow(dead_code)]
pub async fn run_cli_on_bus_timeout(
    address: &str,
    bus_name: &str,
    timeout_secs: &str,
    args: &[&str],
) -> Output {
    let secs: u64 = timeout_secs
        .trim_end_matches('s')
        .parse::<u64>()
        .unwrap_or(10)
        .saturating_add(5);
    tokio::time::timeout(
        std::time::Duration::from_secs(secs),
        tokio::process::Command::new("timeout")
            .arg(timeout_secs)
            .arg(env!("CARGO_BIN_EXE_ucc-cli"))
            .args(args)
            .env("DBUS_SESSION_BUS_ADDRESS", address)
            .env("UCCD_DBUS_SERVICE", bus_name)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("ucc-cli timeout wrapper timed out")
    .expect("failed to spawn ucc-cli binary under timeout")
}

#[allow(dead_code)]
pub async fn run_cmd_output(cmd: &mut tokio::process::Command) -> Output {
    cmd.kill_on_drop(true);
    tokio::time::timeout(std::time::Duration::from_secs(15), cmd.output())
        .await
        .expect("ucc-cli command timed out")
        .expect("failed to spawn ucc-cli binary")
}
