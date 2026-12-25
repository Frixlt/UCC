// SPDX-License-Identifier: GPL-3.0-or-later

use ksni::MenuItem;
use tokio::sync::{mpsc, watch};
use ucc_desktop::tray::{TrayAction, UccTray, NO_ACTIVE_PROFILE};

#[test]
fn test_tray_menu_structure_and_actions() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let profiles = vec![
        "Office".to_string(),
        "Gaming".to_string(),
        "Turbo".to_string(),
    ];
    let mut tray = UccTray::new(profiles, 1, tx);

    // Test title, ID, icon and tooltip
    assert_eq!(ksni::Tray::id(&tray), "ucc-rusted");
    assert_eq!(ksni::Tray::title(&tray), "ucc-rusted");
    assert_eq!(ksni::Tray::icon_name(&tray), "ucc-tray");
    let tooltip = ksni::Tray::tool_tip(&tray);
    assert_eq!(tooltip.title, "ucc-rusted");
    assert!(tooltip.description.contains("Gaming"));

    // Test activate sends OpenGui action
    ksni::Tray::activate(&mut tray, 0, 0);
    assert!(matches!(rx.try_recv().unwrap(), TrayAction::OpenGui(_)));

    // Verify clean menu labels without verbose "(click ...)" suffixes
    let menu = ksni::Tray::menu(&tray);
    assert!(menu.len() >= 5); // OpenGui, ServiceUnavailable(hidden), Separator, RadioGroup, Separator, Fan, WaterCooler, Separator, Quit
    for item in &menu {
        if let MenuItem::Standard(std_item) = item {
            assert!(
                !std_item.label.contains("(click"),
                "unexpected verbose hint in tray label: {}",
                std_item.label
            );
        }
    }

    // Change profile
    tray.set_active_profile(Some(2), None);
    assert!(ksni::Tray::tool_tip(&tray).description.contains("Turbo"));
    // Change water cooler status
    tray.set_water_cooler_connected(true);
    assert!(ksni::Tray::tool_tip(&tray)
        .description
        .contains("Water Cooler: Connected"));

    // TA-11: Distinguish enabled+disconnected ("Searching...") vs disabled ("Off")
    tray.set_water_cooler_connected(false);
    tray.set_water_cooler_enabled(false);
    assert!(ksni::Tray::tool_tip(&tray)
        .description
        .contains("Water Cooler: Off"));
    assert!(ksni::Tray::menu(&tray)
        .iter()
        .any(|item| matches!(item, MenuItem::Standard(s) if s.label == "Water Cooler: Off")));

    tray.set_water_cooler_enabled(true);
    assert!(ksni::Tray::tool_tip(&tray)
        .description
        .contains("Water Cooler: Searching..."));
    assert!(ksni::Tray::menu(&tray).iter().any(
        |item| matches!(item, MenuItem::Standard(s) if s.label == "Water Cooler: Searching...")
    ));
}

#[test]
fn service_unavailable_item_has_constant_index_and_toggles_visibility_without_layout_churn() {
    let (tx, _rx) = mpsc::channel(4);
    let (quit_tx, _quit_rx) = watch::channel(false);
    let tray = UccTray::new_bounded_with_quit(
        vec!["Office".to_string(), "Gaming".to_string()],
        Some(0),
        false,
        tx,
        quit_tx,
    );

    assert!(!tray.is_daemon_connected());
    let menu_disconnected = ksni::Tray::menu(&tray);
    match &menu_disconnected[0] {
        MenuItem::Standard(item) => {
            assert_eq!(item.label, "Service unavailable (reconnecting...)");
            assert!(!item.enabled);
            assert!(item.visible);
        }
        other => panic!("expected Service unavailable item at index 0, got {other:?}"),
    }

    tray.set_daemon_connected(true);
    let menu_connected = ksni::Tray::menu(&tray);
    assert_eq!(
        menu_disconnected.len(),
        menu_connected.len(),
        "menu item count must remain constant across daemon connect/disconnect to prevent DBusMenu layout churn"
    );
    match &menu_connected[0] {
        MenuItem::Standard(item) => {
            assert_eq!(item.label, "Service unavailable (reconnecting...)");
            assert!(!item.enabled);
            assert!(!item.visible);
        }
        other => panic!("expected Service unavailable item at index 0, got {other:?}"),
    }
}

#[test]
fn quit_action_uses_dedicated_channel_and_is_not_dropped_under_backpressure() {
    let (tx, _rx) = mpsc::channel(1);
    let (quit_tx, quit_rx) = watch::channel(false);
    let mut tray =
        UccTray::new_bounded_with_quit(vec!["Office".to_string()], Some(0), true, tx, quit_tx);

    // Fill the bounded action channel to capacity so any further try_send() would be dropped.
    ksni::Tray::activate(&mut tray, 0, 0);
    ksni::Tray::activate(&mut tray, 0, 0);

    let menu = ksni::Tray::menu(&tray);
    let quit_item = menu
        .into_iter()
        .find_map(|item| match item {
            MenuItem::Standard(s) if s.label == "Quit" => Some(s),
            _ => None,
        })
        .expect("Quit item must exist in tray menu");

    assert!(!*quit_rx.borrow());
    (quit_item.activate)(&mut tray);
    assert!(
        *quit_rx.borrow(),
        "Quit must be delivered via dedicated watch channel even when bounded action queue is full"
    );
}

