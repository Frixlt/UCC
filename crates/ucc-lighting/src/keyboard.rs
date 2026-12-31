// SPDX-License-Identifier: GPL-3.0-or-later

//! Per-key / multi-zone keyboard backlight controller (`M6.1`–`M6.2`).

use crate::transport::{KeyboardCapabilities, LightingError, LightingTransport, RgbColor};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use ucc_core::KeyboardBacklightState;

/// Calibrated Mechrevo / Uniwill 0x1A per-key physical LED ID constants (`M6.1`).
pub const MECHREVO_LCTRL_LED_ID: u32 = 0;
pub const MECHREVO_LSHIFT_LED_ID: u32 = 21;
pub const MECHREVO_ENTER_LED_ID: u32 = 56;
pub const MECHREVO_EXPECTED_ZONES: usize = 126;
pub const MECHREVO_PHYSICAL_KEY_COUNT: usize = 101;

#[derive(Debug, Deserialize)]
struct KeyboardStateDto {
    #[serde(default)]
    brightness: i64,
    #[serde(default)]
    red: i64,
    #[serde(default)]
    green: i64,
    #[serde(default)]
    blue: i64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct KeyboardCapabilitiesJson<'a> {
    modes: [u8; 1],
    zones: usize,
    max_brightness: u32,
    #[serde(skip_serializing_if = "is_zero_u8")]
    max_red: u8,
    #[serde(skip_serializing_if = "is_zero_u8")]
    max_green: u8,
    #[serde(skip_serializing_if = "is_zero_u8")]
    max_blue: u8,
    led_ids: &'a [u32],
}

fn is_zero_u8(v: &u8) -> bool {
    *v == 0
}

/// RAII guard guaranteeing `buffer_input` is disabled on scope exit while reporting enable/release I/O errors (`W1-06`).
pub struct BufferInputGuard {
    transport: Arc<dyn LightingTransport>,
    released: bool,
}

impl BufferInputGuard {
    pub fn acquire(transport: Arc<dyn LightingTransport>) -> Result<Self, LightingError> {
        transport.set_keyboard_buffer_input(true)?;
        Ok(Self {
            transport,
            released: false,
        })
    }

    pub fn release(mut self) -> Result<(), LightingError> {
        self.released = true;
        self.transport.set_keyboard_buffer_input(false)?;
        Ok(())
    }
}

impl Drop for BufferInputGuard {
    fn drop(&mut self) {
        if !self.released {
            let _ = self.transport.set_keyboard_buffer_input(false);
        }
    }
}

