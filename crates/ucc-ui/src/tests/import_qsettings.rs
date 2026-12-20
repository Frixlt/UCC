// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::settings::import_qsettings::{apply_qsettings, unescape_qsettings_value};

#[test]
fn qsettings_parses_full_fields_and_sections() {
    let ini = r#"
# legacy Qt6 config
; semicolon comment
[General]
language=en_US
theme=hclight
theme_auto=true
animationsEnabled=false
polling_interval=1000
tray_enabled=false
start_minimized=true
temperature_unit=fahrenheit

[window]
size=@Size(1440 900)
pos=@Point(120 40)
"#;
    let mut pref = Preferences::default();
    assert!(apply_qsettings(&mut pref, ini));
    assert!(pref.english);
    assert_eq!(pref.theme, 3);
    assert!(pref.theme_auto);
    assert_eq!(pref.motion, 0);
    assert_eq!(pref.interval, 1); // 1000 ms
    assert!(!pref.tray_enabled);
    assert!(pref.start_minimized);
    assert!(pref.fahrenheit);
    assert_eq!(pref.window_size, Some([1440, 900]));
    assert_eq!(pref.window_pos, Some([120, 40]));
}

#[test]
fn qsettings_handles_escaping_and_malformed_lines() {
    assert_eq!(
        unescape_qsettings_value(r#""hello\nworld\t\\\"\x0021""#),
        "hello\nworld\t\\\"!"
    );
    assert_eq!(unescape_qsettings_value("plain"), "plain");

    let bad = r#"
no_equals_here
=missing_key
theme=not_a_theme
polling_interval=not_a_number
polling_interval=9999999
[window]
size=@Size(0 -5)
pos=@Point(10 20 30)
language="en_GB"
"#;
    let mut pref = Preferences::default();
    assert!(apply_qsettings(&mut pref, bad));
    assert!(pref.english);
    assert_eq!(pref.theme, 0);
    assert_eq!(pref.window_size, None);
    assert_eq!(pref.window_pos, None);
}

#[test]
fn qsettings_import_is_idempotent_and_preserves_existing_appearance() {
    let ini = "[General]\nlocale=en_US\ntheme=light\nstartMinimized=true\ntemp_unit=F\n";
    let mut pref = Preferences::default();
    assert!(apply_qsettings(&mut pref, ini));
    let first = serde_json::to_value(&pref).expect("serialize first");
    assert!(apply_qsettings(&mut pref, ini));
    let second = serde_json::to_value(&pref).expect("serialize second");
    assert_eq!(first, second);

    // When appearance.json already exists or qsettings_imported is true, migration is skipped.
    let mut existing = Preferences::default();
    assert!(!crate::settings::import_qsettings::import_qsettings_if_needed(&mut existing, true));
    let mut already_done = Preferences {
        qsettings_imported: true,
        ..Preferences::default()
    };
    assert!(
        !crate::settings::import_qsettings::import_qsettings_if_needed(&mut already_done, false)
    );
}
