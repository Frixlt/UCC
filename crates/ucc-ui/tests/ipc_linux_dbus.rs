// SPDX-License-Identifier: GPL-3.0-or-later
//! Real private `dbus-daemon` integration test proving `ucc-ui` passive owner checks
//! and `CacheProperties::No` proxies never trigger D-Bus auto-activation (`W2-P0-02..03`).

#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

struct DaemonGuard(Child);

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn passive_owner_check_and_no_cache_proxy_never_auto_activate_stub_service() {
    let dir = TempDirGuard::new("ucc-ipc-dbus-test");
    let svc_dir = dir.0.join("services");
    fs::create_dir_all(&svc_dir).expect("create services dir");
    let marker = dir.0.join("activated.marker");
    let stub_bin = dir.0.join("stub_activate.sh");
    fs::write(
        &stub_bin,
        format!("#!/bin/sh\necho activated > \"{}\"\n", marker.display()),
    )
    .expect("write stub script");
    let mut perms = fs::metadata(&stub_bin).expect("stat stub").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&stub_bin, perms).expect("chmod stub");

    fs::write(
        svc_dir.join("com.uniwill.uccd.service"),
        format!(
            "[D-BUS Service]\nName=com.uniwill.uccd\nExec={}\n",
            stub_bin.display()
        ),
    )
    .expect("write activation file");

    let socket_path = dir.0.join("bus.sock");
    let cfg_path = dir.0.join("bus.conf");
    fs::write(
        &cfg_path,
        format!(
            r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-BUS Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:path={}</listen>
  <servicedir>{}</servicedir>
  <policy context="default">
    <allow send_destination="*"/>
    <allow receive_sender="*"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
            socket_path.display(),
            svc_dir.display()
        ),
    )
    .expect("write bus config");

    let mut child = Command::new("dbus-daemon")
        .args([
            "--config-file",
            cfg_path.to_str().expect("cfg path utf8"),
            "--print-address=1",
            "--nofork",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn private dbus-daemon");
    let mut addr = String::new();
    let stdout = child.stdout.take().expect("daemon stdout");
    BufReader::new(stdout)
        .read_line(&mut addr)
        .expect("read bus address");
    let _guard = DaemonGuard(child);
    let addr = addr.trim();
    assert!(addr.starts_with("unix:"), "unexpected bus address: {addr}");

    let conn = zbus::blocking::connection::Builder::address(addr)
        .expect("builder address")
        .build()
        .expect("connect to private dbus-daemon");

    let dbus_proxy: zbus::blocking::Proxy<'_> = zbus::blocking::proxy::Builder::new(&conn)
        .destination("org.freedesktop.DBus")
        .expect("dest")
        .path("/org/freedesktop/DBus")
        .expect("path")
        .interface("org.freedesktop.DBus")
        .expect("iface")
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .expect("build org.freedesktop.DBus proxy");

    let has_owner: bool = dbus_proxy
        .call("NameHasOwner", &(ucc_dbus::DBUS_SERVICE,))
        .expect("NameHasOwner");
    assert!(!has_owner, "stub daemon must not be running");

    let uccd_proxy: zbus::blocking::Proxy<'_> = zbus::blocking::proxy::Builder::new(&conn)
        .destination(ucc_dbus::DBUS_SERVICE)
        .expect("uccd dest")
        .path(ucc_dbus::DBUS_PATH)
        .expect("uccd path")
        .interface(ucc_dbus::DBUS_INTERFACE)
        .expect("uccd iface")
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .expect("build no-cache uccd proxy");

    let activatable: Vec<String> = dbus_proxy
        .call("ListActivatableNames", &())
        .expect("ListActivatableNames");
    assert!(
        activatable.iter().any(|n| n == ucc_dbus::DBUS_SERVICE),
        "stub activation file must be registered on private dbus-daemon"
    );

    let res: zbus::Result<Option<String>> = uccd_proxy.call_with_flags(
        "GetActiveProfileJSON",
        zbus::proxy::MethodFlags::NoAutoStart.into(),
        &(),
    );
    assert!(
        res.is_err(),
        "NoAutoStart call to stopped stub must return D-Bus Error"
    );

    let has_owner_after: bool = dbus_proxy
        .call("NameHasOwner", &(ucc_dbus::DBUS_SERVICE,))
        .expect("NameHasOwner after");
    assert!(!has_owner_after, "stub daemon must remain stopped");
    assert!(
        !marker.exists(),
        "private dbus-daemon must NOT have auto-activated com.uniwill.uccd stub"
    );

    let linux_rs = fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ipc/linux.rs"),
    )
    .expect("read src/ipc/linux.rs");
    assert!(
        !linux_rs.contains("Proxy::new("),
        "src/ipc/linux.rs must not contain bare Proxy::new("
    );
    assert!(linux_rs.contains("CacheProperties::No"));
    assert!(linux_rs.contains("NameHasOwner"));
}
