// SPDX-License-Identifier: GPL-3.0-or-later
//! Regression checks for P1-31, P1-35, P1-36, P1-37, and P1-38.

use std::fs;
use std::path::PathBuf;

fn crate_file(rel: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()))
}

#[test]
fn p1_31_startup_token_cleared_before_ucc_ipc_spawn() {
    let src = crate_file("src/desktop/mod.rs");
    let clear_pos = src
        .find("activation::clear_startup_activation_token()")
        .expect("clear_startup_activation_token call must exist");
    let spawn_pos = src
        .find(".name(\"ucc-ipc\".into())")
        .expect("ucc-ipc thread spawn must exist");
    assert!(
        clear_pos < spawn_pos,
        "clear_startup_activation_token() must run before spawning ucc-ipc"
    );
    assert_eq!(
        src.matches("activation::clear_startup_activation_token()")
            .count(),
        1,
        "clear_startup_activation_token() should be called once before thread spawn"
    );
}

#[test]
fn p1_35_edit_builtin_reflects_custom_ids() {
    let src = crate_file("src/view/profiles.rs");
    assert!(
        !src.contains("ui.set_edit_builtin(false);"),
        "edit_builtin must not be hardcoded to false"
    );
    assert!(
        src.contains("ui.set_edit_builtin(!custom_ids.contains(&p.id.as_str()));"),
        "edit_builtin must check membership in custom_ids"
    );
}

#[test]
fn p1_36_charge_slider_snaps_when_many_options() {
    let power_view = crate_file("src/view/power.rs");
    assert!(
        power_view.contains("start_avail.contains(&p)"),
        "quick start chips must only include available thresholds"
    );
    assert!(
        power_view.contains("end_avail.contains(&p)"),
        "quick end chips must only include available thresholds"
    );

    let action = crate_file("src/actions/power_dgpu.rs");
    assert!(
        action.contains("snap_charge_threshold(which, n, &avail, other)"),
        "charge action must snap slider values when avail.len() > 6"
    );
}

#[test]
fn p1_37_general_tab_shortcut_reset_uses_ctrl_k() {
    let slint = crate_file("ui/pages/settings/general_tab.slint");
    assert!(
        slint.contains("if root.shortcut != \"Ctrl+K\": ActionButton"),
        "Reset button condition must compare against default Ctrl+K"
    );
    assert!(
        !slint.contains("root.shortcut != \"Ctrl+Space\""),
        "Stale Ctrl+Space default check must be removed"
    );

    let settings = crate_file("src/settings.rs");
    assert!(
        settings.contains("shortcut: \"Ctrl+K\".into()"),
        "Preferences::default().shortcut must remain Ctrl+K"
    );
}

#[test]
fn p1_38_settings_effective_alpha_uses_effective_theme() {
    let src = crate_file("src/view/settings.rs");
    assert!(
        src.contains("let eff_theme = p.effective_theme(v.system_dark);"),
        "update_settings must compute effective theme"
    );
    assert!(
        !src.contains("p.theme >= 2"),
        "effective_alpha calculation must not read raw p.theme >= 2"
    );
    assert!(
        src.matches("opaque || eff_theme >= 2").count() == 3,
        "w_eff, s_eff, and c_eff must all check eff_theme >= 2"
    );
}
