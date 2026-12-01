// SPDX-License-Identifier: GPL-3.0-or-later

//! Behavioral regression tests for `ucc-desktop` tray menu state and channel lifecycle.

use ksni::Tray;
use tokio::sync::mpsc;
use ucc_desktop::{TrayAction, UccTray};

#[tokio::test]
async fn v2_p2_16_tray_action_channel_close_and_menu_state() {
    let (tx, mut rx) = mpsc::channel::<TrayAction>(4);
    let tray = UccTray::new_bounded(vec!["Balanced".into(), "Performance".into()], 0, tx.clone());
    assert!(
        !tray.menu().is_empty(),
        "connected tray must expose menu items"
    );
    assert_eq!(tray.id(), UccTray::TRAY_ID);

    let preview_tray = UccTray::new_bounded(vec!["Balanced".into()], 0, tx).with_preview(true);
    assert_eq!(preview_tray.id(), UccTray::TRAY_PREVIEW_ID);
    assert_eq!(preview_tray.title(), "ucc-rusted");

    drop(tray);
    drop(preview_tray);
    assert!(
        rx.recv().await.is_none(),
        "closing all tray senders must terminate rx.recv() with None"
    );
}
