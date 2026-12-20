// SPDX-License-Identifier: GPL-3.0-or-later
//! Default mock/in-memory [`UccdBackend`] implementation for tests and skeletons.

use crate::backend::UccdBackend;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::RwLock;

/// Default mock/in-memory backend for `UccdInterface`.
#[derive(Debug)]
pub struct DefaultUccdBackend {
    brightness: AtomicI32,
    active_profile_json: RwLock<Option<String>>,
}

impl DefaultUccdBackend {
    pub fn new() -> Self {
        Self {
            brightness: AtomicI32::new(100),
            active_profile_json: RwLock::new(None),
        }
    }
}

impl Default for DefaultUccdBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl UccdBackend for DefaultUccdBackend {
    fn get_display_brightness(&self) -> i32 {
        self.brightness.load(Ordering::SeqCst)
    }

    fn set_display_brightness(&self, brightness: i32) -> bool {
        if !(0..=100).contains(&brightness) {
            return false;
        }
        self.brightness.store(brightness, Ordering::SeqCst);
        true
    }

    fn apply_profile(&self, profile_json: &str) -> bool {
        let Ok(profile) = serde_json::from_str::<ucc_core::profile::UccProfile>(profile_json)
        else {
            return false;
        };
        if profile.validate().is_err() {
            return false;
        }
        match self.active_profile_json.write() {
            Ok(mut lock) => {
                *lock = Some(profile_json.to_string());
                true
            }
            Err(e) => {
                tracing::warn!(
                    "active_profile_json lock poisoned in DefaultUccdBackend::apply_profile: {e}"
                );
                false
            }
        }
    }

    fn get_active_profile_json(&self) -> String {
        if let Ok(lock) = self.active_profile_json.read() {
            if let Some(ref p) = *lock {
                return p.clone();
            }
        }
        r#"{"id":"High Performance [Built-in]","name":"High Performance"}"#.to_string()
    }
}
