// SPDX-License-Identifier: GPL-3.0-or-later

#![cfg(unix)]
mod common;

use common::{connect_on_bus, run_cli_on_bus_timeout, unique_service_name, PrivateDbusDaemon};
use serde_json::Value;
use std::{collections::HashMap, sync::Arc};
use ucc_dbus::{register_uccd_service, AllowAllAuthorizer, UccdBackend, DBUS_PATH};
use zbus::zvariant::OwnedValue;

struct WideSample;
impl UccdBackend for WideSample {
    fn get_fan_data_cpu(&self) -> HashMap<String, OwnedValue> {
        HashMap::from([("speed".to_string(), OwnedValue::from((1_u64 << 32) + 65))])
    }
}

struct SlowService;
#[zbus::interface(name = "com.uniwill.uccd")]
impl SlowService {
    #[zbus(name = "GetDeviceName")]
    fn device_name(&self) -> &str {
        "audit"
    }

    #[zbus(name = "GetActiveProfileJSON")]
    async fn active_profile_json(&self) -> String {
        std::future::pending().await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_does_not_wrap_out_of_range_dbus_fan_sample() {
    let daemon = PrivateDbusDaemon::spawn().await;
    let bus_name = unique_service_name("sample");
    let conn = connect_on_bus(&daemon.address, &bus_name).await;
    register_uccd_service(&conn, Arc::new(WideSample), Arc::new(AllowAllAuthorizer))
        .await
        .unwrap();
    let output =
        run_cli_on_bus_timeout(&daemon.address, &bus_name, "5s", &["status", "--json"]).await;
    assert!(output.status.success(), "{output:?}");
    let data: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        data["cpu"]["fanPercent"].is_null(),
        "fake reading accepted: {}",
        data["cpu"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_handshake_status_rpc_has_a_deadline() {
    let daemon = PrivateDbusDaemon::spawn().await;
    let bus_name = unique_service_name("deadline");
    let conn = connect_on_bus(&daemon.address, &bus_name).await;
    conn.object_server()
        .at(DBUS_PATH, SlowService)
        .await
        .unwrap();
    let output =
        run_cli_on_bus_timeout(&daemon.address, &bus_name, "20s", &["status", "--json"]).await;
    assert_ne!(
        output.status.code(),
        Some(124),
        "handshake completed, command blocked waiting for later RPC"
    );
}