/// Maps `states` to hardware zone colors matching physical `caps.led_ids` (`W1-13`).
///
/// - When `states.len() > caps.zones` (e.g. a 126-zone profile applied to hardware missing optional
///   keys), indexes by physical `led_id` so `LCtrl (0)`, `LShift (21)`, and `Enter (56)` never
///   shift to neighboring keys.
/// - When `states.len() <= caps.zones` (partial/compact legacy update), returns only `states.len()`
///   colors so untouched trailing zones keep their existing hardware colors.
pub fn map_states_by_led_id(
    caps: &KeyboardCapabilities,
    states: &[KeyboardBacklightState],
) -> Vec<RgbColor> {
    if states.len() > caps.zones && caps.led_ids.len() == caps.zones {
        caps.led_ids
            .iter()
            .map(|&led_id| {
                states
                    .get(led_id as usize)
                    .map(|s| RgbColor::new(s.red, s.green, s.blue))
                    .unwrap_or(RgbColor::BLACK)
            })
            .collect()
    } else {
        states
            .iter()
            .take(caps.zones)
            .map(|s| RgbColor::new(s.red, s.green, s.blue))
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyboardHardwareSnapshot {
    pub colors: Vec<RgbColor>,
    pub brightness: Option<u32>,
    pub states: Vec<KeyboardBacklightState>,
}

/// Synchronous keyboard backlight controller matching `KeyboardBacklightController.hpp`.
pub struct KeyboardBacklightController {
    transport: Arc<dyn LightingTransport>,
    capabilities: Option<KeyboardCapabilities>,
    current_states: Vec<KeyboardBacklightState>,
    current_effect: Option<crate::transport::HwEffectSpec>,
}

impl KeyboardBacklightController {
    pub fn new(transport: Arc<dyn LightingTransport>) -> Self {
        Self {
            transport,
            capabilities: None,
            current_states: Vec::new(),
            current_effect: None,
        }
    }

    /// Probes hardware via [`LightingTransport`] and returns serialized capabilities JSON (`"null"` if absent).
    pub fn init(&mut self) -> Result<String, LightingError> {
        self.capabilities = self.transport.detect_keyboard()?;
        Ok(self.capabilities_json())
    }

    /// Populates `current_states` from physical LED hardware when no state has been recorded yet.
    pub fn hydrate_from_hardware(&mut self) {
        if !self.current_states.is_empty() {
            return;
        }
        let Some(caps) = self.capabilities.as_ref().filter(|c| c.zones > 0) else {
            return;
        };
        if caps.max_red == 0 {
            let Some(raw_br) = self.transport.read_keyboard_brightness().ok().flatten() else {
                return;
            };
            let brightness = raw_br.min(caps.max_brightness).min(u8::MAX as u32) as u8;
            self.current_states = vec![
                KeyboardBacklightState {
                    brightness,
                    red: 0,
                    green: 0,
                    blue: 0,
                };
                caps.zones
            ];
            return;
        }
        let colors = self.transport.read_keyboard_colors().unwrap_or_default();
        if colors.len() != caps.zones {
            return;
        }
        let brightness = self
            .transport
            .read_keyboard_brightness()
            .ok()
            .flatten()
            .unwrap_or(caps.max_brightness)
            .min(caps.max_brightness)
            .min(u8::MAX as u32) as u8;
        self.current_states = colors
            .into_iter()
            .map(|c| KeyboardBacklightState {
                brightness,
                red: c.r,
                green: c.g,
                blue: c.b,
            })
            .collect();
    }

    pub fn is_available(&self) -> bool {
        self.capabilities
            .as_ref()
            .is_some_and(|caps| caps.zones > 0)
    }

    pub fn snapshot_hardware_state(&mut self) -> Option<KeyboardHardwareSnapshot> {
        if !self.is_available() {
            let _ = self.init();
        }
        let caps = self.capabilities.as_ref().filter(|c| c.zones > 0)?;
        let colors = self.transport.read_keyboard_colors().unwrap_or_default();
        let brightness = self
            .transport
            .read_keyboard_brightness()
            .ok()
            .flatten()
            .or_else(|| self.current_states.first().map(|s| s.brightness as u32));
        let states = if colors.len() == caps.zones {
            let b_val = brightness
                .unwrap_or(caps.max_brightness)
                .min(caps.max_brightness)
                .min(u8::MAX as u32) as u8;
            colors
                .iter()
                .map(|c| KeyboardBacklightState {
                    brightness: b_val,
                    red: c.r,
                    green: c.g,
                    blue: c.b,
                })
                .collect()
        } else if caps.max_red == 0 {
            if let Some(b) = brightness {
                let b_val = b.min(caps.max_brightness).min(u8::MAX as u32) as u8;
                vec![
                    KeyboardBacklightState {
                        brightness: b_val,
                        red: 0,
                        green: 0,
                        blue: 0,
                    };
                    caps.zones
                ]
            } else {
                self.current_states.clone()
            }
        } else {
            let mut fallback = self.current_states.clone();
            if let Some(b) = brightness {
                let b_val = b.min(caps.max_brightness).min(u8::MAX as u32) as u8;
                for state in &mut fallback {
                    state.brightness = b_val;
                }
            }
            fallback
        };
        Some(KeyboardHardwareSnapshot {
            colors,
            brightness,
            states,
        })
    }

    pub fn restore_hardware_state(
        &mut self,
        snapshot: &KeyboardHardwareSnapshot,
    ) -> Result<(), LightingError> {
        if !self.is_available() {
            self.init()?;
        }
        let (max_brightness, max_red, fallback_colors) = {
            let caps = self
                .capabilities
                .as_ref()
                .filter(|c| c.zones > 0)
                .ok_or(LightingError::Unavailable)?;
            let fallback_colors =
                if caps.max_red > 0 && snapshot.colors.is_empty() && !snapshot.states.is_empty() {
                    Some(map_states_by_led_id(caps, &snapshot.states))
                } else {
                    None
                };
            (caps.max_brightness, caps.max_red, fallback_colors)
        };
        let prev_brightness = if snapshot.brightness.is_some() {
            self.transport
                .read_keyboard_brightness()
                .ok()
                .flatten()
                .or_else(|| self.current_states.first().map(|s| s.brightness as u32))
        } else {
            None
        };
        let prev_colors = self.read_prev_colors(max_red);
        let buffer_guard = BufferInputGuard::acquire(Arc::clone(&self.transport))?;
        let write_res = (|| -> Result<(), LightingError> {
            if let Some(brightness) = snapshot.brightness {
                self.transport
                    .write_keyboard_brightness(brightness.min(max_brightness))?;
            }
            if max_red > 0 {
                let zones_res = if !snapshot.colors.is_empty() {
                    self.transport.write_keyboard_zones(&snapshot.colors)
                } else if let Some(colors) = fallback_colors.as_deref() {
                    self.transport.write_keyboard_zones(colors)
                } else {
                    Ok(())
                };
                if let Err(err) = zones_res {
                    let prev_b = snapshot.brightness.and(prev_brightness);
                    self.rollback_hw(prev_b, max_brightness, prev_colors.as_deref());
                    return Err(err);
                }
            }
            Ok(())
        })();
        let release_res = buffer_guard.release();
        write_res?;
        release_res?;
        if !snapshot.states.is_empty() || snapshot.colors.is_empty() {
            self.current_states = snapshot.states.clone();
        } else {
            let brightness = snapshot
                .brightness
                .or(prev_brightness)
                .unwrap_or(max_brightness)
                .min(max_brightness)
                .min(u8::MAX as u32) as u8;
            self.current_states = snapshot
                .colors
                .iter()
                .map(|c| KeyboardBacklightState {
                    brightness,
                    red: c.r,
                    green: c.g,
                    blue: c.b,
                })
                .collect();
        }
        self.current_effect = None;
        Ok(())
    }

    fn read_prev_colors(&self, max_red: u8) -> Option<Vec<RgbColor>> {
        if max_red == 0 {
            return None;
        }
        self.transport
            .read_keyboard_colors()
            .ok()
            .filter(|c| !c.is_empty())
            .or_else(|| {
                if !self.current_states.is_empty() {
                    self.capabilities
                        .as_ref()
                        .map(|caps| map_states_by_led_id(caps, &self.current_states))
                } else {
                    None
                }
            })
    }

    pub fn capabilities(&self) -> Option<&KeyboardCapabilities> {
        self.capabilities.as_ref()
    }

    pub fn capabilities_json(&self) -> String {
        let Some(caps) = self.capabilities.as_ref().filter(|c| c.zones > 0) else {
            return "null".to_string();
        };
        let payload = KeyboardCapabilitiesJson {
            modes: [0],
            zones: caps.zones,
            max_brightness: caps.max_brightness,
            max_red: caps.max_red,
            max_green: caps.max_green,
            max_blue: caps.max_blue,
            led_ids: &caps.led_ids,
        };
        serde_json::to_string(&payload).unwrap_or_else(|_| "null".to_string())
    }

    pub fn current_states(&self) -> &[KeyboardBacklightState] {
        &self.current_states
    }

    pub fn current_states_json(&self) -> String {
        serde_json::to_string(&self.current_states).unwrap_or_else(|_| "[]".to_string())
    }

    pub fn build_default_states_json(&self) -> String {
        let Some(caps) = self.capabilities.as_ref().filter(|c| c.zones > 0) else {
            return "[]".to_string();
        };
        let defaults: Vec<KeyboardBacklightState> = (0..caps.zones)
            .map(|_| KeyboardBacklightState {
                brightness: caps.max_brightness.min(u8::MAX as u32) as u8,
                red: caps.max_red,
                green: caps.max_green,
                blue: caps.max_blue,
            })
            .collect();
        serde_json::to_string(&defaults).unwrap_or_else(|_| "[]".to_string())
    }

    /// Applies states inside an RAII [`BufferInputGuard`], propagating buffer toggle errors (`W1-06`)
    /// and mapping full profiles by physical LED ID without index shifting (`W1-13`).
    pub fn apply_states(&mut self, states: &[KeyboardBacklightState]) -> Result<(), LightingError> {
        let caps = self
            .capabilities
            .as_ref()
            .filter(|c| c.zones > 0)
            .ok_or(LightingError::Unavailable)?;
        if states.is_empty() {
            return Err(LightingError::InvalidConfig(
                "Keyboard states array cannot be empty".into(),
            ));
        }

        let prev_brightness = if caps.max_red > 0 {
            self.transport
                .read_keyboard_brightness()
                .ok()
                .flatten()
                .or_else(|| self.current_states.first().map(|s| s.brightness as u32))
        } else {
            None
        };
        let buffer_guard = BufferInputGuard::acquire(Arc::clone(&self.transport))?;

        let target_brightness = (states[0].brightness as u32).min(caps.max_brightness);
        let clamped_brightness = target_brightness.min(u8::MAX as u32) as u8;
        let clamped_states: Vec<KeyboardBacklightState> = states
            .iter()
            .map(|state| KeyboardBacklightState {
                brightness: clamped_brightness,
                red: if caps.max_red > 0 {
                    state.red.min(caps.max_red)
                } else {
                    state.red
                },
                green: if caps.max_green > 0 {
                    state.green.min(caps.max_green)
                } else {
                    state.green
                },
                blue: if caps.max_blue > 0 {
                    state.blue.min(caps.max_blue)
                } else {
                    state.blue
                },
            })
            .collect();

        let prev_colors = self.read_prev_colors(caps.max_red);

        let write_res = (|| -> Result<(), LightingError> {
            self.transport
                .write_keyboard_brightness(target_brightness)?;

            if caps.max_red > 0 {
                let zone_colors = map_states_by_led_id(caps, &clamped_states);
                if let Err(err) = self.transport.write_keyboard_zones(&zone_colors) {
                    self.rollback_hw(prev_brightness, caps.max_brightness, prev_colors.as_deref());
                    return Err(err);
                }
            }
            Ok(())
        })();

        let release_res = buffer_guard.release();
        write_res?;
        release_res?;

        if clamped_states.len() < caps.zones && clamped_states.len() < self.current_states.len() {
            if self.current_states.len() > caps.zones && caps.led_ids.len() == caps.zones {
                let compact_colors = map_states_by_led_id(caps, &self.current_states);
                self.current_states = compact_colors
                    .into_iter()
                    .map(|c| KeyboardBacklightState {
                        brightness: clamped_brightness,
                        red: c.r,
                        green: c.g,
                        blue: c.b,
                    })
                    .collect();
            }
            for (idx, state) in clamped_states.iter().enumerate() {
                if idx < self.current_states.len() {
                    self.current_states[idx] = *state;
                }
            }
            for untouched in &mut self.current_states[clamped_states.len()..] {
                untouched.brightness = clamped_brightness;
            }
        } else {
            self.current_states = clamped_states;
        }
        self.current_effect = None;
        Ok(())
    }

    /// Applies a native controller hardware lighting effect (`048D:600B` / `048D:CE00`).
    pub fn apply_effect(
        &mut self,
        spec: &crate::transport::HwEffectSpec,
    ) -> Result<(), LightingError> {
        if !self.is_available() {
            self.init()?;
        }
        let caps = self
            .capabilities
            .as_ref()
            .filter(|c| c.zones > 0)
            .ok_or(LightingError::Unavailable)?;
        let clamped_brightness = u32::from(spec.brightness).min(caps.max_brightness).min(255) as u8;
        let mut eff = *spec;
        eff.brightness = clamped_brightness;
        self.transport.write_keyboard_effect(&eff)?;
        self.current_effect = Some(eff);
        for state in &mut self.current_states {
            state.brightness = clamped_brightness;
        }
        Ok(())
    }

    /// Reads the current ITE `0x88` hardware effect register from the keyboard controller.
    pub fn read_hw_effect(
        &mut self,
    ) -> Result<Option<crate::transport::HwEffectReadback>, LightingError> {
        if !self.is_available() {
            let _ = self.init();
        }
        self.transport.read_keyboard_hw_effect()
    }

    /// Saves a pre-OS welcome/boot animation into keyboard MCU Flash (`0x14` + `0x08 ctrl=0x03` + `0x1A`, `save=1`).
    pub fn save_boot_effect(
        &mut self,
        enabled: bool,
        timeout: u8,
        spec: &crate::transport::HwEffectSpec,
    ) -> Result<(), LightingError> {
        if !self.is_available() {
            self.init()?;
        }
        let caps = self
            .capabilities
            .as_ref()
            .filter(|c| c.zones > 0)
            .ok_or(LightingError::Unavailable)?;
        let clamped_brightness = u32::from(spec.brightness).min(caps.max_brightness).min(255) as u8;
        let mut eff = *spec;
        eff.brightness = clamped_brightness;
        self.transport
            .save_keyboard_boot_effect(enabled, timeout, &eff)
    }

    fn apply_raw_states(&mut self, raw: Vec<KeyboardStateDto>) -> Result<(), LightingError> {
        let caps = self
            .capabilities
            .as_ref()
            .filter(|c| c.zones > 0)
            .ok_or(LightingError::Unavailable)?;
        let max_b = caps.max_brightness.min(u8::MAX as u32) as i64;
        let max_r = if caps.max_red > 0 {
            i64::from(caps.max_red)
        } else {
            255
        };
        let max_g = if caps.max_green > 0 {
            i64::from(caps.max_green)
        } else {
            255
        };
        let max_bl = if caps.max_blue > 0 {
            i64::from(caps.max_blue)
        } else {
            255
        };
        if raw.is_empty() {
            return Err(LightingError::InvalidConfig(
                "Keyboard states JSON cannot be empty".into(),
            ));
        }

        let normalized: Vec<KeyboardBacklightState> = raw
            .into_iter()
            .map(|entry| KeyboardBacklightState {
                brightness: entry.brightness.clamp(0, max_b) as u8,
                red: entry.red.clamp(0, max_r) as u8,
                green: entry.green.clamp(0, max_g) as u8,
                blue: entry.blue.clamp(0, max_bl) as u8,
            })
            .collect();

        self.apply_states(&normalized)
    }

    pub fn apply_states_json(&mut self, states_json: &str) -> Result<(), LightingError> {
        let raw: Vec<KeyboardStateDto> = serde_json::from_str(states_json)
            .map_err(|e| LightingError::InvalidConfig(e.to_string()))?;
        self.apply_raw_states(raw)
    }

    pub fn apply_profile_keyboard_json(
        &mut self,
        keyboard_data_json: &str,
    ) -> Result<(), LightingError> {
        #[derive(Deserialize)]
        struct ProfileKeyboardDto {
            states: Option<Vec<KeyboardStateDto>>,
        }
        let dto: ProfileKeyboardDto = serde_json::from_str(keyboard_data_json)
            .map_err(|e| LightingError::InvalidConfig(e.to_string()))?;
        let raw = dto
            .states
            .ok_or_else(|| LightingError::InvalidConfig("Missing keyboard states field".into()))?;
        self.apply_raw_states(raw)
    }

    /// Re-probes keyboard hardware after system resume and re-applies `current_effect` or `current_states`.
    pub fn on_resume(&mut self) -> Result<(), LightingError> {
        self.capabilities = self.transport.detect_keyboard()?;
        if let Some(effect) = self.current_effect {
            if !self.is_available() {
                return Err(LightingError::Unavailable);
            }
            return self.apply_effect(&effect);
        }
        if self.current_states.is_empty() {
            return Ok(());
        }
        if !self.is_available() {
            return Err(LightingError::Unavailable);
        }
        let states = self.current_states.clone();
        self.apply_states(&states)
    }

    fn rollback_hw(&self, b: Option<u32>, max: u32, z: Option<&[RgbColor]>) {
        if let Some(b) = b {
            if let Err(e) = self.transport.write_keyboard_brightness(b.min(max)) {
                eprintln!("ucc-lighting: keyboard brightness rollback failed: {e}");
            }
        }
        if let Some(z) = z {
            if let Err(e) = self.transport.write_keyboard_zones(z) {
                eprintln!("ucc-lighting: keyboard zones rollback failed: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{LightbarCapabilities, LightingTransport};
    use std::sync::Mutex;

    struct FallbackSnapshotTransport {
        zone_writes: Mutex<Vec<Vec<RgbColor>>>,
        brightness_writes: Mutex<Vec<u32>>,
    }

    impl LightingTransport for FallbackSnapshotTransport {
        fn detect_keyboard(&self) -> Result<Option<KeyboardCapabilities>, LightingError> {
            Ok(Some(KeyboardCapabilities {
                zones: 2,
                max_brightness: 255,
                max_red: 255,
                max_green: 255,
                max_blue: 255,
                led_ids: vec![0, 1],
            }))
        }

        fn read_keyboard_brightness(&self) -> Result<Option<u32>, LightingError> {
            Ok(Some(120))
        }

        fn read_keyboard_colors(&self) -> Result<Vec<RgbColor>, LightingError> {
            Err(LightingError::Io(std::io::Error::other(
                "transient sysfs read failure",
            )))
        }

        fn write_keyboard_brightness(&self, brightness: u32) -> Result<(), LightingError> {
            self.brightness_writes.lock().unwrap().push(brightness);
            Ok(())
        }

        fn write_keyboard_zones(&self, colors: &[RgbColor]) -> Result<(), LightingError> {
            self.zone_writes.lock().unwrap().push(colors.to_vec());
            Ok(())
        }

        fn set_keyboard_buffer_input(&self, _enabled: bool) -> Result<(), LightingError> {
            Ok(())
        }

        fn detect_lightbar(&self) -> Result<Option<LightbarCapabilities>, LightingError> {
            Ok(None)
        }

        fn write_lightbar_brightness(&self, _brightness: u32) -> Result<(), LightingError> {
            Ok(())
        }

        fn write_lightbar_color(&self, _color: RgbColor) -> Result<(), LightingError> {
            Ok(())
        }
    }

    #[test]
    fn restore_hardware_state_falls_back_to_snapshot_states_when_colors_empty() {
        let transport = Arc::new(FallbackSnapshotTransport {
            zone_writes: Mutex::new(Vec::new()),
            brightness_writes: Mutex::new(Vec::new()),
        });
        let mut ctrl = KeyboardBacklightController::new(transport.clone());
        ctrl.init().unwrap();
        let initial = vec![
            KeyboardBacklightState {
                brightness: 120,
                red: 10,
                green: 20,
                blue: 30,
            },
            KeyboardBacklightState {
                brightness: 120,
                red: 40,
                green: 50,
                blue: 60,
            },
        ];
        ctrl.apply_states(&initial).unwrap();
        transport.zone_writes.lock().unwrap().clear();

        // Snapshot falls back to current_states when read_keyboard_colors() errors.
        let snap = ctrl.snapshot_hardware_state().unwrap();
        assert!(snap.colors.is_empty());
        assert_eq!(snap.states.len(), 2);

        // Restore must write colors derived from snapshot.states.
        ctrl.restore_hardware_state(&snap).unwrap();
        assert_eq!(
            *transport.zone_writes.lock().unwrap(),
            vec![vec![RgbColor::new(10, 20, 30), RgbColor::new(40, 50, 60)]]
        );
    }

    #[test]
    fn w19_05_restore_hardware_state_propagates_detect_keyboard_io_error() {
        struct FailingDetectTransport;

        impl LightingTransport for FailingDetectTransport {
            fn detect_keyboard(
                &self,
            ) -> Result<Option<crate::transport::KeyboardCapabilities>, LightingError> {
                Err(LightingError::Io(std::io::Error::other(
                    "transient hidraw detect failure",
                )))
            }
            fn set_keyboard_buffer_input(&self, _enabled: bool) -> Result<(), LightingError> {
                Ok(())
            }
            fn write_keyboard_zones(&self, _colors: &[RgbColor]) -> Result<(), LightingError> {
                Ok(())
            }
            fn read_keyboard_colors(&self) -> Result<Vec<RgbColor>, LightingError> {
                Ok(Vec::new())
            }
            fn write_keyboard_brightness(&self, _brightness: u32) -> Result<(), LightingError> {
                Ok(())
            }
            fn detect_lightbar(
                &self,
            ) -> Result<Option<crate::transport::LightbarCapabilities>, LightingError> {
                Ok(None)
            }
            fn write_lightbar_color(&self, _rgb: RgbColor) -> Result<(), LightingError> {
                Ok(())
            }
            fn write_lightbar_brightness(&self, _brightness: u32) -> Result<(), LightingError> {
                Ok(())
            }
        }

        let mut ctrl = KeyboardBacklightController::new(Arc::new(FailingDetectTransport));
        let snap = KeyboardHardwareSnapshot {
            brightness: Some(50),
            colors: vec![RgbColor::WHITE],
            states: Vec::new(),
        };
        let err = ctrl.restore_hardware_state(&snap);
        assert!(
            matches!(err, Err(LightingError::Io(_))),
            "restore_hardware_state must propagate detect_keyboard Io error instead of Unavailable, got {err:?}"
        );
    }

    #[test]
    fn w20_03_white_only_snapshot_populates_states_when_current_states_empty() {
        struct WhiteOnlyTransport {
            brightness: std::sync::Mutex<u32>,
            writes: std::sync::Mutex<Vec<u32>>,
        }
        impl LightingTransport for WhiteOnlyTransport {
            fn detect_keyboard(
                &self,
            ) -> Result<Option<crate::transport::KeyboardCapabilities>, LightingError> {
                Ok(Some(crate::transport::KeyboardCapabilities {
                    zones: 1,
                    max_brightness: 2,
                    max_red: 0,
                    max_green: 0,
                    max_blue: 0,
                    led_ids: Vec::new(),
                }))
            }
            fn set_keyboard_buffer_input(&self, _enabled: bool) -> Result<(), LightingError> {
                Ok(())
            }
            fn write_keyboard_zones(&self, _colors: &[RgbColor]) -> Result<(), LightingError> {
                Ok(())
            }
            fn read_keyboard_colors(&self) -> Result<Vec<RgbColor>, LightingError> {
                Ok(Vec::new())
            }
            fn read_keyboard_brightness(&self) -> Result<Option<u32>, LightingError> {
                Ok(Some(*self.brightness.lock().unwrap()))
            }
            fn write_keyboard_brightness(&self, brightness: u32) -> Result<(), LightingError> {
                *self.brightness.lock().unwrap() = brightness;
                self.writes.lock().unwrap().push(brightness);
                Ok(())
            }
            fn detect_lightbar(
                &self,
            ) -> Result<Option<crate::transport::LightbarCapabilities>, LightingError> {
                Ok(None)
            }
            fn write_lightbar_color(&self, _rgb: RgbColor) -> Result<(), LightingError> {
                Ok(())
            }
            fn write_lightbar_brightness(&self, _brightness: u32) -> Result<(), LightingError> {
                Ok(())
            }
        }

        let transport = Arc::new(WhiteOnlyTransport {
            brightness: std::sync::Mutex::new(2),
            writes: std::sync::Mutex::new(Vec::new()),
        });
        let mut ctrl = KeyboardBacklightController::new(Arc::clone(&transport) as _);
        // Do NOT call hydrate_from_hardware() or apply_states() beforehand; snapshot_hardware_state
        // lazily calls init() on a white-only keyboard where read_keyboard_colors() is empty.
        let snap = ctrl.snapshot_hardware_state().expect("snapshot");
        assert_eq!(snap.brightness, Some(2));
        assert_eq!(
            snap.states,
            vec![KeyboardBacklightState {
                brightness: 2,
                red: 0,
                green: 0,
                blue: 0,
            }],
            "white-only snapshot must synthesize states from brightness when current_states is empty"
        );

        ctrl.apply_states(&[KeyboardBacklightState {
            brightness: 0,
            red: 0,
            green: 0,
            blue: 0,
        }])
        .unwrap();
        ctrl.restore_hardware_state(&snap).unwrap();
        assert_eq!(ctrl.current_states(), snap.states.as_slice());

        transport.writes.lock().unwrap().clear();
        ctrl.on_resume().unwrap();
        assert_eq!(
            *transport.writes.lock().unwrap(),
            vec![2],
            "on_resume after restore_hardware_state must re-apply restored white-only brightness"
        );
    }

    #[test]
    fn on_resume_reapplies_active_effect_until_static_apply_clears_it() {
        use crate::transport::HwEffectSpec;

        struct EffectTrackingTransport {
            effects: Mutex<Vec<HwEffectSpec>>,
            zone_writes: Mutex<Vec<Vec<RgbColor>>>,
            brightness_writes: Mutex<Vec<u32>>,
        }

        impl LightingTransport for EffectTrackingTransport {
            fn detect_keyboard(&self) -> Result<Option<KeyboardCapabilities>, LightingError> {
                Ok(Some(KeyboardCapabilities {
                    zones: 2,
                    max_brightness: 255,
                    max_red: 255,
                    max_green: 255,
                    max_blue: 255,
                    led_ids: vec![0, 1],
                }))
            }
            fn set_keyboard_buffer_input(&self, _enabled: bool) -> Result<(), LightingError> {
                Ok(())
            }
            fn write_keyboard_zones(&self, colors: &[RgbColor]) -> Result<(), LightingError> {
                self.zone_writes.lock().unwrap().push(colors.to_vec());
                Ok(())
            }
            fn read_keyboard_colors(&self) -> Result<Vec<RgbColor>, LightingError> {
                Ok(vec![RgbColor::new(0, 0, 0); 2])
            }
            fn read_keyboard_brightness(&self) -> Result<Option<u32>, LightingError> {
                Ok(Some(100))
            }
            fn write_keyboard_brightness(&self, brightness: u32) -> Result<(), LightingError> {
                self.brightness_writes.lock().unwrap().push(brightness);
                Ok(())
            }
            fn write_keyboard_effect(&self, spec: &HwEffectSpec) -> Result<(), LightingError> {
                self.effects.lock().unwrap().push(*spec);
                Ok(())
            }
            fn detect_lightbar(&self) -> Result<Option<LightbarCapabilities>, LightingError> {
                Ok(None)
            }
            fn write_lightbar_color(&self, _rgb: RgbColor) -> Result<(), LightingError> {
                Ok(())
            }
            fn write_lightbar_brightness(&self, _brightness: u32) -> Result<(), LightingError> {
                Ok(())
            }
        }

        let transport = Arc::new(EffectTrackingTransport {
            effects: Mutex::new(Vec::new()),
            zone_writes: Mutex::new(Vec::new()),
            brightness_writes: Mutex::new(Vec::new()),
        });
        let mut ctrl = KeyboardBacklightController::new(Arc::clone(&transport) as _);
        ctrl.init().unwrap();

        let static_states = vec![
            KeyboardBacklightState {
                brightness: 120,
                red: 10,
                green: 20,
                blue: 30,
            },
            KeyboardBacklightState {
                brightness: 120,
                red: 40,
                green: 50,
                blue: 60,
            },
        ];
        ctrl.apply_states(&static_states).unwrap();

        let effect = HwEffectSpec {
            code: 3,
            speed: 4,
            direction: 1,
            brightness: 200,
            palette: [RgbColor::new(255, 0, 128); 7],
            cycle: false,
        };
        ctrl.apply_effect(&effect).unwrap();
        assert_eq!(transport.effects.lock().unwrap().len(), 1);

        transport.effects.lock().unwrap().clear();
        transport.zone_writes.lock().unwrap().clear();
        transport.brightness_writes.lock().unwrap().clear();

        // Resume must re-apply the active hardware effect instead of overwriting with static states.
        ctrl.on_resume().unwrap();
        assert_eq!(transport.effects.lock().unwrap().as_slice(), &[effect]);
        assert!(transport.zone_writes.lock().unwrap().is_empty());

        // Switching back to static clears current_effect so subsequent resumes restore static states.
        ctrl.apply_states(&static_states).unwrap();
        transport.effects.lock().unwrap().clear();
        transport.zone_writes.lock().unwrap().clear();
        ctrl.on_resume().unwrap();
        assert!(transport.effects.lock().unwrap().is_empty());
        assert_eq!(transport.zone_writes.lock().unwrap().len(), 1);
    }
}
