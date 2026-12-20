// SPDX-License-Identifier: GPL-3.0-or-later
#![allow(dead_code)]

#[cfg(unix)]
use std::io::{BufRead, BufReader};
#[cfg(unix)]
use std::process::{Child, ChildStdin, Command, Stdio};
#[cfg(unix)]
use std::sync::OnceLock;
#[cfg(unix)]
use std::time::Duration;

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
            .expect("dbus-daemon must be installed to run private D-Bus daemon tests");
        let mut daemon = Self {
            child,
            address: String::new(),
        };
        let stdout = daemon.child.stdout.take().expect("piped stdout");
        let line = tokio::time::timeout(
            Duration::from_secs(5),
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

#[cfg(unix)]
struct SharedPrivateBus {
    _child: Child,
    _stdin: ChildStdin,
    address: String,
}

/// Returns the address of a process-scoped private `dbus-daemon` that exits
/// automatically when the test process terminates and closes its stdin pipe.
#[cfg(unix)]
pub fn shared_private_bus_address() -> &'static str {
    static BUS: OnceLock<SharedPrivateBus> = OnceLock::new();
    BUS.get_or_init(|| {
        let script = r#"dbus-daemon --session --nofork --nopidfile --print-address=1 </dev/null &
pid=$!
trap 'kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null' EXIT TERM INT
cat >/dev/null"#;
        let mut child = Command::new("sh")
            .args(["-c", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("sh and dbus-daemon must be installed to run private D-Bus tests");
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            let res = reader.read_line(&mut line).map(|_| line);
            let _ = tx.send(res);
        });
        let line = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("timed out reading shared private dbus-daemon address")
            .expect("failed reading shared private dbus-daemon address");
        let address = line.trim().to_string();
        assert!(
            !address.is_empty(),
            "empty shared private dbus-daemon address"
        );
        SharedPrivateBus {
            _child: child,
            _stdin: stdin,
            address,
        }
    })
    .address
    .as_str()
}
