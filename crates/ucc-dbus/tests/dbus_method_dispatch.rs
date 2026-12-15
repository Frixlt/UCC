// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(unix)]
use std::{
    collections::HashMap,
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    sync::Arc,
};
use ucc_dbus::{
    register_uccd_service, AllowAllAuthorizer, AuthAction, Authorizer, DefaultUccdBackend,
    PolkitAuthorizer, UccdProxy, DBUS_SERVICE,
};
use zbus::{connection::Builder, zvariant::OwnedValue};

struct PrivateDbusDaemon {
    child: Child,
    address: String,
}

impl PrivateDbusDaemon {
    async fn start() -> Self {
        let child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn private dbus-daemon");
        let mut daemon = Self {
            child,
            address: String::new(),
        };
        let stdout = daemon.child.stdout.take().expect("dbus-daemon stdout");
        let line = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio::task::spawn_blocking(move || {
                let mut line = String::new();
                BufReader::new(stdout)
                    .read_line(&mut line)
                    .expect("read dbus-daemon address");
                line
            }),
        )
        .await
        .expect("timed out reading dbus-daemon address")
        .expect("dbus-daemon address reader panicked");
        let address = line.trim().to_string();
        assert!(
            !address.is_empty(),
            "private dbus-daemon printed empty address"
        );
        daemon.address = address;
        daemon
    }
}

impl Drop for PrivateDbusDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Rules;
#[zbus::interface(name = "org.freedesktop.PolicyKit1.Authority")]
impl Rules {
    fn check_authorization(
        &self,
        _subject: (String, HashMap<String, OwnedValue>),
        action_id: &str,
        _details: HashMap<String, String>,
        _flags: u32,
        _cancellation_id: &str,
    ) -> (bool, bool, HashMap<String, String>) {
        (action_id.starts_with("de.uniwill."), false, HashMap::new())
    }
}

#[tokio::test]
async fn primary_polkit_denial_does_not_fall_back_to_legacy_allow() {
    assert_ne!(
        std::str::from_utf8(
            &tokio::process::Command::new("id")
                .arg("-u")
                .output()
                .await
                .unwrap()
                .stdout
        )
        .unwrap()
        .trim()
        .parse::<u32>()
        .unwrap(),
        0,
        "audit requires unprivileged caller"
    );
    let bus = PrivateDbusDaemon::start().await;
    let conn = Builder::address(bus.address.as_str())
        .unwrap()
        .name("org.freedesktop.PolicyKit1")
        .unwrap()
        .build()
        .await
        .unwrap();
    conn.object_server()
        .at("/org/freedesktop/PolicyKit1/Authority", Rules)
        .await
        .unwrap();
    let client = Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    let sender = client.unique_name().unwrap().as_str();
    let allowed = PolkitAuthorizer::new()
        .check_auth(&conn, Some(sender), AuthAction::Control)
        .await;
    assert!(
        !allowed,
        "the secondary action reversed an explicit primary denial"
    );
}

#[tokio::test]
async fn default_backend_does_not_report_a_successful_noop_write() {
    let bus = PrivateDbusDaemon::start().await;
    let conn = Builder::address(bus.address.as_str())
        .unwrap()
        .name(DBUS_SERVICE)
        .unwrap()
        .build()
        .await
        .unwrap();
    register_uccd_service(
        &conn,
        Arc::new(DefaultUccdBackend::new()),
        Arc::new(AllowAllAuthorizer),
    )
    .await
    .unwrap();
    let client = Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    let proxy = UccdProxy::new(&client).await.unwrap();
    let wrote = proxy
        .set_display_brightness(37)
        .await
        .expect("SetDisplayBrightness RPC must succeed");
    if wrote {
        assert_eq!(
            proxy.get_display_brightness().await.unwrap(),
            37,
            "public default backend said it wrote brightness but readback is unchanged"
        );
    }
}
