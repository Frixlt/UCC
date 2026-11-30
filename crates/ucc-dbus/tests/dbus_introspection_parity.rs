#![cfg(unix)]
// SPDX-License-Identifier: GPL-3.0-or-later
use std::sync::Arc;
use ucc_dbus::{register_uccd_service, AllowAllAuthorizer, DefaultUccdBackend};
use zbus::{connection::Builder, fdo::IntrospectableProxy};

#[tokio::test]
async fn export_introspection() {
    let name = format!("com.uniwill.uccd.v4_audit_{}", std::process::id());
    let conn = Builder::session()
        .unwrap()
        .name(name.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    register_uccd_service(
        &conn,
        Arc::new(DefaultUccdBackend),
        Arc::new(AllowAllAuthorizer),
    )
    .await
    .unwrap();
    let client = Builder::session().unwrap().build().await.unwrap();
    let mut xmls = Vec::new();
    for path in ["/com/uniwill/uccd", "/de/uniwill/uccd"] {
        let proxy = IntrospectableProxy::builder(&client)
            .destination(name.as_str())
            .unwrap()
            .path(path)
            .unwrap()
            .build()
            .await
            .unwrap();
        let xml = proxy.introspect().await.unwrap();
        assert!(
            xml.contains("interface name=\"com.uniwill.uccd\""),
            "{path} introspection must expose com.uniwill.uccd"
        );
        xmls.push(xml);
    }
    assert_eq!(
        xmls[0], xmls[1],
        "primary and alias object paths must expose identical introspection XML"
    );
}
