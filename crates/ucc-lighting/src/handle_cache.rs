// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded per-path handle cache shared by Linux `/dev/hidraw*` and Windows `hid.dll` transports.

#![cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]

use crate::transport::LightingError;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, TryLockError};

const MAX_OPEN_HANDLES: usize = 16;

type HandleSlot<H> = Arc<Mutex<Option<H>>>;

fn is_slot_empty<H>(slot: &HandleSlot<H>) -> bool {
    match slot.try_lock() {
        Ok(g) => g.is_none(),
        Err(TryLockError::Poisoned(e)) => e.into_inner().is_none(),
        Err(TryLockError::WouldBlock) => false,
    }
}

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

    /// Closes and evicts the cached handle for `key`, if one is currently held.
    ///
    /// On Linux `/dev/hidraw*`, dropping the cached `fs::File` invokes `usbhid_close()` so the
    /// kernel can place idle USB HID lighting controllers into runtime autosuspend.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn close(&self, key: &str) {
        let slot = {
            let map = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            map.get(key).cloned()
        };
        let Some(slot) = slot else {
            return;
        };
        let mut guard = slot.lock().unwrap_or_else(|e| {
            let mut g = e.into_inner();
            *g = None;
            slot.clear_poison();
            g
        });
        *guard = None;
        drop(guard);
        self.evict_slot(key, &slot);
    }

    fn evict_slot(&self, key: &str, slot: &HandleSlot<H>) {
        let mut map = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        if map.get(key).is_some_and(|cur| {
            Arc::ptr_eq(cur, slot) && Arc::strong_count(cur) == 2 && is_slot_empty(cur)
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
                        .filter(|(_, v)| Arc::strong_count(v) == 1 && is_slot_empty(v))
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

        let mut guard = slot.lock().unwrap_or_else(|e| {
            let mut g = e.into_inner();
            *g = None;
            slot.clear_poison();
            g
        });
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

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn keys(&self) -> Vec<String> {
        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect()
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn seed_handle(&self, key: &str, handle: H) {
        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.to_string(), Arc::new(Mutex::new(Some(handle))));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poisoned_slot_is_evicted_after_subsequent_error() {
        let cache: HandleSlotCache<u32> = HandleSlotCache::default();
        let cache_clone = cache.clone();

        let join = std::thread::spawn(move || {
            let _ = cache_clone.with_handle(
                "dev0",
                || Ok(1u32),
                |_handle| -> Result<(), LightingError> {
                    panic!("simulated panic inside handle operation");
                },
            );
        });
        assert!(join.join().is_err());

        let res: Result<(), LightingError> = cache.with_handle(
            "dev0",
            || Ok(2u32),
            |_handle| Err(LightingError::Unavailable),
        );
        assert!(res.is_err());

        let map = cache.slots.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(map.len(), 0);
    }

    #[test]
    fn is_slot_empty_handles_poisoned_and_would_block() {
        let slot: HandleSlot<u32> = Arc::new(Mutex::new(None));
        assert!(is_slot_empty(&slot));

        {
            let _guard = slot.lock().unwrap();
            assert!(!is_slot_empty(&slot));
        }

        let slot_clone = Arc::clone(&slot);
        let _ = std::thread::spawn(move || {
            let _guard = slot_clone.lock().unwrap();
            panic!("poison empty slot");
        })
        .join();
        assert!(slot.is_poisoned());
        assert!(is_slot_empty(&slot));
    }

    #[test]
    fn poisoned_slot_drops_panicked_handle_and_opens_fresh_handle() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cache: HandleSlotCache<u32> = HandleSlotCache::default();
        let open_count = AtomicUsize::new(0);

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = cache.with_handle(
                "dev0",
                || {
                    open_count.fetch_add(1, Ordering::AcqRel);
                    Ok(1u32)
                },
                |_handle| -> Result<(), LightingError> {
                    panic!("simulated panic inside handle operation");
                },
            );
        }));
        assert!(panicked.is_err());
        assert_eq!(open_count.load(Ordering::Acquire), 1);

        let seen = cache
            .with_handle(
                "dev0",
                || {
                    open_count.fetch_add(1, Ordering::AcqRel);
                    Ok(2u32)
                },
                |handle| Ok(*handle),
            )
            .expect("recovery after poisoned slot must succeed with fresh handle");
        assert_eq!(seen, 2u32);
        assert_eq!(open_count.load(Ordering::Acquire), 2);

        let reused = cache
            .with_handle(
                "dev0",
                || {
                    open_count.fetch_add(1, Ordering::AcqRel);
                    Ok(3u32)
                },
                |handle| Ok(*handle),
            )
            .expect("subsequent call must reuse fresh handle");
        assert_eq!(reused, 2u32);
        assert_eq!(open_count.load(Ordering::Acquire), 2);
    }

    #[test]
    fn close_drops_handle_evicts_slot_and_reopens_cleanly() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct DropCounter(Arc<AtomicUsize>);
        impl Drop for DropCounter {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::AcqRel);
            }
        }

        let cache: HandleSlotCache<DropCounter> = HandleSlotCache::default();
        let drops = Arc::new(AtomicUsize::new(0));
        let opens = AtomicUsize::new(0);

        cache
            .with_handle(
                "hidraw0",
                || {
                    opens.fetch_add(1, Ordering::AcqRel);
                    Ok(DropCounter(Arc::clone(&drops)))
                },
                |_| Ok(()),
            )
            .unwrap();
        assert_eq!(opens.load(Ordering::Acquire), 1);
        assert_eq!(drops.load(Ordering::Acquire), 0);

        cache.close("hidraw0");
        assert_eq!(drops.load(Ordering::Acquire), 1);
        assert!(cache
            .slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty());

        // Closing a missing key is a no-op.
        cache.close("hidraw0");

        cache
            .with_handle(
                "hidraw0",
                || {
                    opens.fetch_add(1, Ordering::AcqRel);
                    Ok(DropCounter(Arc::clone(&drops)))
                },
                |_| Ok(()),
            )
            .unwrap();
        assert_eq!(opens.load(Ordering::Acquire), 2);
        assert_eq!(drops.load(Ordering::Acquire), 1);
    }
}
