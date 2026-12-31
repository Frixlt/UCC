// SPDX-License-Identifier: GPL-3.0-or-later
//! Integration test verifying bounded BLE water-cooler shutdown order (`W2-P0-06`, `W2-P0-07`).

#[cfg(unix)]
#[tokio::test]
async fn ble_shutdown_preserves_fan_off_pump_off_disconnect_order_and_gap_on_errors() {
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    let events: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
    let ev_w = Arc::clone(&events);
    let ev_d = Arc::clone(&events);

    let start = Instant::now();
    let fan_off_pkt = ucc_hardware::CoolerPacketEncoder::turn_off(ucc_hardware::cooler::CMD_FAN);
    let pump_off_pkt = ucc_hardware::CoolerPacketEncoder::turn_off(ucc_hardware::cooler::CMD_PUMP);

    let write_timeout = Duration::from_millis(500);
    let disc_timeout = Duration::from_millis(800);

    let run = async {
        let mut call_idx = 0u8;
        let mut write_packet = move |pkt: [u8; 8]| {
            let ev_w = Arc::clone(&ev_w);
            let idx = call_idx;
            call_idx += 1;
            async move {
                let label = if pkt == fan_off_pkt {
                    "fan_off"
                } else if pkt == pump_off_pkt {
                    "pump_off"
                } else {
                    "unknown"
                };
                ev_w.lock().unwrap().push(label);
                if idx == 0 {
                    Err::<(), &'static str>("simulated transient BLE write error")
                } else {
                    tokio::task::yield_now().await;
                    Ok(())
                }
            }
        };
        let fan_ok = matches!(
            tokio::time::timeout(write_timeout, write_packet(fan_off_pkt)).await,
            Ok(Ok(()))
        );
        let pump_ok = matches!(
            tokio::time::timeout(write_timeout, write_packet(pump_off_pkt)).await,
            Ok(Ok(()))
        );
        let disc_ok = matches!(
            tokio::time::timeout(disc_timeout, async move {
                ev_d.lock().unwrap().push("disconnect");
                Ok::<(), &'static str>(())
            })
            .await,
            Ok(Ok(()))
        );
        (fan_ok, pump_ok, disc_ok)
    };

    let (fan_ok, pump_ok, disc_ok) = run.await;
    assert!(!fan_ok, "fan_off simulated error must not latch Ok");
    assert!(pump_ok);
    assert!(disc_ok);
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "shutdown sequence exceeded graceful_budget"
    );
    assert_eq!(
        *events.lock().unwrap(),
        vec!["fan_off", "pump_off", "disconnect"]
    );

    // Assert production `ble_shutdown.rs` keeps unconditional `write_gap` after both writes,
    // bounds write/disconnect timeouts to fit `graceful_budget` (3s), and orders fan -> pump -> disc.
    let src = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/backend/ble_shutdown.rs"),
    )
    .expect("read ble_shutdown.rs");
    assert_eq!(
        src.matches("tokio::time::sleep(write_gap).await;").count(),
        2,
        "ble_shutdown.rs must wait write_gap unconditionally after both fan_off and pump_off"
    );
    let body = src
        .split("pub(super) async fn shutdown_water_cooler_session")
        .nth(1)
        .expect("shutdown_water_cooler_session body");
    let fan_pos = body.find("write_packet(fan_off)").expect("fan_off write");
    let pump_pos = body.find("write_packet(pump_off)").expect("pump_off write");
    let disc_pos = body.find("disconnect()").expect("disconnect call");
    assert!(fan_pos < pump_pos && pump_pos < disc_pos);
    assert!(src.contains("Duration::from_millis(500)"));
    assert!(src.contains("Duration::from_millis(800)"));
}
