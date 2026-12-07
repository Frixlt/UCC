// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded per-path handle cache shared by Linux `/dev/hidraw*` and Windows `hid.dll` transports.

#![cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]

use crate::transport::LightingError;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const MAX_OPEN_HANDLES: usize = 16;

type HandleSlot<H> = Arc<Mutex<Option<H>>>;

/// Bounded 16-slot per-path cache of lazily opened OS device handles.
///
/// Each path gets its own `Arc<Mutex<Option<H>>>` slot so concurrent I/O on distinct devices does
/// not serialize behind the map lock, while failed opens or I/O errors immediately evict stale
/// handles.
#[derive(Debug)]
pub(crate) struct HandleSlotCache<H> {
    slots: Arc<Mutex<BTreeMap<String, HandleSlot<H>>>>,
}

impl<H> Default for HandleSlotCache<H> {
    fn default() -> Self {
        Self {
            slots: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }
}

impl<H> Clone for HandleSlotCache<H> {
    fn clone(&self) -> Self {
        Self {
            slots: Arc::clone(&self.slots),
        }
    }
}

impl<H> HandleSlotCache<H> {
    pub(crate) fn clear(&self) {
        self.slots.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    fn evict_slot(&self, key: &str, slot: &HandleSlot<H>) {
        let mut map = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        if map.get(key).is_some_and(|cur| {
            Arc::ptr_eq(cur, slot)
                && Arc::strong_count(cur) == 2
                && cur.try_lock().is_ok_and(|g| g.is_none())
        }) {
            map.remove(key);
        }
    }

    pub(crate) fn with_handle<T>(
        &self,
        key: &str,
        open: impl FnOnce() -> Result<H, LightingError>,
        mut op: impl FnMut(&mut H) -> Result<T, LightingError>,
    ) -> Result<T, LightingError> {
        let slot = {
            let mut map = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = map.get(key) {
                Arc::clone(existing)
            } else {
                if map.len() >= MAX_OPEN_HANDLES {
                    let empty_keys: Vec<String> = map
                        .iter()
                        .filter(|(_, v)| {
                            Arc::strong_count(v) == 1 && v.try_lock().is_ok_and(|g| g.is_none())
                        })
                        .map(|(k, _)| k.clone())
                        .collect();
                    for k in empty_keys {
                        map.remove(&k);
                    }
                    if map.len() >= MAX_OPEN_HANDLES {
                        // Only evict idle slots; evicting an actively borrowed slot would allow
                        // concurrent callers to open duplicate OS handles for the same device.
                        if let Some(evict_key) = map
                            .iter()
                            .find(|(_, v)| Arc::strong_count(v) == 1)
                            .map(|(k, _)| k.clone())
                        {
                            map.remove(&evict_key);
                        } else {
                            return Err(LightingError::Unavailable);
                        }
                    }
                }
                let entry = Arc::new(Mutex::new(None));
                map.insert(key.to_string(), Arc::clone(&entry));
                entry
            }
        };

        let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            match open() {
                Ok(handle) => *guard = Some(handle),
                Err(err) => {
                    drop(guard);
                    self.evict_slot(key, &slot);
                    return Err(err);
                }
            }
        }
        let Some(handle) = guard.as_mut() else {
            drop(guard);
            self.evict_slot(key, &slot);
            return Err(LightingError::Unavailable);
        };
        let res = op(handle);
        if res.is_err() {
            *guard = None;
            drop(guard);
            self.evict_slot(key, &slot);
        }
        res
    }
}
