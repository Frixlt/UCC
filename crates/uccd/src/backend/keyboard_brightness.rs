// SPDX-License-Identifier: GPL-3.0-or-later

//! Per-profile keyboard backlight brightness resolution and scaling (`Issue #89`).

use super::lighting_power::KeyboardRollbackSnapshot;
use ucc_core::{KeyboardBacklightState, UccProfile};

/// Returns the requested per-profile keyboard backlight brightness percentage (`0..=100`)
/// when `profile.keyboard.use_brightness` is enabled.
pub(super) fn profile_keyboard_brightness_pct(profile: &UccProfile) -> Option<u8> {
    profile
        .keyboard
        .use_brightness
        .then(|| profile.keyboard.brightness.map(|b| b.min(100)))
        .flatten()
}

/// Scales a percentage (`0..=100`) into the hardware `0..=max_brightness` range (clamped to `u8`).
pub(super) fn scale_pct_to_raw(pct: u8, max_brightness: u32) -> u8 {
    if max_brightness == 0 {
        return 0;
    }
    let max_b = max_brightness.min(u32::from(u8::MAX));
    ((u32::from(pct.min(100)) * max_b + 50) / 100).min(max_b) as u8
}

/// Resolves the effective [`KeyboardBacklightState`] list to apply for a profile activation.
///
/// - If a linked keyboard lighting profile provides `linked_states`, applies an optional
///   per-profile `brightness_pct` override on top of those states.
/// - If no keyboard lighting profile is linked but `brightness_pct` is `Some(pct)`, preserves
///   current zone colors from the live hardware snapshot (or saved settings, falling back to
///   white) and applies the scaled brightness.
pub(super) fn resolve_effective_keyboard_states(
    linked_states: Option<Vec<KeyboardBacklightState>>,
    brightness_pct: Option<u8>,
    max_brightness: u32,
    current_snap: Option<&KeyboardRollbackSnapshot>,
    saved_states: Option<&[KeyboardBacklightState]>,
) -> Option<Vec<KeyboardBacklightState>> {
    match (linked_states, brightness_pct) {
        (Some(mut states), Some(pct)) => {
            let raw = scale_pct_to_raw(pct, max_brightness);
            for st in &mut states {
                st.brightness = raw;
            }
            Some(states)
        }
        (Some(states), None) => Some(states),
        (None, Some(pct)) => {
            let raw = scale_pct_to_raw(pct, max_brightness);
            let mut base = current_snap
                .and_then(|s| (!s.0.states.is_empty()).then(|| s.0.states.clone()))
                .or_else(|| current_snap.and_then(|s| s.1.clone()))
                .or_else(|| saved_states.filter(|s| !s.is_empty()).map(<[_]>::to_vec))
                .unwrap_or_else(|| {
                    vec![KeyboardBacklightState {
                        brightness: raw,
                        red: 255,
                        green: 255,
                        blue: 255,
                    }]
                });
            for st in &mut base {
                st.brightness = raw;
            }
            Some(base)
        }
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ucc_lighting::KeyboardHardwareSnapshot;

    #[test]
    fn issue89_scales_percentage_across_hardware_caps() {
        assert_eq!(scale_pct_to_raw(0, 255), 0);
        assert_eq!(scale_pct_to_raw(50, 255), 128);
        assert_eq!(scale_pct_to_raw(100, 255), 255);
        assert_eq!(scale_pct_to_raw(50, 50), 25);
        assert_eq!(scale_pct_to_raw(100, 50), 50);
        assert_eq!(scale_pct_to_raw(150, 50), 50);
        assert_eq!(scale_pct_to_raw(0, 0), 0);
        assert_eq!(scale_pct_to_raw(50, 0), 0);
        assert_eq!(scale_pct_to_raw(100, 0), 0);
    }

    #[test]
    fn issue89_profile_keyboard_brightness_requires_use_brightness_flag() {
        let mut p = UccProfile::new("test", "Test");
        p.keyboard.brightness = Some(75);
        p.keyboard.use_brightness = false;
        assert_eq!(profile_keyboard_brightness_pct(&p), None);

        p.keyboard.use_brightness = true;
        assert_eq!(profile_keyboard_brightness_pct(&p), Some(75));
    }

    #[test]
    fn issue89_resolves_states_preserving_colors_or_overriding_linked_profile() {
        let snap = (
            KeyboardHardwareSnapshot {
                states: vec![KeyboardBacklightState {
                    brightness: 200,
                    red: 10,
                    green: 20,
                    blue: 30,
                }],
                brightness: Some(200),
                colors: Vec::new(),
            },
            None,
        );

        // Without linked profile: preserves current RGB and scales brightness to 40% of 50 = 20
        let resolved =
            resolve_effective_keyboard_states(None, Some(40), 50, Some(&snap), None).unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].brightness, 20);
        assert_eq!(
            (resolved[0].red, resolved[0].green, resolved[0].blue),
            (10, 20, 30)
        );

        // With linked profile + brightness override: keeps linked RGB, overrides brightness
        let linked = vec![KeyboardBacklightState {
            brightness: 255,
            red: 0,
            green: 128,
            blue: 255,
        }];
        let overridden =
            resolve_effective_keyboard_states(Some(linked), Some(0), 255, Some(&snap), None)
                .unwrap();
        assert_eq!(overridden[0].brightness, 0);
        assert_eq!(overridden[0].green, 128);
    }
}
