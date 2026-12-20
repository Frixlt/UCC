// SPDX-License-Identifier: GPL-3.0-or-later
use i_slint_backend_winit::winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};

pub(super) fn shortcut(mods: ModifiersState, key: &Key) -> Option<String> {
    let mut pieces = vec![];
    if mods.control_key() {
        pieces.push("Ctrl")
    }
    if mods.alt_key() {
        pieces.push("Alt")
    }
    if mods.shift_key() {
        pieces.push("Shift")
    }
    if mods.super_key() {
        pieces.push("Super")
    }
    let code = match key {
        Key::Character(s) if s.as_str() == " " => "Space".to_string(),
        Key::Character(s) => s.to_uppercase(),
        Key::Named(NamedKey::Control | NamedKey::Alt | NamedKey::Super | NamedKey::Shift) => {
            return None
        }
        Key::Named(k) => format!("{k:?}"),
        _ => return None,
    };
    if pieces.is_empty()
        && !code
            .strip_prefix('F')
            .is_some_and(|n| n.parse::<u8>().is_ok())
    {
        return None;
    }
    pieces.push(&code);
    Some(pieces.join("+"))
}

pub(super) fn curve_shortcut(
    mods: ModifiersState,
    code: PhysicalKey,
    key: &Key,
) -> Option<&'static str> {
    if !mods.control_key() || mods.alt_key() || mods.super_key() {
        return None;
    }
    let letter = match key {
        Key::Character(s) => s.as_str(),
        _ => "",
    };
    if code == PhysicalKey::Code(KeyCode::KeyZ) || matches!(letter, "z" | "Z" | "я" | "Я") {
        Some(if mods.shift_key() {
            "curve-redo"
        } else {
            "curve-undo"
        })
    } else if code == PhysicalKey::Code(KeyCode::KeyY) || matches!(letter, "y" | "Y" | "н" | "Н")
    {
        Some("curve-redo")
    } else {
        None
    }
}

pub(super) fn reactive_key_label(physical_key: PhysicalKey) -> String {
    let code = match physical_key {
        PhysicalKey::Code(c) => format!("{c:?}"),
        _ => String::new(),
    };
    match code.as_str() {
        "ArrowUp" => "↑",
        "ArrowLeft" => "←",
        "ArrowDown" => "↓",
        "ArrowRight" => "→",
        "Enter" => "↵",
        "Escape" => "Esc",
        "Backspace" => "⌫",
        "Tab" => "↹",
        _ => code
            .strip_prefix("Key")
            .or_else(|| code.strip_prefix("Digit"))
            .unwrap_or(&code),
    }
    .to_owned()
}

#[test]
fn shortcut_capture() {
    let ctrl = ModifiersState::CONTROL;
    assert_eq!(
        shortcut(ctrl, &Key::Character("k".into())).as_deref(),
        Some("Ctrl+K")
    );
    assert_eq!(
        shortcut(ctrl, &Key::Named(NamedKey::Space)).as_deref(),
        Some("Ctrl+Space")
    );
    assert_eq!(
        shortcut(ctrl | ModifiersState::SHIFT, &Key::Character("p".into())).as_deref(),
        Some("Ctrl+Shift+P")
    );
    assert!(shortcut(ModifiersState::empty(), &Key::Character("f".into())).is_none());
    assert_eq!(
        shortcut(ModifiersState::empty(), &Key::Named(NamedKey::F3)).as_deref(),
        Some("F3")
    );
}