#[test]
fn preview_mode_uses_preview_sni_id_and_disables_mutating_items() {
    let (tx, mut rx) = mpsc::channel(8);
    let (quit_tx, quit_rx) = watch::channel(false);
    let mut tray = UccTray::new_bounded_with_quit(
        vec!["Office".to_string(), "Gaming".to_string()],
        Some(0),
        true,
        tx,
        quit_tx,
    )
    .with_preview(true)
    .with_water_cooler_supported(true);

    assert!(tray.is_preview());
    assert_eq!(ksni::Tray::id(&tray), UccTray::TRAY_PREVIEW_ID);
    assert_eq!(ksni::Tray::id(&tray), "ucc-rusted-preview");

    let menu = ksni::Tray::menu(&tray);
    let mut has_open_control_center = false;
    let mut quit_enabled = false;
    let mut radio_disabled = false;
    let mut fan_disabled = false;
    let mut wc_disabled = false;

    for item in menu {
        match item {
            MenuItem::Standard(std_item) => {
                if std_item.label == "Open Control Center" {
                    has_open_control_center = true;
                } else if std_item.label == "Quit" {
                    quit_enabled = std_item.enabled;
                    (std_item.activate)(&mut tray);
                } else if std_item.label.starts_with("Fan:") {
                    fan_disabled = !std_item.enabled;
                    (std_item.activate)(&mut tray);
                } else if std_item.label.starts_with("Water Cooler:") {
                    wc_disabled = !std_item.enabled;
                    (std_item.activate)(&mut tray);
                }
            }
            MenuItem::RadioGroup(rg) => {
                radio_disabled = rg.options.iter().all(|opt| !opt.enabled);
                (rg.select)(&mut tray, 1);
            }
            _ => {}
        }
    }

    assert!(
        !has_open_control_center,
        "Open Control Center must not appear in the tray context menu"
    );
    ksni::Tray::activate(&mut tray, 0, 0);
    assert!(
        matches!(rx.try_recv(), Ok(TrayAction::OpenGui(_))),
        "left-click activate must still emit OpenGui in preview mode"
    );
    assert!(quit_enabled, "Quit must remain enabled in preview mode");
    assert!(
        *quit_rx.borrow(),
        "Quit must still trigger shutdown in preview mode"
    );
    assert!(
        radio_disabled,
        "profile radio options must be disabled in preview mode"
    );
    assert!(fan_disabled, "fan toggle must be disabled in preview mode");
    assert!(
        wc_disabled,
        "water cooler toggle must be disabled in preview mode"
    );
    assert!(
        rx.try_recv().is_err(),
        "disabled mutating controls in preview mode must not enqueue TrayAction"
    );
}

#[test]
fn r6_1_unapplied_or_none_active_profile_leaves_radio_unselected_and_displays_label() {
    let (tx, _rx) = mpsc::channel(4);
    let (quit_tx, _quit_rx) = watch::channel(false);
    let profiles = vec!["Office".to_string(), "Gaming".to_string()];
    let mut tray = UccTray::new_bounded_with_quit(profiles.clone(), None, true, tx, quit_tx)
        .with_active_profile_label(Some("Hardware Baseline (Unapplied)".to_string()));

    let tooltip = ksni::Tray::tool_tip(&tray);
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

    let radio = ksni::Tray::menu(&tray)
        .into_iter()
        .find_map(|item| match item {
            MenuItem::RadioGroup(rg) => Some(rg),
            _ => None,
        })
        .expect("RadioGroup must exist in tray menu");
    assert_eq!(radio.selected, NO_ACTIVE_PROFILE);
    assert!(
        radio.selected >= radio.options.len(),
        "no radio item may be checked when active_idx is None"
    );

    // Out-of-range active index without label must fall back to "Unknown", never profiles[0].
    tray.set_active_profile(Some(99), None);
    let tooltip_unknown = ksni::Tray::tool_tip(&tray);
    assert!(tooltip_unknown.description.contains("Profile: Unknown"));
    assert!(!tooltip_unknown.description.contains("Office"));

    // Updating profiles with active_idx = None and a label keeps RadioGroup unselected.
    tray.set_profiles(
        profiles,
        None,
        Some("Hardware Baseline (Unapplied)".to_string()),
    );
    let radio_after = ksni::Tray::menu(&tray)
        .into_iter()
        .find_map(|item| match item {
            MenuItem::RadioGroup(rg) => Some(rg),
            _ => None,
        })
        .expect("RadioGroup must exist after set_profiles");
    assert_eq!(radio_after.selected, NO_ACTIVE_PROFILE);
    assert!(ksni::Tray::tool_tip(&tray)
        .description
        .contains("Profile: Hardware Baseline (Unapplied)"));
}

#[test]
fn r6_1_select_profile_emits_profile_id_not_positional_index() {
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let (quit_tx, _quit_rx) = tokio::sync::watch::channel(false);
    let mut tray = UccTray::new_bounded_with_quit(
        vec!["Quiet".into(), "Performance".into()],
        Some(0),
        true,
        tx,
        quit_tx,
    )
    .with_profile_ids(vec!["id-quiet".into(), "id-perf".into()]);

    let menu = ksni::Tray::menu(&tray);
    let radio = menu
        .into_iter()
        .find_map(|item| match item {
            ksni::MenuItem::RadioGroup(rg) => Some(rg),
            _ => None,
        })
        .expect("RadioGroup must exist");

    (radio.select)(&mut tray, 1);
    assert_eq!(
        rx.try_recv().ok(),
        Some(TrayAction::SelectProfile("id-perf".to_string())),
        "SelectProfile must carry the concrete profile_id captured at click time"
    );
}
