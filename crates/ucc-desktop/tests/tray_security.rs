// SPDX-License-Identifier: GPL-3.0-or-later

//! Behavioral security & invariant tests for `ucc-desktop` public APIs.

use ksni::Tray;
use tokio::sync::mpsc;
use ucc_desktop::{find_gui_binary, ProcessTerminator, SessionPaths, SessionReader, UccTray};

#[test]
fn t_desk_01_tray_preview_and_production_ids_are_isolated() {
    let (tx, _rx) = mpsc::channel(4);
    let prod = UccTray::new_bounded(vec!["Balanced".into()], 0, tx.clone());
    assert_eq!(prod.id(), UccTray::TRAY_ID);
    assert!(!prod.menu().is_empty());

    let preview = UccTray::new_bounded(vec!["Balanced".into()], 0, tx).with_preview(true);
    assert_eq!(preview.id(), UccTray::TRAY_PREVIEW_ID);
    assert_eq!(preview.title(), "ucc-rusted");
}

#[test]
fn t_desk_02_session_reader_d3cold_safe_snapshot() {
    let reader = SessionReader::new(SessionPaths::default());
    // Must never panic or wake sleeping NVIDIA GPUs (reads sysfs/proc only).
    let snap = reader.snapshot(false);
    assert!(!snap.gpu_state.is_empty());
    assert!(!snap.processes_sampled);
    assert!(snap.processes.is_empty());
}

#[tokio::test]
async fn t_desk_03_pidfd_terminator_and_launcher_handle_edge_cases() {
    let terminator = ProcessTerminator::new(SessionPaths::default());
    let report = terminator.terminate(&[]).await;
    assert_eq!(report.terminated, 0);
    assert!(report.errors.is_empty());
    // find_gui_binary must never panic regardless of PATH contents.
    let _ = find_gui_binary();
}
