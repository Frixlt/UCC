// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(unix)]

//! Reproduction tests for confirmed `ucc-dbus` findings on commit `1d07126`:
//! - R02: `ApplyProfile` with charging fields must require `AuthAction::ManageHardware`
//! - R22: D-Bus aliases (`/com/uniwill/uccd` and `/de/uniwill/uccd`, primary + legacy) must share one `OffloadLanes` budget
//! - N29: Polkit timeout must use a non-empty `cancellation_id` and invoke `CancelCheckAuthorization`

use serde_json::json;
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use ucc_dbus::{
    register_uccd_service, AllowAllAuthorizer, AuthAction, Authorizer, DefaultUccdBackend,
    DenyAllAuthorizer, PolkitAuthorizer, TrackingAuthorizer, UccdBackend, UccdLegacyProxy,
    UccdProxy, DBUS_PATH, DBUS_PATH_ALT,
};
use zbus::connection::Builder;
use zbus::zvariant::OwnedValue;

struct PrivateDbusDaemon {
    child: Child,
    address: String,
}

impl PrivateDbusDaemon {
    async fn spawn() -> Self {
        let child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("dbus-daemon must be installed to run private D-Bus reproduction tests");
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

impl Drop for PrivateDbusDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct CountingApplyBackend {
    apply_calls: AtomicUsize,
}

impl UccdBackend for CountingApplyBackend {
    fn apply_profile(&self, _profile_json: &str) -> bool {
        self.apply_calls.fetch_add(1, Ordering::SeqCst);
        true
    }
}

/// R02: Direct charging setters (`SetChargeStartThreshold`) require `AuthAction::ManageHardware`,
/// so `ApplyProfile` containing charging fields (`charging` or `chargeStartThreshold`) must also
/// request `AuthAction::ManageHardware` and refuse to invoke the backend when denied.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r02_apply_profile_with_charging_fields_requires_manage_hardware() {
    let daemon = PrivateDbusDaemon::spawn().await;
    let allow_service = format!("org.test.uccd.r02_allow_{}", std::process::id());
    let deny_service = format!("org.test.uccd.r02_deny_{}", std::process::id());

    let tracker = Arc::new(TrackingAuthorizer::new(true));
    let server_allow = Builder::address(daemon.address.as_str())
        .unwrap()
        .name(allow_service.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    register_uccd_service(
        &server_allow,
        Arc::new(DefaultUccdBackend::new()),
        tracker.clone(),
    )
    .await
    .unwrap();

    let deny_backend = Arc::new(CountingApplyBackend {
        apply_calls: AtomicUsize::new(0),
    });
    let server_deny = Builder::address(daemon.address.as_str())
        .unwrap()
        .name(deny_service.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    register_uccd_service(
        &server_deny,
        deny_backend.clone(),
        Arc::new(DenyAllAuthorizer),
    )
    .await
    .unwrap();

    let client_conn = Builder::address(daemon.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();

    let allow_proxy = UccdProxy::builder(&client_conn)
        .destination(allow_service.as_str())
        .unwrap()
        .path(DBUS_PATH)
        .unwrap()
        .build()
        .await
        .unwrap();
    let deny_proxy = UccdProxy::builder(&client_conn)
        .destination(deny_service.as_str())
        .unwrap()
        .path(DBUS_PATH)
        .unwrap()
        .build()
        .await
        .unwrap();

    // Baseline: direct charging threshold setter requests ManageHardware.
    let _ = allow_proxy.set_charge_start_threshold(60).await.unwrap();

    // Case 1: nested `charging` object inside ApplyProfile payload.
    let nested_charging_profile = json!({
        "id": "r02_nested_charging",
        "name": "R02 Nested Charging",
        "charging": {
            "startThreshold": 60,
            "endThreshold": 80
        }
    })
    .to_string();
    let _ = allow_proxy
        .apply_profile(&nested_charging_profile)
        .await
        .unwrap();

    // Case 2: flat `chargeStartThreshold` field inside ApplyProfile payload.
    let flat_charging_profile = json!({
        "id": "r02_flat_charging",
        "name": "R02 Flat Charging",
        "chargeStartThreshold": 60,
        "chargeEndThreshold": 80
    })
    .to_string();
    let _ = allow_proxy
        .apply_profile(&flat_charging_profile)
        .await
        .unwrap();

    // Denied path must never reach the backend.
    assert!(
        !deny_proxy
            .apply_profile(&nested_charging_profile)
            .await
            .unwrap(),
        "denied ApplyProfile must return false"
    );
    assert_eq!(
        deny_backend.apply_calls.load(Ordering::SeqCst),
        0,
        "denied ApplyProfile must not invoke backend"
    );

    let recorded = tracker.recorded_actions();
    assert_eq!(
        recorded.len(),
        3,
        "expected 3 authorization checks, got {recorded:?}"
    );
    assert_eq!(
        recorded[0].1,
        AuthAction::ManageHardware,
        "SetChargeStartThreshold must require AuthAction::ManageHardware"
    );
    assert_eq!(
        recorded[1].1,
        AuthAction::ManageHardware,
        "R02: ApplyProfile with nested `charging` fields must require AuthAction::ManageHardware, got {:?}",
        recorded[1].1
    );
    assert_eq!(
        recorded[2].1,
        AuthAction::ManageHardware,
        "R02: ApplyProfile with `chargeStartThreshold` must require AuthAction::ManageHardware, got {:?}",
        recorded[2].1
    );
}

struct BlockingWebcamBackend {
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
    released: std::sync::atomic::AtomicBool,
    gate: Arc<tokio::sync::Notify>,
}

impl UccdBackend for BlockingWebcamBackend {
    fn set_webcam(&self, _enabled: bool) -> bool {
        let cur = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.max_in_flight.fetch_max(cur, Ordering::SeqCst);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            if !self.released.load(Ordering::SeqCst) {
                let notified = self.gate.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if !self.released.load(Ordering::SeqCst) {
                    tokio::time::timeout(Duration::from_secs(3), notified)
                        .await
                        .expect("BlockingWebcamBackend gate must be released before timeout");
                }
            }
        });
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        true
    }
}

/// R22: `register_uccd_service` exports primary and legacy interfaces on both `/com/uniwill/uccd`
/// and `/de/uniwill/uccd`. All 4 alias endpoints must share a single `OffloadLanes` budget
/// (`OffloadLane::Display` = 4 permits) rather than multiplying concurrency 4x.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r22_dbus_aliases_share_single_offload_lanes_budget() {
    let daemon = PrivateDbusDaemon::spawn().await;
    let backend = Arc::new(BlockingWebcamBackend {
        in_flight: AtomicUsize::new(0),
        max_in_flight: AtomicUsize::new(0),
        released: std::sync::atomic::AtomicBool::new(false),
        gate: Arc::new(tokio::sync::Notify::new()),
    });
    let bus_name = format!("org.test.uccd.r22_{}", std::process::id());
    let server = Builder::address(daemon.address.as_str())
        .unwrap()
        .name(bus_name.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    register_uccd_service(&server, backend.clone(), Arc::new(AllowAllAuthorizer))
        .await
        .unwrap();

    let client_conn = Builder::address(daemon.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();

    let primary_main = UccdProxy::builder(&client_conn)
        .destination(bus_name.clone())
        .unwrap()
        .path(DBUS_PATH)
        .unwrap()
        .build()
        .await
        .unwrap();
    let legacy_main = UccdLegacyProxy::builder(&client_conn)
        .destination(bus_name.clone())
        .unwrap()
        .path(DBUS_PATH)
        .unwrap()
        .build()
        .await
        .unwrap();
    let primary_alt = UccdProxy::builder(&client_conn)
        .destination(bus_name.clone())
        .unwrap()
        .path(DBUS_PATH_ALT)
        .unwrap()
        .build()
        .await
        .unwrap();
    let legacy_alt = UccdLegacyProxy::builder(&client_conn)
        .destination(bus_name.clone())
        .unwrap()
        .path(DBUS_PATH_ALT)
        .unwrap()
        .build()
        .await
        .unwrap();

    // Dispatch 4 concurrent `SetWebcam` calls (`OffloadLane::Display`, limit 4) per alias endpoint.
    let mut handles = Vec::with_capacity(16);
    for _ in 0..4 {
        let p1 = primary_main.clone();
        handles.push(tokio::spawn(async move { p1.set_webcam(true).await }));
        let p2 = legacy_main.clone();
        handles.push(tokio::spawn(async move { p2.set_webcam(true).await }));
        let p3 = primary_alt.clone();
        handles.push(tokio::spawn(async move { p3.set_webcam(true).await }));
        let p4 = legacy_alt.clone();
        handles.push(tokio::spawn(async move { p4.set_webcam(true).await }));
    }

    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while backend.max_in_flight.load(Ordering::SeqCst) < 4 && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    let peak = backend.max_in_flight.load(Ordering::SeqCst);
    backend.released.store(true, Ordering::SeqCst);
    backend.gate.notify_waiters();
    let mut completed_ok = 0usize;
    for h in handles {
        if h.await.expect("RPC task must not panic").is_ok() {
            completed_ok += 1;
        }
    }

    assert!(
        completed_ok >= 4,
        "R22: expected at least 4 Display-lane RPCs to complete without D-Bus error, got {completed_ok}"
    );
    assert_eq!(
        peak, 4,
        "R22: aliases across {DBUS_PATH} and {DBUS_PATH_ALT} spawned {peak} concurrent Display-lane ops; expected exactly 4"
    );
}

struct MockTimeoutPolkitAuthority {
    received_cancel_ids: Arc<Mutex<Vec<String>>>,
    cancelled_ids: Arc<Mutex<Vec<String>>>,
    cancel_notify: Arc<tokio::sync::Notify>,
}

#[zbus::interface(name = "org.freedesktop.PolicyKit1.Authority")]
impl MockTimeoutPolkitAuthority {
    async fn check_authorization(
        &self,
        _subject: (String, HashMap<String, OwnedValue>),
        _action_id: String,
        _details: HashMap<String, String>,
        _flags: u32,
        cancellation_id: String,
    ) -> (bool, bool, HashMap<String, String>) {
        self.received_cancel_ids
            .lock()
            .unwrap()
            .push(cancellation_id);
        let notified = self.cancel_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        tokio::time::timeout(Duration::from_secs(10), notified)
            .await
            .expect("MockTimeoutPolkitAuthority must receive cancel notification before timeout");
        (false, false, HashMap::new())
    }

    async fn cancel_check_authorization(&self, cancellation_id: String) {
        self.cancelled_ids.lock().unwrap().push(cancellation_id);
        self.cancel_notify.notify_waiters();
    }
}

/// N29: `PolkitAuthorizer` must pass a non-empty `cancellation_id` to Polkit
/// `CheckAuthorization` and invoke `CancelCheckAuthorization` with the matching ID on timeout.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn n29_polkit_timeout_sends_cancel_check_authorization() {
    let daemon = PrivateDbusDaemon::spawn().await;
    let received_cancel_ids = Arc::new(Mutex::new(Vec::new()));
    let cancelled_ids = Arc::new(Mutex::new(Vec::new()));
    let cancel_notify = Arc::new(tokio::sync::Notify::new());

    let _authority_conn = Builder::address(daemon.address.as_str())
        .unwrap()
        .name("org.freedesktop.PolicyKit1")
        .unwrap()
        .serve_at(
            "/org/freedesktop/PolicyKit1/Authority",
            MockTimeoutPolkitAuthority {
                received_cancel_ids: Arc::clone(&received_cancel_ids),
                cancelled_ids: Arc::clone(&cancelled_ids),
                cancel_notify: Arc::clone(&cancel_notify),
            },
        )
        .unwrap()
        .build()
        .await
        .unwrap();

    let caller_conn = Builder::address(daemon.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    let unique = caller_conn
        .unique_name()
        .expect("unique bus name")
        .as_str()
        .to_string();

    let auth = PolkitAuthorizer::new();
    let allowed = auth
        .check_auth(&caller_conn, Some(&unique), AuthAction::Read)
        .await;
    assert!(
        !allowed,
        "N29: timed-out Polkit CheckAuthorization must deny authorization"
    );

    let received = received_cancel_ids.lock().unwrap().clone();
    let cancelled = cancelled_ids.lock().unwrap().clone();
    assert_eq!(
        received.len(),
        1,
        "N29: expected exactly 1 CheckAuthorization call, got {received:?}"
    );
    assert!(
        !received[0].is_empty(),
        "N29: CheckAuthorization must pass a non-empty cancellation_id"
    );
    assert_eq!(
        cancelled, received,
        "N29: CancelCheckAuthorization must be called with the exact matching cancellation_id"
    );
}

struct MockUidQuotaPolkitAuthority {
    control_in_flight: Arc<AtomicUsize>,
    control_calls: Arc<AtomicUsize>,
    manage_hw_calls: Arc<AtomicUsize>,
    released: Arc<AtomicBool>,
    gate: Arc<tokio::sync::Notify>,
}

#[zbus::interface(name = "org.freedesktop.PolicyKit1.Authority")]
impl MockUidQuotaPolkitAuthority {
    async fn check_authorization(
        &self,
        _subject: (String, HashMap<String, OwnedValue>),
        action_id: String,
        _details: HashMap<String, String>,
        _flags: u32,
        _cancellation_id: String,
    ) -> (bool, bool, HashMap<String, String>) {
        if action_id == "com.uniwill.uccd.control" {
            self.control_calls.fetch_add(1, Ordering::SeqCst);
            self.control_in_flight.fetch_add(1, Ordering::SeqCst);
            if !self.released.load(Ordering::SeqCst) {
                let notified = self.gate.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if !self.released.load(Ordering::SeqCst) {
                    tokio::time::timeout(Duration::from_secs(5), notified)
                        .await
                        .expect("MockUidQuotaPolkitAuthority gate must be released before timeout");
                }
            }
            self.control_in_flight.fetch_sub(1, Ordering::SeqCst);
            (true, false, HashMap::new())
        } else {
            self.manage_hw_calls.fetch_add(1, Ordering::SeqCst);
            (true, false, HashMap::new())
        }
    }
}

/// M-SEC-03: Polkit rate-limit quotas must be keyed by Unix UID (shared across distinct D-Bus
/// connections from the same user), and `AuthAction::Control` must be isolated from
/// `AuthAction::ManageHardware`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m_sec_03_polkit_quotas_keyed_by_uid_and_control_isolated_from_manage_hardware() {
    let daemon = PrivateDbusDaemon::spawn().await;
    let control_in_flight = Arc::new(AtomicUsize::new(0));
    let control_calls = Arc::new(AtomicUsize::new(0));
    let manage_hw_calls = Arc::new(AtomicUsize::new(0));
    let released = Arc::new(AtomicBool::new(false));
    let gate = Arc::new(tokio::sync::Notify::new());

    let _authority_conn = Builder::address(daemon.address.as_str())
        .unwrap()
        .name("org.freedesktop.PolicyKit1")
        .unwrap()
        .serve_at(
            "/org/freedesktop/PolicyKit1/Authority",
            MockUidQuotaPolkitAuthority {
                control_in_flight: Arc::clone(&control_in_flight),
                control_calls: Arc::clone(&control_calls),
                manage_hw_calls: Arc::clone(&manage_hw_calls),
                released: Arc::clone(&released),
                gate: Arc::clone(&gate),
            },
        )
        .unwrap()
        .build()
        .await
        .unwrap();

    let conn1 = Builder::address(daemon.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    let conn2 = Builder::address(daemon.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    let unique1 = conn1.unique_name().expect("conn1 unique name").to_string();
    let unique2 = conn2.unique_name().expect("conn2 unique name").to_string();
    assert_ne!(
        unique1, unique2,
        "two client connections must have distinct unique bus names"
    );

    let auth = PolkitAuthorizer::new();
    let c1 = conn1.clone();
    let u1 = unique1.clone();
    let t1 =
        tokio::spawn(async move { auth.check_auth(&c1, Some(&u1), AuthAction::Control).await });

    let c2 = conn2.clone();
    let u2 = unique2.clone();
    let t2 =
        tokio::spawn(async move { auth.check_auth(&c2, Some(&u2), AuthAction::Control).await });

    // Wait until both Control checks (one per connection, same UID) are in-flight at Polkit.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while control_in_flight.load(Ordering::SeqCst) < 2 && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        control_in_flight.load(Ordering::SeqCst),
        2,
        "M-SEC-03: expected 2 in-flight Control checks across two connections"
    );

    // A 3rd Control check for the same UID must be denied immediately even though conn2 only holds 1 slot.
    let third_control = tokio::time::timeout(
        Duration::from_millis(500),
        auth.check_auth(&conn2, Some(&unique2), AuthAction::Control),
    )
    .await
    .expect("M-SEC-03: 3rd Control check must fail fast instead of blocking");
    assert!(
        !third_control,
        "M-SEC-03: Control quota must be keyed by UID across separate connections"
    );
    assert_eq!(
        control_calls.load(Ordering::SeqCst),
        2,
        "M-SEC-03: rejected 3rd Control check must not reach Polkit authority"
    );

    // ManageHardware must remain available while Control quota is saturated.
    let manage_hw_ok = tokio::time::timeout(
        Duration::from_millis(500),
        auth.check_auth(&conn2, Some(&unique2), AuthAction::ManageHardware),
    )
    .await
    .expect("M-SEC-03: ManageHardware must not block when Control quota is saturated");
    assert!(
        manage_hw_ok,
        "M-SEC-03: ManageHardware must remain available while Control quota is exhausted"
    );
    assert_eq!(
        manage_hw_calls.load(Ordering::SeqCst),
        1,
        "M-SEC-03: ManageHardware must reach Polkit independently of Control"
    );

    released.store(true, Ordering::SeqCst);
    gate.notify_waiters();
    assert!(
        t1.await.unwrap(),
        "first Control check should succeed once released"
    );
    assert!(
        t2.await.unwrap(),
        "second Control check should succeed once released"
    );

    // Verify Control quota slots recover after in-flight checks complete.
    assert!(
        auth.check_auth(&conn1, Some(&unique1), AuthAction::Control)
            .await,
        "M-SEC-03: Control quota must recover after in-flight checks complete"
    );
}

/// M-SEC-11: `uccd/com.uniwill.uccd.conf` must symmetrically allow signals for all 4 combinations
/// of `(com.uniwill.uccd, de.uniwill.uccd)` sender and interface in `<policy context="default">`.
#[test]
fn m_sec_11_dbus_conf_allows_de_uniwill_signals_symmetrically() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let conf_path = manifest_dir.join("../../uccd/com.uniwill.uccd.conf");
    let conf = std::fs::read_to_string(&conf_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", conf_path.display()));

    let default_start = conf
        .find("<policy context=\"default\">")
        .expect("com.uniwill.uccd.conf must define `<policy context=\"default\">`");
    let default_section = &conf[default_start..];

    // Normalize whitespace inside `<allow ... />` tags to inspect attribute combinations reliably.
    let mut allow_tags = Vec::new();
    let mut rest = default_section;
    while let Some(start) = rest.find("<allow") {
        let after = &rest[start..];
        let end = after.find("/>").expect("unterminated <allow tag");
        let normalized: String = after[..end + 2]
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        allow_tags.push(normalized);
        rest = &after[end + 2..];
    }

    for sender in ["com.uniwill.uccd", "de.uniwill.uccd"] {
        for iface in ["com.uniwill.uccd", "de.uniwill.uccd"] {
            let expected_sender = format!("receive_sender=\"{sender}\"");
            let expected_iface = format!("receive_interface=\"{iface}\"");
            let found = allow_tags.iter().any(|tag| {
                tag.contains(&expected_sender)
                    && tag.contains("receive_type=\"signal\"")
                    && tag.contains(&expected_iface)
            });
            assert!(
                found,
                "M-SEC-11: com.uniwill.uccd.conf default policy is missing symmetric signal allow rule for sender={sender}, interface={iface}"
            );
        }
    }
}
