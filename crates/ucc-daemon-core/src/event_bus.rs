// SPDX-License-Identifier: GPL-3.0-or-later
//! 4-class `EventBus` isolating `State`, `Edge`, `Stream`, and `Safety` channels (`M16 §2.2`).

use std::sync::Mutex;

use thiserror::Error;
use tokio::sync::{broadcast, mpsc, watch};
use ucc_contracts::{LifecycleState, SystemEvent};

use crate::state::ThermalSafetyState;

/// Typed error returned by `EventBus::try_emit_edge`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum EdgeEmitError {
    #[error("edge event channel full (capacity 64)")]
    Full,
    #[error("edge event receiver closed")]
    Closed,
}

/// Snapshot published on the `Safety` watch channel (`M16 §2.2`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafetyLatchSnapshot {
    pub thermal_safety: ThermalSafetyState,
    pub lifecycle: LifecycleState,
    pub arbiter_epoch: u64,
}

impl Default for SafetyLatchSnapshot {
    fn default() -> Self {
        Self {
            thermal_safety: ThermalSafetyState::Normal,
            lifecycle: LifecycleState::Starting,
            arbiter_epoch: 0,
        }
    }
}

/// 4-class event bus isolating `State`, `Edge`, `Stream`, and `Safety` channels (`M16 §2.2`).
pub struct EventBus {
    state_tx: broadcast::Sender<SystemEvent>,
    edge_tx: mpsc::Sender<SystemEvent>,
    edge_rx: Mutex<Option<mpsc::Receiver<SystemEvent>>>,
    stream_tx: watch::Sender<u64>,
    safety_tx: watch::Sender<SafetyLatchSnapshot>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBus {
    /// Creates a new `EventBus` with `broadcast(256)` for `State`, `mpsc(64)` for `Edge`,
    /// `watch` for `Stream` revision ticks, and `watch` for `Safety` latches.
    #[must_use]
    pub fn new() -> Self {
        let (state_tx, _) = broadcast::channel(256);
        let (edge_tx, edge_rx) = mpsc::channel(64);
        let (stream_tx, _) = watch::channel(0u64);
        let (safety_tx, _) = watch::channel(SafetyLatchSnapshot::default());
        Self {
            state_tx,
            edge_tx,
            edge_rx: Mutex::new(Some(edge_rx)),
            stream_tx,
            safety_tx,
        }
    }

    /// Emits a `State` class event (subscribers that lag recover from `StateStore::snapshot()`).
    pub fn emit_state(&self, event: SystemEvent) {
        let _ = self.state_tx.send(event);
    }

    /// Subscribes to `State` class events.
    #[must_use]
    pub fn subscribe_state(&self) -> broadcast::Receiver<SystemEvent> {
        self.state_tx.subscribe()
    }

    /// Emits an `Edge` class event on the isolated `mpsc(64)` channel (never subject to broadcast lag).
    pub fn try_emit_edge(&self, event: SystemEvent) -> Result<(), EdgeEmitError> {
        self.edge_tx.try_send(event).map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => EdgeEmitError::Full,
            mpsc::error::TrySendError::Closed(_) => EdgeEmitError::Closed,
        })
    }

    /// Takes the single consumer receiver for `Edge` events (e.g. `ActionExecutor` input loop).
    pub fn take_edge_receiver(&self) -> Option<mpsc::Receiver<SystemEvent>> {
        self.edge_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    /// Notifies `Stream` subscribers of a monotonic `StateSnapshot::published_revision`.
    pub fn notify_stream(&self, published_revision: u64) {
        self.stream_tx.send_if_modified(|cur| {
            if published_revision > *cur {
                *cur = published_revision;
                true
            } else {
                false
            }
        });
    }

    /// Subscribes to `Stream` revision updates.
    #[must_use]
    pub fn subscribe_stream(&self) -> watch::Receiver<u64> {
        self.stream_tx.subscribe()
    }

    /// Publishes a `Safety` latch snapshot (updates even with 0 subscribers and enforces monotonic epoch).
    pub fn publish_safety(&self, latch: SafetyLatchSnapshot) {
        self.safety_tx.send_if_modified(|cur| {
            if latch.arbiter_epoch >= cur.arbiter_epoch && *cur != latch {
                *cur = latch;
                true
            } else {
                false
            }
        });
    }

    /// Subscribes to `Safety` latch updates.
    #[must_use]
    pub fn subscribe_safety(&self) -> watch::Receiver<SafetyLatchSnapshot> {
        self.safety_tx.subscribe()
    }
}
