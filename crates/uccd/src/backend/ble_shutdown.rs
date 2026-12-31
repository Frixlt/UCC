// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded BLE water-cooler shutdown sequencing (`W2-P0-06`, `W2-P0-07`).

#[cfg(any(unix, test))]
use std::time::Duration;
#[cfg(unix)]
use ucc_hardware::BluezGattSession;

#[cfg(unix)]
pub(super) async fn shutdown_ble_session(sess: BluezGattSession) {
    let _ = shutdown_water_cooler_session(
        |p| sess.write_packet(p),
        || sess.disconnect(),
        Duration::from_millis(500),
        Duration::from_millis(800),
        ucc_hardware::BLE_WRITE_GAP,
    )
    .await;
}

/// Explicitly stops the water cooler fan and pump before tearing down BLE so the
/// LCT/Aquaris firmware does not trigger its lost-link watchdog spin-up on reboot/shutdown.
#[cfg(any(unix, test))]
pub(super) async fn shutdown_water_cooler_session<W, WF, D, DF, E>(
    mut write_packet: W,
    disconnect: D,
    write_timeout: Duration,
    disconnect_timeout: Duration,
    write_gap: Duration,
) -> (bool, bool, bool)
where
    W: FnMut([u8; 8]) -> WF,
    WF: std::future::Future<Output = Result<(), E>>,
    D: FnOnce() -> DF,
    DF: std::future::Future<Output = Result<(), E>>,
    E: std::fmt::Display,
{
    let fan_off = ucc_hardware::CoolerPacketEncoder::turn_off(ucc_hardware::cooler::CMD_FAN);
    let pump_off = ucc_hardware::CoolerPacketEncoder::turn_off(ucc_hardware::cooler::CMD_PUMP);
    let fan_ok = matches!(
        tokio::time::timeout(write_timeout, write_packet(fan_off)).await,
        Ok(Ok(()))
    );
    if !fan_ok {
        tracing::warn!("Failed or timed out sending water cooler fan-off command during shutdown");
    }
    tokio::time::sleep(write_gap).await;
    let pump_ok = matches!(
        tokio::time::timeout(write_timeout, write_packet(pump_off)).await,
        Ok(Ok(()))
    );
    if !pump_ok {
        tracing::warn!("Failed or timed out sending water cooler pump-off command during shutdown");
    }
    tokio::time::sleep(write_gap).await;
    let disc_ok = match tokio::time::timeout(disconnect_timeout, disconnect()).await {
        Ok(Ok(())) => true,
        Ok(Err(err)) => {
            tracing::warn!(%err, "Failed to disconnect water cooler BLE session during shutdown");
            false
        }
        Err(_) => {
            tracing::warn!("Timed out disconnecting water cooler BLE session during shutdown");
            false
        }
    };
    (fan_ok, pump_ok, disc_ok)
}
