// SPDX-License-Identifier: GPL-3.0-or-later
use ksni::menu::MenuItem;
use ksni::Tray;
use tokio::sync::mpsc;
use ucc_desktop::tray::{TrayAction, UccTray, NO_ACTIVE_PROFILE};

#[test]
fn queued_fan_command_is_not_displayed_as_an_applied_state() {
    let (sender, mut receiver) = mpsc::unbounded_channel();
    let mut tray = UccTray::new(vec!["Office".to_string()], 0, sender);
    let menu = tray.menu();
    let item = menu
        .iter()
        .find_map(|item| match item {
            MenuItem::Standard(item) if item.label.starts_with("Fan:") => Some(item),
            _ => None,
        })
        .unwrap();
    (item.activate)(&mut tray);
    assert_eq!(receiver.try_recv().unwrap(), TrayAction::ToggleFanAuto);
    // Receiver has not issued the command and can still reject it.
    assert!(tray.menu().iter().any(
        |item| matches!(item, MenuItem::Standard(item) if item.label.starts_with("Fan: Auto"))
    ));
}

#[test]
fn r6_1_transition_to_unapplied_clears_selection_and_never_falls_back_to_first_profile() {
    let (sender, _receiver) = mpsc::unbounded_channel();
    let profiles = vec!["Office".to_string(), "Gaming".to_string()];
    let mut tray = UccTray::new(profiles.clone(), 1, sender);

    assert!(tray.tool_tip().description.contains("Profile: Gaming"));
    let initial_selected = tray
        .menu()
        .into_iter()
        .find_map(|item| match item {
            MenuItem::RadioGroup(rg) => Some(rg.selected),
            _ => None,
        })
        .expect("RadioGroup present");
    assert_eq!(initial_selected, 1);

    // Transition from active index 1 -> unapplied (None + explicit label).
    tray.set_active_profile(None, Some("Hardware Baseline (Unapplied)".to_string()));
    let tooltip = tray.tool_tip();
    assert!(
        tooltip
            .description
            .contains("Profile: Hardware Baseline (Unapplied)"),
        "expected unapplied label in tooltip, got: {}",
        tooltip.description
    );
    assert!(
        !tooltip.description.contains("Office"),
        "tooltip must never fall back to profiles[0], got: {}",
        tooltip.description
    );
    let radio = tray
        .menu()
        .into_iter()
        .find_map(|item| match item {
            MenuItem::RadioGroup(rg) => Some(rg),
            _ => None,
        })
        .expect("RadioGroup present");
    assert_eq!(radio.selected, NO_ACTIVE_PROFILE);
    assert!(radio.selected >= radio.options.len());

    // Transitioning back to an applied profile restores selection and tooltip.
    tray.set_profiles(profiles, Some(1), Some("Gaming".to_string()));
    let restored_selected = tray
        .menu()
        .into_iter()
        .find_map(|item| match item {
            MenuItem::RadioGroup(rg) => Some(rg.selected),
            _ => None,
        })
        .expect("RadioGroup present");
    assert_eq!(restored_selected, 1);
    assert!(tray.tool_tip().description.contains("Profile: Gaming"));
}

#[cfg(unix)]
#[tokio::test]
async fn ta_14_tray_sigterm_exits_promptly_during_hung_dbus_rpc() {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Stdio};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::Notify;

    struct DbusDaemonGuard {
        child: Child,
        address: String,
    }

    impl DbusDaemonGuard {
        async fn spawn() -> Self {
            let child = std::process::Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("dbus-daemon required");
            let mut daemon = Self {
                child,
                address: String::new(),
            };
            let stdout = daemon.child.stdout.take().unwrap();
            let addr = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                tokio::task::spawn_blocking(move || {
                    let mut reader = BufReader::new(stdout);
                    let mut addr = String::new();
                    reader.read_line(&mut addr).unwrap();
                    addr
                }),
            )
            .await
            .expect("timed out reading dbus-daemon address")
            .expect("dbus-daemon address reader panicked");
            let address = addr.trim().to_string();
            assert!(!address.is_empty(), "empty dbus-daemon address");
            daemon.address = address;
            daemon
        }
    }

    impl Drop for DbusDaemonGuard {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    let dbus = DbusDaemonGuard::spawn().await;
    let call_entered = Arc::new(Notify::new());

    struct HungUccd {
        entered: Arc<Notify>,
    }
    #[zbus::interface(name = "com.uniwill.uccd")]
    impl HungUccd {
        #[zbus(name = "GetDefaultProfilesJSON")]
        async fn get_default_profiles_json(&self) -> String {
            self.entered.notify_one();
            tokio::time::sleep(Duration::from_secs(30)).await;
            "[]".to_string()
        }
    }

    let svc = "org.test.uccd.tray.hung";
    let _server = zbus::connection::Builder::address(dbus.address.as_str())
        .unwrap()
        .name(svc)
        .unwrap()
        .serve_at(
            "/com/uniwill/uccd",
            HungUccd {
                entered: Arc::clone(&call_entered),
            },
        )
        .unwrap()
        .build()
        .await
        .unwrap();

    let notified = call_entered.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    let mut tray_proc = tokio::process::Command::new(env!("CARGO_BIN_EXE_ucc-desktop-tray"))
        .env("DBUS_SESSION_BUS_ADDRESS", &dbus.address)
        .env("UCCD_DBUS_SERVICE", svc)
        .env("UCCD_DBUS_SESSION", "1")
        .env("UCC_DBUS_TIMEOUT_MS", "5000")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), notified)
        .await
        .expect("TA-14: tray must issue initial GetDefaultProfilesJSON call");
    let pid = nix::unistd::Pid::from_raw(tray_proc.id().unwrap() as i32);
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).unwrap();

    let status = tokio::time::timeout(Duration::from_secs(3), tray_proc.wait())
        .await
        .expect("TA-14: tray must exit within 3s on SIGTERM despite hung D-Bus call")
        .unwrap();
    assert_eq!(status.code(), Some(0));
}
